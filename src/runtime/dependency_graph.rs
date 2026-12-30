use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::function::{SyncGuard, SyncOwner};
use crate::hash::FxIndexMap;
use crate::key::DatabaseKeyIndex;
use crate::runtime::WaitResult;
use crate::sync::thread::ThreadId;
use crate::sync::{Arc, Condvar, MutexGuard};
use crate::tracing;
use crate::zalsa_local::ZalsaLocal;

type QueryDependents = FxHashMap<DatabaseKeyIndex, SmallVec<[ThreadId; 4]>>;
type TransferredDependents = FxHashMap<DatabaseKeyIndex, SmallSet<DatabaseKeyIndex, 4>>;

#[derive(Debug, Default)]
pub(super) struct DependencyGraph {
    /// Each blocked thread waits for one query. When we wake a thread,
    /// we store the result of its wait here. The thread removes its
    /// entry when it resumes.
    waits: FxIndexMap<ThreadId, Wait>,

    /// Encodes the `ThreadId` that are blocked waiting for the result
    /// of a given query.
    query_dependents: QueryDependents,

    /// A `K -> Q` pair indicates that the query `K`'s lock is now owned by the query
    /// `Q`. It's important that `transferred` always forms a tree (must be acyclic),
    /// or else deadlock will result.
    transferred: FxHashMap<DatabaseKeyIndex, (ThreadId, DatabaseKeyIndex)>,

    /// A `K -> [Q]` pair indicates that the query `K` owns the locks of
    /// `Q`. This is the reverse mapping of `transferred` to allow efficient unlocking
    /// of all dependent queries when `K` completes.
    transferred_dependents: TransferredDependents,
}

impl DependencyGraph {
    /// Returns `true` if `from` is `to` or is waiting for `to`, directly or
    /// through other threads. In either case, making `to` wait for `from`
    /// would deadlock.
    pub(super) fn depends_on(&self, mut from: ThreadId, to: ThreadId) -> bool {
        while from != to {
            let Some(Wait::Blocked { blocked_on_id, .. }) = self.waits.get(&from) else {
                return false;
            };
            from = *blocked_on_id;
        }
        true
    }

    /// Register the wait before releasing the sync shard so a concurrent release
    /// cannot miss the waiter. The caller checked that `to_id` does not depend
    /// on `from_id` under the same graph lock.
    pub(super) fn block_on(
        mut me: MutexGuard<'_, Self>,
        from_id: ThreadId,
        database_key: DatabaseKeyIndex,
        to_id: ThreadId,
        query_mutex_guard: SyncGuard<'_>,
        local: &ZalsaLocal,
    ) -> WaitResult {
        assert_ne!(from_id, to_id);
        debug_assert!(!me.waits.contains_key(&from_id));
        debug_assert!(!me.depends_on(to_id, from_id));

        me.query_dependents
            .entry(database_key)
            .or_default()
            .push(from_id);
        let condvar = local.condvar();
        me.waits.insert(
            from_id,
            Wait::Blocked {
                blocked_on_id: to_id,
                condvar: Arc::clone(condvar),
            },
        );
        debug_assert!(me.depends_on(from_id, to_id));
        drop(query_mutex_guard);

        loop {
            me = condvar.wait(me);
            if let Wait::Ready(result) = me.waits[&from_id] {
                me.waits.swap_remove(&from_id);
                return result;
            }
        }
    }

