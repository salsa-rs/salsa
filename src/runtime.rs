use crossbeam_utils::CachePadded;

use self::dependency_graph::DependencyGraph;
use crate::durability::Durability;
use crate::function::{SyncGuard, SyncOwner};
use crate::key::DatabaseKeyIndex;
use crate::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use crate::sync::thread::ThreadId;
use crate::sync::{Condvar, Mutex, current_thread_id};
use crate::table::Table;
use crate::zalsa::Zalsa;
use crate::zalsa_local::{LocalId, ZalsaLocal};
use crate::{Event, EventKind, Revision};

mod dependency_graph;

/// Result returned by a cooperative yield callback invoked while a query waits for another
/// query that is currently executing concurrently.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum YieldOutcome {
    /// The scheduler executed (or made progress on) a unit of ready work.
    ///
    /// Salsa will re-check whether the awaited query has completed and, if not, may invoke
    /// the callback again before sleeping on an OS condition variable.
    Progress,

    /// No ready work is currently available in the scheduler.
    ///
    /// Salsa parks until the awaited query finishes or its [`YieldWaker`] is woken.
    Idle,
}

/// Wakes a waiting worker so its scheduler can look for ready work again.
#[derive(Clone, Debug)]
pub struct YieldWaker(std::sync::Arc<WaitSignal>);

#[derive(Debug, Default)]
struct WaitSignal {
    state: Mutex<WakeState>,
    ready: Condvar,
}

#[derive(Debug, Default)]
enum WakeState {
    #[default]
    Waiting,
    Notified,
}

impl YieldWaker {
    fn new() -> Self {
        Self(std::sync::Arc::default())
    }

    /// Records a wakeup, including when the worker has yet to return from its callback.
    pub fn wake(&self) {
        *self.0.state.lock() = WakeState::Notified;
        self.0.ready.notify_one();
    }

    fn wait(&self) {
        let mut state = self.0.state.lock();
        while let WakeState::Waiting = *state {
            state = self.0.ready.wait(state);
        }
        *state = WakeState::Waiting;
    }
}

pub(crate) type YieldCallback = Box<dyn Fn(&YieldWaker) -> YieldOutcome + Send + Sync + 'static>;

#[cfg_attr(feature = "persistence", derive(serde::Serialize, serde::Deserialize))]
pub struct Runtime {
    /// Set to true when the current revision has been cancelled.
    /// This is done when we an input is being changed. The flag
    /// is set back to false once the input has been changed.
    #[cfg_attr(feature = "persistence", serde(skip))]
    revision_cancelled: AtomicBool,

    /// Distinguishes provisional cycle results created before and after cancelling other handles
    /// within the same revision. Reset when the revision advances.
    #[cfg_attr(feature = "persistence", serde(skip))]
    cancellation_count: AtomicU8,

    /// Stores the "last change" revision for values of each duration.
    /// This vector is always of length at least 1 (for Durability 0)
    /// but its total length depends on the number of durations. The
    /// element at index 0 is special as it represents the "current
    /// revision".  In general, we have the invariant that revisions
    /// in here are *declining* -- that is, `revisions[i] >=
    /// revisions[i + 1]`, for all `i`. This is because when you
    /// modify a value with durability D, that implies that values
    /// with durability less than D may have changed too.
    revisions: [Revision; Durability::LEN],

    /// The dependency graph tracks which runtimes are blocked on one
    /// another, waiting for queries to terminate.
    ///
    /// Keep the mutex off the cache line that stores the current revision.
    /// Otherwise, locking the graph invalidates a line that every worker
    /// reads when fetching a memo.
    #[cfg_attr(feature = "persistence", serde(skip))]
    dependency_graph: CachePadded<Mutex<DependencyGraph>>,

    /// Lazily records each handle's OS thread id when an event callback is installed
    /// so [`EventKind::WillBlockOn`] can report `other_thread_id` without bloating `SyncState`.
    #[cfg_attr(feature = "persistence", serde(skip))]
    owner_threads: Mutex<crate::hash::FxHashMap<LocalId, ThreadId>>,

    /// Data for instances
    #[cfg_attr(feature = "persistence", serde(skip))]
    table: Table,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum WaitResult {
    Completed,
    Panicked,
    Cancelled,
    StackInversion,
}

impl WaitResult {
    /// Propagate cancellation only after the graph and shard locks have been released.
    pub(crate) fn check(self, local: &ZalsaLocal) {
        match self {
            Self::Panicked => local.unwind_propagated_panic(),
            Self::StackInversion => local.unwind_stack_inversion(),
            Self::Cancelled | Self::Completed => {}
        }
    }
}

/// Hints for which wait lists to drain on release. A waiter may have withdrawn.
#[derive(Debug)]
pub(crate) enum Waiters {
    None,
    Direct,
    /// Includes queries whose locks were transferred here.
    TransferTarget,
}

/// Ownership of an occupied sync-table entry while its shard is locked.
pub(crate) enum ClaimState<'a> {
    /// A transferred claim whose owner has finished.
    Released,
    /// The caller can reclaim a transferred query on the path to its owner.
    TransferredToCaller,
    Cycle,
    Running(PendingWait<'a>),
}

/// Holds the graph lock from cycle detection through waiter registration.
pub(crate) struct PendingWait<'a> {
    mutex: &'a Mutex<DependencyGraph>,
    graph: crate::sync::MutexGuard<'a, DependencyGraph>,
    local: &'a ZalsaLocal,
    database_key: DatabaseKeyIndex,
    other: LocalId,
}

