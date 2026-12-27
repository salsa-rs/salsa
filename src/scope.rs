use std::num::NonZeroU64;
use std::panic::AssertUnwindSafe;

use crate::active_query::ChildFrame;
use crate::attach;
use crate::key::DatabaseKeyIndex;
use crate::nonce::StorageId;
use crate::runtime::Stamp;
use crate::sync::atomic::Ordering;
use crate::zalsa_local::{LocalId, with_abandon_on_contention};
use crate::{Cancelled, Database};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct ScopeId(NonZeroU64);

impl ScopeId {
    fn next() -> Self {
        static NEXT: portable_atomic::AtomicU64 = portable_atomic::AtomicU64::new(1);
        let id = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .expect("ScopeId counter exhausted");
        Self(NonZeroU64::new(id).expect("ScopeId counter overflow"))
    }
}

#[derive(Copy, Clone)]
struct ParentContext {
    scope_id: ScopeId,
    local_id: LocalId,
    key: DatabaseKeyIndex,
    stamp: Stamp,
}

#[derive(Copy, Clone)]
struct ParentReceipt {
    #[expect(dead_code, reason = "distinguishes scopes in debug inspection")]
    scope_id: ScopeId,
    local_id: LocalId,
    key: DatabaseKeyIndex,
}

/// Coordinates scoped subtasks forked from a single Salsa database handle.
///
/// Created by [`with_query_scope`] and shared (`Sync`) across any executor
/// (`std::thread::scope`, Rayon, or a custom worker pool) without hardcoding
/// a threading runtime inside Salsa.
pub struct QueryScope {
    storage_id: StorageId,
    parent: Option<ParentContext>,
}

/// Dependencies and accumulated outputs recorded by one subtask in a [`QueryScope`].
///
/// Pass each value to [`ChildDependencies::merge_into`] on the parent database in
/// deterministic order after [`with_query_scope`] returns.
#[must_use = "merge recorded dependencies into the parent database with `merge_into`"]
pub struct ChildDependencies {
    storage_id: StorageId,
    parent: Option<ParentReceipt>,
    frame: Option<ChildFrame>,
}

/// Outcome of executing one subtask via [`QueryScope::run_subtask`].
pub enum SubtaskResult<T> {
    /// The subtask completed and captured its recorded dependencies for merging.
    Done(T, ChildDependencies),
    /// The subtask encountered a contended query (or potential cycle back into its parent)
    /// and was abandoned. Re-run this item directly on the parent database after the scope.
    Contended,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    assert_sync::<QueryScope>();
    assert_send::<ChildDependencies>();
};

/// Suspends the active query on `db` while `op` runs subtasks on forked handles
/// from the same storage.
///
/// When called inside a tracked query, each [`QueryScope::run_subtask`] records
/// reads and accumulated values into an isolated child frame and abandons on
/// contention ([`SubtaskResult::Contended`]) so parent-child cycles cannot deadlock.
/// After `with_query_scope` returns, merge each [`ChildDependencies`] into `db` via
/// [`ChildDependencies::merge_into`] and execute any `Contended` items directly on `db`
/// in deterministic order.
///
/// When called outside any tracked query (top-level execution), subtasks run
/// cooperatively without dependency tracking or contention abandonment.
///
/// # Panics
///
/// Panics if a different database handle is currently attached on this thread.
pub fn with_query_scope<Db, R>(db: &Db, op: impl FnOnce(&QueryScope) -> R) -> R
where
    Db: ?Sized + Database,
{
    let storage_id = db.storage_id();
    let local = db.zalsa_local();
    let parent = local.active_query().map(|(key, stamp)| ParentContext {
        scope_id: ScopeId::next(),
        local_id: local.id(),
        key,
        stamp,
    });
    let scope = QueryScope { storage_id, parent };
    attach::suspend_for_scope(db.as_dyn_database(), || op(&scope))
}

impl QueryScope {
    /// Returns `true` if this scope was opened inside an active tracked query.
    #[inline]
    pub fn is_inside_query(&self) -> bool {
        self.parent.is_some()
    }

