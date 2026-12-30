//! # When can a thread wait for a query?
//!
//! `A`, `B` and `C` each stand for a query with specific inputs. Suppose thread
//! `T1` is running `B` and thread `T2` is running `C`. Both call `A`. `T1` gets there
//! first.
//!
//! Before computing `A`, `T1` *claims* `A`. The sync table records that `T1` has
//! the exclusive right to check `A`'s cached result (its *memo*) or run `A`.
//! `T1` also holds `A`'s *lock*, which keeps other threads from running `A`.
//! Normally `T1` releases both the claim and the lock when `A` returns.
//!
//! Can `T2` wait for `A`? If `T1` already waits for `T2`, blocking `T2` would
//! deadlock. [`DependencyGraph::depends_on`] starts at `T1`. If `T1` is
//! blocked, it looks up the query `T1` needs and continues with the thread
//! that owns that query's lock. Reaching `T2` means we found a cycle.
//!
//! Here `T1` is still running, so `T2` can wait. [`DependencyGraph::block_on`]
//! records that `T2` needs `A` in `waits` and that `T1` owns `A`'s lock in `locks`.
//! `T2` goes to sleep. It still holds `C`'s lock.
//!
//! # Why `A` can stay locked after it returns
//!
//! Now `A` calls `B`. `B` is already running on `T1`, so `T1` cannot wait for it.
//! `B` is the *cycle head*, the query called again before it returned.
//! Suppose these queries use fixed-point iteration. On the first iteration,
//! the recursive call returns the value from `B`'s `cycle_initial` function.
//! On later iterations, it returns `B`'s result from the previous iteration.
//!
//! `A`'s result depends on `B`'s value, so `A`'s memo is *provisional* until
//! `B`'s value stabilizes. When `A` returns to `B`, it transfers its lock to `B`.
//! Releasing the lock here would let `T2` run `A` while `B` is still iterating.
//! Each arrow points to the owner.
//!
//! ```text
//! A --owned by--> B --owned by--> T1
//! ```
//!
//! In `locks`, `A` is a child of `B`. `B` is the root of this tree because a
//! thread owns it directly. One thread can own several trees. If `B`
//! releases its lock now, Salsa also releases `A`'s lock and wakes `T2`.
//!
//! # Why `waits` records `A`
//!
//! Suppose `B` now calls `C`. `T1` cannot wait for `T2` because `T2` is waiting
//! for `A`, whose lock `T1` owns through `B`. The call to `C` gets a provisional
//! value for `C` instead. `B` now depends on `C` and transfers its lock to `C`.
//!
//! This would leave `T2` waiting for itself. While holding the graph mutex,
//! [`DependencyGraph::transfer_lock`] marks `T2` ready to retry `A` and
//! changes `B`'s owner. `T2` sees the new tree when it reacquires the mutex.
//!
//! ```text
//! A --owned by--> B --owned by--> C --owned by--> T2
//! ```
//!
//! `T1` can now wait for `C`. Any other thread waiting for `A` still has `A` in
//! `waits`. A cycle check now follows `A`'s parents to `T2`. This costs a
//! lookup per parent but saves updating every reader when `B` moves.
//!
//! # How `T2` can read `A`
//!
//! `T2` owns `C`, so waiting for `A` would mean waiting for itself. `T2` can
//! claim `A` in the sync table while `B` still owns `A`'s lock in the graph.
//! `T2` checks `A`'s memo and keeps the same claim if it needs to run `A`.
//!
//! * To reuse the memo, `T2` releases the claim without detaching `A` from `B`.
//! * Before running `A` again, `T2` detaches `A` from `B`. `B` keeps its own lock.
//!   Releasing `B` can now release only the children still attached to `B`.
//!   If `B` needs to run `A` again, it must claim `A` like any other caller.
//!
//! Now suppose `T2` waits for a query on `T3` and `T3` calls `A`. Waiting
//! for `T2` would deadlock, so `T3` can claim `A` too. Checking whether
//! `A`'s provisional memo is reusable doesn't execute any queries. By the
//! time `T3` can unblock `T2`, it has either released the claim or detached
//! `A`'s lock. Other readers can keep waiting for `A` in both cases.

use rustc_hash::FxHashMap;
use thin_vec::ThinVec;

