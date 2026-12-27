use std::cell::Cell;
use std::panic::AssertUnwindSafe;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use rustc_hash::FxHashSet;

use crate::zalsa::Zalsa;
use crate::zalsa_local::{LocalId, ZalsaLocal};
use crate::{Cancelled, Database, StorageId};

// Counts active `suspend` frames across the process. Because a thread checks
// this counter on the same thread that incremented it before setting `paused`,
// a `Relaxed` zero check is sufficient to skip TLS when nothing is suspended.
static SUSPENDED_COUNT: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "shuttle")]
crate::sync::thread_local! {
    static ATTACHED: Attached = Attached::new();
}

#[cfg(not(feature = "shuttle"))]
crate::sync::thread_local! {
    static ATTACHED: Attached = const { Attached::new() }
}

// Both slots have trivial destructors. A user's thread-local destructor can still inspect
// or attach a database after other thread-local destructors have run.
struct Attached {
    database: Cell<Option<Handle>>,
    paused: Cell<Option<NonNull<Pause>>>,
    root_cleanup: Cell<Option<RootCleanup>>,
}

#[derive(Clone, Copy)]
struct RootCleanup {
    zalsa: NonNull<Zalsa>,
    parent: Option<LocalId>,
}

#[derive(Clone, Copy)]
struct Handle {
    local: NonNull<ZalsaLocal>,
    db: NonNull<dyn Database>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Suspension {
    Scheduler,
    WaitObserver,
    Prewarm,
    Switch,
}

struct Pause {
    id: LocalId,
    storage: StorageId,
    kind: Suspension,
    db: NonNull<dyn Database>,
    previous: Option<NonNull<Pause>>,
    previous_cleanup: Option<RootCleanup>,
}

struct RootGuard<'db>(&'db ZalsaLocal);

const _: () =
    assert!(std::mem::size_of::<Option<RootGuard<'static>>>() == std::mem::size_of::<usize>());

impl Drop for RootGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        ATTACHED.with(|a| {
            a.database.set(None);
            if a.root_cleanup.get().is_some() {
                a.drop_cleanup(self.0);
            }
        });
        self.0.uncancel();
    }
}

impl Attached {
    const fn new() -> Self {
        Self {
            database: Cell::new(None),
            paused: Cell::new(None),
            root_cleanup: Cell::new(None),
        }
    }

    #[cold]
    #[inline(never)]
    fn drop_cleanup(&self, local: &ZalsaLocal) {
        let Some(RootCleanup { zalsa, parent }) = self.root_cleanup.take() else {
            return;
        };
        // SAFETY: `RootGuard` is dropped before the attached `&'db Db` borrow ends.
        let zalsa = unsafe { zalsa.as_ref() };
        if let Some(parent) = parent {
            zalsa.runtime().pop_stack_child(parent, local.id());
        }
        if zalsa.has_event_callback() {
            zalsa.runtime().clear_owner_thread(local.id());
        }
    }

    fn pauses(&self) -> impl Iterator<Item = (LocalId, StorageId, Suspension)> {
        let mut current = self.paused.get();
        std::iter::from_fn(move || {
            // SAFETY: suspend keeps each immutable Pause alive until restoring its predecessor.
            // These private walks run synchronously on the owning thread.
            let pause = unsafe { current?.as_ref() };
            current = pause.previous;
            Some((pause.id, pause.storage, pause.kind))
        })
    }

