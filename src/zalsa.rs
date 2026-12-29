use std::any::{Any, TypeId};
use std::hash::BuildHasherDefault;
use std::panic::RefUnwindSafe;

use hashbrown::HashMap;

use crate::hash::TypeIdHasher;
use crate::ingredient::Ingredient;
use crate::runtime::Runtime;
use crate::table::memo::{MemoTableTypes, MemoTableWithTypes};
use crate::table::{Slot, Table};
use crate::zalsa_local::ZalsaLocal;
use crate::{Durability, Id, Revision};

/// Internal plumbing trait.
///
/// [`ZalsaDatabase`] is created automatically when [`#[salsa::db]`](`crate::db`)
/// is attached to a database struct. It contains methods that give access
/// to the internal data from the `storage` field.
///
/// # Safety
///
/// All accessors must return state from the same storage field owned by `self`.
///
/// The system assumes this is implemented by a salsa procedural macro
/// which makes use of private data from the [`Storage`](`crate::storage::Storage`) struct.
/// Do not implement this yourself, instead, apply the [`#[salsa::db]`](`crate::db`) macro
/// to your database.
pub unsafe trait ZalsaDatabase: Any {
    /// Plumbing method: access both zalsa and zalsa-local at once.
    /// More efficient if you need both as it does only a single vtable dispatch.
    #[doc(hidden)]
    fn zalsas(&self) -> Zalsas<'_> {
        Zalsas {
            zalsa: self.zalsa(),
            local: self.zalsa_local(),
        }
    }

    /// Plumbing method: Access the internal salsa methods.
    #[doc(hidden)]
    fn zalsa(&self) -> &Zalsa;

    /// Cancels other handles and waits for exclusive access to the storage.
    ///
    /// This can deadlock if the current thread holds another handle.
    #[doc(hidden)]
    fn zalsa_mut(&mut self) -> ZalsaMut<'_>;

    /// Access the thread-local state associated with this database
    #[doc(hidden)]
    fn zalsa_local(&self) -> &ZalsaLocal;
}

/// Shared and local state borrowed from the same database handle.
///
/// Only [`ZalsaDatabase::zalsas`] constructs this pair. Keeping the fields
/// private prevents callers from mixing references from different handles.
#[derive(Clone, Copy)]
pub struct Zalsas<'db> {
    zalsa: &'db Zalsa,
    local: &'db ZalsaLocal,
}

impl<'db> Zalsas<'db> {
    #[inline]
    pub const fn zalsa(self) -> &'db Zalsa {
        self.zalsa
    }

    #[inline]
    pub(crate) const fn local(self) -> &'db ZalsaLocal {
        self.local
    }

    #[inline]
    pub(crate) fn into_tuple(self) -> (&'db Zalsa, &'db ZalsaLocal) {
        (self.zalsa, self.local)
    }

    /// Starts unwinding the stack if the current revision is cancelled.
    ///
    /// This method can be called by query implementations that perform
    /// potentially expensive computations, in order to speed up propagation of
    /// cancellation.
    ///
    /// Cancellation will automatically be triggered by salsa on any query
    /// invocation.
    #[inline]
    pub(crate) fn unwind_if_revision_cancelled(self) {
        self.zalsa
            .event(&|| crate::Event::new(crate::EventKind::WillCheckCancellation));
        if self.local.should_trigger_local_cancellation() {
            self.local.unwind_cancelled();
        }
        if self.zalsa.runtime().load_cancellation_flag() {
            self.local.unwind_pending_write();
        }
    }
}

/// Nonce type representing the underlying database storage.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[cfg(not(feature = "inventory"))]
pub struct StorageNonce;

// Generator for storage nonces.
#[cfg(not(feature = "inventory"))]
static NONCE: crate::nonce::NonceGenerator<StorageNonce> = crate::nonce::NonceGenerator::new();

