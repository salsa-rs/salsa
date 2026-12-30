use crossbeam_utils::CachePadded;
use hashbrown::HashTable;
use hashbrown::hash_table::Entry;
use rustc_hash::FxBuildHasher;
use std::hash::BuildHasher;

use crate::key::DatabaseKeyIndex;
use crate::plumbing::ZalsaLocal;
use crate::runtime::{BlockResult, Running, WaitResult};
use crate::sync::{Mutex, current_thread_id, max_parallelism, thread};
use crate::tracing;
use crate::zalsa::{Zalsa, Zalsas};
use crate::{Id, IngredientIndex};

pub(crate) type SyncGuard<'me> = crate::sync::MutexGuard<'me, HashTable<SyncState>>;

/// A thread *claims* a query key before it checks a cached result (a memo)
/// that might be stale or runs the query. The table records which thread
/// has the claim so that two threads can't do this work at the same time.
///
/// Suppose `B` calls `A` and `A` calls `B` again. With fixed-point iteration,
/// the first recursive call returns `B`'s initial value. `A`'s result is
/// provisional because `B`'s value can change in later iterations.
///
/// When `A` returns to `B`, it transfers its lock to `B`. The sync table records
/// [`SyncOwner::Transferred`]. The dependency graph adds `A` to the list of
/// queries whose locks Salsa releases when `B` releases its lock.
///
/// A thread that needs `A` normally waits for `B` to release `A`'s lock.
/// If waiting would form a cycle, [`Reentrancy::Allow`] lets the thread
/// claim `A` while `B` still owns `A`'s lock. Like any other claim, this gives
/// the thread the exclusive right to check `A`'s memo or run `A`.
pub(crate) struct SyncTable {
    shards: Box<[CachePadded<SyncShard>]>,
    ingredient: IngredientIndex,
}

struct SyncShard {
    syncs: Mutex<HashTable<SyncState>>,

    /// Fits into the shard's cache-line padding and keeps it out of `ClaimGuard`.
    ingredient: IngredientIndex,
}

