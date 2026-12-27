//! Public API facades for the implementation details of [`Zalsa`] and [`ZalsaLocal`].
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::panic::RefUnwindSafe;

use crate::runtime::{YieldCallback, YieldOutcome, YieldWaker};
use crate::sync::{Arc, Condvar, Mutex};
use crate::zalsa::{ErasedJar, HasJar, Zalsa, ZalsaDatabase, ZalsaMut};
use crate::zalsa_local::{self, ZalsaLocal};
use crate::{Database, Event, EventKind};

/// A handle to non-local database state.
pub struct StorageHandle<Db> {
    // Note: Drop order is important, zalsa_impl needs to drop before coordinate
    /// Reference to the database.
    zalsa_impl: Arc<Zalsa>,

    // Note: Drop order is important, coordinate needs to drop after zalsa_impl
    /// Coordination data for cancellation of other handles when `zalsa_mut` is called.
    /// This could be stored in Zalsa but it makes things marginally cleaner to keep it separate.
    coordinate: CoordinateDrop,

    // Keep `Db` invariant. Cached downcasters in this storage require
    // the exact concrete database type they were created for.
    phantom: PhantomData<fn(Db) -> Db>,
}

impl<Db> Clone for StorageHandle<Db> {
    fn clone(&self) -> Self {
        *self.coordinate.clones.lock() += 1;

        Self {
            zalsa_impl: self.zalsa_impl.clone(),
            coordinate: CoordinateDrop(Arc::clone(&self.coordinate)),
            phantom: PhantomData,
        }
    }
}

impl<Db: Database> Default for StorageHandle<Db> {
    fn default() -> Self {
        Self::new(None)
    }
}

impl<Db: Database> StorageHandle<Db> {
    pub fn new(event_callback: Option<Box<dyn Fn(crate::Event) + Send + Sync + 'static>>) -> Self {
        Self::with_options(event_callback, None, Vec::new())
    }

    fn with_options(
        event_callback: Option<Box<dyn Fn(crate::Event) + Send + Sync + 'static>>,
        yield_callback: Option<YieldCallback>,
        jars: Vec<ErasedJar>,
    ) -> Self {
        Self {
            zalsa_impl: Arc::new(Zalsa::new(event_callback, yield_callback, jars)),
            coordinate: CoordinateDrop(Arc::new(Coordinate {
                clones: Mutex::new(1),
                cvar: Default::default(),
            })),
            phantom: PhantomData,
        }
    }

    pub fn into_storage(self) -> Storage<Db> {
        Storage {
            handle: self,
            zalsa_local: ZalsaLocal::new(),
        }
    }
}

/// Access the "storage" of a Salsa database: this is an internal plumbing trait
/// automatically implemented by `#[salsa::db]` applied to a struct.
///
/// # Safety
///
/// The `storage` and `storage_mut` methods must both return a reference to the same
/// storage field which must be owned by `self`.
pub unsafe trait HasStorage: Database + Sized {
    fn storage(&self) -> &Storage<Self>;
    fn storage_mut(&mut self) -> &mut Storage<Self>;

    // Resolve `StorageField` here so it stays private and the caller can't shadow
    // its path independently of the trait the macro implements.
    #[doc(hidden)]
    #[inline(always)]
    fn storage_from_field(field: &impl StorageField<Self>) -> &Storage<Self> {
        StorageField::get(field)
    }

    #[doc(hidden)]
    #[inline(always)]
    fn storage_from_field_mut(field: &mut impl StorageField<Self>) -> &mut Storage<Self> {
        StorageField::get_mut(field)
    }
}

/// A field that can provide the storage for a `#[salsa::db]` struct.
///
/// # Safety
///
/// `get` and `get_mut` must always borrow the same `Storage<Db>` owned by `self`.
/// The generated [`HasStorage`] implementation relies on this for exclusive access.
#[diagnostic::on_unimplemented(
    message = "the `storage` field must have type `salsa::Storage<{Db}>` or `ManuallyDrop<salsa::Storage<{Db}>>`",
    label = "found `{Self}`"
)]
pub unsafe trait StorageField<Db> {
    fn get(&self) -> &Storage<Db>;
    fn get_mut(&mut self) -> &mut Storage<Db>;
}

// SAFETY: Both methods borrow the storage itself.
unsafe impl<Db> StorageField<Db> for Storage<Db> {
    #[inline(always)]
    fn get(&self) -> &Storage<Db> {
        self
    }

    #[inline(always)]
    fn get_mut(&mut self) -> &mut Storage<Db> {
        self
    }
}

