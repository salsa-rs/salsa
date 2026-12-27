#[cfg(feature = "persistence")]
use crate::zalsa_local::QueryRevisions;
pub(crate) use maybe_changed_after::VerifyResult;
pub(crate) use memo::ErasedMemo;
pub(crate) use sync::{ClaimGuard, PeekResult, Reentrancy, SyncGuard, SyncOwner, SyncTable};

use crate::zalsa_local::MemoState;
use std::any::Any;
use std::fmt;
use std::sync::OnceLock;

use crate::cycle::{CycleRecoveryStrategy, IterationStamp, ProvisionalStatus};
use crate::database::{DatabaseDownCaster, DatabaseView, RawDatabase};
use crate::function::delete::DeletedEntries;
use crate::hash::{FxHashSet, FxIndexSet};
use crate::ingredient::Ingredient;
use crate::key::DatabaseKeyIndex;
use crate::memo_ingredient_indices::{IngredientIndices, NewMemoIngredientIndices};
use crate::plumbing::{self, MemoIngredientMap};
use crate::salsa_struct::SalsaStructInDb;
use crate::table::Table;
use crate::table::memo::{MemoEntryType, MemoTableTypes};
use crate::zalsa::{IngredientIndex, JarKind, MemoIngredientIndex, Zalsa, ZalsaDatabase};
use crate::zalsa_local::QueryEdge;
use crate::{Cycle, Id, Revision};

#[cfg(feature = "accumulator")]
mod accumulated;
mod backdate;
mod delete;
mod diff_outputs;
mod eviction;
mod execute;
mod fetch;
mod interned_arguments;
mod maybe_changed_after;
mod memo;
mod specify;
mod sync;

#[cfg(feature = "salsa_unstable")]
pub use eviction::Sieve;
pub use eviction::{EvictionPolicy, HasCapacity, Lru, NoopEviction};
pub use interned_arguments::{InternedArguments, InternedArgumentsConfiguration};

pub type Memo<C> = memo::Memo<C>;

/// Configuration for a Salsa function ingredient.
///
/// # Safety
///
/// For every lifetime `'db`, `Output<'db>` must be safe for Salsa to retain
/// after erasing `'db` and to use after rebranding it with a later database
/// lifetime. This is guaranteed when the output implements [`crate::SalsaValue`]
/// or when it is the same `'static` type for every `'db`.
pub unsafe trait Configuration: Any {
    const DEBUG_NAME: &'static str;
    const LOCATION: crate::ingredient::Location;
    const PERSIST: bool;

    /// The database that this function is associated with.
    type DbView: ?Sized + crate::Database + DatabaseView;

    /// The handle used to look up this function's memo table.
    /// This is the single Salsa struct argument or [`InternedArguments`]
    /// when the function interns its arguments.
    type SalsaStruct<'db>: SalsaStructInDb;

    /// The input to the function
    type Input<'db>: Send + Sync;

    /// The value computed by the function.
    type Output<'db>: Send + Sync;

    /// The eviction policy for this function's memoized values.
    type Eviction: EvictionPolicy;

    /// Determines whether this function can recover from being a participant in a cycle
    /// (and, if so, how).
    const CYCLE_STRATEGY: CycleRecoveryStrategy;

    /// Invokes after a new result `new_value` has been computed for which an older memoized value
    /// existed `old_value`, or in fixpoint iteration. Returns true if the new value is equal to
    /// the older one.
    ///
    /// This invokes user code in form of the `Eq` impl.
    fn values_equal<'db>(old_value: &Self::Output<'db>, new_value: &Self::Output<'db>) -> bool;

    /// Convert from the id used internally to the value that execute is expecting.
    /// This is a no-op if the input to the function is a salsa struct.
    fn id_to_input(zalsa: &Zalsa, key: Id) -> Self::Input<'_>;

    /// Returns the size of any heap allocations in the output value, in bytes.
    fn heap_size(_value: &Self::Output<'_>) -> Option<usize> {
        None
    }

    /// Invoked when we need to compute the value for the given key, either because we've never
    /// computed it before or because the old one relied on inputs that have changed.
    ///
    /// This invokes the function the user wrote.
    fn execute<'db>(db: &'db Self::DbView, input: Self::Input<'db>) -> Self::Output<'db>;

