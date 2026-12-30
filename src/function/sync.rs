use crossbeam_utils::CachePadded;
use hashbrown::HashTable;
use hashbrown::hash_table::{Entry, OccupiedEntry};
use rustc_hash::FxBuildHasher;
use std::hash::BuildHasher;

use crate::key::DatabaseKeyIndex;
use crate::plumbing::ZalsaLocal;
use crate::runtime::{
    BlockOnTransferredOwner, BlockResult, BlockTransferredResult, Running, WaitResult,
};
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

pub(crate) enum ClaimResult<'a, Guard = ClaimGuard<'a>> {
    /// Successfully claimed the query.
    Claimed(Guard),
    /// Can't claim the query because another thread is running it or still
    /// holds its lock. Calling [`Running::block_on`] puts this thread to sleep.
    /// Retry the read when it wakes up.
    Running(Running<'a>),
    /// Claiming the query results in a cycle.
    Cycle {
        /// `true` if waiting for a transferred lock would form a cycle.
        /// In that case [`Reentrancy::Allow`] lets a fetch claim the query.
        inner: bool,
    },
}

#[derive(Debug)]
pub(crate) struct SyncState {
    key: Id,

    /// When a thread claims `A` after `A` transferred its lock to `B`, record
    /// the thread claiming `A` here. A different thread may still own `B`.
    id: SyncOwner,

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