    #[inline]
    fn attach<'db, Db: ?Sized + Database>(
        &self,
        db: &'db Db,
        zalsa: &'db Zalsa,
        local: &'db ZalsaLocal,
    ) -> Option<RootGuard<'db>> {
        let current = self
            .database
            .get()
            .map_or(std::ptr::null(), |handle| handle.local.as_ptr());
        if std::ptr::eq(current, local) {
            return None;
        }

        std::hint::cold_path();
        if let Some(current) = self.database.get() {
            panic!(
                "Cannot change database mid-query. current: {:?}",
                current.db
            );
        }
        if self.paused.get().is_some() || zalsa.has_event_callback() {
            let parent = self.attach_while_suspended(zalsa, local);
            self.root_cleanup.set(Some(RootCleanup {
                zalsa: NonNull::from(zalsa),
                parent,
            }));
        }
        self.database.set(Some(Handle {
            db: NonNull::from(db.as_dyn_database()),
            local: NonNull::from(local),
        }));
        Some(RootGuard(local))
    }

    #[cold]
    #[inline(never)]
    fn attach_while_suspended(&self, zalsa: &Zalsa, local: &ZalsaLocal) -> Option<LocalId> {
        self.paused.get()?;
        self.check_suspended_access(zalsa, local);
        self.pauses().next().and_then(|(parent, storage, _)| {
            if storage == zalsa.storage_id {
                zalsa.runtime().push_stack_child(parent, local.id());
                Some(parent)
            } else {
                None
            }
        })
    }

    #[cold]
    fn check_suspended_access(&self, zalsa: &Zalsa, local: &ZalsaLocal) {
        if let Some(handle) = self.database.get() {
            assert_eq!(
                handle.local,
                NonNull::from(local),
                "use the currently attached handle for a suspended task"
            );
            // This handle was already checked when it attached.
            return;
        }
        for (paused, storage, kind) in self.pauses() {
            assert_ne!(
                paused,
                local.id(),
                "cannot access a suspended Salsa database handle"
            );
            assert!(
                kind == Suspension::Switch || storage == zalsa.storage_id,
                "suspended tasks must use the same Salsa storage"
            );
        }
    }

    #[inline]
    fn with<R>(&self, op: impl FnOnce(&dyn Database) -> R) -> Option<R> {
        let db = self.database.get()?.db;
        // SAFETY: attach borrows the database for its entire dynamic scope.
        Some(op(unsafe { db.as_ref() }))
    }

    fn suspend<R>(&self, kind: Suspension, op: impl FnOnce() -> R) -> R {
        let Some(handle) = self.database.get() else {
            return op();
        };
        // SAFETY: The original attach scope encloses this entire call.
        let db = unsafe { handle.db.as_ref() };
        let (zalsa, local) = db.zalsas_raw();
        match kind {
            Suspension::Switch => {
                // The result may depend on reads made on a different handle.
                local.report_untracked_read(zalsa.current_revision());
            }
            Suspension::Scheduler | Suspension::WaitObserver | Suspension::Prewarm => {}
        }
        let frame = Pause {
            id: local.id(),
            storage: zalsa.storage_id,
            kind,
            db: handle.db,
            previous: self.paused.get(),
            previous_cleanup: self.root_cleanup.take(),
        };
        struct Restore<'a> {
            attached: &'a Attached,
            handle: Handle,
            frame: &'a Pause,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.attached.paused.set(self.frame.previous);
                self.attached.root_cleanup.set(self.frame.previous_cleanup);
                self.attached.database.set(Some(self.handle));
                SUSPENDED_COUNT.fetch_sub(1, Ordering::Relaxed);
            }
        }
        SUSPENDED_COUNT.fetch_add(1, Ordering::Relaxed);
        let restore = Restore {
            attached: self,
            handle,
            frame: &frame,
        };
        self.paused.set(Some(NonNull::from(&frame)));
        self.database.set(None);
        let result = Cancelled::catch(AssertUnwindSafe(op));
        drop(restore);
        match result {
            Ok(value) => value,
            Err(cancelled) => cancelled.resume(db),
        }
    }
}

/// Attaches the database to the current thread while running `op`.
///
/// # Panics
///
/// Panics if a different handle is already attached or this handle is suspended.
#[inline]
pub fn attach<R, Db: ?Sized + Database>(db: &Db, op: impl FnOnce() -> R) -> R {
    attach_query(db, |_, _| op())
}

/// Attaches a tracked function using the storage references needed by the query.
#[inline]
pub fn attach_query<'db, R, Db: ?Sized + Database>(
    db: &'db Db,
    op: impl FnOnce(&'db Zalsa, &'db ZalsaLocal) -> R,
) -> R {
    let (zalsa, local) = db.zalsas_raw();
    let _guard = ATTACHED.with(|a| a.attach(db, zalsa, local));
    op(zalsa, local)
}

/// Attaches a database, restoring the previous handle on return or unwind.
///
/// Switching storage is supported for uncontended work. A wait across such a switch unwinds
/// with [`Cancelled::StackInversion`] because the two storages have independent wait graphs.
#[inline]
pub fn attach_allow_change<R, Db: ?Sized + Database>(db: &Db, op: impl FnOnce() -> R) -> R {
    ATTACHED.with(|a| {
        if let Some(current) = a.database.get()
            && current.local == NonNull::from(db.zalsa_local())
        {
            return op();
        }
        a.suspend(Suspension::Switch, || attach(db, op))
    })
}