    /// Get the cycle recovery initial value.
    ///
    /// `last_provisional_value` is `Some` when this query was a participant in a broader
    /// cycle and becomes a new cycle head. It contains the query's previous provisional
    /// result. Otherwise, it is `None`.
    fn cycle_initial<'db>(
        _db: &'db Self::DbView,
        _id: Id,
        _last_provisional_value: Option<&Self::Output<'db>>,
        input: Self::Input<'db>,
    ) -> Self::Output<'db> {
        drop(input);
        panic!("no cycle initial value")
    }

    /// Decide what value to use for this cycle iteration. Takes ownership of the new value
    /// and returns an owned value to use.
    ///
    /// The function is called for every iteration of the cycle head, regardless of whether the cycle
    /// has converged (the values are equal).
    ///
    /// # Id
    ///
    /// The id can be used to uniquely identify the query instance. This can be helpful
    /// if the cycle function has to re-identify a value it returned previously.
    ///
    /// # Values
    ///
    /// The `last_provisional_value` is the value from the previous iteration of this cycle
    /// and `value` is the new value that was computed in the current iteration.
    ///
    /// # Iteration count
    ///
    /// The `iteration` parameter isn't guaranteed to start from zero or to be contiguous:
    ///
    /// * **Initial value**: `iteration` may be non-zero on the first call for a given query if that
    ///   query becomes the outermost cycle head after a nested cycle complete a few iterations. In this case,
    ///   `iteration` continues from the nested cycle's iteration count rather than resetting to zero.
    /// * **Non-contiguous values**: The iteration count can be non-contigious for cycle heads
    ///   that are only conditionally part of a cycle.
    ///
    /// # Return value
    ///
    /// The function should return the value to use for this iteration. This can be the `value`
    /// that was computed, or a different value (e.g., a fallback value). This cycle will continue
    /// iterating until the returned value equals the previous iteration's value.
    fn recover_from_cycle<'db>(
        _db: &'db Self::DbView,
        _cycle: &Cycle,
        _last_provisional_value: &Self::Output<'db>,
        value: Self::Output<'db>,
        input: Self::Input<'db>,
    ) -> Self::Output<'db> {
        drop(input);
        value
    }

    /// Serialize the output type using `serde`.
    ///
    /// Panics if the value is not persistable, i.e. `Configuration::PERSIST` is `false`.
    fn serialize<S>(_value: &Self::Output<'_>, _serializer: S) -> Result<S::Ok, S::Error>
    where
        S: plumbing::serde::Serializer,
    {
        panic!("attempted to serialize value not marked with `persist` attribute")
    }

    /// Deserialize the output type using `serde`.
    ///
    /// Panics if the value is not persistable, i.e. `Configuration::PERSIST` is `false`.
    fn deserialize<'de, D>(_deserializer: D) -> Result<Self::Output<'static>, D::Error>
    where
        D: plumbing::serde::Deserializer<'de>,
    {
        panic!("attempted to deserialize value not marked with `persist` attribute")
    }
}

/// The function-specific interface for an [`Ingredient`].
///
/// This type is public because it appears in the public [`Ingredient`] trait, but it can only be
/// constructed and used inside salsa.
#[doc(hidden)]
pub struct FunctionIngredientRef<'db> {
    ingredient: &'db dyn FunctionIngredient,
}

impl<'db> FunctionIngredientRef<'db> {
    fn new(ingredient: &'db dyn FunctionIngredient) -> Self {
        Self { ingredient }
    }

    pub(crate) fn memo(&self, zalsa: &'db Zalsa, input: Id) -> Option<ErasedMemo<'db>> {
        self.ingredient.memo(zalsa, input)
    }

    #[cfg(feature = "persistence")]
    /// # Safety
    /// The caller must hold exclusive storage access throughout the traversal.
    pub(crate) unsafe fn visit_output_owners(
        &self,
        zalsa: &Zalsa,
        visit: &mut dyn FnMut(Id, &QueryRevisions, bool),
    ) {
        // SAFETY: The caller holds exclusive storage access.
        unsafe { self.ingredient.visit_output_owners(zalsa, visit) };
    }

    pub(crate) fn memo_entry_type(&self) -> MemoEntryType {
        self.ingredient.memo_entry_type()
    }

    pub(crate) fn sync_table(&self) -> &'db SyncTable {
        self.ingredient.sync_table()
    }

    /// Returns information about the current provisional status of `input`.
    ///
    /// Is it a provisional value, a poisoned provisional memo, or has it been finalized and in
    /// which iteration.
    ///
    /// Returns `None` if `input` doesn't exist.
    pub(crate) fn provisional_status(
        &self,
        zalsa: &'db Zalsa,
        input: Id,
    ) -> Option<ProvisionalStatus<'db>> {
        self.ingredient.provisional_status(zalsa, input)
    }
}