use crate::function::{SyncGuard, SyncOwner};
use crate::hash::FxIndexMap;
use crate::key::DatabaseKeyIndex;
use crate::runtime::WaitResult;
use crate::sync::thread::ThreadId;
use crate::sync::{Arc, Condvar, MutexGuard};
use crate::tracing;
use crate::zalsa_local::ZalsaLocal;

#[derive(Debug, Default)]
pub(super) struct DependencyGraph {
    /// Each blocked thread waits for one query. When we wake a thread,
    /// we store the result of its wait here. The thread removes its
    /// entry when it resumes.
    waits: FxIndexMap<ThreadId, Wait>,

    /// We add a lock when a thread waits for it or when a transfer
    /// involves it. The sync table alone handles uncontended queries.
    locks: FxHashMap<DatabaseKeyIndex, Lock>,
}

impl DependencyGraph {
    /// Returns `true` if `from` is `to` or is waiting for `to`, directly or
    /// through other threads. In either case, making `to` wait for `from`
    /// would deadlock.
    pub(super) fn depends_on(&self, mut from: ThreadId, to: ThreadId) -> bool {
        while from != to {
            let Some((_, next)) = self.blocked_on(from) else {
                return false;
            };
            from = next;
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

        // Keep the existing owner of a transferred lock. `to_id` may be
        // checking the memo while the owner waits for it.
        me.locks
            .entry(database_key)
            .or_insert_with(|| Lock::new(to_id));

        let condvar = local.condvar();
        me.waits.insert(
            from_id,
            Wait::Blocked {
                query: database_key,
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

    /// Returns the thread at the root of the lock tree. If the sync table
    /// still says `Transferred`, `None` means the owner already released the lock.
    pub(super) fn owner_thread(&self, query: DatabaseKeyIndex) -> Option<ThreadId> {
        self.root(query).map(|(_, thread)| thread)
    }

    /// Makes `query` the root of its own lock tree, executed by `thread`.
    ///
    /// Suppose `A` transferred its lock to `Q` in the previous iteration.
    /// This time `T1` runs `A`, which calls `Q`. If `Q` transfers its lock to a
    /// query on `T2`, all of `Q`'s children go with it. Detaching `A` from `Q`
    /// first keeps `A`'s lock on `T1` while `T1` is still running `A`.
    pub(super) fn detach_for_execution(&mut self, query: DatabaseKeyIndex, thread: ThreadId) {
        let lock = self.locks.entry(query).or_insert_with(|| Lock::new(thread));
        let old = std::mem::replace(&mut lock.owner, LockOwner::Thread(thread));
        self.unlink(query, old);
    }

    /// Release `query` and its descendants and wake their readers with `result`.
    pub(super) fn release(&mut self, query: DatabaseKeyIndex, result: WaitResult) {
        let Some(lock) = self.locks.remove(&query) else {
            return;
        };
        // A fetch can unwind before it detaches the query from its parent.
        self.unlink(query, lock.owner);
        let mut pending = lock.children;
        while let Some(child) = pending.pop() {
            pending.extend(self.locks.remove(&child).unwrap().children);
        }

        // Every blocked reader had a lock on entry. Now only readers of
        // this subtree have lost theirs. One pass over the IndexMap finds
        // them all, with work proportional to its length even if many
        // more threads waited in an earlier revision.
        for wait in self.waits.values_mut() {
            if let Wait::Blocked { query, .. } = wait
                && !self.locks.contains_key(query)
            {
                wait.wake(result);
            }
        }
    }

    /// Transfer an executing query and its subtree. If the new owner can
    /// proceed independently afterwards, wait for it before retrying the read.
    pub(super) fn transfer_lock(
        mut me: MutexGuard<Self>,
        query: DatabaseKeyIndex,
        current_thread: ThreadId,
        new_owner: DatabaseKeyIndex,
        new_owner_id: SyncOwner,
        guard: SyncGuard,
        local: &ZalsaLocal,
    ) -> Option<WaitResult> {
        let new_thread = match new_owner_id {
            SyncOwner::Thread(thread) => thread,
            SyncOwner::Transferred => me.owner_thread(new_owner).expect("missing transfer target"),
        };
        debug_assert!(me.depends_on(new_thread, current_thread));

        // The new owner's only wait path ends at us. If it enters the
        // moving subtree, waking that waiter breaks the path. Otherwise
        // it reaches us through a different root and survives the transfer.
        let should_wait =
            current_thread != new_thread && me.unblock_transfer_target(query, new_thread);
        me.attach(query, new_owner, new_thread);
        debug_assert_eq!(should_wait, !me.depends_on(new_thread, current_thread));

        // Wait here to avoid a race between returning the provisional memo
        // and waiting for its first cycle head.
        if should_wait {
            return Some(Self::block_on(
                me,
                current_thread,
                new_owner,
                new_thread,
                guard,
                local,
            ));
        }

        None
    }

    /// Follow the new owner's wait chain before the transfer redirects it.
    /// Only the edge into the moving subtree would close a cycle. Return true
    /// if we woke that waiter, which can be an intermediate thread in the chain.
    fn unblock_transfer_target(&mut self, query: DatabaseKeyIndex, mut thread: ThreadId) -> bool {
        while let Some((root, next)) = self.blocked_on(thread) {
            if root == query {
                self.waits[&thread].wake(WaitResult::Completed);
                tracing::debug!("Unblocking {thread:?} waiting on the subtree of {query:?}");
                return true;
            }
            thread = next;
        }
        false
    }

    /// Returns the query key and thread currently blocking `id`, or `None`
    /// if `id` isn't waiting or has already been woken.
    ///
    /// Suppose `T2` waits for `A`. If `A` transferred its lock to `B` on `T1`,
    /// this returns `(B, T1)`.
    fn blocked_on(&self, id: ThreadId) -> Option<(DatabaseKeyIndex, ThreadId)> {
        match self.waits.get(&id)? {
            Wait::Blocked { query, .. } => {
                Some(self.root(*query).expect("missing lock for blocked thread"))
            }
            Wait::Ready(_) => None,
        }
    }

    fn root(&self, mut query: DatabaseKeyIndex) -> Option<(DatabaseKeyIndex, ThreadId)> {
        loop {
            match self.locks.get(&query)?.owner {
                LockOwner::Query { parent, .. } => query = parent,
                LockOwner::Thread(thread) => return Some((query, thread)),
            }
        }
    }

    fn attach(&mut self, query: DatabaseKeyIndex, parent: DatabaseKeyIndex, thread: ThreadId) {
        debug_assert_ne!(query, parent);
        debug_assert!(self.root(parent).is_none_or(|(root, _)| root != query));
        let children = &mut self
            .locks
            .entry(parent)
            .or_insert_with(|| Lock::new(thread))
            .children;
        let index = children.len();
        children.push(query);

        let lock = self.locks.entry(query).or_insert_with(|| Lock::new(thread));
        debug_assert!(matches!(lock.owner, LockOwner::Thread(_)));
        lock.owner = LockOwner::Query { parent, index };
    }

    fn unlink(&mut self, query: DatabaseKeyIndex, owner: LockOwner) {
        let LockOwner::Query { parent, index } = owner else {
            return;
        };
        let children = &mut self.locks.get_mut(&parent).unwrap().children;
        let removed = children.swap_remove(index);
        debug_assert_eq!(removed, query);
        if let Some(&moved) = children.get(index) {
            self.locks.get_mut(&moved).unwrap().owner = LockOwner::Query { parent, index };
        }
    }
}

/// The lock for one query in [`DependencyGraph::locks`].
#[derive(Debug)]
struct Lock {
    owner: LockOwner,
    /// Queries that transferred their locks directly to this query.
    /// If `A` transferred to `B` and `B` to `C`, `C` lists only `B`. Releasing `C`
    /// visits `B`'s children to find `A`.
    children: ThinVec<DatabaseKeyIndex>,
}

impl Lock {
    fn new(thread: ThreadId) -> Self {
        Self {
            owner: LockOwner::Thread(thread),
            children: ThinVec::new(),
        }
    }
}

/// The immediate owner of a query's lock. In `A -> B -> T2`, `A`'s owner
/// is `Query { parent: B, .. }` and `B`'s owner is `Thread(T2)`.
#[derive(Copy, Clone, Debug)]
enum LockOwner {
    /// This query is the root of a lock tree owned by the given thread.
    Thread(ThreadId),
    /// This query transferred its lock to `parent` and moves with it.
    Query {
        parent: DatabaseKeyIndex,
        /// This query's position in `locks[&parent].children`. It lets us
        /// detach the query without searching thousands of siblings on
        /// each iteration of a large cycle.
        index: usize,
    },
}

/// The state of one thread in [`DependencyGraph::waits`]. The map key is
/// the ID of the thread that went to sleep.
#[derive(Debug)]
enum Wait {
    /// Cycle detection follows this thread's dependency on `query`.
    Blocked {
        /// The query the thread requested, even if its lock changes hands.
        query: DatabaseKeyIndex,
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

#[cfg(all(test, not(feature = "shuttle")))]
mod tests {
    use super::*;
    use crate::{Id, IngredientIndex};

    fn key(i: u32) -> DatabaseKeyIndex {
        DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_index(i))
    }

    #[test]
    fn detaching_a_child_updates_the_moved_sibling() {
        let mut graph = DependencyGraph::default();
        let thread = crate::sync::current_thread_id();
        let [root, a, b, c, leaf] = [0, 1, 2, 3, 4].map(key);
        for child in [a, b, c] {
            graph.attach(child, root, thread);
        }
        graph.attach(leaf, c, thread);

        // Removing `a` moves `c` into its slot. Removing `c` must keep its own subtree.
        graph.detach_for_execution(a, thread);
        graph.detach_for_execution(c, thread);
        assert_eq!(graph.locks[&root].children, [b]);
        assert_eq!(graph.locks[&c].children, [leaf]);

        graph.release(root, WaitResult::Completed);
        assert!(graph.owner_thread(b).is_none());
        assert_eq!(graph.owner_thread(leaf), Some(thread));
    }

    #[test]
    fn transfer_preserves_a_wait_on_another_root_of_the_same_thread() {
        let mut graph = DependencyGraph::default();
        let [source, other, destination] = [0, 1, 2].map(key);
        let current = crate::sync::current_thread_id();
        let target = std::thread::spawn(crate::sync::current_thread_id)
            .join()
            .unwrap();
        graph.locks.insert(source, Lock::new(current));
        graph.locks.insert(other, Lock::new(current));
        graph.waits.insert(
            target,
            Wait::Blocked {
                query: other,
                condvar: Arc::default(),
            },
        );

        assert!(!graph.unblock_transfer_target(source, target));
        graph.attach(source, destination, target);
        assert!(graph.depends_on(target, current));
        assert_eq!(graph.blocked_on(target), Some((other, current)));
    }

    #[test]
    fn transfer_only_wakes_the_wait_on_the_moving_subtree() {
        let mut graph = DependencyGraph::default();
        let [source, child, other, destination] = [0, 1, 2, 3].map(key);
        let current = crate::sync::current_thread_id();
        let [target, middle, reader] = std::array::from_fn(|_| {
            std::thread::spawn(crate::sync::current_thread_id)
                .join()
                .unwrap()
        });

        // target -> other (middle) -> child (current)
        // reader ------------------> child (current)
        graph.attach(child, source, current);
        graph.locks.insert(other, Lock::new(middle));
        for (thread, query) in [(target, other), (middle, child), (reader, child)] {
            graph.waits.insert(
                thread,
                Wait::Blocked {
                    query,
                    condvar: Arc::default(),
                },
            );
        }

        assert!(graph.unblock_transfer_target(source, target));
        graph.attach(source, destination, target);
        assert!(matches!(
            graph.waits[&middle],
            Wait::Ready(WaitResult::Completed)
        ));
        assert_eq!(graph.blocked_on(target), Some((other, middle)));
        assert_eq!(graph.blocked_on(reader), Some((destination, target)));

        // Releasing the new owner propagates failure only to the remaining
        // reader. The middle thread may still be waiting to take its result.
        graph.release(destination, WaitResult::Panicked);
        assert!(matches!(
            graph.waits[&reader],
            Wait::Ready(WaitResult::Panicked)
        ));
        assert!(matches!(
            graph.waits[&middle],
            Wait::Ready(WaitResult::Completed)
        ));
        assert_eq!(graph.blocked_on(target), Some((other, middle)));
    }
}