/// Runs `op` with the database currently attached to this thread, if any.
///
/// During a [`WillBlockOn`](crate::EventKind::WillBlockOn) callback this exposes the waiting
/// handle for diagnostics. Starting a tracked function on that handle panics.
#[inline]
pub fn with_attached_database<R>(op: impl FnOnce(&dyn Database) -> R) -> Option<R> {
    ATTACHED.with(|a| {
        let db = match a.database.get() {
            Some(handle) => handle.db,
            None => {
                // SAFETY: suspend keeps the frame alive during the callback.
                let pause = unsafe { a.paused.get()?.as_ref() };
                (pause.kind == Suspension::WaitObserver).then_some(pause.db)?
            }
        };
        // SAFETY: The original attachment encloses any observer callback.
        Some(op(unsafe { db.as_ref() }))
    })
}

/// Suspends the attached handle to warm caches without recording an untracked read.
///
/// Run the warm-up on distinct handles cloned from the same storage. A nested wait that
/// would block a suspended query unwinds with [`Cancelled::StackInversion`]. The enclosing
/// query must produce the same result if the warm-up is skipped. In particular,
/// do not pass results back through captured state. Fetch every result the query
/// needs again on the resumed handle so Salsa records its dependencies, even on
/// cache hits. Use [`crate::with_abandon_on_contention`] on each worker handle
/// to skip work that would have to wait.
///
/// # Panics
///
/// Using a suspended handle to read fields or run queries, accessing a different storage,
/// or requesting exclusive access to the suspended storage panics.
pub fn with_suspended_database_for_prewarm(op: impl FnOnce()) {
    ATTACHED.with(|a| a.suspend(Suspension::Prewarm, op))
}

pub(crate) fn suspend_for_scope<R>(db: &dyn Database, op: impl FnOnce() -> R) -> R {
    ATTACHED.with(|a| {
        if let Some(current) = a.database.get() {
            assert_eq!(
                current.local,
                NonNull::from(db.zalsa_local()),
                "`with_query_scope` must be called with the currently attached database handle"
            );
        }
        a.suspend(Suspension::Prewarm, op)
    })
}

pub(crate) fn yield_to_scheduler(
    id: LocalId,
    op: impl FnOnce() -> crate::YieldOutcome,
) -> crate::YieldOutcome {
    ATTACHED.with(|a| {
        if a.with(|db| db.zalsa_local().id()) == Some(id)
            && !a.pauses().any(|(_, _, kind)| kind == Suspension::Scheduler)
        {
            a.suspend(Suspension::Scheduler, op)
        } else {
            crate::YieldOutcome::Idle
        }
    })
}

pub(crate) fn observe_wait<R>(op: impl FnOnce() -> R) -> R {
    ATTACHED.with(|a| a.suspend(Suspension::WaitObserver, op))
}

#[inline(always)]
pub(crate) fn check_suspended_access(zalsa: &Zalsa, local: &ZalsaLocal) {
    if SUSPENDED_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    check_suspended_access_cold(zalsa, local);
}

#[cold]
#[inline(never)]
fn check_suspended_access_cold(zalsa: &Zalsa, local: &ZalsaLocal) {
    ATTACHED.with(|a| {
        let Some(_) = a.paused.get() else { return };
        a.check_suspended_access(zalsa, local);
    });
}

#[inline]
pub(crate) fn assert_storage_writable(storage: StorageId) {
    if SUSPENDED_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    assert_storage_writable_cold(storage);
}

#[cold]
#[inline(never)]
fn assert_storage_writable_cold(storage: StorageId) {
    ATTACHED.with(|a| {
        for (_, paused, kind) in a.pauses() {
            assert_ne!(
                paused, storage,
                "cannot obtain exclusive access to a suspended Salsa storage"
            );
            assert!(
                kind == Suspension::Switch,
                "suspended tasks must use the same Salsa storage"
            );
        }
    });
}

/// A wait cannot span storages because their dependency graphs are independent.
pub(crate) fn paused_locals_snapshot() -> Option<FxHashSet<LocalId>> {
    ATTACHED.with(|a| {
        let current = a.with(|db| db.zalsa().storage_id);
        a.pauses()
            .map(|(id, storage, _)| (current == Some(storage)).then_some(id))
            .collect()
    })
}

pub(crate) fn clear_attached_unwind_state() {
    ATTACHED.with(|a| a.with(|db| db.zalsa_local().clear_unwinding_cancellation()));
}