pub(crate) trait FunctionIngredient: Send + Sync {
    #[cfg(feature = "persistence")]
    /// # Safety
    /// The caller must hold exclusive storage access throughout the traversal.
    unsafe fn visit_output_owners(
        &self,
        zalsa: &Zalsa,
        visit: &mut dyn FnMut(Id, &QueryRevisions, bool),
    );
    fn memo<'db>(&'db self, zalsa: &'db Zalsa, input: Id) -> Option<ErasedMemo<'db>>;

    fn memo_entry_type(&self) -> MemoEntryType;

    fn sync_table(&self) -> &SyncTable;

    /// Returns information about the current provisional status of `input`.
    ///
    /// Is it a provisional value, a poisoned provisional memo, or has it been finalized and in
    /// which iteration.
    ///
    /// Returns `None` if `input` doesn't exist.
    fn provisional_status<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        input: Id,
    ) -> Option<ProvisionalStatus<'db>>;
}

/// Function ingredients are the "workhorse" of salsa.
///
/// They are used for tracked functions, for the "value" fields of tracked structs, and for the fields of input structs.
/// The function ingredient is fairly complex and so its code is spread across multiple modules, typically one per method.
/// The main entry points are:
///
/// * the `fetch` method, which is invoked when the function is called by the user's code;
///   it will return a memoized value if one exists, or execute the function otherwise.
/// * the `specify` method, which can only be used when the key is an entity created by the active query.
///   It sets the value of the function imperatively, so that when later fetches occur, they'll return this value.
/// * the `store` method, which can only be invoked with an `&mut` reference, and is to set input fields.
// Put `eviction` first to avoid padding before highly aligned policies like SIEVE.
// A memo hit reads the `OnceLock` state in `view_caster`, `index`, and `memo_ingredient_indices`.
// With `sync_table` before `view_caster`, those reads fit on one cache line for
// 64-byte-aligned ingredients on x86-64, even with a supertype's two-word memo index map.
#[repr(C)]
pub struct IngredientImpl<C: Configuration> {
    /// Eviction policy - type determined by Configuration.
    /// Used to find memos to throw out when we have too many memoized values.
    eviction: C::Eviction,

    sync_table: SyncTable,

    /// A downcaster to `C::DbView`.
    ///
    /// # Safety
    ///
    /// The downcaster must be valid for the concrete type of the database
    /// that owns this ingredient.
    view_caster: OnceLock<DatabaseDownCaster<C::DbView>>,

    /// The ingredient index we were assigned in the database.
    /// Used to construct `DatabaseKeyIndex` values.
    index: IngredientIndex,

    /// The index for the memo/sync tables
    ///
    /// This may be a [`crate::memo_ingredient_indices::MemoIngredientSingletonIndex`] or a
    /// [`crate::memo_ingredient_indices::MemoIngredientIndices`], depending on whether the
    /// tracked function's struct is a plain salsa struct or an enum `#[derive(Supertype)]`.
    memo_ingredient_indices: <C::SalsaStruct<'static> as SalsaStructInDb>::MemoIngredientMap,

    /// When `fetch` and friends execute, they return a reference to the
    /// value stored in the memo. Its lifetime is tied to the `&self`
    /// reference we start with. This means that whenever we remove something
    /// from `memo_map` with an `&self` reference, there *could* be references to its
    /// internals still in use. Therefore we push the memo into this queue and
    /// only *actually* free up memory when we have `&mut self`.
    ///
    /// You might think that we could do this only if the memo was verified in the
    /// current revision: you would be right, but we are being defensive, because
    /// we don't know that we can trust the database to give us the same runtime
    /// everytime and so forth.
    deleted_entries: DeletedEntries<C>,
}