/// An ingredient index identifies a particular [`Ingredient`] in the database.
///
/// The database contains a number of jars, and each jar contains a number of ingredients.
/// Each ingredient is given a unique index as the database is being created.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[cfg_attr(feature = "persistence", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "persistence", serde(transparent))]
pub struct IngredientIndex(u32);

impl IngredientIndex {
    /// The maximum supported ingredient index.
    ///
    /// This reserves one bit for an optional tag.
    const MAX_INDEX: u32 = 0x7FFF_FFFF;

    /// Create an ingredient index from a `u32`.
    pub(crate) fn new(v: u32) -> Self {
        assert!(v <= Self::MAX_INDEX);
        Self(v)
    }

    /// Create an ingredient index from a `u32`, without performing validating
    /// that the index is valid.
    ///
    /// # Safety
    ///
    /// The index must be less than or equal to `IngredientIndex::MAX_INDEX`.
    pub(crate) const unsafe fn new_unchecked(v: u32) -> Self {
        Self(v)
    }

    /// Convert the ingredient index back into a `u32`.
    pub(crate) const fn as_u32(self) -> u32 {
        self.0
    }

    pub fn successor(self, index: usize) -> Self {
        IngredientIndex(self.0 + 1 + index as u32)
    }

    /// Returns a new `IngredientIndex` with the tag bit set to the provided value.
    pub(crate) const fn with_tag(mut self, tag: bool) -> IngredientIndex {
        self.0 &= Self::MAX_INDEX;
        self.0 |= (tag as u32) << 31;
        self
    }

    /// Returns the value of the tag bit.
    pub(crate) const fn tag(self) -> bool {
        self.0 & !Self::MAX_INDEX != 0
    }
}

/// A special secondary index *just* for ingredients that attach
/// "memos" to salsa structs (currently: just tracked functions).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct MemoIngredientIndex(u32);

impl MemoIngredientIndex {
    pub(crate) fn from_usize(u: usize) -> Self {
        assert!(u <= u32::MAX as usize);
        MemoIngredientIndex(u as u32)
    }

    #[inline]
    pub(crate) fn as_usize(self) -> usize {
        self.0 as usize
    }
}

type IngredientMap = HashMap<TypeId, IngredientIndex, BuildHasherDefault<TypeIdHasher>>;

/// The "plumbing interface" to the Salsa database. Stores all the ingredients and other data.
///
/// **NOT SEMVER STABLE.**
pub struct Zalsa {
    #[cfg(not(feature = "inventory"))]
    nonce: crate::nonce::Nonce<StorageNonce>,

    /// Map from the [`IngredientIndex::as_usize`][] of a salsa struct to a list of
    /// [ingredient-indices](`IngredientIndex`) for tracked functions that have this salsa struct
    /// as input.
    memo_ingredient_indices: Vec<Vec<IngredientIndex>>,

    /// One index per concrete ingredient type, including argument interners.
    /// Fields share a type and are addressed relative to their struct instead.
    ingredient_indices: IngredientMap,

    // Zero disables shared indices. Otherwise this is the length of the
    // finished ingredient vector, which cannot shrink after registration.
    #[cfg(feature = "inventory")]
    shared_ingredient_count: u32,

    /// Vector of ingredients.
    ingredients_vec: Vec<Box<dyn Ingredient>>,

    /// Indices of ingredients that require reset when a new revision starts.
    ingredients_requiring_reset: Vec<IngredientIndex>,

    /// The runtime for this particular salsa database handle.
    /// Each handle gets its own runtime, but the runtimes have shared state between them.
    runtime: Runtime,

    event_callback: Option<Box<dyn Fn(crate::Event) + Send + Sync>>,
}

/// All fields on Zalsa are locked behind [`Mutex`]es and [`RwLock`]s and cannot enter
/// inconsistent states. The contents of said fields are largely ID mappings, with the exception
/// of [`Runtime::dependency_graph`]. However, [`Runtime::dependency_graph`] does not
/// invoke any queries and as such there will be no panic from code downstream of Salsa. It can only
/// panic if an assertion inside of Salsa fails.
impl RefUnwindSafe for Zalsa {}

