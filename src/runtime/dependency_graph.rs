use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::attach::paused_locals_snapshot;
use crate::function::SyncGuard;
use crate::key::DatabaseKeyIndex;
use crate::runtime::{LockTransfer, WaitResult, YieldOutcome, YieldWaker};
use crate::sync::{Mutex, MutexGuard};
use crate::tracing;
use crate::zalsa_local::{Contention, LocalId, ZalsaLocal};

type QueryDependents = FxHashMap<DatabaseKeyIndex, SmallVec<[LocalId; 4]>>;
type TransferredDependents = FxHashMap<DatabaseKeyIndex, SmallSet<DatabaseKeyIndex, 4>>;

#[derive(Debug, Default)]
pub(super) struct DependencyGraph {
    /// A `(K -> V)` pair in this map indicates that the handle
    /// `K` is blocked on some query executing in the handle `V`.
    /// This encodes a graph that must be acyclic (or else deadlock
    /// will result).
    edges: Edges,

    /// Encodes the [`LocalId`]s that are blocked waiting for the result
    /// of a given query.
    query_dependents: QueryDependents,

    /// When a key K completes which had dependent queries Qs blocked on it,
    /// it stores its `WaitResult` here. As they wake up, each query Q in Qs will
    /// come here to fetch their results.
    wait_results: FxHashMap<LocalId, WaitResult>,

    /// A `K -> (owner, Q)` pair indicates that the query `K`'s lock is now
    /// owned by the query `Q`. It's important that `transferred` always forms a tree (must be
    /// acyclic), or else deadlock will result.
    transferred: FxHashMap<DatabaseKeyIndex, (LocalId, DatabaseKeyIndex)>,

    /// A `K -> [Q]` pair indicates that the query `K` owns the locks of
    /// `Q`. This is the reverse mapping of `transferred` to allow efficient unlocking
    /// of all dependent queries when `K` completes.
    transferred_dependents: TransferredDependents,

    /// Active nested attachments. A suspended parent can only resume when its child returns.
    stack_children: FxHashMap<LocalId, LocalId>,
}

impl DependencyGraph {
    /// True if `from_id` depends on `to_id` purely via query-wait edges.
    ///
    /// (i.e., there is a path from `from_id` to `to_id` in `self.edges`.)
    pub(super) fn depends_on(&self, from_id: LocalId, to_id: LocalId) -> bool {
        self.edges.depends_on(from_id, to_id)
    }

    pub(super) fn push_stack_child(&mut self, parent: LocalId, child: LocalId) {
        assert_ne!(parent, child);
        let std::collections::hash_map::Entry::Vacant(entry) = self.stack_children.entry(parent)
        else {
            panic!("handle {parent:?} already has an active stack child");
        };
        entry.insert(child);
    }

    pub(super) fn pop_stack_child(&mut self, parent: LocalId, child: LocalId) {
        assert_eq!(self.stack_children.remove(&parent), Some(child));
    }

    /// True if any handle in `locals` has a pending [`WaitResult::StackInversion`].
    fn any_has_stack_inversion(&self, locals: &FxHashSet<LocalId>) -> bool {
        locals
            .iter()
            .any(|id| matches!(self.wait_results.get(id), Some(WaitResult::StackInversion)))
    }

    /// True if `start` can reach any handle in `targets` via query-wait edges (`self.edges`)
    /// and/or OS-stack edges (`self.stack_children`).
    fn reaches_via_query_or_stack(&self, start: LocalId, targets: &FxHashSet<LocalId>) -> bool {
        if targets.is_empty() {
            return false;
        }
        if targets.contains(&start) {
            return true;
        }
        // Fast path: when no cooperatively stolen tasks are blocked, only query edges exist.
        if self.stack_children.is_empty() {
            let mut p = start;
            while let Some(q) = self.edges.get(&p).map(|edge| edge.blocked_on_id) {
                if targets.contains(&q) {
                    return true;
                }
                p = q;
            }
            return false;
        }

        let mut visited = FxHashSet::default();
        let mut work: SmallVec<[LocalId; 8]> = SmallVec::new();
        work.push(start);
        while let Some(node) = work.pop() {
            if !visited.insert(node) {
                continue;
            }

            if let Some(next) = self.edges.get(&node).map(|edge| edge.blocked_on_id) {
                if targets.contains(&next) {
                    return true;
                }
                work.push(next);
            }
            if let Some(&child) = self.stack_children.get(&node) {
                if targets.contains(&child) {
                    return true;
                }
                work.push(child);
            }
        }
        false
    }