impl<C: Configuration> IngredientImpl<C>
where
    <C::SalsaStruct<'static> as SalsaStructInDb>::MemoIngredientMap: NewMemoIngredientIndices,
{
    /// Register a tracked function keyed directly by a Salsa struct.
    pub fn create_ingredients(
        zalsa: &mut Zalsa,
        first_index: IngredientIndex,
        capacity: usize,
    ) -> Vec<Box<dyn Ingredient>> {
        // Struct ingredients are registered before tracked functions.
        let indices = C::SalsaStruct::<'static>::lookup_ingredient_index(zalsa);
        vec![Self::for_jar(zalsa, first_index, capacity, indices)]
    }

    /// Register a tracked function and the interner for its argument tuple.
    pub fn create_ingredients_with_interner(
        zalsa: &mut Zalsa,
        first_index: IngredientIndex,
        capacity: usize,
    ) -> Vec<Box<dyn Ingredient>>
    where
        C: crate::interned::Configuration,
    {
        let index = first_index.successor(0);
        let interner = crate::interned::IngredientImpl::<C>::new(index);
        // Generated ingredient caches expect the function first and the interner second.
        vec![
            Self::for_jar(zalsa, first_index, capacity, index.into()),
            Box::new(interner),
        ]
    }

    fn for_jar(
        zalsa: &mut Zalsa,
        first_index: IngredientIndex,
        capacity: usize,
        indices: IngredientIndices,
    ) -> Box<dyn Ingredient> {
        let memos = NewMemoIngredientIndices::create(zalsa, indices, first_index);
        Box::new(Self::new(first_index, memos, capacity))
    }
}

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    fn new(
        index: IngredientIndex,
        memo_ingredient_indices: <C::SalsaStruct<'static> as SalsaStructInDb>::MemoIngredientMap,
        eviction_capacity: usize,
    ) -> Self {
        Self {
            index,
            memo_ingredient_indices,
            eviction: C::Eviction::new(eviction_capacity),
            deleted_entries: Default::default(),
            view_caster: OnceLock::new(),
            sync_table: SyncTable::new(index),
        }
    }

    /// Initialize the view for the database that owns this ingredient.
    #[inline]
    pub fn get_or_init(&self, db: &C::DbView) -> &Self {
        if self.view_caster.get().is_none() {
            self.init_view_caster(db);
        }
        self
    }

    #[cold]
    fn init_view_caster(&self, db: &C::DbView) {
        self.view_caster.get_or_init(|| {
            let owner = db.zalsa().lookup_ingredient(self.index);
            assert!(
                std::ptr::addr_eq(owner, self),
                "ingredient belongs to another database"
            );
            DatabaseView::downcaster(db)
        });
    }

    #[inline]
    pub fn database_key_index(&self, key: Id) -> DatabaseKeyIndex {
        DatabaseKeyIndex::new(self.index, key)
    }

    /// Set eviction capacity. Only available when eviction policy supports it.
    pub fn set_capacity(db: &mut C::DbView, capacity: usize)
    where
        C: plumbing::HasJar,
        C::Eviction: HasCapacity,
    {
        let caster = DatabaseView::downcaster(db);
        let ingredient = db.zalsa_mut().ingredient_mut::<C::Jar, Self>();
        // A restored memo can be validated before the first direct call to this query.
        ingredient.view_caster.get_or_init(|| caster);
        ingredient.eviction.set_capacity(capacity);
    }

    fn insert_memo<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        id: Id,
        mut memo: memo::Memo<C>,
        memo_ingredient_index: MemoIngredientIndex,
    ) -> &'db memo::Memo<C> {
        if let Some(tracked_struct_ids) = memo.header.revisions.tracked_struct_ids_mut() {
            tracked_struct_ids.shrink_to_fit();
        }

        let memo_table = C::SalsaStruct::memo_table(zalsa, id);
        let (memo, old_value) = memo_table.insert(memo_ingredient_index, Box::new(memo));

        if let Some(old_value) = old_value {
            // SAFETY: The table transfers ownership of the old boxed memo and
            // returns its original pointer. Readers may still borrow it until
            // we regain exclusive access to the ingredient to clear or drop it.
            unsafe { self.deleted_entries.push(old_value) };
        }
        // SAFETY: The table owns the memo until it is replaced. Clearing the displaced
        // memos in `self.deleted_entries` requires exclusive access to the ingredient.
        unsafe { memo.as_ref() }
    }

    #[inline]
    fn memo_ingredient_index(&self, zalsa: &Zalsa, id: Id) -> MemoIngredientIndex {
        self.memo_ingredient_indices.get_zalsa_id(zalsa, id)
    }

    /// # Safety
    ///
    /// `db` must belong to the database that owns this ingredient.
    unsafe fn db_view<'db>(&self, db: RawDatabase<'db>) -> &'db C::DbView {
        let cast = self.view_caster.get().expect("uninitialized database view");
        // SAFETY: `db` comes from a live borrow for 'db. The caller guarantees
        // it belongs to this ingredient, so the cached cast restores the
        // correct view metadata while preserving the pointer's provenance.
        unsafe { cast(db.ptr).as_ref() }
    }
}

