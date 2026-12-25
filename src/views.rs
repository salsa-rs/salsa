use std::{
    any::{Any, TypeId},
    marker::PhantomData,
    mem,
    ptr::NonNull,
};

use crate::{Database, database::RawDatabase};

/// A `Views` struct is associated with some specific database type
/// (a `DatabaseImpl<U>` for some existential `U`). It contains functions
/// to downcast to `dyn DbView` for various traits `DbView` via this specific
/// database type.
/// None of these types are known at compilation time, they are all checked
/// dynamically through `TypeId` magic.
pub struct Views {
    source_type_id: TypeId,
    view_casters: boxcar::Vec<ViewCaster>,
}

#[derive(Copy, Clone)]
struct ViewCaster {
    /// The type ID of the concrete database that `cast` expects.
    /// Each query ingredient checks this against its database before caching `cast`.
    source_type_id: TypeId,

    /// The id of the target type `dyn DbView` that we can cast to.
    target_type_id: TypeId,

    /// The name of the target type `dyn DbView` that we can cast to.
    type_name: &'static str,

    /// Type-erased function pointer that downcasts to `dyn DbView`.
    cast: ErasedDatabaseDownCasterSig,
}

impl ViewCaster {
    fn new<DbView: ?Sized + Any>(
        source_type_id: TypeId,
        func: DatabaseDownCasterSig<DbView>,
    ) -> ViewCaster {
        ViewCaster {
            source_type_id,
            target_type_id: TypeId::of::<DbView>(),
            type_name: std::any::type_name::<DbView>(),
            // SAFETY: We are type erasing for storage, taking care of unerasing before we call
            // the function pointer.
            cast: unsafe {
                mem::transmute::<DatabaseDownCasterSig<DbView>, ErasedDatabaseDownCasterSig>(func)
            },
        }
    }
}

type ErasedDatabaseDownCasterSig = unsafe fn(RawDatabase<'_>) -> NonNull<()>;
type DatabaseDownCasterSig<DbView> = unsafe fn(RawDatabase<'_>) -> NonNull<DbView>;

/// A registered cast, including the concrete database type it accepts.
#[repr(transparent)]
pub struct DatabaseDownCaster<DbView: ?Sized>(ViewCaster, PhantomData<fn(&DbView) -> &DbView>);

/// Only the checked function pointer is cached in each query ingredient.
pub(crate) struct CheckedDownCaster<DbView: ?Sized>(DatabaseDownCasterSig<DbView>);

impl<DbView: ?Sized> Copy for DatabaseDownCaster<DbView> {}
impl<DbView: ?Sized> Clone for DatabaseDownCaster<DbView> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DbView: ?Sized + Any> DatabaseDownCaster<DbView> {
    pub(crate) fn checked_for(&self, db: &DbView) -> CheckedDownCaster<DbView> {
        assert_eq!(
            self.0.source_type_id,
            db.type_id(),
            "wrong database type for view"
        );
        // SAFETY: The registry checked the target type before returning this caster.
        let cast = unsafe {
            mem::transmute::<ErasedDatabaseDownCasterSig, DatabaseDownCasterSig<DbView>>(
                self.0.cast,
            )
        };
        CheckedDownCaster(cast)
    }
}

impl<DbView: ?Sized> CheckedDownCaster<DbView> {
    /// # Safety
    ///
    /// `db` must belong to the ingredient that checked this cast.
    pub(crate) unsafe fn downcast_unchecked<'db>(&self, db: RawDatabase<'db>) -> &'db DbView {
        // SAFETY: The database has the checked type and the registered cast preserves its lifetime.
        unsafe { (self.0)(db).as_ref() }
    }
}

impl Views {
    pub(crate) fn new<Db: Database>() -> Self {
        let source_type_id = TypeId::of::<Db>();
        let view_casters = boxcar::Vec::new();
        view_casters.push(ViewCaster::new::<dyn Database>(source_type_id, |db| {
            db.ptr.cast::<Db>()
        }));
        Self {
            source_type_id,
            view_casters,
        }
    }

    /// Add a new downcaster to `dyn DbView`.
    ///
    /// # Safety
    ///
    /// For every live `Concrete`, `func` must return a pointer to the same
    /// database viewed as `DbView`, with the correct metadata and provenance.
    pub unsafe fn add<Concrete: 'static, DbView: ?Sized + Any>(
        &self,
        func: fn(NonNull<Concrete>) -> NonNull<DbView>,
    ) -> &DatabaseDownCaster<DbView> {
        assert_eq!(
            self.source_type_id,
            TypeId::of::<Concrete>(),
            "mismatched source type"
        );
        let target_type_id = TypeId::of::<DbView>();
        if let Some((_, caster)) = self
            .view_casters
            .iter()
            .find(|(_, u)| u.target_type_id == target_type_id)
        {
            // SAFETY: The target type matches and `DatabaseDownCaster` is transparent over `ViewCaster`.
            return unsafe { &*std::ptr::from_ref(caster).cast::<DatabaseDownCaster<DbView>>() };
        }

        // SAFETY: We are type erasing the function pointer for storage, and we will unerase it
        // before we call it.
        let caster = unsafe {
            mem::transmute::<fn(NonNull<Concrete>) -> NonNull<DbView>, DatabaseDownCasterSig<DbView>>(
                func,
            )
        };
        let caster = ViewCaster::new::<DbView>(self.source_type_id, caster);
        let idx = self.view_casters.push(caster);
        // SAFETY: We registered this cast for `DbView` and `DatabaseDownCaster` is transparent over it.
        unsafe { &*(&raw const self.view_casters[idx]).cast::<DatabaseDownCaster<DbView>>() }
    }

    /// Retrieve the registered downcaster for `DbView`.
    ///
    /// # Panics
    ///
    /// Panics if no downcaster has been registered for `DbView`.
    pub fn downcaster_for<DbView: ?Sized + Any>(&self) -> &DatabaseDownCaster<DbView> {
        let view_type_id = TypeId::of::<DbView>();
        for (_, view) in self.view_casters.iter() {
            if view.target_type_id == view_type_id {
                // SAFETY: The target type matches and `DatabaseDownCaster` is transparent over `ViewCaster`.
                return unsafe { &*std::ptr::from_ref(view).cast::<DatabaseDownCaster<DbView>>() };
            }
        }

        panic!(
            "No downcaster registered for type `{}` in `Views`",
            std::any::type_name::<DbView>(),
        );
    }
}

impl std::fmt::Debug for Views {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Views")
            .field("view_casters", &self.view_casters)
            .finish()
    }
}

impl std::fmt::Debug for ViewCaster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DynViewCaster")
            .field(&self.type_name)
            .finish()
    }
}
