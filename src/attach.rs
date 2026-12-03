use std::cell::Cell;
use std::ptr::NonNull;

use crate::{Storage, zalsa_local::ZalsaLocal};

#[cfg(feature = "shuttle")]
crate::sync::thread_local! {
    /// The thread-local state salsa requires for a given thread
    static ATTACHED: Attached = Attached::new();
}

// shuttle's `thread_local` macro does not support const-initialization.
#[cfg(not(feature = "shuttle"))]
crate::sync::thread_local! {
    /// The thread-local state salsa requires for a given thread
    static ATTACHED: Attached = const { Attached::new() }
}

/// State that is specific to a single execution thread.
///
/// **Note also that all mutations to the database handle (and hence
/// to the local-state) must be undone during unwinding.**
struct Attached {
    /// The active attachment borrows both the database and its local storage.
    database: Cell<Option<NonNull<Storage>>>,
}

/// Clears an attachment installed on a previously empty thread.
struct RootGuard<'db>(&'db ZalsaLocal);

impl Drop for RootGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        ATTACHED.with(|a| a.database.set(None));
        self.0.uncancel();
    }
}

impl Attached {
    const fn new() -> Self {
        Self {
            database: Cell::new(None),
        }
    }

    #[inline]
    fn attach<'db>(&self, db: &'db Storage) -> Option<RootGuard<'db>> {
        // A borrowed local is never null, so one comparison covers an empty slot.
        let current = self
            .database
            .get()
            .map_or(std::ptr::null(), |handle| handle.as_ptr().cast());
        if std::ptr::eq(current, db) {
            return None;
        }

        std::hint::cold_path();
        let db_ptr = NonNull::from(db);
        if let Some(current) = self.database.get() {
            panic!("Cannot change database mid-query. current: {current:?}, new: {db_ptr:?}");
        }
        self.database.set(Some(db_ptr));
        Some(RootGuard(db.zalsa_local()))
    }

    /// Access the "attached" database. Returns `None` if no database is attached.
    /// Databases are attached with `attach_database`.
    #[inline]
    fn with<R>(&self, op: impl FnOnce(&Storage) -> R) -> Option<R> {
        let db = self.database.get()?;

        // SAFETY: We always attach the database in for the entire duration of a function,
        // so it cannot become "unattached" while this function is running.
        Some(op(unsafe { db.as_ref() }))
    }
}

/// Attach the database to the current thread and execute `op`.
/// Panics if a different database has already been attached.
#[inline]
pub fn attach<R>(db: &Storage, op: impl FnOnce() -> R) -> R {
    let _guard = ATTACHED.with(|a| a.attach(db));
    op()
}

/// Access the "attached" database. Returns `None` if no database is attached.
/// Databases are attached with `attach_database`.
#[inline]
pub fn with_attached_database<R>(op: impl FnOnce(&Storage) -> R) -> Option<R> {
    ATTACHED.with(
        #[inline]
        |a| a.with(op),
    )
}