impl<C> FunctionIngredient for IngredientImpl<C>
where
    C: Configuration,
{
    #[cfg(feature = "persistence")]
    unsafe fn visit_output_owners(
        &self,
        zalsa: &Zalsa,
        visit: &mut dyn FnMut(Id, &QueryRevisions, bool),
    ) {
        for entry in C::SalsaStruct::entries(zalsa) {
            // SAFETY: Exclusive access pins all slots; looking them up this way avoids
            // read-locking unrelated tracked structs merely to serialize the database.
            if let Some(memo) = unsafe { self.memo_unchecked(zalsa, entry.key_index()) }
                && !memo.header().revisions.tracked_struct_ids().is_empty()
            {
                let revisions = &memo.header().revisions;
                let interrupted = revisions.is_abandoned()
                    || (!memo.has_value() && revisions.may_be_provisional());
                visit(entry.key_index(), revisions, interrupted);
            }
        }
    }

    fn memo_entry_type(&self) -> MemoEntryType {
        MemoEntryType::of::<Memo<C>>()
    }

    fn memo<'db>(&'db self, zalsa: &'db Zalsa, input: Id) -> Option<ErasedMemo<'db>> {
        let index = self.memo_ingredient_index(zalsa, input);
        self.memo_slot(zalsa, input, index).get_erased()
    }

    fn sync_table(&self) -> &SyncTable {
        &self.sync_table
    }

    /// Returns `final` if the memo has the `verified_final` flag set.
    ///
    /// Otherwise, the value is still provisional or the provisional memo has been poisoned. It
    /// also returns the iteration in which this memo was created (always 0 except for cycle
    /// heads).
    fn provisional_status<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        input: Id,
    ) -> Option<ProvisionalStatus<'db>> {
        let memo =
            self.get_memo_from_table_for(zalsa, input, self.memo_ingredient_index(zalsa, input))?;

        if memo.header.revisions.is_abandoned() {
            return Some(ProvisionalStatus::Abandoned);
        }
        if memo.value.is_none() && memo.header.may_be_provisional() {
            return Some(ProvisionalStatus::Poisoned {
                iteration: memo.header.revisions.iteration(),
                verified_at: memo.header.verified_at.load(),
            });
        }

        Some(memo.header.provisional_status())
    }
}

impl<C> Ingredient for IngredientImpl<C>
where
    C: Configuration,
{
    fn location(&self) -> &'static crate::ingredient::Location {
        &C::LOCATION
    }

    fn ingredient_index(&self) -> IngredientIndex {
        self.index
    }

    unsafe fn maybe_changed_after(
        &self,
        _zalsa: &Zalsa,
        db: RawDatabase<'_>,
        input: Id,
        revision: Revision,
    ) -> VerifyResult {
        // SAFETY: The `db` belongs to the ingredient as per caller invariant
        let db = unsafe { self.db_view(db) };
        self.maybe_changed_after(db, input, revision)
    }

    unsafe fn collect_minimum_serialized_edges(
        &self,
        zalsa: &Zalsa,
        edge: QueryEdge,
        serialized_edges: &mut FxIndexSet<QueryEdge>,
        visited_edges: &mut FxHashSet<QueryEdge>,
    ) {
        // SAFETY: The caller prevents database writes throughout the traversal.
        let Some(memo) = (unsafe { self.memo_unchecked(zalsa, edge.key().key_index()) }) else {
            return;
        };

        // SAFETY: The caller prevents database writes throughout the traversal.
        unsafe {
            collect_minimum_serialized_edges(memo, zalsa, edge, serialized_edges, visited_edges);
        }
    }

    fn as_function(&self) -> Option<FunctionIngredientRef<'_>> {
        Some(FunctionIngredientRef::new(self))
    }

    fn flatten_cycle_head_dependencies(
        &self,
        zalsa: &Zalsa,
        id: Id,
        flattened_input_outputs: &mut FxIndexSet<QueryEdge>,
        seen: &mut FxHashSet<DatabaseKeyIndex>,
    ) {
        flatten_cycle_head_dependencies(
            self,
            zalsa,
            self.database_key_index(id),
            C::CYCLE_STRATEGY,
            flattened_input_outputs,
            seen,
        );
    }

    fn mark_validated_output(
        &self,
        zalsa: &Zalsa,
        executor: DatabaseKeyIndex,
        output_key: crate::Id,
    ) {
        let memo_ingredient_index = self.memo_ingredient_index(zalsa, output_key);
        let database_key_index = self.database_key_index(output_key);
        let memo_slot = self.memo_slot(zalsa, output_key, memo_ingredient_index);
        specify::validate_specified_value(zalsa, executor, database_key_index, memo_slot);
    }

    fn remove_stale_output(
        &self,
        _zalsa: &Zalsa,
        _executor: DatabaseKeyIndex,
        _stale_output_key: crate::Id,
        _on_remove: &dyn Fn(),
    ) {
        // This function is invoked when a query Q specifies the value for `stale_output_key` in rev 1,
        // but not in rev 2. We don't do anything in this case, we just leave the (now stale) memo.
        // Since its `verified_at` field has not changed, it will be considered dirty if it is invoked.
    }

    fn requires_reset_for_new_revision(&self) -> bool {
        true
    }

    fn reset_for_new_revision(&mut self, table: &mut Table) {
        self.eviction.for_each_evicted(|evict| {
            let (ingredient_index, memos) = table.ingredient_and_memos_mut(evict);
            Self::evict_value_from_memo_for(
                memos,
                self.memo_ingredient_indices.get(ingredient_index),
            )
        });

        self.deleted_entries.clear();
    }

    fn debug_name(&self) -> &'static str {
        C::DEBUG_NAME
    }

    fn jar_kind(&self) -> JarKind {
        JarKind::TrackedFn
    }

    fn memo_table_types(&self) -> &MemoTableTypes {
        unreachable!("function does not allocate pages")
    }

    #[cfg(feature = "accumulator")]
    unsafe fn accumulated<'db>(
        &'db self,
        db: RawDatabase<'db>,
        key_index: Id,
    ) -> (
        Option<&'db crate::accumulator::accumulated_map::AccumulatedMap>,
        crate::accumulator::accumulated_map::InputAccumulatedValues,
    ) {
        // SAFETY: The `db` belongs to the ingredient as per caller invariant
        let db = unsafe { self.db_view(db) };
        self.accumulated_map(db, key_index)
    }

    fn is_persistable(&self) -> bool {
        C::PERSIST
    }

    fn should_serialize(&self, zalsa: &Zalsa) -> bool {
        if !C::PERSIST {
            return false;
        }

        // We only serialize the query if there are any memos associated with it.
        for entry in <C::SalsaStruct<'_> as SalsaStructInDb>::entries(zalsa) {
            #[cfg(feature = "persistence")]
            if !zalsa.snapshot_includes(entry.key_index()) {
                continue;
            }
            let memo_ingredient_index = self.memo_ingredient_indices.get(entry.ingredient_index());

            let memo =
                self.get_memo_from_table_for(zalsa, entry.key_index(), memo_ingredient_index);

            if memo.is_some_and(|memo| memo.should_serialize()) {
                return true;
            }
        }

        false
    }

    #[cfg(feature = "persistence")]
    unsafe fn serialize<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        f: &mut dyn FnMut(&dyn erased_serde::Serialize),
    ) {
        f(&persistence::SerializeIngredient {
            zalsa,
            ingredient: self,
        })
    }

    #[cfg(feature = "persistence")]
    unsafe fn deserialize(
        &mut self,
        table: &mut Table,
        deserializer: &mut dyn erased_serde::Deserializer,
    ) -> Result<(), erased_serde::Error> {
        let deserialize = persistence::DeserializeIngredient {
            table,
            ingredient: self,
        };

        serde::de::DeserializeSeed::deserialize(deserialize, deserializer)
    }
}