impl Zalsa {
    pub(crate) fn new(
        event_callback: Option<Box<dyn Fn(crate::Event) + Send + Sync + 'static>>,
        jars: Vec<Jar>,
    ) -> Self {
        let mut zalsa = Self {
            ingredient_indices: HashMap::default(),
            #[cfg(feature = "inventory")]
            shared_ingredient_count: 0,
            ingredients_vec: Vec::new(),
            ingredients_requiring_reset: Vec::new(),
            runtime: Runtime::default(),
            memo_ingredient_indices: Default::default(),
            event_callback,
            #[cfg(not(feature = "inventory"))]
            nonce: NONCE.nonce(),
        };

        #[cfg(feature = "inventory")]
        let jars = inventory::iter::<Jar>().copied().chain(jars).collect();

        zalsa.register_jars(jars);
        zalsa.initialize_memo_types();

        #[cfg(feature = "inventory")]
        if zalsa.matches_shared_layout() {
            zalsa.shared_ingredient_count = u32::try_from(zalsa.ingredients_vec.len()).unwrap();
        }

        zalsa
    }

    /// Append the new jars without changing any previously assigned indices.
    fn register_jars(&mut self, mut jars: Vec<Jar>) {
        // Queries attach memo slots to their keys, so register structs first.
        // Break ties by type name for deterministic ordering.
        jars.sort_by_key(|jar| (jar.kind, (jar.type_name)()));

        for jar in jars {
            // Inventory and manual registration may both supply the same jar.
            if !self.ingredient_indices.contains_key(&jar.type_id) {
                let first = IngredientIndex::new(self.ingredients_vec.len() as u32);
                (jar.register)(self, first);
                debug_assert_eq!(self.ingredient_indices.get(&jar.type_id), Some(&first));
            }
        }
    }

    /// Finalize each key's memo layout once, before any pages can be allocated.
    fn initialize_memo_types(&mut self) {
        // The function indices for each key are already in memo-slot order.
        // Build a single immutable slice, shared with every page for that key.
        for (key, functions) in self.memo_ingredient_indices.iter().enumerate() {
            if functions.is_empty() {
                continue;
            }
            let types = MemoTableTypes::new(functions.iter().map(|&function| {
                self.lookup_ingredient(function)
                    .as_function()
                    .expect("memo slots belong to function ingredients")
                    .memo_entry_type()
            }));
            self.ingredients_vec[key].initialize_memo_types(types);
        }
    }

    /// Returns whether `index` can be cached for reuse across databases.
    ///
    /// The index must be in bounds and this database must match the shared layout
    /// defined by the first database, with the same concrete ingredient type at each index.
    #[cfg(feature = "inventory")]
    #[inline]
    pub(crate) fn can_share_ingredient_index(&self, index: u32) -> bool {
        index < self.shared_ingredient_count
    }

    /// Returns this database's ingredient for a shared `index`.
    ///
    /// Returns `None` if `index` is out of bounds or this database does not use
    /// the [shared layout](Self::can_share_ingredient_index).
    #[cfg(feature = "inventory")]
    #[inline]
    pub(crate) fn shared_ingredient(&self, index: u32) -> Option<&dyn Ingredient> {
        if !self.can_share_ingredient_index(index) {
            return None;
        }
        // SAFETY: shared_ingredient_count is at most ingredients_vec.len().
        Some(unsafe { self.ingredients_vec.get_unchecked(index as usize) }.as_ref())
    }

    #[cfg(feature = "inventory")]
    fn matches_shared_layout(&self) -> bool {
        // Only independently indexed ingredients can be cached. Each has a unique
        // type, so identical type sequences put it at the same index in both databases.
        static LAYOUT: std::sync::OnceLock<Box<[TypeId]>> = std::sync::OnceLock::new();
        let types = || self.ingredients().map(|ingredient| ingredient.type_id());
        let layout = LAYOUT.get_or_init(|| types().collect());
        types().eq(layout.iter().copied())
    }