// SAFETY: Both deref implementations on `ManuallyDrop` borrow its single owned value.
unsafe impl<Db> StorageField<Db> for ManuallyDrop<Storage<Db>> {
    #[inline(always)]
    fn get(&self) -> &Storage<Db> {
        std::ops::Deref::deref(self)
    }

    #[inline(always)]
    fn get_mut(&mut self) -> &mut Storage<Db> {
        std::ops::DerefMut::deref_mut(self)
    }
}

/// Concrete implementation of the [`Database`] trait with local state that can be used to drive computations.
pub struct Storage<Db> {
    handle: StorageHandle<Db>,

    /// Per-thread state
    zalsa_local: zalsa_local::ZalsaLocal,
}

impl<Db> Drop for Storage<Db> {
    fn drop(&mut self) {
        self.zalsa_local
            .record_unfilled_pages(self.handle.zalsa_impl.table());
    }
}

struct Coordinate {
    /// Counter of the number of clones of actor. Begins at 1.
    /// Incremented when cloned, decremented when dropped.
    clones: Mutex<usize>,
    cvar: Condvar,
}

// We cannot panic while holding a lock to `clones: Mutex<usize>` and therefore we cannot enter an
// inconsistent state.
impl RefUnwindSafe for Coordinate {}

impl<Db: Database> Default for Storage<Db> {
    fn default() -> Self {
        Self::new(None)
    }
}

impl<Db: Database> Storage<Db> {
    /// Create a new database storage.
    ///
    /// The `event_callback` function is invoked by the salsa runtime at various points during execution.
    pub fn new(event_callback: Option<Box<dyn Fn(crate::Event) + Send + Sync + 'static>>) -> Self {
        StorageHandle::new(event_callback).into_storage()
    }

    /// Returns a builder for database storage.
    pub fn builder() -> StorageBuilder<Db> {
        StorageBuilder::default()
    }

    /// Convert this instance of [`Storage`] into a [`StorageHandle`].
    ///
    /// This will discard the local state of this [`Storage`], thereby returning a value that
    /// is both [`Sync`] and [`std::panic::UnwindSafe`].
    pub fn into_zalsa_handle(mut self) -> StorageHandle<Db> {
        self.zalsa_local
            .record_unfilled_pages(self.handle.zalsa_impl.table());
        let Self {
            handle,
            zalsa_local,
        } = &mut self;
        // Avoid rust's annoying destructure prevention rules for `Drop` types
        // SAFETY: We forget `Self` afterwards to discard the original copy, and the destructure
        // above makes sure we won't forget to take into account newly added fields.
        let handle = unsafe { std::ptr::read(handle) };
        // SAFETY: We forget `Self` afterwards to discard the original copy, and the destructure
        // above makes sure we won't forget to take into account newly added fields.
        unsafe { std::ptr::drop_in_place(zalsa_local) };
        std::mem::forget::<Self>(self);
        handle
    }

    // ANCHOR: cancel_other_workers
    /// Sets cancellation flag and blocks until all other workers with access
    /// to this storage have completed.
    ///
    /// This could deadlock if there is a single worker with two handles to the
    /// same database!
    ///
    /// Needs to be paired with a call to `reset_cancellation_flag`.
    fn cancel_others(&mut self) -> &mut Zalsa {
        crate::attach::assert_storage_writable(self.handle.zalsa_impl.storage_id);
        debug_assert!(
            self.zalsa_local
                .try_with_query_stack(|stack| stack.is_empty())
                == Some(true),
            "attempted to cancel within query computation, this is a deadlock"
        );
        {
            let _cancellation_flag = CancellationFlagGuard::new(&self.handle.zalsa_impl);

            self.handle
                .zalsa_impl
                .event(&|| Event::new(EventKind::DidSetCancellationFlag));

            let mut clones = self.handle.coordinate.clones.lock();
            while *clones != 1 {
                clones = self.handle.coordinate.cvar.wait(clones);
            }
        }

        // The ref count on the `Arc` should now be 1
        let zalsa = Arc::get_mut(&mut self.handle.zalsa_impl).unwrap();
        // Increment the cancellation count only after cancelled workers have dropped their
        // handles. Otherwise, a worker unwinding from cancellation could insert a provisional
        // memo with the new cancellation count.
        let overflow = zalsa.runtime_mut().bump_cancellation_count();
        if overflow {
            zalsa.new_revision();
        }
        zalsa
    }
    // ANCHOR_END: cancel_other_workers
}