/// # Safety
///
/// The caller must prevent database writes throughout the traversal, including query
/// execution that can reuse slots or modify memos. Concurrent read-only access is allowed.
unsafe fn collect_minimum_serialized_edges(
    memo: ErasedMemo<'_>,
    zalsa: &Zalsa,
    edge: QueryEdge,
    serialized_edges: &mut FxIndexSet<QueryEdge>,
    visited_edges: &mut FxHashSet<QueryEdge>,
) {
    visited_edges.insert(edge);

    // Collect the minimum dependency tree.
    for edge in memo.header().origin().edges() {
        // Avoid forming cycles.
        if visited_edges.contains(&edge) {
            continue;
        }

        // Avoid flattening edges that we're going to serialize directly.
        if serialized_edges.contains(&edge) {
            continue;
        }

        let dependency = zalsa.lookup_ingredient(edge.key().ingredient_index());
        // SAFETY: The caller prevents database writes throughout recursive traversal.
        unsafe {
            dependency.collect_minimum_serialized_edges(
                zalsa,
                edge,
                serialized_edges,
                visited_edges,
            );
        }
    }
}

fn flatten_cycle_head_dependencies(
    ingredient: &dyn FunctionIngredient,
    zalsa: &Zalsa,
    database_key_index: DatabaseKeyIndex,
    cycle_recovery_strategy: CycleRecoveryStrategy,
    flattened_input_outputs: &mut FxIndexSet<QueryEdge>,
    seen: &mut FxHashSet<DatabaseKeyIndex>,
) {
    let Some(memo) = ingredient.memo(zalsa, database_key_index.key_index()) else {
        return;
    };

    let memo_header = memo.header();

    // Only flatten dependencies of provisional queries, because only those
    // contain cyclic dependencies.
    if !memo_header.may_be_provisional() {
        flattened_input_outputs.insert(QueryEdge::input(database_key_index));
        return;
    }

    // There's nothing to do if we've visited this query before.
    if !seen.insert(database_key_index) {
        return;
    }

    let inputs = memo_header.origin().inputs();

    match cycle_recovery_strategy {
        // Queries with cycle handling already flattened their own dependencies when completing
        // the query. Cycle participants commonly share most of those inputs, often in long
        // contiguous runs, so compare by ordered index to avoid a hash-table lookup for every
        // edge. On a mismatch, `insert_full` preserves insertion order and resynchronizes the
        // expected index.
        CycleRecoveryStrategy::FallbackImmediate | CycleRecoveryStrategy::Fixpoint => {
            let mut expected_index = 0;
            for input in inputs.map(QueryEdge::input) {
                if flattened_input_outputs.get_index(expected_index) == Some(&input) {
                    expected_index += 1;
                } else {
                    let (index, _) = flattened_input_outputs.insert_full(input);
                    expected_index = index + 1;
                }
            }
        }
        // For regular queries, recurse
        CycleRecoveryStrategy::Panic => {
            for input in inputs {
                let ingredient = zalsa.lookup_ingredient(input.ingredient_index());
                ingredient.flatten_cycle_head_dependencies(
                    zalsa,
                    input.key_index(),
                    flattened_input_outputs,
                    seen,
                );
            }
        }
    }
}