    #[cfg(not(feature = "inventory"))]
    pub(crate) fn nonce(&self) -> crate::nonce::Nonce<StorageNonce> {
        self.nonce
    }

    pub(crate) fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    pub(crate) fn runtime_mut(&mut self) -> &mut Runtime {
        &mut self.runtime
    }

    /// Returns the [`Table`] used to store the value of salsa structs
    #[inline]
    pub(crate) fn table(&self) -> &Table {
        self.runtime.table()
    }

    /// Borrow the concrete slot's memo table in this database's current revision.
    #[inline]
    pub(crate) fn memos<T: Slot>(&self, id: Id) -> MemoTableWithTypes<'_> {
        // SAFETY: The table and revision come from the same runtime. Advancing
        // the revision requires exclusive access to `self`.
        unsafe { self.table().memos::<T>(id, self.current_revision()) }
    }

    /// Return the owning ingredient and memo table for a supertype key.
    #[inline]
    pub(crate) fn dyn_memos(&self, id: Id) -> (IngredientIndex, MemoTableWithTypes<'_>) {
        // SAFETY: The table and revision come from the same runtime. Advancing
        // the revision requires exclusive access to `self`.
        unsafe { self.table().dyn_memos(id, self.current_revision()) }
    }

    /// Returns the ingredient at the given index, or panics if it is out-of-bounds.
    #[inline]
    pub fn lookup_ingredient(&self, index: IngredientIndex) -> &dyn Ingredient {
        self.ingredient_at(index.as_u32())
            .expect("ingredient index outside the database")
    }

    /// Returns this database's ingredient at `index`, or `None` if it is out of bounds.
    #[inline]
    pub(crate) fn ingredient_at(&self, index: u32) -> Option<&dyn Ingredient> {
        self.ingredients_vec.get(index as usize).map(Box::as_ref)
    }

    pub(crate) fn ingredient_index_for_memo(
        &self,
        struct_ingredient_index: IngredientIndex,
        memo_ingredient_index: MemoIngredientIndex,
    ) -> IngredientIndex {
        self.memo_ingredient_indices[struct_ingredient_index.as_u32() as usize]
            [memo_ingredient_index.as_usize()]
    }

    #[allow(unused)]
    pub(crate) fn ingredients(&self) -> impl Iterator<Item = &dyn Ingredient> {
        self.ingredients_vec
            .iter()
            .map(|ingredient| ingredient.as_ref())
    }

    pub(crate) fn next_memo_ingredient_index(
        &mut self,
        struct_ingredient_index: IngredientIndex,
        ingredient_index: IngredientIndex,
    ) -> MemoIngredientIndex {
        let memo_ingredients = &mut self.memo_ingredient_indices;
        let idx = struct_ingredient_index.as_u32() as usize;
        let memo_ingredients = if let Some(memo_ingredients) = memo_ingredients.get_mut(idx) {
            memo_ingredients
        } else {
            memo_ingredients.resize_with(idx + 1, Vec::new);
            memo_ingredients.get_mut(idx).unwrap()
        };
        let mi = MemoIngredientIndex::from_usize(memo_ingredients.len());
        memo_ingredients.push(ingredient_index);

        mi
    }
}

/// Semver unstable APIs used by the macro expansions
impl Zalsa {
    /// **NOT SEMVER STABLE**
    #[inline]
    pub fn lookup_page_type_id(&self, id: Id) -> TypeId {
        self.lookup_ingredient(self.ingredient_index(id))
            .id_struct_type_id()
            .expect("only struct ingredients own pages")
    }