    /// Invoked when runtime `to_id` completes executing
    /// `database_key`.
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
            self.waits[&from_id].wake(wait_result);
        }
    }

    /// Invoked when the query `database_key` completes and it owns the locks of other queries
    /// (the queries transferred their locks to `database_key`).
    pub(super) fn unblock_runtimes_blocked_on_transferred_queries_owned_by(
        &mut self,
        database_key: DatabaseKeyIndex,
        wait_result: WaitResult,
    ) {
        fn unblock_recursive(
            me: &mut DependencyGraph,
            query: DatabaseKeyIndex,
            wait_result: WaitResult,
        ) {
            me.transferred.remove(&query);

            for query in me.transferred_dependents.remove(&query).unwrap_or_default() {
                me.unblock_runtimes_blocked_on(query, wait_result);
                unblock_recursive(me, query, wait_result);
            }
        }

        // If `database_key` is `c` and it has been transferred to `b` earlier, remove its entry.
        tracing::trace!(
            "unblock_runtimes_blocked_on_transferred_queries_owned_by({database_key:?}"
        );

        if let Some((_, owner)) = self.transferred.remove(&database_key) {
            // If this query previously transferred its lock ownership to another query, remove
            // it from that queries dependents as it is now completing.
            self.transferred_dependents
                .get_mut(&owner)
                .unwrap()
                .remove(&database_key);
        }

        unblock_recursive(self, database_key, wait_result);
    }

    pub(super) fn undo_transfer_lock(&mut self, database_key: DatabaseKeyIndex) {
        if let Some((_, owner)) = self.transferred.remove(&database_key) {
            self.transferred_dependents
                .get_mut(&owner)
                .unwrap()
                .remove(&database_key);
        }
    }

    /// Recursively resolves the thread id that currently owns the lock for `database_key`.
    ///
    /// Returns `None` if `database_key` hasn't (or has since then been released) transferred its lock
    /// and the thread id must be looked up in the `SyncTable` instead.
    pub(super) fn thread_id_of_transferred_query(
        &self,
        database_key: DatabaseKeyIndex,
        skip_over: Option<DatabaseKeyIndex>,
    ) -> Option<ThreadId> {
        let &(mut resolved_thread, owner) = self.transferred.get(&database_key)?;

        let mut current_owner = owner;

        while let Some(&(next_thread, next_key)) = self.transferred.get(&current_owner) {
            current_owner = next_key;

            // Ignore the `skip_over` key. E.g. if we have `a -> b -> c` and we want to resolve `a` but are transferring `b` to `c`, then
            // we don't want to resolve `a` to the owner of `c`. But for `a -> c -> b`, we want resolve `a` to the owner of `c` and not `b`
            // (because `b` will be owned by `a`).
            if Some(next_key) == skip_over {
                continue;
            }

            resolved_thread = next_thread;
        }

        Some(resolved_thread)
    }

    /// Modifies the graph so that the lock on `query` (currently owned by `current_thread`) is
    /// transferred to `new_owner` (which is owned by `new_owner_id`).
    ///
    /// Note, this function will block if `new_owner` runs on a different thread, unless `new_owner` is blocked
    /// on current thread after transferring the query ownership.
    ///
    /// Returns `Some` containing the [`WaitResult`] if the transfer blocked on `new_owner`,
    /// or `None` otherwise.
    pub(super) fn transfer_lock(
        mut me: MutexGuard<Self>,
        query: DatabaseKeyIndex,
        current_thread: ThreadId,
        new_owner: DatabaseKeyIndex,
        new_owner_id: SyncOwner,
        guard: SyncGuard,
        local: &ZalsaLocal,
    ) -> Option<WaitResult> {
        let dg = &mut *me;
        let new_owner_thread = match new_owner_id {
            SyncOwner::Thread(thread) => thread,
            SyncOwner::Transferred => {
                // Skip over `query` to skip over any existing mapping from `new_owner` to `query` that may
                // exist from previous transfers.
                dg.thread_id_of_transferred_query(new_owner, Some(query))
                    .expect("new owner should be blocked on `query`")
            }
        };

        debug_assert!(
            new_owner_thread == current_thread || dg.depends_on(new_owner_thread, current_thread),
            "new owner {new_owner:?} ({new_owner_thread:?}) must be blocked on {query:?} ({current_thread:?})"
        );

        let thread_changed = match dg.transferred.entry(query) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                // Transfer `c -> b` and there's no existing entry for `c`.
                entry.insert((new_owner_thread, new_owner));
                current_thread != new_owner_thread
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                // If we transfer to the same owner as before, return immediately as this is a no-op.
                if entry.get() == &(new_owner_thread, new_owner) {
                    return None;
                }

                // `Transfer `c -> b` after a previous `c -> d` mapping.
                // Update the owner and remove the query from the old owner's dependents.
                let &(old_owner_thread, old_owner) = entry.get();

                // For the example below, remove `d` from `b`'s dependents.`
                dg.transferred_dependents
                    .get_mut(&old_owner)
                    .unwrap()
                    .remove(&query);

                entry.insert((new_owner_thread, new_owner));

                // If we have `c -> a -> d` and we now insert a mapping `d -> c`, rewrite the mapping to
                // `d -> c -> a` to avoid cycles.
                //
                // Or, starting with `e -> c -> a -> d -> b` insert `d -> c`. We need to rewrite the tree to
                // ```
                // e -> c -> a -> b
                // d /
                // ```
                //
                // A cycle between transfers can occur when a later iteration has a different outer most query than
                // a previous iteration. The second iteration then hits `cycle_initial` for a different head, (e.g. for `c` where it previously was `d`).
                let mut last_segment = dg.transferred.entry(new_owner);

                while let std::collections::hash_map::Entry::Occupied(mut entry) = last_segment {
                    let source = *entry.key();
                    let next_target = entry.get().1;

                    // If it's `a -> d`, remove `a -> d` and insert an edge from `a -> b`
                    if next_target == query {
                        tracing::trace!(
                            "Remap edge {source:?} -> {next_target:?} to {source:?} -> {old_owner:?} to prevent a cycle",
                        );

                        // Remove `a` from the dependents of `d` and remove the mapping from `a -> d`.
                        dg.transferred_dependents
                            .get_mut(&query)
                            .unwrap()
                            .remove(&source);

                        // if the old mapping was `c -> d` and we now insert `d -> c`, remove `c -> d`
                        if old_owner == new_owner {
                            entry.remove();
                        } else {
                            // otherwise (when `d` pointed to some other query, e.g. `b` in the example),
                            // add an edge from `a` to `b`
                            entry.insert((old_owner_thread, old_owner));
                            dg.transferred_dependents
                                .get_mut(&old_owner)
                                .unwrap()
                                .push(source);
                        }

                        break;
                    }

                    last_segment = dg.transferred.entry(next_target);
                }

                // We simply assume here that the thread has changed because we'd have to walk the entire
                // transferred chaine of `old_owner` to know if the thread has changed. This won't save us much
                // compared to just updating all dependent threads.
                true
            }
        };

        // Register `c` as a dependent of `b`.
        let all_dependents = dg.transferred_dependents.entry(new_owner).or_default();
        debug_assert!(!all_dependents.contains(&new_owner));
        all_dependents.push(query);

        if thread_changed {
            tracing::debug!("Unblocking new owner of transfer target {new_owner:?}");
            dg.unblock_transfer_target(query, new_owner_thread);
            dg.update_transferred_edges(query, new_owner_thread);

            // Block on the new owner, unless new owner is blocked on this query.
            // This is necessary to avoid a race between `fetch` completing and `provisional_retry` blocking on the
            // first cycle head.
            if current_thread != new_owner_thread
                && !dg.depends_on(new_owner_thread, current_thread)
            {
                crate::tracing::debug!(
                    "block_on: thread {current_thread:?} is blocking on {new_owner:?} in thread {new_owner_thread:?}",
                );
                return Some(Self::block_on(
                    me,
                    current_thread,
                    new_owner,
                    new_owner_thread,
                    guard,
                    local,
                ));
            }
        }

        None
    }

    /// Finds the one query in the dependents of the `source_query` (the one that is transferred to a new owner)
    /// on which the `new_owner_id` thread blocks on and unblocks it, to ensure progress.
    fn unblock_transfer_target(&mut self, source_query: DatabaseKeyIndex, new_owner_id: ThreadId) {
        /// Finds the thread that's currently blocking the `new_owner_id` thread.
        ///
        /// Returns `Some` if there's such a thread where the first element is the query
        /// that the thread is blocked on (key into `query_dependents`) and the second element
        /// is the index in the list of blocked threads (index into the `query_dependents` value) for that query.
        fn find_blocked_thread(
            me: &DependencyGraph,
            query: DatabaseKeyIndex,
            new_owner_id: ThreadId,
        ) -> Option<(DatabaseKeyIndex, usize)> {
            if let Some(blocked_threads) = me.query_dependents.get(&query) {
                for (i, id) in blocked_threads.iter().copied().enumerate() {
                    if id == new_owner_id || me.depends_on(new_owner_id, id) {
                        return Some((query, i));
                    }
                }
            }

            me.transferred_dependents
                .get(&query)
                .iter()
                .copied()
                .flatten()
                .find_map(|dependent| find_blocked_thread(me, *dependent, new_owner_id))
        }

        if let Some((query, query_dependents_index)) =
            find_blocked_thread(self, source_query, new_owner_id)
        {
            let blocked_threads = self.query_dependents.get_mut(&query).unwrap();

            let thread_id = blocked_threads.swap_remove(query_dependents_index);
            if blocked_threads.is_empty() {
                self.query_dependents.remove(&query);
            }

            self.waits[&thread_id].wake(WaitResult::Completed);
        }
    }

    fn update_transferred_edges(&mut self, query: DatabaseKeyIndex, new_owner_thread: ThreadId) {
        if let Some(readers) = self.query_dependents.get(&query) {
            for reader in readers {
                let Wait::Blocked { blocked_on_id, .. } = &mut self.waits[reader] else {
                    unreachable!()
                };
                *blocked_on_id = new_owner_thread;
                debug_assert!(!self.depends_on(new_owner_thread, *reader));
            }
        }
        if let Some(children) = self.transferred_dependents.get(&query).cloned() {
            for child in children {
                self.update_transferred_edges(child, new_owner_thread);
            }
        }
    }
}

#[derive(Clone, Debug)]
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

    fn contains(&self, value: &T) -> bool {
        self.0.contains(value)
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

/// The state of one thread in [`DependencyGraph::waits`]. The map key is
/// the ID of the thread that went to sleep.
#[derive(Debug)]
enum Wait {
    Blocked {
        blocked_on_id: ThreadId,
        /// The blocked thread's database handle can only wait on one query
        /// at a time, so notifying this condition variable wakes just that thread.
        condvar: Arc<Condvar>,
    },
    /// The thread has been woken but hasn't yet resumed.
    /// It no longer depends on any other thread to make progress.
    Ready(WaitResult),
}

impl Wait {
    fn wake(&mut self, result: WaitResult) {
        let Self::Blocked { condvar, .. } = std::mem::replace(self, Self::Ready(result)) else {
            unreachable!("a thread can only be woken once");
        };
        condvar.notify_one();
    }
}