    /// Claims the given key index, or blocks if it is running on another thread.
    pub(crate) fn try_claim<'me>(
        &'me self,
        zalsas: Zalsas<'me>,
        key_index: Id,
        reentrant: Reentrancy,
    ) -> ClaimResult<'me> {
        let hash = FxBuildHasher.hash_one(key_index);
        let shard = self.shard_for(hash);
        let mut write = shard.syncs.lock();
        match write.entry(
            hash,
            |state| state.key == key_index,
            |state| FxBuildHasher.hash_one(state.key),
        ) {
            Entry::Occupied(occupied_entry) => {
                let id = match occupied_entry.get().id {
                    SyncOwner::Thread(id) => id,
                    SyncOwner::Transferred => {
                        return match self.try_claim_transferred(
                            zalsas,
                            occupied_entry,
                            shard,
                            reentrant,
                        ) {
                            Ok(claimed) => claimed,
                            Err(other_thread) => ClaimResult::Running(other_thread.block(write)),
                        };
                    }
                };

                occupied_entry.into_mut().needs_release = true;
                match zalsas.zalsa().runtime().block(
                    DatabaseKeyIndex::new(self.ingredient, key_index),
                    id,
                    write,
                ) {
                    BlockResult::Running(blocked_on) => ClaimResult::Running(blocked_on),
                    BlockResult::Cycle => ClaimResult::Cycle { inner: false },
                }
            }
            Entry::Vacant(vacant_entry) => {
                vacant_entry.insert(SyncState {
                    key: key_index,
                    id: SyncOwner::Thread(current_thread_id()),
                    needs_release: false,
                });
                ClaimResult::Claimed(ClaimGuard {
                    key_index,
                    zalsas,
                    shard,
                    mode: ReleaseMode::Default,
                })
            }
        }
    }

    /// Claims the given key index, or blocks if it is running on another thread.
    pub(crate) fn peek_claim<'me>(
        &'me self,
        zalsa: &'me Zalsa,
        key_index: Id,
        reentrant: Reentrancy,
    ) -> ClaimResult<'me, ()> {
        let hash = FxBuildHasher.hash_one(key_index);
        let mut write = self.shard_for(hash).syncs.lock();
        match write.find_entry(hash, |state| state.key == key_index) {
            Ok(occupied_entry) => {
                let id = match occupied_entry.get().id {
                    SyncOwner::Thread(id) => id,
                    SyncOwner::Transferred => {
                        return match self.peek_claim_transferred(zalsa, occupied_entry, reentrant) {
                            Ok(claimed) => claimed,
                            Err(other_thread) => ClaimResult::Running(other_thread.block(write)),
                        };
                    }
                };

                occupied_entry.into_mut().needs_release = true;
                match zalsa.runtime().block(
                    DatabaseKeyIndex::new(self.ingredient, key_index),
                    id,
                    write,
                ) {
                    BlockResult::Running(blocked_on) => ClaimResult::Running(blocked_on),
                    BlockResult::Cycle => ClaimResult::Cycle { inner: false },
                }
            }
            Err(_) => ClaimResult::Claimed(()),
        }
    }

    #[cold]
    #[inline(never)]
    fn try_claim_transferred<'me>(
        &'me self,
        zalsas: Zalsas<'me>,
        mut entry: OccupiedEntry<SyncState>,
        shard: &'me SyncShard,
        reentrant: Reentrancy,
    ) -> Result<ClaimResult<'me>, Box<BlockOnTransferredOwner<'me>>> {
        let key_index = entry.get().key;
        let database_key_index = DatabaseKeyIndex::new(self.ingredient, key_index);
        let thread_id = current_thread_id();

        match zalsas
            .zalsa()
            .runtime()
            .block_transferred(database_key_index, thread_id)
        {
            BlockTransferredResult::ImTheOwner if reentrant.is_allow() => {
                let state = entry.into_mut();
                state.id = SyncOwner::Thread(thread_id);
                state.needs_release = true;

                Ok(ClaimResult::Claimed(ClaimGuard {
                    key_index,
                    zalsas,
                    shard,
                    mode: ReleaseMode::SelfOnly,
                }))
            }
            BlockTransferredResult::ImTheOwner => Ok(ClaimResult::Cycle { inner: true }),
            BlockTransferredResult::OwnedBy(other_thread) => {
                entry.get_mut().needs_release = true;
                Err(other_thread)
            }
            BlockTransferredResult::Released => {
                *entry.get_mut() = SyncState {
                    key: key_index,
                    id: SyncOwner::Thread(thread_id),
                    needs_release: false,
                };
                Ok(ClaimResult::Claimed(ClaimGuard {
                    key_index,
                    zalsas,
                    shard,
                    mode: ReleaseMode::Default,
                }))
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn peek_claim_transferred<'me>(
        &'me self,
        zalsa: &'me Zalsa,
        mut entry: OccupiedEntry<SyncState>,
        reentrant: Reentrancy,
    ) -> Result<ClaimResult<'me, ()>, Box<BlockOnTransferredOwner<'me>>> {
        let key_index = entry.get().key;
        let database_key_index = DatabaseKeyIndex::new(self.ingredient, key_index);
        let thread_id = current_thread_id();

        match zalsa
            .runtime()
            .block_transferred(database_key_index, thread_id)
        {
            BlockTransferredResult::ImTheOwner if reentrant.is_allow() => {
                Ok(ClaimResult::Claimed(()))
            }
            BlockTransferredResult::ImTheOwner => Ok(ClaimResult::Cycle { inner: true }),
            BlockTransferredResult::OwnedBy(other_thread) => {
                entry.get_mut().needs_release = true;
                Err(other_thread)
            }
            BlockTransferredResult::Released => Ok(ClaimResult::Claimed(())),
        }
    }

    /// Marks `key_index` as a transfer target.
    ///
    /// Returns the current `SyncOwner`. The target must be on this thread or
    /// depend on it so that it cannot finish before we attach the transferred lock.
    pub(super) fn mark_as_transfer_target(&self, key_index: Id) -> Option<SyncOwner> {
        let hash = FxBuildHasher.hash_one(key_index);
        let mut syncs = self.shard_for(hash).syncs.lock();
        syncs
            .find_mut(hash, |state| state.key == key_index)
            .map(|state| {
                // Even if nobody waits on this query directly, ClaimGuard::release
                // must release the locks transferred to it and wake their readers.
                state.needs_release = true;
                state.id
            })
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
/// | When we claim `A` | Reuse the memo ([`Self::complete`]) | Must execute ([`Self::start_execution`]) |
/// | --- | --- | --- |
/// | `A` is unlocked | Release `A` | We already hold `A`'s lock |
/// | `B` owns `A`'s lock | Restore `Transferred` | Detach `A`'s lock from `B` |
///
/// After execution, [`Self::complete`] releases or transfers the
/// lock once the new memo is visible. Unwinding releases `A`'s subtree in
/// `Drop` regardless of how we acquired the claim.
#[must_use]
pub(crate) struct ClaimGuard<'me> {
    key_index: Id,
    zalsas: Zalsas<'me>,
    shard: &'me SyncShard,
    mode: ReleaseMode,
}

impl<'me> ClaimGuard<'me> {
    pub(crate) const fn zalsas(&self) -> Zalsas<'me> {
        self.zalsas
    }

    pub(crate) const fn zalsa(&self) -> &'me Zalsa {
        self.zalsas.zalsa()
    }

    pub(crate) fn zalsa_local(&self) -> &'me ZalsaLocal {
        self.zalsas.local()
    }

    pub(crate) const fn database_key_index(&self) -> DatabaseKeyIndex {
        DatabaseKeyIndex::new(self.shard.ingredient, self.key_index)
    }

    pub(crate) fn transfer_to(&mut self, owner: DatabaseKeyIndex) {
        self.mode = ReleaseMode::TransferTo(owner);
    }

    /// Suppose `B` called `A` in the previous iteration. `A` returned first
    /// and transferred its lock to `B`. Checking `A`'s memo leaves the lock with `B`.
    ///
    /// Now suppose `A` runs first and calls `B`. `B` can finish while `A` is still
    /// running. Detach `A` before running it so that when `B` releases its lock,
    /// it doesn't also release `A`'s lock.
    #[inline]
    pub(super) fn start_execution(&mut self) {
        if matches!(self.mode, ReleaseMode::SelfOnly) {
            self.zalsa()
                .runtime()
                .detach_for_execution(self.database_key_index());
            self.mode = ReleaseMode::Default;
        }
    }

    #[inline]
    fn hash(&self) -> u64 {
        FxBuildHasher.hash_one(self.key_index)
    }

    #[cold]
    #[inline(never)]
    fn release_panicking(&self) {
        let hash = self.hash();
        let mut syncs = self.shard.syncs.lock();
        let state = syncs
            .find_entry(hash, |state| state.key == self.key_index)
            .expect("key claimed twice?")
            .remove()
            .0;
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
        self.release(state, result);
    }

    #[inline(always)]
    fn release(&self, state: SyncState, wait_result: WaitResult) {
        if state.needs_release {
            self.zalsa()
                .runtime()
                .release_query(self.database_key_index(), wait_result);
        }
    }

    #[cold]
    #[inline(never)]
    fn release_self(&self) {
        let hash = self.hash();
        let mut syncs = self.shard.syncs.lock();
        let state = syncs
            .find_mut(hash, |state| state.key == self.key_index)
            .expect("missing claim on a query with a transferred lock");
        state.id = SyncOwner::Transferred;
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn transfer(&self, new_owner: DatabaseKeyIndex) -> Option<WaitResult> {
        let hash = self.hash();

        // Get the owning thread of `new_owner`.
        // The thread id is guaranteed to not be stale because `new_owner` must be blocked on `self_key`
        // or `transfer_lock` will panic (at least in debug builds).
        let Some(new_owner_thread_id) = self
            .zalsa()
            .lookup_ingredient(new_owner.ingredient_index())
            .as_function()
            .expect("lock owners must be function ingredients")
            .sync_table()
            .mark_as_transfer_target(new_owner.key_index())
        else {
            self.release(
                self.shard
                    .syncs
                    .lock()
                    .find_entry(hash, |state| state.key == self.key_index)
                    .expect("key should only be claimed/released once")
                    .remove()
                    .0,
                WaitResult::Panicked,
            );

            panic!("new owner to be a locked query")
        };

        let mut syncs = self.shard.syncs.lock();

        let self_key = self.database_key_index();
        tracing::debug!(
            "Transferring lock ownership of {self_key:?} to {new_owner:?} ({new_owner_thread_id:?})"
        );

        let state = syncs
            .find_mut(hash, |state| state.key == self.key_index)
            .expect("missing transfer source");
        state.id = SyncOwner::Transferred;

        self.zalsa().runtime().transfer_lock(
            self_key,
            new_owner,
            new_owner_thread_id,
            syncs,
            self.zalsa_local(),
        )
    }

    /// Completes the claim on the memo, releasing or transferring its lock.
    ///
    /// Returns `true` if the transfer blocked on the new owner. In that
    /// case the caller must fetch the memo again because it may have changed.
    ///
    /// Panics if this thread waited on an owner that panicked.
    pub(crate) fn complete(mut self) -> bool {
        let wait_result = self.drop_impl();
        // The claim has ended. Disarm the guard before propagating a panic
        // so unwinding cannot release the claim again.
        std::mem::forget(self);
        if matches!(wait_result, Some(WaitResult::Panicked)) {
            crate::Cancelled::PropagatedPanic.throw();
        }
        wait_result.is_some()
    }

    fn drop_impl(&mut self) -> Option<WaitResult> {
        match self.mode {
            ReleaseMode::Default => {
                let hash = self.hash();
                let mut syncs = self.shard.syncs.lock();
                let state = syncs
                    .find_entry(hash, |state| state.key == self.key_index)
                    .expect("key should only be claimed/released once")
                    .remove()
                    .0;

                self.release(state, WaitResult::Completed);
                None
            }
            ReleaseMode::SelfOnly => {
                self.release_self();
                None
            }
            ReleaseMode::TransferTo(new_owner) => self.transfer(new_owner),
        }
    }
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.release_panicking();
            return;
        }

        self.drop_impl();
    }
}