    /// All waits rewritten by a transfer now point to the same owner. Walk that owner's
    /// reachable graph once per round and cancel the stolen waits that would close cycles.
    fn resolve_stack_inversions(&mut self, owner: LocalId, waiters: &FxHashSet<LocalId>) {
        loop {
            let mut roots = FxHashSet::default();
            let mut visited = FxHashSet::default();
            let mut work = SmallVec::<[(LocalId, Option<LocalId>); 8]>::new();
            work.push((owner, None));
            while let Some((node, first_stack_parent)) = work.pop() {
                if !visited.insert((node, first_stack_parent.is_some())) {
                    continue;
                }
                if let Some(edge) = self.edges.get(&node) {
                    let next = edge.blocked_on_id;
                    if waiters.contains(&next) {
                        if let Some(root) = first_stack_parent {
                            roots.insert(root);
                        }
                    } else {
                        work.push((next, first_stack_parent));
                    }
                }
                if let Some(&child) = self.stack_children.get(&node) {
                    let root = first_stack_parent.unwrap_or(node);
                    if waiters.contains(&child) {
                        if self.edges.contains_key(&child) {
                            roots.insert(root);
                        }
                    } else {
                        work.push((child, Some(root)));
                    }
                }
            }
            let mut changed = false;
            for root in roots {
                changed |= self.unblock_stack_inversion_chain(root);
            }
            if !changed {
                return;
            }
        }
    }

    /// Unblocks every blocked stolen handle stacked above `root` with
    /// [`WaitResult::StackInversion`], returning `true` if at least one blocked edge was removed.
    ///
    /// Stack links remain intact until each nested attachment returns, including through deeper steals
    /// (`B -S-> C -S-> D`) if an intermediate handle `C` already received its `WaitResult` while
    /// `D` is still blocked on top of it.
    fn unblock_stack_inversion_chain(&mut self, mut root: LocalId) -> bool {
        let mut unblocked_any = false;
        while let Some(&child) = self.stack_children.get(&root) {
            if self.unblock_for_stack_inversion(child) {
                unblocked_any = true;
            }
            root = child;
        }
        unblocked_any
    }

    /// Unblocks a single blocked handle due to stack inversion, cleaning up its
    /// `query_dependents` entry so the target query can complete normally.
    fn unblock_for_stack_inversion(&mut self, id: LocalId) -> bool {
        let Some(edge) = self.remove_blocked_edge(id) else {
            return false;
        };
        self.wait_results.insert(id, WaitResult::StackInversion);
        edge.waker.wake();
        true
    }

    /// Removes `id`'s blocked edge from `edges` and `query_dependents`.
    fn remove_blocked_edge(&mut self, id: LocalId) -> Option<Edge> {
        let edge = self.edges.remove(&id)?;

        if let Some(dependents) = self.query_dependents.get_mut(&edge.database_key) {
            if let Some(pos) = dependents.iter().position(|&dep| dep == id) {
                dependents.swap_remove(pos);
            }
            if dependents.is_empty() {
                self.query_dependents.remove(&edge.database_key);
            }
        }

        Some(edge)
    }