impl PendingWait<'_> {
    pub(crate) fn block_on(self, zalsa: &Zalsa, shard: SyncGuard<'_>) {
        let Self {
            mutex,
            graph,
            local,
            database_key,
            other,
        } = self;
        let result =
            DependencyGraph::block_on(mutex, graph, local, database_key, other, shard, || {
                zalsa.event_while_blocked(|| {
                    Event::new(EventKind::WillBlockOn {
                        other_thread_id: zalsa
                            .runtime()
                            .owner_thread(other)
                            .unwrap_or_else(current_thread_id),
                        database_key,
                    })
                });
                zalsa.yield_callback()
            });
        result.check(local);
    }
}

#[derive(Copy, Clone, Debug)]
pub struct Stamp {
    pub durability: Durability,
    pub changed_at: Revision,
}

pub fn stamp(revision: Revision, durability: Durability) -> Stamp {
    Stamp {
        durability,
        changed_at: revision,
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Runtime {
            revisions: [Revision::start(); Durability::LEN],
            revision_cancelled: Default::default(),
            cancellation_count: Default::default(),
            dependency_graph: Default::default(),
            owner_threads: Default::default(),
            table: Default::default(),
        }
    }
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("Runtime")
            .field("revisions", &self.revisions)
            .field("revision_cancelled", &self.revision_cancelled)
            .field("dependency_graph", &self.dependency_graph)
            .finish()
    }
}

impl Runtime {
    #[cold]
    pub(crate) fn record_owner_thread(&self, id: LocalId, thread_id: ThreadId) {
        self.owner_threads.lock().insert(id, thread_id);
    }

    #[cold]
    pub(crate) fn clear_owner_thread(&self, id: LocalId) {
        self.owner_threads.lock().remove(&id);
    }

    #[cold]
    fn owner_thread(&self, id: LocalId) -> Option<ThreadId> {
        self.owner_threads.lock().get(&id).copied()
    }

    pub(crate) fn push_stack_child(&self, parent: LocalId, child: LocalId) {
        self.dependency_graph.lock().push_stack_child(parent, child);
    }

    pub(crate) fn pop_stack_child(&self, parent: LocalId, child: LocalId) {
        self.dependency_graph.lock().pop_stack_child(parent, child);
    }

    #[inline]
    pub(crate) fn current_revision(&self) -> Revision {
        self.revisions[0]
    }

    /// Reports that an input with durability `durability` changed.
    /// This will update the 'last changed at' values for every durability
    /// less than or equal to `durability` to the current revision.
    ///
    /// # Panics
    ///
    /// Panics if `durability` is [`Durability::NEVER_CHANGE`].
    pub(crate) fn report_tracked_write(&mut self, durability: Durability) {
        assert_ne!(
            durability,
            Durability::NEVER_CHANGE,
            "never-changing inputs cannot be mutated"
        );
        let new_revision = self.current_revision();
        self.revisions[1..=durability.index()].fill(new_revision);
    }

    /// The revision in which values with durability `d` may have last
    /// changed.  For D0, this is just the current revision. But for
    /// higher levels of durability, this value may lag behind the
    /// current revision. If we encounter a value of durability Di,
    /// then, we can check this function to get a "bound" on when the
    /// value may have changed, which allows us to skip walking its
    /// dependencies.
    #[inline]
    pub(crate) fn last_changed_revision(&self, d: Durability) -> Revision {
        match self.revisions.get(d.index()) {
            Some(&revision) => revision,
            None => never_changed_revision(),
        }
    }

