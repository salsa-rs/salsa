//! Public API facades for the implementation details of [`Zalsa`] and [`ZalsaLocal`].
use std::borrow::Cow;
use std::panic::RefUnwindSafe;

use crate::sync::{Arc, Condvar, Mutex};
use crate::table::Slot;
use crate::zalsa::{ErasedJar, HasJar, Zalsa};
use crate::zalsa_local::{self, ZalsaLocal};
use crate::{CancellationToken, Durability, Event, EventKind, Id, IngredientIndex, Revision};

/// A handle to non-local database state.
struct SharedHandle {
    // Note: Drop order is important, zalsa_impl needs to drop before coordinate
    /// Reference to the database.
    zalsa_impl: Arc<Zalsa>,

    // Note: Drop order is important, coordinate needs to drop after zalsa_impl
    /// Coordination data for cancellation of other handles when `zalsa_mut` is called.
    /// This could be stored in Zalsa but it makes things marginally cleaner to keep it separate.
    coordinate: CoordinateDrop,
}

impl Clone for SharedHandle {
    fn clone(&self) -> Self {
        *self.coordinate.clones.lock() += 1;

        Self {
            zalsa_impl: self.zalsa_impl.clone(),
            coordinate: CoordinateDrop(Arc::clone(&self.coordinate)),
        }
    }
}

impl Default for SharedHandle {
    fn default() -> Self {
        Self::new(None)
    }
}

impl SharedHandle {
    pub fn new(event_callback: Option<Box<dyn Fn(crate::Event) + Send + Sync + 'static>>) -> Self {
        Self::with_jars(event_callback, Vec::new())
    }

    fn with_jars(
        event_callback: Option<Box<dyn Fn(crate::Event) + Send + Sync + 'static>>,
        jars: Vec<ErasedJar>,
    ) -> Self {
        Self {
            zalsa_impl: Arc::new(Zalsa::new(event_callback, jars)),
            coordinate: CoordinateDrop(Arc::new(Coordinate {
                clones: Mutex::new(1),
                cvar: Default::default(),
            })),
        }
    }

    pub fn into_storage(self) -> StorageCore {
        StorageCore {
            handle: self,
            zalsa_local: ZalsaLocal::new(),
        }
    }
}

/// Concrete implementation of the [`Database`] trait with local state that can be used to drive computations.
pub struct StorageCore {
    handle: SharedHandle,

    /// Per-thread state
    zalsa_local: zalsa_local::ZalsaLocal,
}

impl Drop for StorageCore {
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

/// Storage owned by exactly one concrete kind of database.
#[repr(transparent)]
pub struct Storage<Db> {
    core: StorageCore,
    owner: std::marker::PhantomData<fn(Db) -> Db>,
}

pub struct StorageHandle<Db> {
    shared: SharedHandle,
    owner: std::marker::PhantomData<fn(Db) -> Db>,
}

impl<Db> Clone for StorageHandle<Db> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            owner: self.owner,
        }
    }
}

impl<Db> Default for StorageHandle<Db> {
    fn default() -> Self {
        Self::new(None)
    }
}

impl<Db> StorageHandle<Db> {
    pub fn new(event_callback: Option<Box<dyn Fn(Event) + Send + Sync + 'static>>) -> Self {
        Self {
            shared: SharedHandle::new(event_callback),
            owner: std::marker::PhantomData,
        }
    }

    pub fn into_storage(self) -> Storage<Db> {
        Storage {
            core: self.shared.into_storage(),
            owner: self.owner,
        }
    }
}

impl<Db> Default for Storage<Db> {
    fn default() -> Self {
        Self::new(None)
    }
}

impl<Db> Storage<Db> {
    pub fn new(event_callback: Option<Box<dyn Fn(Event) + Send + Sync + 'static>>) -> Self {
        StorageHandle::new(event_callback).into_storage()
    }

    pub fn builder() -> StorageBuilder<Db> {
        StorageBuilder {
            jars: Vec::new(),
            event_callback: None,
            owner: std::marker::PhantomData,
        }
    }

    pub fn into_zalsa_handle(self) -> StorageHandle<Db> {
        StorageHandle {
            shared: self.core.into_zalsa_handle(),
            owner: self.owner,
        }
    }
}

