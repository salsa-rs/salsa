use crossbeam_utils::CachePadded;
use hashbrown::HashTable;
use hashbrown::hash_table::Entry;
use rustc_hash::FxBuildHasher;
use std::hash::BuildHasher;

use crate::function::Configuration;
use crate::function::memo::{Memo, MemoHeader};
use crate::key::DatabaseKeyIndex;
use crate::plumbing::ZalsaLocal;
use crate::runtime::{ClaimState, WaitResult, Waiters};
use crate::sync::{Mutex, current_thread_id, max_parallelism, thread};
use crate::zalsa::Zalsa;
use crate::zalsa_local::LocalId;
use crate::{Id, IngredientIndex};

pub(crate) type SyncGuard<'me> = crate::sync::MutexGuard<'me, HashTable<SyncState>>;

/// Tracks the keys that are currently being processed; used to coordinate between
/// worker threads.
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
    /// Another handle finished or cancelled. Check the memo again.
    Retry,
    /// Claiming the query results in a cycle.
    Cycle,
}

/// Read-only probe result returned by [`SyncTable::peek_claim`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum PeekResult {
    Unclaimed,
    Running,
    /// Blocking on the current owner would close a query cycle.
    Cycle,
    /// This handle already owns the query through a transferred claim.
    TransferredToCaller,
}

#[derive(Debug)]
pub(crate) struct SyncState {
    owner: Option<LocalId>,
    key: Id,
    reclaimed: bool,
    waiters: Waiters,
}

const _: () = assert!(std::mem::size_of::<SyncState>() == 24);

impl SyncState {
    fn new(key: Id, local: &ZalsaLocal) -> Self {
        Self {
            owner: Some(local.id()),
            key,
            reclaimed: false,
            waiters: Waiters::None,
        }
    }

    #[inline]
    fn owner(&self) -> SyncOwner {
        match (self.owner, self.reclaimed) {
            (Some(owner), false) => SyncOwner::Local(owner),
            (Some(owner), true) => SyncOwner::Reclaimed(owner),
            (None, _) => SyncOwner::Transferred,
        }
    }

    #[inline]
    fn set_owner(&mut self, owner: SyncOwner) {
        match owner {
            SyncOwner::Local(owner) => {
                self.owner = Some(owner);
                self.reclaimed = false;
            }
            SyncOwner::Reclaimed(owner) => {
                self.owner = Some(owner);
                self.reclaimed = true;
            }
            SyncOwner::Transferred => {
                self.owner = None;
                self.reclaimed = false;
            }
        }
    }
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