    /// Returns the index of the primary ingredient registered by `T`.
    #[doc(hidden)]
    #[inline]
    pub fn lookup_jar_by_type<T: HasJar>(&self) -> IngredientIndex {
        self.lookup_index(T::JAR.type_id, (T::JAR.type_name)())
    }

    /// Looks up an independently addressable ingredient by its concrete type.
    #[inline]
    pub(crate) fn ingredient_index_of<I: Ingredient>(&self) -> IngredientIndex {
        self.lookup_index(TypeId::of::<I>(), std::any::type_name::<I>())
    }

    fn lookup_index(&self, ty: TypeId, name: &'static str) -> IngredientIndex {
        *self
            .ingredient_indices
            .get(&ty)
            .unwrap_or_else(|| panic!("ingredient `{name}` was not registered"))
    }

    /// Register a struct, accumulator, function or argument interner exactly once.
    pub(crate) fn register_ingredient(&mut self, ingredient: Box<dyn Ingredient>) {
        let ty = ingredient.as_ref().type_id();
        let index = ingredient.ingredient_index();
        assert!(
            self.ingredient_indices.insert(ty, index).is_none(),
            "duplicate ingredient type"
        );
        self.push_ingredient(ingredient);
    }

    /// Fields of the same struct share a type. Only their position identifies them.
    pub(crate) fn register_field(&mut self, field: impl crate::ingredient::FieldIngredient) {
        self.push_ingredient(Box::new(field));
    }

    fn push_ingredient(&mut self, ingredient: Box<dyn Ingredient>) {
        let index = IngredientIndex::new(self.ingredients_vec.len() as u32);
        assert_eq!(
            ingredient.ingredient_index(),
            index,
            "unexpected ingredient index"
        );
        if ingredient.requires_reset_for_new_revision() {
            self.ingredients_requiring_reset.push(index);
        }
        self.ingredients_vec.push(ingredient);
    }

    #[inline]
    pub(crate) fn lookup_ingredient_mut(
        &mut self,
        index: IngredientIndex,
    ) -> (&mut dyn Ingredient, &mut Runtime) {
        let index = index.as_u32() as usize;
        let ingredient = self
            .ingredients_vec
            .get_mut(index)
            .unwrap_or_else(|| panic!("index `{index}` is uninitialized"));
        (ingredient.as_mut(), &mut self.runtime)
    }

    /// **NOT SEMVER STABLE**
    #[doc(hidden)]
    #[inline]
    pub fn current_revision(&self) -> Revision {
        self.runtime.current_revision()
    }

    /// **NOT SEMVER STABLE**
    #[doc(hidden)]
    #[inline]
    pub fn last_changed_revision(&self, durability: Durability) -> Revision {
        self.runtime.last_changed_revision(durability)
    }

    /// Triggers a new revision.
    pub(crate) fn new_revision(&mut self) -> Revision {
        let new_revision = self.runtime.new_revision();
        #[cfg(feature = "detailed-trace")]
        let _span = crate::tracing::debug_span!("new_revision", ?new_revision).entered();

        for ingredient in &self.ingredients_requiring_reset {
            self.ingredients_vec[ingredient.as_u32() as usize]
                .reset_for_new_revision(self.runtime.table_mut());
        }

        new_revision
    }

    pub(crate) fn evict_lru(&mut self) {
        #[cfg(feature = "detailed-trace")]
        let _span = crate::tracing::debug_span!("evict_lru").entered();
        for ingredient in &self.ingredients_requiring_reset {
            self.ingredients_vec[ingredient.as_u32() as usize]
                .reset_for_new_revision(self.runtime.table_mut());
        }
    }

    #[inline]
    pub(crate) fn ingredient_index(&self, id: Id) -> IngredientIndex {
        self.table().ingredient_index(id)
    }

    #[inline(always)]
    pub(crate) fn event(&self, event: &dyn Fn() -> crate::Event) {
        if self.event_callback.is_some() {
            self.event_cold(event);
        }
    }