    /// Registers the waiter while holding the query shard and graph locks, then calls user
    /// code with both locks released. An unwind removes only this registration.
    pub(super) fn block_on<'a, QueryMutexGuard>(
        dg_mutex: &Mutex<Self>,
        mut dg: MutexGuard<'_, Self>,
        local: &ZalsaLocal,
        database_key: DatabaseKeyIndex,
        to_id: LocalId,
        query_mutex_guard: QueryMutexGuard,
        on_registered: impl FnOnce() -> Option<&'a (dyn Fn(&YieldWaker) -> YieldOutcome + Send + Sync)>,
    ) -> WaitResult {
        struct Registration<'a> {
            graph: &'a Mutex<DependencyGraph>,
            waiter: LocalId,
        }

        impl Drop for Registration<'_> {
            fn drop(&mut self) {
                let mut graph = self.graph.lock();
                graph.remove_blocked_edge(self.waiter);
                graph.wait_results.remove(&self.waiter);
            }
        }

        let from_id = local.id();
        // Reject the wait before registering it or invoking an observer. For a lock
        // transfer the new owner has already been woken and remains responsible for it.
        if let Contention::Abandon = local.contention.get() {
            return WaitResult::StackInversion;
        }
        assert!(
            !dg.edges.contains_key(&from_id) && !dg.wait_results.contains_key(&from_id),
            "handle {from_id:?} already has an outstanding wait"
        );
        let Some(paused) = paused_locals_snapshot() else {
            return WaitResult::StackInversion;
        };
        if !paused.is_empty()
            && (dg.any_has_stack_inversion(&paused)
                || dg.reaches_via_query_or_stack(to_id, &paused))
        {
            return WaitResult::StackInversion;
        }
        if !dg.stack_children.is_empty() {
            dg.resolve_stack_inversions(to_id, &FxHashSet::from_iter([from_id]));
        }

        tracing::debug!(
            "block_on: handle {from_id:?} is blocking on {database_key:?} in handle {to_id:?}"
        );
        let waker = YieldWaker::new();
        dg.edges.insert(
            from_id,
            Edge {
                blocked_on_id: to_id,
                database_key,
                waker: waker.clone(),
            },
        );
        dg.query_dependents
            .entry(database_key)
            .or_default()
            .push(from_id);
        let registration = Registration {
            graph: dg_mutex,
            waiter: from_id,
        };
        drop(query_mutex_guard);
        drop(dg);

        let yield_callback = on_registered();
        loop {
            if let Some(result) = dg_mutex.lock().wait_results.remove(&from_id) {
                std::mem::forget(registration);
                return result;
            }
            if let Some(callback) = yield_callback
                && crate::attach::yield_to_scheduler(from_id, || callback(&waker))
                    == YieldOutcome::Progress
            {
                continue;
            }
            waker.wait();
        }
    }

    /// Invoked when a handle completes executing `database_key`.
    pub(super) fn unblock_runtimes_blocked_on(
        &mut self,
        database_key: DatabaseKeyIndex,
        wait_result: WaitResult,
    ) {
        let dependents = self
            .query_dependents
            .remove(&database_key)
            .unwrap_or_default();

        for from_id in dependents {
            self.unblock_runtime(from_id, wait_result);
        }
    }

    /// Unblock the handle with the given id with the given wait-result.
    /// This will cause it to resume execution (though it will have to grab
    /// the lock on this data structure first, to recover the wait result).
    fn unblock_runtime(&mut self, id: LocalId, wait_result: WaitResult) {
        let edge = self.edges.remove(&id).expect("not blocked");
        self.wait_results.insert(id, wait_result);

        // Now that we have inserted the `wait_results`,
        // notify the handle.
        edge.waker.wake();
    }

    pub(super) fn unblock_transferred(&mut self, key: DatabaseKeyIndex, result: WaitResult) {
        for child in self.transferred_dependents.remove(&key).unwrap_or_default() {
            self.transferred.remove(&child);
            self.unblock_runtimes_blocked_on(child, result);
            self.unblock_transferred(child, result);
        }
    }

    pub(super) fn undo_transfer_lock(&mut self, database_key: DatabaseKeyIndex) {
        if let Some((_, owner)) = self.transferred.remove(&database_key) {
            self.transferred_dependents
                .get_mut(&owner)
                .unwrap()
                .remove(&database_key);
        }
    }

    /// A root cannot adopt an existing descendant as owner. It has no former owner
    /// to inherit the back edge when rotating the transfer tree.
    pub(super) fn can_transfer_to(
        &self,
        source: DatabaseKeyIndex,
        target: DatabaseKeyIndex,
    ) -> bool {
        if self.transferred.contains_key(&source) {
            return source != target;
        }
        let mut candidate = target;
        while candidate != source {
            let Some(&(_, parent)) = self.transferred.get(&candidate) else {
                return true;
            };
            candidate = parent;
        }
        false
    }

    /// Recursively resolves the [`LocalId`] that currently owns the lock for `database_key`.
    ///
    /// Returns `None` if `database_key` hasn't (or has since then been released) transferred its lock
    /// and the owner must be looked up in the `SyncTable` instead.
    pub(super) fn owner_of_transferred_query(
        &self,
        database_key: DatabaseKeyIndex,
        skip_over: Option<DatabaseKeyIndex>,
    ) -> Option<LocalId> {
        let &(mut resolved_owner, owner_key) = self.transferred.get(&database_key)?;

        let mut current_owner = owner_key;

        while let Some(&(next_owner, next_key)) = self.transferred.get(&current_owner) {
            current_owner = next_key;

            // Ignore the `skip_over` key. E.g. if we have `a -> b -> c` and we want to resolve `a` but are transferring `b` to `c`, then
            // we don't want to resolve `a` to the owner of `c`. But for `a -> c -> b`, we want resolve `a` to the owner of `c` and not `b`
            // (because `b` will be owned by `a`).
            if Some(next_key) == skip_over {
                continue;
            }

            resolved_owner = next_owner;
        }

        Some(resolved_owner)
    }
}