impl memo::MemoHeader {
    fn provisional_status(&self) -> ProvisionalStatus<'_> {
        let iteration = self.revisions.iteration();
        let verified_at = self.verified_at.load();

        match self.revisions.state.load() {
            MemoState::Final => ProvisionalStatus::Final {
                iteration,
                verified_at,
            },
            MemoState::Provisional => ProvisionalStatus::Provisional {
                iteration,
                verified_at,
                cycle_heads: self.cycle_heads(),
            },
            MemoState::Abandoned => ProvisionalStatus::Abandoned,
        }
    }

    fn set_cycle_iteration_count(
        &self,
        database_key_index: DatabaseKeyIndex,
        iteration: IterationStamp,
    ) {
        self.revisions
            .set_iteration_count(database_key_index, iteration);
    }

    fn finalize_cycle_head(&self) {
        self.revisions.state.finalize();
    }

    fn cycle_converged(&self) -> bool {
        self.revisions.cycle_converged()
    }
}

impl<C> std::fmt::Debug for IngredientImpl<C>
where
    C: Configuration,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(std::any::type_name::<Self>())
            .field("index", &self.index)
            .finish()
    }
}

#[cfg(feature = "persistence")]
mod persistence {
    use super::{Configuration, IngredientImpl, Memo};
    use crate::hash::{FxHashSet, FxIndexSet};
    use crate::plumbing::{MemoIngredientMap, SalsaStructInDb};
    use crate::table::Table;
    use crate::zalsa::Zalsa;
    use crate::zalsa_local::persistence::PersistentQueryOrigin;
    use crate::zalsa_local::{QueryEdge, QueryOriginRef};
    use crate::{Id, IngredientIndex};

    use serde::de;
    use serde::ser::SerializeMap;

    pub struct SerializeIngredient<'db, C>
    where
        C: Configuration,
    {
        pub zalsa: &'db Zalsa,
        pub ingredient: &'db IngredientImpl<C>,
    }