pub(crate) enum ClaimResult<'a> {
    /// Successfully claimed the query.
    Claimed(ClaimGuard<'a>),
    /// Can't claim the query because another thread is running it or still
    /// holds its lock. Calling [`Running::block_on`] puts this thread to sleep.
    /// Retry the read when it wakes up.
    Running(Running<'a>),
    /// Claiming the query results in a cycle.
    Cycle,
}

#[derive(Debug)]
pub(crate) struct SyncState {
    key: Id,

    /// When a thread claims `A` after `A` transferred its lock to `B`, record
    /// the thread claiming `A` here. A different thread may still own `B`.
    owner: SyncOwner,

    /// Set when readers may be waiting or this query has transferred
    /// its lock or received a lock from another query.
    /// This can stay true after the last child detaches. Only a false value
    /// guarantees we can skip the graph when releasing the claim.
    needs_release: bool,
}

impl SyncTable {
    pub(crate) fn new(ingredient: IngredientIndex) -> Self {
        let shard_count = max_parallelism().next_power_of_two().max(2);

        Self {
            shards: (0..shard_count)
                .map(|_| {
                    CachePadded::new(SyncShard {
                        syncs: Mutex::default(),
                        ingredient,
                    })
                })
                .collect(),
            ingredient,
        }
    }

    #[inline]
    fn shard_index(&self, hash: u64) -> usize {
        let hash = hash as usize;
        let shift = usize::BITS - self.shards.len().trailing_zeros();
        (hash << 7) >> shift
    }

    #[inline]
    fn shard_for(&self, hash: u64) -> &SyncShard {
        &self.shards[self.shard_index(hash)]
    }

    /// Try to claim the query. If the claim fails, return [`ClaimResult::Cycle`]
    /// when waiting would deadlock or [`ClaimResult::Running`] otherwise.
    ///
    /// [`Running`] keeps the sync shard and dependency graph locked until
    /// [`Running::block_on`] registers the wait. If the owner could release
    /// the query between the cycle check and registration, we'd miss the wakeup.
    pub(crate) fn try_claim<'me>(
        &'me self,
        zalsas: Zalsas<'me>,
        key_index: Id,
        reentrant: Reentrancy,
    ) -> ClaimResult<'me> {
        let hash = FxBuildHasher.hash_one(key_index);
        let shard = self.shard_for(hash);
        let mut write = shard.syncs.lock();
        let mut entry = write.entry(
            hash,
            |state| state.key == key_index,
            |state| FxBuildHasher.hash_one(state.key),
        );
        let claimed_while_transferred = match &mut entry {
            Entry::Vacant(_) => false,
            Entry::Occupied(occupied) => {
                let state = occupied.get_mut();
                let query = DatabaseKeyIndex::new(self.ingredient, key_index);
                match zalsas
                    .zalsa()
                    .runtime()
                    .prepare_to_block(query, state.owner)
                {
                    BlockResult::Wait(wait) => {
                        state.needs_release = true;
                        return ClaimResult::Running(Running {
                            wait,
                            query_mutex_guard: write,
                        });
                    }
                    // Claim the query now. Detach its lock only if we need to run it.
                    BlockResult::Cycle if reentrant.can_claim_transferred(state.owner) => true,
                    BlockResult::Cycle => {
                        #[cfg(feature = "detailed-trace")]
                        if let SyncOwner::Thread(other_id) = state.owner
                            && other_id != current_thread_id()
                        {
                            tracing::debug!(
                                "block_on: cycle detected for {query:?} in thread {:?} on {other_id:?}",
                                current_thread_id()
                            );
                        }
                        return ClaimResult::Cycle;
                    }
                    BlockResult::Released => false,
                }
            }
        };

        entry.insert(SyncState {
            key: key_index,
            owner: SyncOwner::Thread(current_thread_id()),
            needs_release: claimed_while_transferred,
        });
        ClaimResult::Claimed(ClaimGuard {
            key_index,
            zalsas,
            shard,
            claimed_while_transferred,
        })
    }

    /// Would [`Self::try_claim`] return [`ClaimResult::Cycle`] right now?
    ///
    /// This check releases the locks before returning. To wait for the
    /// query, use [`Self::try_claim`] instead.
    pub(super) fn would_detect_cycle(
        &self,
        zalsa: &Zalsa,
        key_index: Id,
        reentrant: Reentrancy,
    ) -> bool {
        let hash = FxBuildHasher.hash_one(key_index);
        // Keep the shard locked while checking the graph so the claim can't change.
        let syncs = self.shard_for(hash).syncs.lock();
        let Some(state) = syncs.find(hash, |state| state.key == key_index) else {
            return false;
        };

        // A fetch never gets ClaimResult::Cycle for a transferred lock.
        // If waiting would deadlock, it can claim the query. Otherwise
        // it waits for the owner or finds that the lock was released.
        if reentrant.can_claim_transferred(state.owner) {
            return false;
        }
        let query = DatabaseKeyIndex::new(self.ingredient, key_index);
        matches!(
            zalsa.runtime().prepare_to_block(query, state.owner),
            BlockResult::Cycle
        )
    }

    /// Mark the query as a transfer target if it still runs on this thread
    /// or on a thread waiting for us.
    fn mark_as_transfer_target(&self, zalsa: &Zalsa, key_index: Id) -> Option<thread::ThreadId> {
        let hash = FxBuildHasher.hash_one(key_index);
        let mut syncs = self.shard_for(hash).syncs.lock();
        let state = syncs.find_mut(hash, |state| state.key == key_index)?;
        let SyncOwner::Thread(thread) = state.owner else {
            return None;
        };

        // Suppose `B` waits for `X`, whose lock belongs to `A`. Salsa chooses
        // `B` as the outer cycle head for `A`. But `A`'s recovery function can
        // run `X` again and wake `B`. Recheck that waiting for `B` would
        // still deadlock. We run no more queries before transferring the lock.
        let query = DatabaseKeyIndex::new(self.ingredient, key_index);
        if !matches!(
            zalsa.runtime().prepare_to_block(query, state.owner),
            BlockResult::Cycle
        ) {
            return None;
        }

        // Even if nobody waits on this query directly, ClaimGuard::release
        // must release the locks transferred to it and wake their readers.
        state.needs_release = true;
        Some(thread)
    }
}

#[derive(Copy, Clone, Debug)]
pub enum SyncOwner {
    /// This thread holds the claim on the query.
    Thread(thread::ThreadId),

    /// The query transferred its lock to another query.
    ///
    /// If `A` transfers its lock to `B`, releasing `B` removes `A`'s lock from the
    /// dependency graph but leaves `A` marked as `Transferred`. This avoids
    /// locking each transferred query's sync table when `B` releases its lock.
    ///
    /// Since `Transferred` can be stale, check the dependency graph for
    /// the current owner. If the lock is gone, `A` is free to claim.
    Transferred,
}