    /// Runs `op` on a forked database handle from the same storage.
    ///
    /// Inside an active parent query, `worker_db` must be a distinct clone of the
    /// parent handle, runs with contention abandonment enabled, and must not directly
    /// create parent-owned tracked structs or call `specify` (calling child tracked
    /// functions that create their own tracked structs is allowed).
    ///
    /// Outside an active tracked query, `op` runs cooperatively on `worker_db` without
    /// abandoning on contention.
    ///
    /// # Panics
    ///
    /// Panics if `worker_db` belongs to a different storage, or if inside an active
    /// query `worker_db` is the suspended parent handle itself.
    pub fn run_subtask<Db, R>(&self, worker_db: &Db, op: impl FnOnce(&Db) -> R) -> SubtaskResult<R>
    where
        Db: ?Sized + Database,
    {
        assert_eq!(
            worker_db.storage_id(),
            self.storage_id,
            "`QueryScope` subtasks must use a database from the same storage"
        );

        let Some(parent) = self.parent else {
            let value = attach::attach(worker_db, || op(worker_db));
            return SubtaskResult::Done(
                value,
                ChildDependencies {
                    storage_id: self.storage_id,
                    parent: None,
                    frame: None,
                },
            );
        };

        let local = worker_db.zalsa_local();
        assert_ne!(
            local.id(),
            parent.local_id,
            "`QueryScope` subtasks inside a tracked query must run on a forked database handle"
        );

        attach::attach(worker_db, || {
            with_abandon_on_contention(worker_db.as_dyn_database(), || {
                struct ChildScopeGuard<'a> {
                    local: &'a crate::zalsa_local::ZalsaLocal,
                    parent_key: DatabaseKeyIndex,
                    push_len: usize,
                    completed: bool,
                }

                impl<'a> ChildScopeGuard<'a> {
                    fn new(
                        local: &'a crate::zalsa_local::ZalsaLocal,
                        parent_key: DatabaseKeyIndex,
                        parent_stamp: Stamp,
                    ) -> Self {
                        let push_len = local.push_child_scope(parent_key, parent_stamp);
                        Self {
                            local,
                            parent_key,
                            push_len,
                            completed: false,
                        }
                    }

                    fn finish(mut self) -> ChildFrame {
                        self.completed = true;
                        self.local.pop_child_scope(self.parent_key, self.push_len)
                    }
                }

                impl Drop for ChildScopeGuard<'_> {
                    fn drop(&mut self) {
                        if !self.completed {
                            self.local.abort_child_scope(self.parent_key, self.push_len);
                        }
                    }
                }

                let guard = ChildScopeGuard::new(local, parent.key, parent.stamp);
                match Cancelled::catch(AssertUnwindSafe(|| op(worker_db))) {
                    Ok(value) => {
                        let frame = guard.finish();
                        SubtaskResult::Done(
                            value,
                            ChildDependencies {
                                storage_id: self.storage_id,
                                parent: Some(ParentReceipt {
                                    scope_id: parent.scope_id,
                                    local_id: parent.local_id,
                                    key: parent.key,
                                }),
                                frame: Some(frame),
                            },
                        )
                    }
                    Err(Cancelled::StackInversion) => {
                        drop(guard);
                        SubtaskResult::Contended
                    }
                    Err(other) => {
                        drop(guard);
                        other.resume(worker_db.as_dyn_database());
                    }
                }
            })
        })
    }
}

impl ChildDependencies {
    /// Merges the dependencies and accumulated outputs recorded by this subtask into
    /// the active query on `db`.
    ///
    /// # Panics
    ///
    /// Panics if `db` is not the parent database handle (and active query) that created
    /// the [`QueryScope`].
    pub fn merge_into<Db: ?Sized + Database>(self, db: &Db) {
        assert_eq!(
            db.storage_id(),
            self.storage_id,
            "cannot merge `ChildDependencies` into a different storage"
        );
        let Some(parent) = self.parent else {
            return;
        };
        let local = db.zalsa_local();
        assert_eq!(
            local.id(),
            parent.local_id,
            "cannot merge `ChildDependencies` into a different database handle"
        );
        let frame = self.frame.expect("query child dependencies carry a frame");
        local.merge_child_frame(parent.key, frame);
    }
}
