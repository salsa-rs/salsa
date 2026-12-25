use std::any::{Any, TypeId};
use std::hash::BuildHasherDefault;
use std::panic::RefUnwindSafe;

use hashbrown::HashMap;
use rustc_hash::FxHashMap;

use crate::hash::TypeIdHasher;
use crate::ingredient::{Ingredient, Jar};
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
    pub fn into_tuple(self) -> (&'db Zalsa, &'db ZalsaLocal) {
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

// Each jar owns a contiguous range in `ingredients_vec`.
type JarMap = HashMap<TypeId, (IngredientIndex, u32), BuildHasherDefault<TypeIdHasher>>;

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

    /// Map each jar to its first ingredient index and ingredient count.
    jar_map: JarMap,

    // Zero disables shared indices. Otherwise this is the length of the
    // finished ingredient vector, which cannot shrink after registration.
    #[cfg(feature = "inventory")]
    shared_ingredient_count: u32,

    /// A map from the `IngredientIndex` to the `TypeId` of its ID struct.
    ///
    /// Notably this is not the reverse mapping of `jar_map`.
    ingredient_to_id_struct_type_id_map: FxHashMap<IngredientIndex, TypeId>,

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
        jars: Vec<ErasedJar>,
    ) -> Self {
        let mut zalsa = Self {
            jar_map: HashMap::default(),
            #[cfg(feature = "inventory")]
            shared_ingredient_count: 0,
            ingredient_to_id_struct_type_id_map: Default::default(),
            ingredients_vec: Vec::new(),
            ingredients_requiring_reset: Vec::new(),
            runtime: Runtime::default(),
            memo_ingredient_indices: Default::default(),
            event_callback,
            #[cfg(not(feature = "inventory"))]
            nonce: NONCE.nonce(),
        };

        // Collect and initialize all registered ingredients.
        #[cfg(feature = "inventory")]
        let mut jars = inventory::iter::<ErasedJar>()
            .copied()
            .chain(jars)
            .collect::<Vec<_>>();

        #[cfg(not(feature = "inventory"))]
        let mut jars = jars;

        // Ensure structs are initialized before tracked functions.
        //
        // We also further sort by debug name, to maintain a consistent ordering across
        // builds.
        jars.sort_by(|a, b| a.kind.cmp(&b.kind).then(a.type_name().cmp(b.type_name())));

        for jar in jars {
            zalsa.insert_jar(jar);
        }

        // The function indices for each key are already in memo-slot order.
        // Build a single immutable slice, shared with every page for that key.
        for (key, functions) in zalsa.memo_ingredient_indices.iter().enumerate() {
            if functions.is_empty() {
                continue;
            }
            let types = MemoTableTypes::new(functions.iter().map(|&function| {
                zalsa
                    .lookup_ingredient(function)
                    .as_function()
                    .expect("memo slots belong to function ingredients")
                    .memo_entry_type()
            }));
            zalsa.ingredients_vec[key].initialize_memo_types(types);
        }

        #[cfg(feature = "inventory")]
        if zalsa.matches_shared_layout() {
            zalsa.shared_ingredient_count = u32::try_from(zalsa.ingredients_vec.len()).unwrap();
        }

        zalsa
    }

    /// Returns whether `index` can be cached for reuse across databases.
    ///
    /// The index must be in bounds and this database must match the shared layout
    /// defined by the first database. This requires the same jar ranges and the
    /// same concrete ingredient type at each index.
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
        // The first database defines the shared layout after duplicate jars have been removed.
        // Jar boundaries alone do not guarantee that each slot has the same type.
        static LAYOUT: std::sync::OnceLock<(JarMap, Box<[TypeId]>)> = std::sync::OnceLock::new();
        let types = || self.ingredients().map(|ingredient| ingredient.type_id());
        let (jars, slots) = LAYOUT.get_or_init(|| (self.jar_map.clone(), types().collect()));
        self.jar_map == *jars && types().eq(slots.iter().copied())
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
    pub fn memos<T: Slot>(&self, id: Id) -> MemoTableWithTypes<'_> {
        // SAFETY: The table and revision come from the same runtime. Advancing
        // the revision requires exclusive access to `self`.
        unsafe { self.table().memos::<T>(id, self.current_revision()) }
    }

    /// Borrow a supertype's memo table using the concrete type stored in the page.
    #[inline]
    pub fn dyn_memos(&self, id: Id) -> MemoTableWithTypes<'_> {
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
        let ingredient_index = self.ingredient_index(id);
        *self
            .ingredient_to_id_struct_type_id_map
            .get(&ingredient_index)
            .expect("should have the ingredient index available")
    }

    /// **NOT SEMVER STABLE**
    #[doc(hidden)]
    #[inline]
    pub fn lookup_jar_by_type<J: Jar>(&self) -> IngredientIndex {
        self.jar_range::<J>().0
    }

    /// Converts a zero-based `offset` within jar `J` to an ingredient index in this database.
    ///
    /// If `J` starts at index 3 and contains two ingredients, offsets 0 and 1
    /// resolve to indices 3 and 4.
    ///
    /// # Panics
    ///
    /// Panics if `J` is not registered or `offset` is outside the jar.
    #[inline]
    pub(crate) fn ingredient_index_for_jar<J: Jar>(&self, offset: u32) -> IngredientIndex {
        let (first, count) = self.jar_range::<J>();
        assert!(offset < count, "ingredient offset outside the jar");
        // `insert_jar` checks that the entire range fits in an ingredient index.
        IngredientIndex(first.as_u32() + offset)
    }

    #[inline]
    fn jar_range<J: Jar>(&self) -> (IngredientIndex, u32) {
        fn inner(jars: &JarMap, jar: TypeId, name: &'static str) -> (IngredientIndex, u32) {
            *jars
                .get(&jar)
                .unwrap_or_else(|| panic!("ingredient `{name}` was not registered"))
        }

        inner(&self.jar_map, TypeId::of::<J>(), std::any::type_name::<J>())
    }

    fn insert_jar(&mut self, jar: ErasedJar) {
        let jar_type_id = (jar.type_id)();

        let index = IngredientIndex::new(self.ingredients_vec.len() as u32);

        if self.jar_map.contains_key(&jar_type_id) {
            return;
        }

        let ingredients = (jar.create_ingredients)(self, index);
        assert_eq!(self.ingredients_vec.len(), index.as_u32() as usize);
        let count = u32::try_from(ingredients.len()).expect("too many ingredients in jar");
        assert!(
            count <= IngredientIndex::MAX_INDEX + 1 - index.as_u32(),
            "too many ingredients"
        );
        for ingredient in ingredients {
            let expected_index = ingredient.ingredient_index();
            if ingredient.requires_reset_for_new_revision() {
                self.ingredients_requiring_reset.push(expected_index);
            }

            self.ingredients_vec.push(ingredient);

            let actual_index = self.ingredients_vec.len() - 1;
            assert_eq!(
                expected_index.as_u32() as usize,
                actual_index,
                "ingredient `{:?}` was predicted to have index `{:?}` but actually has index `{:?}`",
                self.ingredients_vec[actual_index],
                expected_index.as_u32(),
                actual_index,
            );
        }

        self.jar_map.insert(jar_type_id, (index, count));

        self.ingredient_to_id_struct_type_id_map
            .insert(index, (jar.id_struct_type_id)());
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

    /// **NOT SEMVER STABLE**
    /// Triggers a new revision.
    #[doc(hidden)]
    pub fn new_revision(&mut self) -> Revision {
        let new_revision = self.runtime.new_revision();
        #[cfg(feature = "detailed-trace")]
        let _span = crate::tracing::debug_span!("new_revision", ?new_revision).entered();

        for ingredient in &self.ingredients_requiring_reset {
            self.ingredients_vec[ingredient.as_u32() as usize]
                .reset_for_new_revision(self.runtime.table_mut());
        }

        new_revision
    }

    /// **NOT SEMVER STABLE**
    #[doc(hidden)]
    pub fn evict_lru(&mut self) {
        #[cfg(feature = "detailed-trace")]
        let _span = crate::tracing::debug_span!("evict_lru").entered();
        for ingredient in &self.ingredients_requiring_reset {
            self.ingredients_vec[ingredient.as_u32() as usize]
                .reset_for_new_revision(self.runtime.table_mut());
        }
    }

    #[inline]
    pub fn ingredient_index(&self, id: Id) -> IngredientIndex {
        self.table().ingredient_index(id)
    }

    #[inline(always)]
    pub fn event(&self, event: &dyn Fn() -> crate::Event) {
        if self.event_callback.is_some() {
            self.event_cold(event);
        }
    }

    // Avoid inlining, as events are typically only enabled for debugging purposes.
    #[cold]
    #[inline(never)]
    pub fn event_cold(&self, event: &dyn Fn() -> crate::Event) {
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

    /// Borrow the first ingredient in jar `J`.
    #[inline]
    pub(crate) fn ingredient_mut<J: Jar, I: Ingredient>(self) -> &'db mut I {
        let index = self.zalsa.lookup_jar_by_type::<J>();
        let (ingredient, _) = self.zalsa.lookup_ingredient_mut(index);
        ingredient.assert_type_mut::<I>()
    }
}