/// An exclusive claim on a query in the sync table.
///
/// See [`SyncTable`] for how a thread can claim `A` while `B` still owns its
/// lock.
///
/// The sync table records which thread has claimed `A`. This lets us release
/// the sync shard and dependency graph mutexes before checking `A`'s memo.
/// We may need to acquire either mutex again when checking `A`'s dependencies
/// or cycle heads.
///
/// A fetch first checks whether it can reuse `A`'s memo. If it needs to
/// run `A`, it passes the same guard to `execute`.
///
/// | When we claim `A` | Reuse the memo ([`Self::complete_without_execution`]) | Must execute ([`Self::start_execution`]) |
/// | --- | --- | --- |
/// | `A` is unlocked | Release `A` | We already hold `A`'s lock |
/// | `B` owns `A`'s lock | Restore `Transferred` | Detach `A`'s lock from `B` |
///
/// After execution, [`Self::complete_execution`] releases or transfers the
/// lock once the new memo is visible. Unwinding releases `A`'s subtree in
/// `Drop` regardless of how we acquired the claim.
#[must_use]
pub(crate) struct ClaimGuard<'me> {
    key_index: Id,
    zalsas: Zalsas<'me>,
    shard: &'me SyncShard,
    /// Whether another query owned this query's lock when we claimed it.
    /// This stays true even if `start_execution` later detaches the lock.
    claimed_while_transferred: bool,
}

impl<'me> ClaimGuard<'me> {
    pub(crate) const fn zalsa(&self) -> &'me Zalsa {
        self.zalsas.zalsa()
    }

    pub(crate) fn zalsa_local(&self) -> &'me ZalsaLocal {
        self.zalsas.local()
    }

    pub(crate) const fn database_key_index(&self) -> DatabaseKeyIndex {
        DatabaseKeyIndex::new(self.shard.ingredient, self.key_index)
    }

    /// End the claim after `fetch_cold` verified the existing memo.
    ///
    /// If we claimed `A` while `B` owned `A`'s lock, restore `Transferred`.
    pub(super) fn complete_without_execution(self) {
        if !self.claimed_while_transferred {
            self.release_completed();
            return;
        }

        let hash = self.hash();
        let mut syncs = self.shard.syncs.lock();
        let state = syncs
            .find_mut(hash, |state| state.key == self.key_index)
            .expect("missing claim on a query with a transferred lock");
        state.owner = SyncOwner::Transferred;
        // We released the claim. Dropping the guard would also release the subtree.
        std::mem::forget(self);
    }

    /// Suppose `B` called `A` in the previous iteration. `A` returned first
    /// and transferred its lock to `B`. Checking `A`'s memo leaves the lock with `B`.
    ///
    /// Now suppose `A` runs first and calls `B`. `B` can finish while `A` is still
    /// running. Detach `A` before running it so that when `B` releases its lock,
    /// it doesn't also release `A`'s lock.
    #[inline]
    pub(super) fn start_execution(&self) {
        if self.claimed_while_transferred {
            self.zalsa()
                .runtime()
                .detach_for_execution(self.database_key_index());
        }
    }

    /// After publishing the memo, transfer the lock to the outer cycle head, if any.
    /// Returns true if the caller must refetch the memo because we waited
    /// for the new owner or it could already make progress independently.
    ///
    /// Panics if this thread waited on an owner that panicked.
    #[must_use]
    pub(super) fn complete_execution(self, transfer_to: Option<DatabaseKeyIndex>) -> bool {
        let Some(new_owner) = transfer_to else {
            self.release_completed();
            return false;
        };

        self.transfer(new_owner)
    }

    #[inline]
    fn hash(&self) -> u64 {
        FxBuildHasher.hash_one(self.key_index)
    }

    /// Wake readers with `Completed` when this query succeeds.
    ///
    /// A destructor can call this query while unwinding an earlier panic.
    /// Even if the query returns normally, `thread::panicking()` is still
    /// true. Letting `ClaimGuard::drop` release the claim would tell readers
    /// that this query panicked.
    #[inline]
    fn release_completed(self) {
        self.release(WaitResult::Completed);
        std::mem::forget(self);
    }

    #[inline(always)]
    fn release(&self, wait_result: WaitResult) {
        let mut syncs = self.shard.syncs.lock();
        let state = syncs
            .find_entry(self.hash(), |state| state.key == self.key_index)
            .expect("key should only be claimed/released once")
            .remove()
            .0;
        if state.needs_release {
            self.zalsa()
                .runtime()
                .release_query(self.database_key_index(), wait_result);
        }
    }

    #[cold]
    #[inline(never)]
    fn transfer(self, new_owner: DatabaseKeyIndex) -> bool {
        let Some(new_owner_thread_id) = self
            .zalsa()
            .lookup_ingredient(new_owner.ingredient_index())
            .as_function()
            .expect("lock owners must be function ingredients")
            .sync_table()
            .mark_as_transfer_target(self.zalsa(), new_owner.key_index())
        else {
            // The value we read from the outer cycle head was provisional.
            // Retry the read so we don't return it to the caller.
            self.release_completed();
            return true;
        };

        let hash = self.hash();
        let mut syncs = self.shard.syncs.lock();

        let self_key = self.database_key_index();
        tracing::debug!(
            "Transferring lock ownership of {self_key:?} to {new_owner:?} ({new_owner_thread_id:?})"
        );

        let state = syncs
            .find_mut(hash, |state| state.key == self.key_index)
            .expect("missing transfer source");
        state.owner = SyncOwner::Transferred;

        let result = self.zalsa().runtime().transfer_lock(
            self_key,
            new_owner,
            new_owner_thread_id,
            syncs,
            self.zalsa_local(),
        );
        // The lock has been transferred. Disarm this guard before propagating
        // a panic so unwinding cannot release the claim again.
        std::mem::forget(self);
        if matches!(result, Some(WaitResult::Panicked)) {
            crate::Cancelled::PropagatedPanic.throw();
        }
        result.is_some()
    }

    #[cold]
    #[inline(never)]
    fn panic_result(&self) -> WaitResult {
        let result = if self.zalsa_local().should_trigger_local_cancellation() {
            WaitResult::Cancelled
        } else {
            WaitResult::Panicked
        };
        tracing::debug!(
            "Release claim on {:?} due to {:?}",
            self.database_key_index(),
            result
        );
        result
    }
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        // Unwinding releases the subtree even if the lock is still attached to its parent.
        let result = if thread::panicking() {
            self.panic_result()
        } else {
            WaitResult::Completed
        };
        self.release(result);
    }
}