    /// Claims the query or waits for its owner, unless waiting would form a cycle.
    pub(crate) fn try_claim<'me>(
        &'me self,
        zalsa: &'me Zalsa,
        zalsa_local: &'me ZalsaLocal,
        key_index: Id,
        reentrant: Reentrancy,
    ) -> ClaimResult<'me> {
        if zalsa.has_event_callback() {
            zalsa
                .runtime()
                .record_owner_thread(zalsa_local.id(), current_thread_id());
        }
        let hash = FxBuildHasher.hash_one(key_index);
        let shard = self.shard_for(hash);
        let mut write = shard.syncs.lock();
        match write.entry(
            hash,
            |state| state.key == key_index,
            |state| FxBuildHasher.hash_one(state.key),
        ) {
            Entry::Vacant(entry) => {
                entry.insert(SyncState::new(key_index, zalsa_local));
                ClaimResult::Claimed(ClaimGuard {
                    key_index,
                    zalsa,
                    zalsa_local,
                    shard,
                    mode: ReleaseMode::Default,
                })
            }
            Entry::Occupied(entry) => {
                let state = entry.into_mut();
                let owner = state.owner();
                self.try_claim_occupied(
                    zalsa,
                    zalsa_local,
                    key_index,
                    reentrant,
                    shard,
                    owner,
                    hash,
                    write,
                )
            }
        }
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn try_claim_occupied<'me>(
        &'me self,
        zalsa: &'me Zalsa,
        zalsa_local: &'me ZalsaLocal,
        key_index: Id,
        reentrant: Reentrancy,
        shard: &'me SyncShard,
        owner: SyncOwner,
        hash: u64,
        mut write: crate::sync::MutexGuard<'_, HashTable<SyncState>>,
    ) -> ClaimResult<'me> {
        let key = DatabaseKeyIndex::new(self.ingredient, key_index);
        let mode = match zalsa.runtime().claim_state(key, zalsa_local, owner) {
            ClaimState::Released => {
                let state = write
                    .find_mut(hash, |state| state.key == key_index)
                    .expect("occupied entry disappeared while shard lock was held");
                *state = SyncState::new(key_index, zalsa_local);
                ReleaseMode::Default
            }
            ClaimState::TransferredToCaller => match reentrant {
                Reentrancy::Deny => return ClaimResult::Cycle,
                Reentrancy::Allow => {
                    let state = write
                        .find_mut(hash, |state| state.key == key_index)
                        .expect("occupied entry disappeared while shard lock was held");
                    state.set_owner(SyncOwner::Reclaimed(zalsa_local.id()));
                    ReleaseMode::SelfOnly
                }
            },
            ClaimState::Cycle => return ClaimResult::Cycle,
            ClaimState::Running(wait) => {
                let state = write
                    .find_mut(hash, |state| state.key == key_index)
                    .expect("occupied entry disappeared while shard lock was held");
                if let Waiters::None = state.waiters {
                    state.waiters = Waiters::Direct;
                }
                wait.block_on(zalsa, write);
                return ClaimResult::Retry;
            }
        };
        ClaimResult::Claimed(ClaimGuard {
            key_index,
            zalsa,
            zalsa_local,
            shard,
            mode,
        })
    }

    /// Claims an unclaimed key without waiting or reclaiming a transferred query.
    pub(crate) fn try_claim_if_unclaimed<'me>(
        &'me self,
        zalsa: &'me Zalsa,
        zalsa_local: &'me ZalsaLocal,
        key_index: Id,
    ) -> Option<ClaimGuard<'me>> {
        if zalsa.has_event_callback() {
            zalsa
                .runtime()
                .record_owner_thread(zalsa_local.id(), current_thread_id());
        }
        let hash = FxBuildHasher.hash_one(key_index);
        let shard = self.shard_for(hash);
        let mut write = shard.syncs.lock();
        match write.entry(
            hash,
            |state| state.key == key_index,
            |state| FxBuildHasher.hash_one(state.key),
        ) {
            Entry::Occupied(mut entry) => {
                let SyncOwner::Transferred = entry.get().owner() else {
                    return None;
                };
                let key = DatabaseKeyIndex::new(self.ingredient, key_index);
                let ClaimState::Released =
                    zalsa
                        .runtime()
                        .claim_state(key, zalsa_local, entry.get().owner())
                else {
                    return None;
                };
                *entry.get_mut() = SyncState::new(key_index, zalsa_local);
            }
            Entry::Vacant(entry) => {
                entry.insert(SyncState::new(key_index, zalsa_local));
            }
        }
        Some(ClaimGuard {
            key_index,
            zalsa,
            zalsa_local,
            shard,
            mode: ReleaseMode::Default,
        })
    }

    /// A cycle initializer can run user code while the remote head abandons its wait.
    /// Recheck both ownership and the dependency path before publishing into the head's slot.
    pub(super) fn with_cycle_claim<R>(
        &self,
        zalsa: &Zalsa,
        local: &ZalsaLocal,
        key: Id,
        publish: impl FnOnce() -> Option<R>,
    ) -> Option<R> {
        let hash = FxBuildHasher.hash_one(key);
        let states = self.shard_for(hash).syncs.lock();
        let state = states.find(hash, |state| state.key == key)?;
        let (SyncOwner::Local(owner) | SyncOwner::Reclaimed(owner)) = state.owner() else {
            return None;
        };
        let _cycle = zalsa.runtime().cycle_guard(local.id(), owner)?;
        publish()
    }

    /// Probes whether claiming the given key index would succeed, block, or form a cycle,
    /// without acquiring a claim, allocating, or mutating the dependency graph.
    pub(crate) fn peek_claim(
        &self,
        zalsa: &Zalsa,
        zalsa_local: &ZalsaLocal,
        key_index: Id,
    ) -> PeekResult {
        let hash = FxBuildHasher.hash_one(key_index);
        let states = self.shard_for(hash).syncs.lock();
        let Some(state) = states.find(hash, |state| state.key == key_index) else {
            return PeekResult::Unclaimed;
        };
        let key = DatabaseKeyIndex::new(self.ingredient, key_index);
        match zalsa.runtime().claim_state(key, zalsa_local, state.owner()) {
            ClaimState::Released => PeekResult::Unclaimed,
            ClaimState::TransferredToCaller => PeekResult::TransferredToCaller,
            ClaimState::Cycle => PeekResult::Cycle,
            ClaimState::Running(_) => PeekResult::Running,
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub enum SyncOwner {
    /// Query is owned by this database handle.
    Local(LocalId),

    /// The transfer is still recorded while its owner runs another iteration.
    Reclaimed(LocalId),

    /// The query's lock ownership has been transferred to another query.
    /// E.g. if `a` transfers its ownership to `b`, then only a handle on the critical path
    /// to complete `b` can claim `a` (in most instances, only the handle owning `b` can claim `a`).
    ///
    /// The handle owning `a` is stored in the `DependencyGraph`.
    ///
    /// A query can be marked as `Transferred` even if it has since then been released by the owning query.
    /// In that case, the query is effectively unclaimed and the `Transferred` state is stale. The reason
    /// for this is that it avoids the need for locking each sync table when releasing the transferred queries.
    Transferred,
}

/// Marks an active 'claim' in the synchronization map. The claim is
/// released when this value is dropped.
#[must_use]
pub(crate) struct ClaimGuard<'me> {
    key_index: Id,
    zalsa: &'me Zalsa,
    shard: &'me SyncShard,
    mode: ReleaseMode,
    zalsa_local: &'me ZalsaLocal,
}

impl<'me> ClaimGuard<'me> {
    pub(crate) const fn zalsa(&self) -> &'me Zalsa {
        self.zalsa
    }

    pub(crate) fn zalsa_local(&self) -> &'me ZalsaLocal {
        self.zalsa_local
    }

    pub(crate) const fn database_key_index(&self) -> DatabaseKeyIndex {
        DatabaseKeyIndex::new(self.shard.ingredient, self.key_index)
    }

    pub(crate) fn set_release_mode(&mut self, mode: ReleaseMode) {
        self.mode = mode;
    }

    #[inline]
    fn hash(&self) -> u64 {
        FxBuildHasher.hash_one(self.key_index)
    }

    #[inline]
    fn release(&self, state: SyncState, result: WaitResult) {
        if let (SyncOwner::Local(_), Waiters::None) = (state.owner(), &state.waiters) {
            return;
        }
        self.release_slow(state.waiters, result);
    }

    #[cold]
    #[inline(never)]
    fn release_slow(&self, waiters: Waiters, result: WaitResult) {
        self.zalsa
            .runtime()
            .release_claim(self.database_key_index(), waiters, result);
    }

    #[cold]
    #[inline(never)]
    fn transfer(&self, new_owner: DatabaseKeyIndex, memo: &MemoHeader) -> Option<WaitResult> {
        let source = self.database_key_index();
        let target_hash = FxBuildHasher.hash_one(new_owner.key_index());
        let target_shard = self
            .zalsa
            .lookup_ingredient(new_owner.ingredient_index())
            .as_function()
            .expect("lock owners must be function ingredients")
            .sync_table()
            .shard_for(target_hash);

        // Transfers can run in opposite directions. Acquire distinct shards in address order
        // and acquire the graph last, as a normal claim does.
        let (mut source_states, mut target_states) = match std::ptr::from_ref(self.shard)
            .cmp(&std::ptr::from_ref(target_shard))
        {
            std::cmp::Ordering::Equal => (self.shard.syncs.lock(), None),
            std::cmp::Ordering::Less => (self.shard.syncs.lock(), Some(target_shard.syncs.lock())),
            std::cmp::Ordering::Greater => {
                let target = target_shard.syncs.lock();
                (self.shard.syncs.lock(), Some(target))
            }
        };
        let targets = target_states.as_deref_mut().unwrap_or(&mut source_states);
        let transfer = targets
            .find_mut(target_hash, |state| state.key == new_owner.key_index())
            .and_then(|target| {
                let transfer = self.zalsa.runtime().prepare_transfer(
                    source,
                    self.zalsa_local,
                    new_owner,
                    target.owner(),
                )?;
                target.waiters = Waiters::TransferTarget;
                Some(transfer)
            });
        drop(target_states);

        let mut entry = source_states
            .find_entry(self.hash(), |state| state.key == self.key_index)
            .expect("transfer source must be claimed");
        let Some(transfer) = transfer else {
            // The destination could withdraw its wait while its cooperative callback runs.
            // Make the stale provisional value unavailable before any waiter can reclaim it.
            memo.abandon(source);
            #[cfg(feature = "persistence")]
            self.zalsa.note_interrupted_outputs();
            self.release(entry.remove().0, WaitResult::Cancelled);
            return Some(WaitResult::StackInversion);
        };
        entry.get_mut().set_owner(SyncOwner::Transferred);
        transfer.commit(source_states)
    }

    /// A memo may have changed while waiting for a new owner. Refetch it in that case.
    #[inline]
    pub(super) fn complete<C: Configuration>(mut self, memo: &Memo<C>) -> Option<&Memo<C>> {
        match std::mem::replace(&mut self.mode, ReleaseMode::Released) {
            ReleaseMode::TransferTo(destination) => {
                if let Some(result) = self.transfer(destination, &memo.header) {
                    result.check(self.zalsa_local);
                    return None;
                }
            }
            mode => self.release_mode(mode, WaitResult::Completed),
        }
        Some(memo)
    }

    /// Releases a claim after successful validation, including inside a panicking destructor.
    #[inline]
    pub(super) fn release_verified(self) {
        self.release_mode(self.mode, WaitResult::Completed);
        std::mem::forget(self);
    }

    #[inline]
    fn release_mode(&self, mode: ReleaseMode, result: WaitResult) {
        let mut syncs = self.shard.syncs.lock();
        let mut state = syncs
            .find_entry(self.hash(), |state| state.key == self.key_index)
            .expect("key should only be claimed/released once");
        if let (ReleaseMode::SelfOnly, WaitResult::Completed) = (mode, result) {
            std::hint::cold_path();
            debug_assert!(matches!(state.get().owner(), SyncOwner::Reclaimed(_)));
            state.get_mut().set_owner(SyncOwner::Transferred);
            if let Waiters::Direct | Waiters::TransferTarget = state.get().waiters {
                self.zalsa
                    .runtime()
                    .finish_reclaim(self.database_key_index(), self.zalsa_local.id());
            }
        } else {
            self.release(state.remove().0, result);
        }
    }
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        if let ReleaseMode::Released = self.mode {
            return;
        }
        let result = if !thread::panicking() {
            WaitResult::Completed
        } else if self.zalsa_local.should_trigger_local_cancellation()
            || self.zalsa_local.is_unwinding_cancellation()
        {
            WaitResult::Cancelled
        } else {
            WaitResult::Panicked
        };
        self.release_mode(self.mode, result);
    }
}