impl StorageCore {
    /// Convert this instance of [`StorageCore`] into a [`SharedHandle`].
    ///
    /// This will discard the local state of this [`StorageCore`], thereby returning a value that
    /// is both [`Sync`] and [`std::panic::UnwindSafe`].
    fn into_zalsa_handle(mut self) -> SharedHandle {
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

    pub(crate) fn allocate<T: Slot>(
        &self,
        ingredient: IngredientIndex,
        value: impl FnOnce(Id) -> T,
    ) -> (Id, &T) {
        ZalsaLocal::allocate(self, ingredient, value)
    }

    /// **NOT SEMVER STABLE**
    #[inline(always)]
    #[doc(hidden)]
    pub fn zalsa(&self) -> &Zalsa {
        crate::attach::check_active(self);
        self.shared_engine()
    }

    #[inline(always)]
    pub(crate) fn shared_engine(&self) -> &Zalsa {
        &self.handle.zalsa_impl
    }

    /// **NOT SEMVER STABLE**
    #[inline]
    #[doc(hidden)]
    pub(crate) fn zalsa_mut(&mut self) -> &mut Zalsa {
        crate::attach::check_active(self);
        self.cancel_others()
    }

    /// **NOT SEMVER STABLE**
    #[inline(always)]
    #[doc(hidden)]
    pub fn zalsa_local(&self) -> &ZalsaLocal {
        &self.zalsa_local
    }

    /// **NOT SEMVER STABLE**
    #[inline(always)]
    #[doc(hidden)]
    pub fn current_revision(&self) -> Revision {
        self.zalsa().current_revision()
    }

    /// Enforces the configured eviction policies for all tracked functions.
    ///
    /// Like [`Self::trigger_lru_eviction`], this cancels running queries and
    /// waits for outstanding snapshots to be dropped.
    #[cfg(feature = "salsa_unstable")]
    pub fn trigger_eviction(&mut self) {
        self.trigger_lru_eviction();
    }

    /// Enforces current eviction limits, evicting entries if necessary.
    ///
    /// **WARNING:** Just like an ordinary write, this method triggers
    /// cancellation. If you invoke it while a snapshot exists, it
    /// will block until that snapshot is dropped -- if that snapshot
    /// is owned by the current thread, this could trigger deadlock.
    pub fn trigger_lru_eviction(&mut self) {
        self.zalsa_mut().evict_lru();
    }

    /// A "synthetic write" causes the system to act *as though* some
    /// input of durability `durability` has changed, triggering a new revision.
    /// This is mostly useful for profiling scenarios.
    ///
    /// **WARNING:** Just like an ordinary write, this method triggers
    /// cancellation. If you invoke it while a snapshot exists, it
    /// will block until that snapshot is dropped -- if that snapshot
    /// is owned by the current thread, this could trigger deadlock.
    ///
    /// # Panics
    ///
    /// Panics if `durability` is [`Durability::NEVER_CHANGE`].
    pub fn synthetic_write(&mut self, durability: Durability) {
        let zalsa_mut = self.zalsa_mut();
        zalsa_mut.new_revision();
        zalsa_mut.runtime_mut().report_tracked_write(durability);
    }

    /// This method cancels all outstanding computations.
    /// If you invoke it while a snapshot exists, it
    /// will block until that snapshot is dropped -- if that snapshot
    /// is owned by the current thread, this could trigger deadlock.
    pub fn trigger_cancellation(&mut self) {
        let _ = self.zalsa_mut();
    }

    /// Retrieves a [`CancellationToken`] for the current database handle.
    #[inline]
    pub fn cancellation_token(&self) -> CancellationToken {
        self.zalsa_local().cancellation_token()
    }

    /// Reports that the query depends on some state unknown to salsa.
    ///
    /// Queries which report untracked reads will be re-executed in the next
    /// revision.
    #[inline]
    pub fn report_untracked_read(&self) {
        self.zalsa_local()
            .report_untracked_read(self.zalsa().current_revision())
    }

    /// Return the "debug name" (i.e., the struct name, etc) for an "ingredient",
    /// which are the fine-grained components we use to track data. This is intended
    /// for debugging and the contents of the returned string are not semver-guaranteed.
    ///
    /// Ingredient indices can be extracted from [`DatabaseKeyIndex`](`crate::DatabaseKeyIndex`) values.
    pub fn ingredient_debug_name(&self, ingredient_index: IngredientIndex) -> Cow<'_, str> {
        Cow::Borrowed(
            self.zalsa()
                .lookup_ingredient(ingredient_index)
                .debug_name(),
        )
    }

    /// Starts unwinding the stack if the current revision is cancelled.
    ///
    /// This method can be called by query implementations that perform
    /// potentially expensive computations, in order to speed up propagation of
    /// cancellation.
    ///
    /// Cancellation will automatically be triggered by salsa on any query
    /// invocation.
    ///
    /// This method should not be overridden by `Database` implementors. A
    /// `salsa_event` is emitted when this method is called, so that should be
    /// used instead.
    #[inline]
    pub fn unwind_if_revision_cancelled(&self) {
        self.zalsa()
            .unwind_if_revision_cancelled(self.zalsa_local());
    }
}

/// A builder for a [`StorageCore`] instance.
///
/// This type can be created with the [`Storage::builder`] function.
#[derive(Default)]
pub struct StorageBuilder<Db> {
    owner: std::marker::PhantomData<fn(Db) -> Db>,
    jars: Vec<ErasedJar>,
    event_callback: Option<Box<dyn Fn(crate::Event) + Send + Sync + 'static>>,
}

impl<Db> StorageBuilder<Db> {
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

    /// Manually register an ingredient.
    ///
    /// Manual ingredient registration is necessary when the `inventory` feature is disabled.
    pub fn ingredient<I: HasJar>(mut self) -> Self {
        self.jars.push(ErasedJar::erase::<I>());
        self
    }

    /// Construct the [`StorageCore`] using the provided builder options.
    pub fn build(self) -> Storage<Db> {
        StorageHandle {
            shared: SharedHandle::with_jars(self.event_callback, self.jars),
            owner: self.owner,
        }
        .into_storage()
    }
}

impl<Db> Clone for Storage<Db> {
    fn clone(&self) -> Self {
        Self {
            core: self.core.handle.clone().into_storage(),
            owner: self.owner,
        }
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