impl std::fmt::Debug for SyncTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncTable").finish()
    }
}

impl std::fmt::Debug for ClaimGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimGuard")
            .field("key_index", &self.key_index)
            .field("claimed_while_transferred", &self.claimed_while_transferred)
            .finish_non_exhaustive()
    }
}

#[cfg(all(not(feature = "shuttle"), target_pointer_width = "64"))]
const _: [(); std::mem::size_of::<ClaimGuard<'static>>()] = [(); std::mem::size_of::<[usize; 5]>()];

// Keep the wait inline without increasing the size of a successful claim.
#[cfg(all(not(feature = "shuttle"), target_pointer_width = "64"))]
const _: [(); std::mem::size_of::<ClaimResult<'static>>()] =
    [(); std::mem::size_of::<ClaimGuard<'static>>()];

#[cfg(all(not(feature = "shuttle"), target_pointer_width = "64"))]
const _: [(); std::mem::size_of::<CachePadded<SyncShard>>()] =
    [(); std::mem::size_of::<CachePadded<Mutex<HashTable<SyncState>>>>()];

/// Controls how to handle a transferred lock when waiting would form a cycle.
/// This happens if the current thread owns the tree or the owner is waiting
/// directly or indirectly on the current thread.
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum Reentrancy {
    /// Allow the thread to claim the query while its lock is still transferred.
    Allow,

    /// Report a cycle in this case.
    Deny,
}

impl Reentrancy {
    const fn can_claim_transferred(self, owner: SyncOwner) -> bool {
        matches!((self, owner), (Self::Allow, SyncOwner::Transferred))
    }
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn checking_for_a_cycle_does_not_require_graph_cleanup() {
    use crate::zalsa::ZalsaDatabase;

    let db = crate::DatabaseImpl::default();
    let table = SyncTable::new(IngredientIndex::new(0));
    let key = Id::from_index(0);
    let ClaimResult::Claimed(guard) = table.try_claim(db.zalsas(), key, Reentrancy::Deny) else {
        unreachable!();
    };

    let zalsa = db.zalsa();
    assert!(table.would_detect_cycle(zalsa, key, Reentrancy::Allow));
    // A recursive call to a running query still reports a cycle.
    assert!(matches!(
        table.try_claim(db.zalsas(), key, Reentrancy::Allow),
        ClaimResult::Cycle
    ));
    std::thread::scope(|scope| {
        scope.spawn(|| assert!(!table.would_detect_cycle(zalsa, key, Reentrancy::Deny)));
    });

    let syncs = guard.shard.syncs.lock();
    let state = syncs.find(guard.hash(), |state| state.key == key).unwrap();
    assert!(!state.needs_release);
}