    // Avoid inlining, as events are typically only enabled for debugging purposes.
    #[cold]
    #[inline(never)]
    fn event_cold(&self, event: &dyn Fn() -> crate::Event) {
        let event_callback = self.event_callback.as_ref().unwrap();
        event_callback(event());
    }
}

/// Exclusive access to a database's storage.
///
/// Only Salsa can access the underlying `&mut Zalsa`. Exposing it would let
/// callers swap storage between databases with different downcasters.
pub struct ZalsaMut<'db> {
    zalsa: &'db mut Zalsa,
}

impl<'db> ZalsaMut<'db> {
    #[inline]
    pub(crate) fn new(zalsa: &'db mut Zalsa) -> Self {
        Self { zalsa }
    }

    #[inline]
    pub(crate) fn into_inner(self) -> &'db mut Zalsa {
        self.zalsa
    }

    /// Borrow the registered ingredient of type `I`.
    #[inline]
    pub(crate) fn ingredient_mut<I: Ingredient>(self) -> &'db mut I {
        let index = self.zalsa.ingredient_index_of::<I>();
        let (ingredient, _) = self.zalsa.lookup_ingredient_mut(index);
        ingredient.assert_type_mut::<I>()
    }
}

/// A registration for a group of ingredients created together.
///
/// Salsa selects the primary ingredient type and the code that registers it.
#[derive(Clone, Copy)]
pub struct Jar {
    kind: JarKind,
    type_id: TypeId,
    type_name: fn() -> &'static str,
    register: fn(&mut Zalsa, IngredientIndex),
}

/// Registration order for jars.
///
/// Note that the ordering of the variants is important. Struct ingredients must be
/// initialized before tracked functions, as tracked function ingredients depend on
/// their input struct.
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy, Debug)]
pub enum JarKind {
    /// An input/tracked/interned struct.
    Struct,

    /// A tracked function.
    TrackedFn,
}

impl Jar {
    pub(crate) const fn new<I: Ingredient>(
        kind: JarKind,
        register: fn(&mut Zalsa, IngredientIndex),
    ) -> Self {
        Self::new_named::<I, I>(kind, register)
    }

    /// Use `Name` for registration order while keeping `I` as the lookup key.
    /// Persisted indices depend on sorting tracked functions by their function
    /// marker, whose path differs from that of the generated configuration.
    pub(crate) const fn new_named<I: Ingredient, Name>(
        kind: JarKind,
        register: fn(&mut Zalsa, IngredientIndex),
    ) -> Self {
        Self {
            kind,
            type_id: TypeId::of::<I>(),
            type_name: std::any::type_name::<Name>,
            register,
        }
    }
}

/// The same registration is used by inventory and the storage builder.
pub trait HasJar {
    const JAR: Jar;
}

// Collect jars statically at compile-time if supported.
#[cfg(feature = "inventory")]
inventory::collect!(Jar);

#[cfg(feature = "inventory")]
pub use inventory::submit as register_jar;

#[cfg(not(feature = "inventory"))]
#[macro_export]
#[doc(hidden)]
macro_rules! register_jar {
    ($($_:tt)*) => {};
}

#[cfg(not(feature = "inventory"))]
pub use crate::register_jar;

#[cfg(all(
    feature = "inventory",
    feature = "macros",
    feature = "accumulator",
    not(feature = "shuttle")
))]
#[test]
fn shared_layout_requires_matching_ingredient_types() {
    use crate as salsa;
    use crate::accumulator::IngredientImpl;

    #[salsa::accumulator]
    struct First;
    #[salsa::accumulator]
    struct Second;

    let mut db = Zalsa::new(None, vec![]);
    assert!(db.matches_shared_layout());

    // Simulate a different concrete ingredient at the cached index.
    let index = db.lookup_jar_by_type::<First>();
    db.ingredients_vec[index.as_u32() as usize] = Box::new(IngredientImpl::<Second>::new(index));
    assert!(!db.matches_shared_layout());
}