impl LockTransfer<'_> {
    /// Publishes the transfer, then waits if the new owner no longer depends on us.
    pub(crate) fn commit(self, guard: SyncGuard<'_>) -> Option<WaitResult> {
        let Self {
            mutex,
            mut graph,
            source: query,
            local,
            destination: new_owner,
            owner: new_owner_local,
        } = self;
        let dg = &mut *graph;
        let current_id = local.id();

        let target = (new_owner_local, new_owner);
        let previous = dg.transferred.insert(query, target);
        let refresh_waiters = match previous {
            Some(previous) if previous != target => {
                let siblings = dg.transferred_dependents.get_mut(&previous.1).unwrap();
                siblings.remove(&query);

                // A later iteration can choose a descendant as its head. For
                // c -> a -> d -> b, transferring d to c must also redirect a to b.
                let mut child = new_owner;
                while let Some(edge) = dg.transferred.get_mut(&child) {
                    if edge.1 == query {
                        *edge = previous;
                        dg.transferred_dependents
                            .get_mut(&query)
                            .unwrap()
                            .remove(&child);
                        dg.transferred_dependents
                            .get_mut(&previous.1)
                            .unwrap()
                            .push(child);
                        break;
                    }
                    child = edge.1;
                }
                true
            }
            // Even an unchanged transfer may have acquired new children and
            // waiters while a different handle temporarily held the claim.
            _ => current_id != new_owner_local,
        };

        if previous != Some(target) {
            dg.transferred_dependents
                .entry(new_owner)
                .or_default()
                .push(query);
        }

        if refresh_waiters {
            tracing::debug!("Unblocking new owner of transfer target {new_owner:?}");
            dg.unblock_transfer_target(query, new_owner_local);
            dg.update_transferred_edges(query, new_owner_local);

            // Block on the new owner, unless new owner is blocked on this query.
            // This is necessary to avoid a race between `fetch` completing and `provisional_retry` blocking on the
            // first cycle head.
            if current_id != new_owner_local && !dg.depends_on(new_owner_local, current_id) {
                // Transferring a claim cannot run scheduler or event callbacks.
                return Some(DependencyGraph::block_on(
                    mutex,
                    graph,
                    local,
                    new_owner,
                    new_owner_local,
                    guard,
                    || None,
                ));
            }
        }

        None
    }
}