    impl<C> serde::Serialize for SerializeIngredient<'_, C>
    where
        C: Configuration,
    {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let Self { ingredient, zalsa } = self;

            let count = <C::SalsaStruct<'_> as SalsaStructInDb>::entries(zalsa)
                .filter(|entry| zalsa.snapshot_includes(entry.key_index()))
                .filter(|entry| {
                    let memo_ingredient_index = ingredient
                        .memo_ingredient_indices
                        .get(entry.ingredient_index());

                    let memo = ingredient.get_memo_from_table_for(
                        zalsa,
                        entry.key_index(),
                        memo_ingredient_index,
                    );

                    memo.is_some_and(|memo| memo.should_serialize())
                })
                .count();

            let mut map = serializer.serialize_map(Some(count))?;

            let mut visited_edges = FxHashSet::default();
            let mut flattened_edges = FxIndexSet::default();

            for entry in <C::SalsaStruct<'_> as SalsaStructInDb>::entries(zalsa)
                .filter(|entry| zalsa.snapshot_includes(entry.key_index()))
            {
                let memo_ingredient_index = ingredient
                    .memo_ingredient_indices
                    .get(entry.ingredient_index());

                let memo = ingredient.get_memo_from_table_for(
                    zalsa,
                    entry.key_index(),
                    memo_ingredient_index,
                );

                if let Some(memo) = memo.filter(|memo| memo.should_serialize()) {
                    // Flatten the dependencies of this query down to the base inputs.
                    let flattened_origin = match memo.header.origin() {
                        QueryOriginRef::Derived(edges) => {
                            // SAFETY: Serialization's exclusive storage access prevents database writes.
                            unsafe {
                                collect_minimum_serialized_edges(
                                    zalsa,
                                    edges,
                                    &mut visited_edges,
                                    &mut flattened_edges,
                                );
                            }

                            PersistentQueryOrigin::derived(flattened_edges.drain(..))
                        }
                        QueryOriginRef::DerivedUntracked(edges) => {
                            // SAFETY: Serialization's exclusive storage access prevents database writes.
                            unsafe {
                                collect_minimum_serialized_edges(
                                    zalsa,
                                    edges,
                                    &mut visited_edges,
                                    &mut flattened_edges,
                                );
                            }

                            PersistentQueryOrigin::derived_untracked(flattened_edges.drain(..))
                        }
                        QueryOriginRef::Assigned(key) => {
                            let dependency = zalsa.lookup_ingredient(key.ingredient_index());
                            assert!(
                                dependency.is_persistable(),
                                "specified query `{}` must be persistable",
                                dependency.debug_name()
                            );

                            PersistentQueryOrigin::assigned(key)
                        }
                    };

                    let memo = memo.with_origin(flattened_origin);

                    // TODO: Group structs by ingredient index into a nested map.
                    let key = format!(
                        "{}:{}",
                        entry.ingredient_index().as_u32(),
                        entry.key_index().as_bits()
                    );

                    map.serialize_entry(&key, &memo)?;

                    visited_edges.clear();
                }
            }

            map.end()
        }
    }

    /// Flatten the dependency edges before serialization.
    ///
    /// # Safety
    ///
    /// The caller must prevent database writes throughout the traversal, including query
    /// execution that can reuse slots or modify memos. Concurrent read-only access is allowed.
    unsafe fn collect_minimum_serialized_edges(
        zalsa: &Zalsa,
        edges: crate::zalsa_local::QueryEdges<'_>,
        visited_edges: &mut FxHashSet<QueryEdge>,
        flattened_edges: &mut FxIndexSet<QueryEdge>,
    ) {
        for edge in edges {
            let dependency = zalsa.lookup_ingredient(edge.key().ingredient_index());

            if dependency.is_persistable() {
                // If the dependency will be serialized, we can serialize the edge directly.
                flattened_edges.insert(edge);
            } else {
                // Otherwise, serialize the minimum edges necessary to cover the dependency.
                // SAFETY: The caller prevents database writes throughout the traversal.
                unsafe {
                    dependency.collect_minimum_serialized_edges(
                        zalsa,
                        edge,
                        flattened_edges,
                        visited_edges,
                    );
                }
            }
        }
    }

    pub struct DeserializeIngredient<'db, C>
    where
        C: Configuration,
    {
        pub table: &'db mut Table,
        pub ingredient: &'db mut IngredientImpl<C>,
    }

    impl<'de, C> de::DeserializeSeed<'de> for DeserializeIngredient<'_, C>
    where
        C: Configuration,
    {
        type Value = ();

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            deserializer.deserialize_map(self)
        }
    }

    impl<'de, C> de::Visitor<'de> for DeserializeIngredient<'_, C>
    where
        C: Configuration,
    {
        type Value = ();

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a map")
        }

        fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
        where
            M: de::MapAccess<'de>,
        {
            let DeserializeIngredient { table, ingredient } = self;

            while let Some((key, memo)) = access.next_entry::<&str, Memo<C>>()? {
                let (ingredient_index, id) = key
                    .split_once(':')
                    .ok_or_else(|| de::Error::custom("invalid database key"))?;

                let ingredient_index = IngredientIndex::new(
                    ingredient_index.parse::<u32>().map_err(de::Error::custom)?,
                );

                let id = Id::from_bits(id.parse::<u64>().map_err(de::Error::custom)?);

                let memo_ingredient_index =
                    ingredient.memo_ingredient_indices.get(ingredient_index);

                // SAFETY: Deserialization holds exclusive database access. The slot was restored
                // before its memos, but its saved revision may differ from the current runtime.
                let memo_table = unsafe { table.dyn_memos_unchecked(id) };

                let (_, previous) = memo_table.insert(memo_ingredient_index, Box::new(memo));
                if let Some(previous) = previous {
                    // SAFETY: Insertion transferred ownership of the previous allocation
                    // and exclusive table access rules out surviving readers.
                    unsafe { drop(Box::from_raw(previous.as_ptr())) };
                }
            }

            Ok(())
        }
    }
}