impl std::fmt::Debug for SyncTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncTable").finish()
    }
}

/// Controls how the lock is released when the `ClaimGuard` is dropped.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) enum ReleaseMode {
    /// The guard handed its claim to the completion protocol.
    Released,
    /// The default release mode.
    ///
    /// Releases the query for which this claim guard holds the lock and any queries that have
    /// transferred ownership to this query.
    #[default]
    Default,

    /// Only releases the lock for this query. Any query that has transferred ownership to this query
    /// will remain locked.
    ///
    /// If this thread panics, the query will be released as normal (default mode).
    SelfOnly,

    /// Transfers the ownership of the lock to the specified query.
    ///
    /// The query will remain locked and only the handle owning the transfer target will be resumed.
    ///
    /// Completion checks that the destination still depends on the source before transferring.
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

/// Controls whether a handle can reclaim a query whose lock was transferred to one it owns.
///
/// For example: if query `a` transferred its ownership to query `b`, and this handle holds
/// the lock for `b`, then this handle can also claim `a` — but only when using [`Self::Allow`].
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum Reentrancy {
    /// Allow reclaiming a query whose ownership was transferred to a query on this handle.
    Allow,

    /// Only allow claiming unclaimed queries.
    Deny,
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn waiter_on_a_reclaimed_query_retries_after_the_head_withdraws() {
    let (registered, ready) = std::sync::mpsc::channel();
    let zalsa = Zalsa::new(
        Some(Box::new(move |event| {
            if let crate::EventKind::WillBlockOn { .. } = event.kind {
                registered.send(()).unwrap();
            }
        })),
        None,
        Vec::new(),
    );
    let table = SyncTable::new(IngredientIndex::new(0));
    let local = ZalsaLocal::new();
    let id = Id::from_bits(1);
    let key = DatabaseKeyIndex::new(table.ingredient, id);
    let head = DatabaseKeyIndex::new(table.ingredient, Id::from_bits(2));
    let owner = SyncOwner::Local(local.id());
    let hash = FxBuildHasher.hash_one(id);
    let mut shard = table.shard_for(hash).syncs.lock();
    shard.insert_unique(
        hash,
        SyncState {
            owner: None,
            key: id,
            reclaimed: false,
            waiters: Waiters::None,
        },
        |s| FxBuildHasher.hash_one(s.key),
    );
    let runtime = zalsa.runtime();
    let transfer = runtime.prepare_transfer(key, &local, head, owner).unwrap();
    assert_eq!(transfer.commit(shard), None);

    let ClaimResult::Claimed(guard) = table.try_claim(&zalsa, &local, id, Reentrancy::Allow) else {
        panic!("the head can reclaim its participant");
    };
    // The head's wait can unwind after another handle validates the participant
    // but before that handle gives up its temporary claim.
    runtime.release_claim(head, Waiters::TransferTarget, WaitResult::Cancelled);
    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let other = ZalsaLocal::new();
            assert!(matches!(
                table.try_claim(&zalsa, &other, id, Reentrancy::Allow),
                ClaimResult::Retry
            ));
        });
        ready.recv().unwrap();
        guard.release_verified();
        // Fail a stranded waiter instead of hanging the test.
        runtime.release_claim(key, Waiters::Direct, WaitResult::Panicked);
        waiter.join().unwrap();
    });
}