    #[inline]
    pub(crate) fn load_cancellation_flag(&self) -> bool {
        self.revision_cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn cancellation_count(&self) -> u8 {
        self.cancellation_count.load(Ordering::Acquire)
    }

    pub(crate) fn set_cancellation_flag(&self) {
        crate::tracing::trace!("set_cancellation_flag");
        self.revision_cancelled.store(true, Ordering::Release);
    }

    pub(crate) fn reset_cancellation_flag(&self) {
        self.revision_cancelled.store(false, Ordering::Release);
    }

    pub(crate) fn bump_cancellation_count(&mut self) -> bool {
        let count = self.cancellation_count.get_mut();
        let Some(next) = count.checked_add(1) else {
            return true;
        };
        *count = next;
        false
    }

    /// Returns the [`Table`] used to store the value of salsa structs
    #[inline]
    pub(crate) fn table(&self) -> &Table {
        &self.table
    }

    pub(crate) fn table_mut(&mut self) -> &mut Table {
        &mut self.table
    }

    /// Increments the "current revision" counter and clears
    /// the cancellation flag.
    ///
    /// This should only be done by the storage when the state is "quiescent".
    pub(crate) fn new_revision(&mut self) -> Revision {
        let r_old = self.current_revision();
        let r_new = r_old.next();
        self.revisions[0] = r_new;
        *self.cancellation_count.get_mut() = 0;
        crate::tracing::info!("new_revision: {r_old:?} -> {r_new:?}");
        r_new
    }

    /// A probe drops the pending wait. A claim registers it before releasing the shard.
    pub(crate) fn claim_state<'a>(
        &'a self,
        database_key: DatabaseKeyIndex,
        local: &'a ZalsaLocal,
        owner: SyncOwner,
    ) -> ClaimState<'a> {
        let (graph, other) = match owner {
            SyncOwner::Local(other) | SyncOwner::Reclaimed(other) => {
                if local.id() == other {
                    return ClaimState::Cycle;
                }
                let graph = self.dependency_graph.lock();
                if graph.depends_on(other, local.id()) {
                    return ClaimState::Cycle;
                }
                (graph, other)
            }
            SyncOwner::Transferred => {
                let graph = self.dependency_graph.lock();
                let Some(other) = graph.owner_of_transferred_query(database_key, None) else {
                    return ClaimState::Released;
                };
                if other == local.id() || graph.depends_on(other, local.id()) {
                    return ClaimState::TransferredToCaller;
                }
                (graph, other)
            }
        };
        ClaimState::Running(PendingWait {
            mutex: &self.dependency_graph,
            graph,
            local,
            database_key,
            other,
        })
    }

    /// Keeps a cycle lookup valid while its caller publishes a provisional memo.
    pub(crate) fn cycle_guard(&self, local: LocalId, owner: LocalId) -> Option<impl Drop + '_> {
        let graph = self.dependency_graph.lock();
        (local == owner || graph.depends_on(owner, local)).then_some(graph)
    }

    /// A temporary claim can outlive the head's wait. A waiter registered during
    /// validation must retry if the claim changes hands or loses its owner.
    pub(crate) fn finish_reclaim(&self, key: DatabaseKeyIndex, local: LocalId) {
        let mut graph = self.dependency_graph.lock();
        match graph.owner_of_transferred_query(key, None) {
            Some(owner) if owner == local => return,
            Some(_) => {}
            None => graph.unblock_transferred(key, WaitResult::Completed),
        }
        graph.unblock_runtimes_blocked_on(key, WaitResult::Completed);
    }

    /// Detach a reclaimed query and wake all of its waiters under one graph lock.
    pub(crate) fn release_claim(
        &self,
        key: DatabaseKeyIndex,
        waiters: Waiters,
        result: WaitResult,
    ) {
        let mut graph = self.dependency_graph.lock();
        graph.undo_transfer_lock(key);
        match waiters {
            Waiters::None => {}
            Waiters::Direct => graph.unblock_runtimes_blocked_on(key, result),
            Waiters::TransferTarget => {
                graph.unblock_runtimes_blocked_on(key, result);
                graph.unblock_transferred(key, result);
            }
        }
    }

    /// Pins the graph between checking the destination and publishing the transfer.
    /// The caller holds both query shards so the candidate cannot be replaced in between.
    pub(crate) fn prepare_transfer<'a>(
        &'a self,
        source: DatabaseKeyIndex,
        local: &'a ZalsaLocal,
        destination: DatabaseKeyIndex,
        candidate: SyncOwner,
    ) -> Option<LockTransfer<'a>> {
        let graph = self.dependency_graph.lock();
        if !graph.can_transfer_to(source, destination) {
            return None;
        }
        let owner = match candidate {
            SyncOwner::Local(owner) | SyncOwner::Reclaimed(owner) => owner,
            SyncOwner::Transferred => {
                graph.owner_of_transferred_query(destination, Some(source))?
            }
        };
        if owner != local.id() && !graph.depends_on(owner, local.id()) {
            return None;
        }
        Some(LockTransfer {
            graph,
            mutex: &self.dependency_graph,
            source,
            local,
            destination,
            owner,
        })
    }

    #[cfg(feature = "persistence")]
    pub(crate) fn deserialize_from(&mut self, other: &mut Runtime) {
        // The only field that is serialized is `revisions`.
        self.revisions = other.revisions;
    }
}

pub(crate) struct LockTransfer<'a> {
    graph: crate::sync::MutexGuard<'a, DependencyGraph>,
    mutex: &'a Mutex<DependencyGraph>,
    source: DatabaseKeyIndex,
    local: &'a ZalsaLocal,
    destination: DatabaseKeyIndex,
    owner: LocalId,
}

#[cold]
#[inline(never)]
fn never_changed_revision() -> Revision {
    Revision::start()
}

#[cfg(test)]
mod tests {
    use super::Runtime;
    use crate::Revision;

    #[test]
    fn cancellation_count_overflow_requires_revision_bump() {
        let mut runtime = Runtime::default();

        for _ in 0..u8::MAX {
            assert!(!runtime.bump_cancellation_count());
        }

        assert!(runtime.bump_cancellation_count());
        runtime.new_revision();

        assert_eq!(runtime.current_revision(), Revision::start().next());
        assert_eq!(runtime.cancellation_count(), 0);
    }
}