impl DependencyGraph {
    /// Finds the one query in the dependents of the `source_query` (the one that is transferred to a new owner)
    /// on which the `new_owner_id` handle blocks on and unblocks it, to ensure progress.
    fn unblock_transfer_target(&mut self, source_query: DatabaseKeyIndex, new_owner_id: LocalId) {
        /// Finds the handle that's currently blocking the `new_owner_id` handle.
        ///
        /// Returns `Some` if there's such a handle where the first element is the query
        /// that the handle is blocked on (key into `query_dependents`) and the second element
        /// is the index in the list of blocked handles (index into the `query_dependents` value) for that query.
        fn find_blocked_handle(
            me: &DependencyGraph,
            query: DatabaseKeyIndex,
            new_owner_id: LocalId,
        ) -> Option<(DatabaseKeyIndex, usize)> {
            if let Some(blocked_handles) = me.query_dependents.get(&query) {
                for (i, id) in blocked_handles.iter().copied().enumerate() {
                    if id == new_owner_id || me.edges.depends_on(new_owner_id, id) {
                        return Some((query, i));
                    }
                }
            }

            me.transferred_dependents
                .get(&query)
                .iter()
                .copied()
                .flatten()
                .find_map(|dependent| find_blocked_handle(me, *dependent, new_owner_id))
        }

        if let Some((query, query_dependents_index)) =
            find_blocked_handle(self, source_query, new_owner_id)
        {
            let blocked_handles = self.query_dependents.get_mut(&query).unwrap();

            let handle_id = blocked_handles.swap_remove(query_dependents_index);
            if blocked_handles.is_empty() {
                self.query_dependents.remove(&query);
            }

            self.unblock_runtime(handle_id, WaitResult::Completed);
        }
    }

    fn update_transferred_edges(&mut self, query: DatabaseKeyIndex, new_owner_id: LocalId) {
        fn update_transferred_edges(
            edges: &mut Edges,
            query_dependents: &QueryDependents,
            transferred_dependents: &TransferredDependents,
            query: DatabaseKeyIndex,
            new_owner_id: LocalId,
            rewritten: &mut FxHashSet<LocalId>,
        ) {
            tracing::trace!("update_transferred_edges({query:?}");
            if let Some(dependents) = query_dependents.get(&query) {
                for dependent in dependents.iter() {
                    let edge = edges.get_mut(dependent).unwrap();

                    tracing::trace!(
                        "Rewrite edge from {:?} to {new_owner_id:?}",
                        edge.blocked_on_id
                    );
                    edge.blocked_on_id = new_owner_id;
                    debug_assert!(
                        !edges.depends_on(new_owner_id, *dependent),
                        "Circular reference between blocked edges: {edges:#?}"
                    );
                    rewritten.insert(*dependent);
                }
            };

            if let Some(dependents) = transferred_dependents.get(&query) {
                for dependent in dependents {
                    update_transferred_edges(
                        edges,
                        query_dependents,
                        transferred_dependents,
                        *dependent,
                        new_owner_id,
                        rewritten,
                    )
                }
            }
        }

        let mut rewritten = FxHashSet::default();
        update_transferred_edges(
            &mut self.edges,
            &self.query_dependents,
            &self.transferred_dependents,
            query,
            new_owner_id,
            &mut rewritten,
        );
        if !self.stack_children.is_empty() && !rewritten.is_empty() {
            self.resolve_stack_inversions(new_owner_id, &rewritten);
        }
    }
}

#[derive(Debug, Default)]
struct Edges(FxHashMap<LocalId, Edge>);

impl Edges {
    fn depends_on(&self, from_id: LocalId, to_id: LocalId) -> bool {
        let mut p = from_id;
        while let Some(q) = self.0.get(&p).map(|edge| edge.blocked_on_id) {
            if q == to_id {
                return true;
            }

            p = q;
        }
        p == to_id
    }

    fn get(&self, id: &LocalId) -> Option<&Edge> {
        self.0.get(id)
    }