impl std::fmt::Debug for SyncTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncTable").finish()
    }
}

/// Controls how the lock is released when the `ClaimGuard` is dropped.
#[derive(Copy, Clone, Debug, Default)]
enum ReleaseMode {
    /// The default release mode.
    ///
    /// Releases the query for which this claim guard holds the lock and any queries that have
    /// transferred ownership to this query.
    #[default]
    Default,

    /// Release the claim by restoring [`SyncOwner::Transferred`] in the sync
    /// table. If another query still owns the lock, leave it with that query.
    /// During unwinding, release all locks in this query's subtree instead.
    SelfOnly,

    /// Transfer this query's lock and all the locks it owns to the specified query.
    ///
    /// Suppose `A` transferred its lock to `B` on `T1` and `T2` is waiting for `A`.
    /// If `B` transfers its lock to a query on `T2`, `T2` now owns `A`'s lock too.
    /// Wake `T2` to retry `A`. Otherwise `T2` would wait for itself.
    ///
    /// The target must be on this thread or depend on it. Otherwise it could
    /// finish before the transfer and leave this query locked forever.
    ///
    /// If this thread panics, the query will be released as normal (default mode).
    TransferTo(DatabaseKeyIndex),
}

impl std::fmt::Debug for ClaimGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimGuard")
            .field("key_index", &self.key_index)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

#[cfg(all(not(feature = "shuttle"), target_pointer_width = "64"))]
const _: [(); std::mem::size_of::<ClaimGuard<'static>>()] = [(); std::mem::size_of::<[usize; 6]>()];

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
    const fn is_allow(self) -> bool {
        matches!(self, Reentrancy::Allow)
    }
}