/// A type-erased `Jar`, used for ingredient registration.
#[derive(Clone, Copy)]
pub struct ErasedJar {
    kind: JarKind,
    type_id: fn() -> TypeId,
    type_name: fn() -> &'static str,
    id_struct_type_id: fn() -> TypeId,
    create_ingredients: fn(&mut Zalsa, IngredientIndex) -> Vec<Box<dyn Ingredient>>,
}

/// The kind of an `Jar`.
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

impl ErasedJar {
    /// Performs type-erasure of a given ingredient.
    pub const fn erase<I: HasJar>() -> Self {
        Self {
            kind: I::KIND,
            // This is a false positive of the lint on beta, fixed on nightly.
            // FIXME: Remove this when nightly stabilizes.
            #[allow(clippy::incompatible_msrv)]
            type_id: TypeId::of::<I::Jar>,
            type_name: std::any::type_name::<I::Jar>,
            create_ingredients: <I::Jar>::create_ingredients,
            id_struct_type_id: <I::Jar>::id_struct_type_id,
        }
    }

    pub fn type_name(&self) -> &'static str {
        (self.type_name)()
    }
}

/// A salsa ingredient that can be registered in the database.
///
/// This trait is implemented for tracked functions and salsa structs.
pub trait HasJar {
    /// The [`Jar`] associated with this ingredient.
    type Jar: Jar;

    /// The [`JarKind`] for `Self::Jar`.
    const KIND: JarKind;
}

// Collect jars statically at compile-time if supported.
#[cfg(feature = "inventory")]
inventory::collect!(ErasedJar);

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
    use crate::accumulator::{IngredientImpl, JarImpl};

    #[salsa::accumulator]
    struct First;
    #[salsa::accumulator]
    struct Second;

    let mut db = Zalsa::new(None, vec![]);
    assert!(db.matches_shared_layout());

    // A custom jar can return another ingredient type at the same index.
    let index = db.lookup_jar_by_type::<JarImpl<First>>();
    db.ingredients_vec[index.as_u32() as usize] = Box::new(IngredientImpl::<Second>::new(index));
    assert!(!db.matches_shared_layout());
}