    fn get_mut(&mut self, id: &LocalId) -> Option<&mut Edge> {
        self.0.get_mut(id)
    }

    fn contains_key(&self, id: &LocalId) -> bool {
        self.0.contains_key(id)
    }

    fn insert(&mut self, id: LocalId, edge: Edge) {
        self.0.insert(id, edge);
    }

    fn remove(&mut self, id: &LocalId) -> Option<Edge> {
        self.0.remove(id)
    }
}

#[derive(Debug)]
struct SmallSet<T, const N: usize>(SmallVec<[T; N]>);

impl<T, const N: usize> SmallSet<T, N>
where
    T: PartialEq,
{
    const fn new() -> Self {
        Self(SmallVec::new_const())
    }

    fn push(&mut self, value: T) {
        debug_assert!(!self.0.contains(&value));

        self.0.push(value);
    }

    fn remove(&mut self, value: &T) -> bool {
        if let Some(index) = self.0.iter().position(|x| x == value) {
            self.0.swap_remove(index);
            true
        } else {
            false
        }
    }

    fn iter(&self) -> std::slice::Iter<'_, T> {
        self.0.iter()
    }
}

impl<T, const N: usize> IntoIterator for SmallSet<T, N> {
    type Item = T;
    type IntoIter = smallvec::IntoIter<[T; N]>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a, T, const N: usize> IntoIterator for &'a SmallSet<T, N>
where
    T: PartialEq,
{
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<T, const N: usize> Default for SmallSet<T, N>
where
    T: PartialEq,
{
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct Edge {
    blocked_on_id: LocalId,
    database_key: DatabaseKeyIndex,
    waker: YieldWaker,
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn reentrant_wait_cannot_consume_the_outer_registration() {
    use crate::{Id, IngredientIndex};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let graph = Mutex::new(DependencyGraph::default());
    let waiter = ZalsaLocal::new();
    let owner = ZalsaLocal::new();
    let key = DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_bits(1));
    let second = || {
        DependencyGraph::block_on(&graph, graph.lock(), &waiter, key, owner.id(), (), || {
            panic!("registered twice")
        })
    };
    let result =
        DependencyGraph::block_on(&graph, graph.lock(), &waiter, key, owner.id(), (), || {
            assert!(catch_unwind(AssertUnwindSafe(second)).is_err());
            graph
                .lock()
                .unblock_runtimes_blocked_on(key, WaitResult::Completed);
            assert!(catch_unwind(AssertUnwindSafe(second)).is_err());
            None
        });
    assert_eq!(result, WaitResult::Completed);
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn withdrawn_wait_can_no_longer_accept_a_transfer() {
    use crate::function::SyncOwner;
    use crate::runtime::Runtime;
    use crate::{Id, IngredientIndex};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let runtime = Runtime::default();
    let waiter = ZalsaLocal::new();
    let owner = ZalsaLocal::new();
    let candidate = SyncOwner::Local(waiter.id());
    let source = DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_bits(1));
    let destination = DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_bits(2));
    let graph = &*runtime.dependency_graph;
    let result = catch_unwind(AssertUnwindSafe(|| {
        DependencyGraph::block_on(graph, graph.lock(), &waiter, source, owner.id(), (), || {
            assert!(
                runtime
                    .prepare_transfer(source, &owner, destination, candidate)
                    .is_some()
            );
            panic!("withdraw candidate wait");
        })
    }));
    assert!(result.is_err());
    assert!(
        runtime
            .prepare_transfer(source, &owner, destination, candidate)
            .is_none()
    );
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn withdrawing_after_transfer_registration_wakes_the_source() {
    use crate::function::SyncOwner;
    use crate::runtime::Runtime;
    use crate::{Id, IngredientIndex};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::mpsc;

    let runtime = Runtime::default();
    let waiter = ZalsaLocal::new();
    let owner = ZalsaLocal::new();
    let source = DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_bits(1));
    let destination = DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_bits(2));
    let owner_id = owner.id();
    let graph = &*runtime.dependency_graph;
    let (registered, registration) = mpsc::channel();
    let (withdraw, withdrawal) = mpsc::channel();
    std::thread::scope(|scope| {
        let runtime = &runtime;
        scope.spawn(move || {
            let transfer = runtime
                .prepare_transfer(source, &owner, destination, registration.recv().unwrap())
                .unwrap();
            // The caller has marked the target. Race callback unwind against graph publication.
            withdraw.send(()).unwrap();
            let shard = Mutex::default();
            assert_eq!(transfer.commit(shard.lock()), Some(WaitResult::Panicked));
        });
        let result = catch_unwind(AssertUnwindSafe(|| {
            DependencyGraph::block_on(graph, graph.lock(), &waiter, source, owner_id, (), || {
                registered.send(SyncOwner::Local(waiter.id())).unwrap();
                withdrawal.recv().unwrap();
                panic!("withdraw during transfer");
            })
        }));
        assert!(result.is_err());
        runtime.release_claim(
            destination,
            crate::runtime::Waiters::TransferTarget,
            WaitResult::Panicked,
        );
    });
    assert_eq!(graph.lock().owner_of_transferred_query(source, None), None);
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn root_cannot_transfer_to_a_candidate_that_now_depends_on_its_lock() {
    use crate::function::SyncOwner;
    use crate::runtime::Runtime;
    use crate::{Id, IngredientIndex};
    let runtime = Runtime::default();
    let local = ZalsaLocal::new();
    let source = DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_bits(1));
    let destination = DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_bits(2));
    let owner = local.id();
    let shard = Mutex::default();
    let transfer = runtime
        .prepare_transfer(destination, &local, source, SyncOwner::Local(owner))
        .unwrap();
    assert_eq!(transfer.commit(shard.lock()), None);
    assert!(
        runtime
            .prepare_transfer(source, &local, destination, SyncOwner::Transferred)
            .is_none()
    );
    assert_eq!(
        runtime
            .dependency_graph
            .lock()
            .owner_of_transferred_query(destination, None),
        Some(owner)
    );
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn returning_a_reclaimed_participant_redirects_its_new_childs_waiter() {
    use crate::function::SyncOwner;
    use crate::runtime::{Runtime, Waiters};
    use crate::{Id, IngredientIndex};

    let runtime = Runtime::default();
    let graph = &*runtime.dependency_graph;
    let shard = Mutex::default();
    let [head, participant, child, other] =
        [1, 2, 3, 4].map(|id| DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_bits(id)));
    let owner = ZalsaLocal::new();
    let worker = ZalsaLocal::new();
    let waiter = ZalsaLocal::new();
    let transfer = |source, local: &ZalsaLocal, destination, target| {
        let transfer = runtime
            .prepare_transfer(source, local, destination, target)
            .unwrap();
        assert_eq!(transfer.commit(shard.lock()), None);
    };
    let target = SyncOwner::Local(owner.id());
    transfer(participant, &owner, head, target);
    // While the head waits for the worker, the worker reclaims the participant
    // and acquires a child with a waiter of its own.
    let waiting_on_child = || {
        transfer(
            child,
            &worker,
            participant,
            SyncOwner::Reclaimed(worker.id()),
        );
        transfer(participant, &worker, head, target);
        assert!(graph.lock().depends_on(waiter.id(), owner.id()));
        runtime.release_claim(head, Waiters::TransferTarget, WaitResult::Completed);
        None
    };
    let waiting_on_worker = || {
        let result = DependencyGraph::block_on(
            graph,
            graph.lock(),
            &waiter,
            child,
            worker.id(),
            (),
            waiting_on_child,
        );
        assert_eq!(result, WaitResult::Completed);
        runtime.release_claim(other, Waiters::Direct, WaitResult::Completed);
        None
    };
    let result = DependencyGraph::block_on(
        graph,
        graph.lock(),
        &owner,
        other,
        worker.id(),
        (),
        waiting_on_worker,
    );
    assert_eq!(result, WaitResult::Completed);
}