/// A builder for a [`Storage`] instance.
///
/// This type can be created with the [`Storage::builder`] function.
pub struct StorageBuilder<Db> {
    jars: Vec<ErasedJar>,
    event_callback: Option<Box<dyn Fn(crate::Event) + Send + Sync + 'static>>,
    yield_callback: Option<YieldCallback>,
    _db: PhantomData<Db>,
}

impl<Db> Default for StorageBuilder<Db> {
    fn default() -> Self {
        Self {
            jars: Vec::new(),
            event_callback: None,
            yield_callback: None,
            _db: PhantomData,
        }
    }
}

impl<Db: Database> StorageBuilder<Db> {
    /// Set a callback for salsa events.
    ///
    /// The `event_callback` function will be invoked by the salsa runtime at various points during execution.
    pub fn event_callback(
        mut self,
        callback: Box<dyn Fn(crate::Event) + Send + Sync + 'static>,
    ) -> Self {
        self.event_callback = Some(callback);
        self
    }

    /// Set a cooperative yield callback invoked while a query waits for another query
    /// executing concurrently.
    ///
    /// While waiting, Salsa releases its internal dependency-graph lock and detaches the
    /// paused database handle from TLS before calling `callback`, allowing a scheduler to
    /// execute another ready task on the current OS thread instead of parking it.
    ///
    /// Stolen tasks run inside `callback` must use a distinct database handle (cloned from
    /// this storage) and should catch [`crate::Cancelled::StackInversion`] to re-queue the
    /// task if it transitively depends on a paused outer query on the same OS thread.
    /// A stolen task may read the database. Exclusive storage access panics while a handle to
    /// the same storage is suspended. While the callback runs, nested waits park directly.
    /// Only steal work that can finish without requiring this worker to drain another queue.
    /// If the only task available inverted against this worker, defer it to another worker or
    /// until the outer wait finishes. Immediately stealing that task again can spin.
    ///
    /// Before returning [`YieldOutcome::Idle`], store a clone of the [`YieldWaker`] under
    /// the queue lock used to observe the empty queue. One slot per worker suffices. Replace
    /// that worker's previous waker, since its previous query may already have finished.
    /// When enqueuing ready work, drain and wake the registered workers. Registration is
    /// optional if another worker guarantees progress.
    pub fn yield_callback(
        mut self,
        callback: Box<dyn Fn(&YieldWaker) -> YieldOutcome + Send + Sync + 'static>,
    ) -> Self {
        self.yield_callback = Some(callback);
        self
    }

    /// Manually register an ingredient.
    ///
    /// Manual ingredient registration is necessary when the `inventory` feature is disabled.
    pub fn ingredient<I: HasJar>(mut self) -> Self {
        self.jars.push(ErasedJar::erase::<I>());
        self
    }

    /// Construct the [`Storage`] using the provided builder options.
    pub fn build(self) -> Storage<Db> {
        StorageHandle::with_options(self.event_callback, self.yield_callback, self.jars)
            .into_storage()
    }
}

// SAFETY: `HasStorage` guarantees that both accessors borrow the same storage
// owned by `self`. `cancel_others` waits for exclusive access before returning.
unsafe impl<T: HasStorage> ZalsaDatabase for T {
    #[inline(always)]
    fn zalsas_raw(&self) -> (&Zalsa, &ZalsaLocal) {
        let storage = self.storage();
        (&storage.handle.zalsa_impl, &storage.zalsa_local)
    }

    #[inline(always)]
    fn zalsa(&self) -> &Zalsa {
        &self.storage().handle.zalsa_impl
    }

    fn zalsa_mut(&mut self) -> ZalsaMut<'_> {
        ZalsaMut::new(self.storage_mut().cancel_others())
    }

    #[inline(always)]
    fn zalsa_local(&self) -> &ZalsaLocal {
        &self.storage().zalsa_local
    }
}

impl<Db: Database> Clone for Storage<Db> {
    fn clone(&self) -> Self {
        self.handle.clone().into_storage()
    }
}

struct CoordinateDrop(Arc<Coordinate>);

impl std::ops::Deref for CoordinateDrop {
    type Target = Arc<Coordinate>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for CoordinateDrop {
    fn drop(&mut self) {
        *self.0.clones.lock() -= 1;
        self.0.cvar.notify_all();
    }
}

#[must_use]
struct CancellationFlagGuard<'a>(&'a Zalsa);

impl<'a> CancellationFlagGuard<'a> {
    fn new(zalsa: &'a Zalsa) -> Self {
        zalsa.runtime().set_cancellation_flag();
        Self(zalsa)
    }
}

impl Drop for CancellationFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.runtime().reset_cancellation_flag();
    }
}
