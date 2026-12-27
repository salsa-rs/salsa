use std::any::TypeId;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
#[cfg(feature = "salsa_unstable")]
use std::mem;
use std::ops::Index;
use std::{fmt, iter};

use crossbeam_queue::SegQueue;
use thin_vec::ThinVec;
use tracked_field::FieldIngredientImpl;

use crate::function::VerifyResult;
use crate::hash::{FxHashMap, FxHashSet, FxIndexSet};
use crate::id::{AsId, FromId};
use crate::ingredient::{Ingredient, Jar};
use crate::key::DatabaseKeyIndex;
use crate::plumbing::{self, ZalsaLocal};
use crate::revision::{AtomicRevision, OptionalAtomicRevision};
use crate::runtime::Stamp;
use crate::salsa_struct::SalsaStructInDb;
use crate::table::memo::{MemoTable, MemoTableTypes};
use crate::table::{Slot, Table};
use crate::zalsa::{IngredientIndex, JarKind, Zalsa};
use crate::zalsa_local::QueryEdge;
use crate::{Durability, Event, EventKind, Id, Revision};

pub mod tracked_field;

// ANCHOR: Configuration
/// Trait that defines the key properties of a tracked struct.
///
/// Implemented by the `#[salsa::tracked]` macro when applied
/// to a struct.
///
/// # Safety
///
/// For every lifetime `'db`, `Fields<'db>` must be safe for Salsa to retain
/// as `Fields<'static>` and later expose with the lifetime of a database
/// borrow. Both types must have identical layouts and validity invariants.
pub unsafe trait Configuration: Sized + 'static {
    const LOCATION: crate::ingredient::Location;

    /// The debug name of the tracked struct.
    const DEBUG_NAME: &'static str;

    /// The debug names of any tracked fields.
    const TRACKED_FIELD_NAMES: &'static [&'static str];

    /// The relative indices of any tracked fields.
    const TRACKED_FIELD_INDICES: &'static [usize];

    /// Whether this struct should be persisted with the database.
    const PERSIST: bool;

    /// A (possibly empty) tuple of the fields for this struct.
    type Fields<'db>: Send + Sync;

    /// A array of [`AtomicRevision`][] values, one per each of the tracked value fields.
    /// When a struct is re-recreated in a new revision, the corresponding
    /// entries for each field are updated to the new revision if their
    /// values have changed (or if the field is marked as `#[no_eq]`).
    #[cfg(feature = "persistence")]
    type Revisions: Send
        + Sync
        + Index<usize, Output = AtomicRevision>
        + plumbing::serde::Serialize
        + for<'de> plumbing::serde::Deserialize<'de>;

    #[cfg(not(feature = "persistence"))]
    type Revisions: Send + Sync + Index<usize, Output = AtomicRevision>;

    type Struct<'db>: Copy + FromId + AsId;

    /// Compares a replay's proposed fields with an already published, read-locked value.
    fn fields_equal<'db>(old: &Self::Fields<'db>, new: &Self::Fields<'db>) -> bool;

    fn untracked_fields(fields: &Self::Fields<'_>) -> impl Hash;

    /// Create a new value revision array where each element is set to `current_revision`.
    fn new_revisions(current_revision: Revision) -> Self::Revisions;

    /// Update the field data and, if the value has changed,
    /// the appropriate entry in the `revisions` array (tracked fields only).
    ///
    /// Returns `true` if any identity field changed and the struct should be
    /// considered re-created.
    ///
    fn update_fields<'db>(
        current_revision: Revision,
        revisions: &Self::Revisions,
        old_fields: &mut Self::Fields<'db>,
        new_fields: Self::Fields<'db>,
    ) -> bool;

    /// Returns the size of any heap allocations in the output value, in bytes.
    fn heap_size(_value: &Self::Fields<'_>) -> Option<usize> {
        None
    }

    /// Serialize the fields using `serde`.
    ///
    /// Panics if the value is not persistable, i.e. `Configuration::PERSIST` is `false`.
    fn serialize<S>(value: &Self::Fields<'_>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: plumbing::serde::Serializer;

    /// Deserialize the fields using `serde`.
    ///
    /// Panics if the value is not persistable, i.e. `Configuration::PERSIST` is `false`.
    fn deserialize<'de, D>(deserializer: D) -> Result<Self::Fields<'static>, D::Error>
    where
        D: plumbing::serde::Deserializer<'de>;
}
// ANCHOR_END: Configuration

/// Replaces a recreated field when `old_value` and `new_value` are not equal.
#[doc(hidden)]
pub fn update_field<T>(
    old_value: &mut T,
    new_value: T,
    values_equal: impl FnOnce(&T, &T) -> bool,
) -> bool {
    if values_equal(old_value, &new_value) {
        return false;
    }

    *old_value = new_value;
    true
}

pub struct JarImpl<C>
where
    C: Configuration,
{
    phantom: PhantomData<C>,
}

impl<C: Configuration> Default for JarImpl<C> {
    fn default() -> Self {
        Self {
            phantom: Default::default(),
        }
    }
}

impl<C: Configuration> Jar for JarImpl<C> {
    fn create_ingredients(
        _zalsa: &mut Zalsa,
        struct_index: crate::zalsa::IngredientIndex,
    ) -> Vec<Box<dyn Ingredient>> {
        let struct_ingredient = <IngredientImpl<C>>::new(struct_index);

        let tracked_field_ingredients =
            C::TRACKED_FIELD_INDICES
                .iter()
                .copied()
                .map(|tracked_index| {
                    Box::new(<FieldIngredientImpl<C>>::new(
                        tracked_index,
                        struct_index.successor(tracked_index),
                    )) as _
                });

        iter::once(Box::new(struct_ingredient) as _)
            .chain(tracked_field_ingredients)
            .collect()
    }

    fn id_struct_type_id() -> TypeId {
        TypeId::of::<C::Struct<'static>>()
    }
}

pub trait TrackedStructInDb: SalsaStructInDb {
    /// Converts the identifier for this tracked struct into a `DatabaseKeyIndex`.
    fn database_key_index(zalsa: &Zalsa, id: Id) -> DatabaseKeyIndex;
}

/// Created for each tracked struct.
///
/// This ingredient only stores the "id" fields. It is a kind of "dressed up" interner;
/// the active query + values of id fields are hashed to create the tracked
/// struct id. The value fields are stored in [`crate::function::IngredientImpl`]
/// instances keyed by the tracked struct id.
///
/// Unlike normal interned values, tracked struct indices can be deleted and reused aggressively
/// without dependency edges on the creating query. When a tracked function is collected,
/// any tracked structs it created can be deleted. Additionally, when a tracked function
/// re-executes but does not create a tracked struct that was previously created, it can
/// be deleted. No dependency edge is required as the lifetime of a tracked struct is tied
/// directly to the query that created it.
pub struct IngredientImpl<C>
where
    C: Configuration,
{
    /// Our index in the database.
    ingredient_index: IngredientIndex,

    /// Phantom data: we fetch `Value<C>` out from `Table`
    phantom: PhantomData<fn() -> Value<C>>,

    /// Store freed ids
    free_list: SegQueue<Id>,

    memo_table_types: MemoTableTypes,
}

/// Defines the identity of a tracked struct.
/// The active query maps each identity to an ID. The memo retains the
/// identity and ID pairs to seed the map on the next execution.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Copy, Clone)]
#[cfg_attr(feature = "persistence", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct Identity {
    // Conceptually, this contains an `IdentityHash`, but using `IdentityHash` directly will grow the size
    // of this struct struct by a `std::mem::size_of::<usize>()` due to unusable padding. To avoid this increase
    // in size, we inline the fields of `IdentityHash`.
    /// Index of the tracked struct ingredient.
    ingredient_index: IngredientIndex,

    /// Hash of the id fields.
    hash: u64,

    /// The unique disambiguator assigned within the active query
    /// to distinguish distinct tracked structs with the same identity_hash.
    disambiguator: Disambiguator,
}

impl Identity {
    pub(crate) fn new(key: IdentityHash, disambiguator: Disambiguator) -> Self {
        Self {
            ingredient_index: key.ingredient_index,
            hash: key.hash,
            disambiguator,
        }
    }

    pub(crate) fn ingredient_index(&self) -> IngredientIndex {
        self.ingredient_index
    }
}

impl Hash for Identity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Hash the disambiguator so inserting many structs with the same identity
        // fields doesn't take quadratic time. The ingredient index is constant
        // for structs of the same type, so only compare it for equality.
        self.hash.hash(state);
        self.disambiguator.0.hash(state);
    }
}

/// Stores the data that (almost) uniquely identifies a tracked struct.
///
/// This includes the ingredient index of that struct type plus the hash of its untracked
/// fields. This is mapped to a disambiguator -- a value that starts as 0 but increments
/// each round, allowing for multiple tracked structs with the same hash and `IngredientIndex`
/// created within the query to each have a unique ID.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Copy, Clone)]
pub struct IdentityHash {
    /// Index of the tracked struct ingredient.
    ingredient_index: IngredientIndex,

    /// Hash of the id fields.
    hash: u64,
}

/// Assigns disambiguators and maps tracked struct identities to their IDs.
///
/// When a query creates a tracked struct, Salsa hashes its identity fields.
/// The first struct with a given [`IdentityHash`] gets disambiguator 0, the
/// next gets 1, and so on. The entry for disambiguator 0 holds the counter.
///
/// When the query runs again in a new revision, Salsa seeds the map with the
/// previous identities and IDs. The counters start at 0, so if the query
/// recreates the structs with a given identity hash in the same relative
/// order, each gets the same disambiguator as before.
#[derive(Default, Debug)]
pub(crate) struct IdentityMap {
    table: FxHashMap<Identity, TrackedEntry>,
    pub(crate) mode: IdentityMode,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum IdentityMode {
    #[default]
    Query,
    Replay,
    CycleInitializer,
}

impl IdentityMap {
    /// Seeds the identity map with the IDs from a previous revision.
    pub(crate) fn seed(&mut self, source: &[(Identity, Id)]) {
        for &(key, id) in source {
            self.table.insert(
                key,
                TrackedEntry {
                    id: Some(id),
                    ..Default::default()
                },
            );
        }
    }

    pub(crate) fn prepare_replay(&mut self, specified: &FxHashSet<Id>) {
        self.mode = IdentityMode::Replay;
        if !specified.is_empty() {
            for entry in self.table.values_mut() {
                entry.previously_specified = entry.id.is_some_and(|id| specified.contains(&id));
            }
        }
    }

    /// Keep the previous iteration's active IDs and reserve their disambiguators.
    pub(crate) fn mark_all_active(&mut self, items: &[(Identity, Id)]) {
        for &(key, id) in items {
            let entry = self.table.entry(key).or_default();
            entry.id = Some(id);
            entry.active = true;
            let first = Identity {
                disambiguator: Disambiguator(0),
                ..key
            };
            self.table.entry(first).or_default().next_disambiguator += 1;
        }
    }

    /// Reserve the next identity and look up its ID from the previous execution.
    #[inline]
    fn identify(&mut self, key: IdentityHash) -> (Identity, Option<Id>) {
        let mut identity = Identity::new(key, Disambiguator(0));
        let mut entry = self.table.entry_ref(&identity).or_default();
        let next = entry.next_disambiguator;
        entry.next_disambiguator += 1;
        if next != 0 {
            identity.disambiguator = Disambiguator(next);
            entry = self.table.entry_ref(&identity).or_default();
        }
        debug_assert!(!entry.active, "identity {identity:?} already reserved");
        entry.active = true;
        (identity, entry.id)
    }

    /// Returns `true` if the given tracked struct key was created in the current query execution.
    pub(crate) fn is_active(&self, key: DatabaseKeyIndex) -> bool {
        self.table
            .iter()
            .find(|(identity, entry)| {
                entry.id == Some(key.key_index())
                    && identity.ingredient_index() == key.ingredient_index()
            })
            .is_some_and(|(_, entry)| entry.active)
    }

    /// Drains the [`IdentityMap`] into a tuple of active and stale tracked structs.
    ///
    /// The first entry contains the identity and IDs of any tracked structs that were
    /// created by the current execution of the query, while the second entry contains any
    /// tracked structs that were created in a previous execution but not the current one.
    ///
    /// Most queries have no tracked IDs. Keep the drain loop and stale ID sort in a
    /// separate function so the empty check can inline into query completion.
    #[expect(clippy::type_complexity)]
    #[inline]
    pub(crate) fn drain(&mut self) -> (ThinVec<(Identity, Id)>, Vec<(Identity, Id)>) {
        self.mode = IdentityMode::Query;
        if self.table.is_empty() {
            return (ThinVec::new(), Vec::new());
        }

        self.drain_nonempty()
    }

    #[expect(clippy::type_complexity)]
    fn drain_nonempty(&mut self) -> (ThinVec<(Identity, Id)>, Vec<(Identity, Id)>) {
        let mut stale = Vec::new();
        let mut active = ThinVec::with_capacity(self.table.len());

        for (identity, entry) in self.table.drain() {
            let Some(id) = entry.id else { continue };
            if entry.active {
                active.push((identity, id));
            } else {
                stale.push((identity, id));
            }
        }

        // Removing a stale tracked struct ID shows up in the event logs, so make sure
        // the order is stable here.
        stale.sort_unstable_by(|a, b| {
            (a.0.ingredient_index(), a.1).cmp(&(b.0.ingredient_index(), b.1))
        });

        (active, stale)
    }

    /// Yields active tracked struct identities that already have an allocated ID.
    pub(crate) fn iter_active_ids(&self) -> impl Iterator<Item = (Identity, Id)> + '_ {
        self.table.iter().filter_map(|(&identity, entry)| {
            entry
                .active
                .then_some(entry.id)
                .flatten()
                .map(|id| (identity, id))
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.mode = IdentityMode::Query;
        self.table.clear()
    }
}

/// A tracked struct identity reserved in the active query. Updating or allocating
/// the struct can run user code, so the entry holds no borrow of the query stack.
/// Dropping it keeps the previous ID, if any, and leaves the disambiguator reserved.
#[must_use]
struct TrackedStructEntry {
    identity: Identity,
    existing_id: Option<Id>,
    previously_specified: bool,
    query_key: DatabaseKeyIndex,
    mode: IdentityMode,
}

impl TrackedStructEntry {
    #[inline]
    #[track_caller]
    fn reserve(zalsa_local: &ZalsaLocal, key: IdentityHash) -> (Stamp, Self) {
        zalsa_local
            .with_tracked_struct_ids(|ids, _query_key| {
                assert!(ids.mode != IdentityMode::CycleInitializer, "cycle initializers cannot directly create tracked structs; call another tracked query instead");
                let (identity, existing_id) = ids.identify(key);
                Self {
                    identity,
                    existing_id,
                    query_key: _query_key,
                    previously_specified: ids.mode == IdentityMode::Replay && ids.table[&identity].previously_specified,
                    mode: ids.mode,
                }
            })
            .expect("cannot create a tracked struct disambiguator outside of a tracked function")
    }

    /// Record a new or replacement ID in the query that reserved the identity.
    #[inline]
    #[track_caller]
    fn insert(self, zalsa_local: &ZalsaLocal, id: Id) {
        zalsa_local
            .with_tracked_struct_ids(|ids, _query_key| {
                #[cfg(debug_assertions)]
                debug_assert_eq!(_query_key, self.query_key);
                // Nested creations may have grown the table since reservation.
                ids.table
                    .get_mut(&self.identity)
                    .expect("identity was reserved when creating this tracked struct")
                    .id = Some(id);
            })
            .expect("cannot store a tracked struct ID outside of a tracked function");
    }
}

/// A tracked struct entry stored in an [`IdentityMap`].
#[derive(Debug, Default)]
struct TrackedEntry {
    /// The ID to reuse or the newly allocated ID. A reserved identity can
    /// lack an ID, for example while allocating the struct or after a panic.
    id: Option<Id>,

    /// Next disambiguator for this identity hash, stored only in entry zero.
    next_disambiguator: u32,

    /// Whether the query reserved this identity or kept it from an earlier
    /// iteration. Only active entries with an ID become outputs.
    active: bool,

    /// A same-revision retry may skip the assignment or change its value.
    previously_specified: bool,
}

// ANCHOR: ValueStruct
pub struct Value<C>
where
    C: Configuration,
{
    /// The revision in which this slot was last updated or read-locked.
    ///
    /// This also acts as a read/write lock for the fields and memo table.
    ///
    /// * `Some(current_revision)` allows shared borrows until the revision ends.
    /// * `Some(older_revision)` means the slot can still be updated or deleted.
    ///   Readers must atomically advance `updated_at` to the current revision
    ///   before borrowing.
    /// * `None` means a writer has claimed the slot or the slot has been deleted.
    updated_at: OptionalAtomicRevision,

    /// The durability minimum durability of all inputs consumed
    /// by the creator query prior to creating this tracked struct.
    /// If any of those inputs changes, then the creator query may
    /// create this struct with different values.
    durability: Durability,

    /// The revision information for each field: when did this field last change.
    /// When tracked structs are re-created, this revision may be updated to the
    /// current revision if the value is different.
    revisions: C::Revisions,

    /// Fields of this tracked struct. They can change across revisions,
    /// but they do not change within a particular revision.
    ///
    /// TODO: Consider whether we need a more explicit aliasing barrier or whether
    /// this should be restructured (e.g., with a nested struct for `fields` + `memos`)
    /// to make the aliasing guarantees more obvious. See PR #741 for prior discussion.
    fields: C::Fields<'static>,

    /// Memo table storing the results of query functions etc.
    /*unsafe */
    memos: MemoTable,
}

// ANCHOR_END: ValueStruct

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Copy, Clone)]
#[cfg_attr(feature = "persistence", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "persistence", serde(transparent))]
pub struct Disambiguator(u32);

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    /// Create a tracked struct ingredient. Generated by the `#[tracked]` macro,
    /// not meant to be called directly by end-users.
    fn new(index: IngredientIndex) -> Self {
        Self {
            ingredient_index: index,
            phantom: PhantomData,
            free_list: Default::default(),
            memo_table_types: MemoTableTypes::default(),
        }
    }

    /// Returns the database key index for a tracked struct with the given id.
    pub fn database_key_index(&self, id: Id) -> DatabaseKeyIndex {
        DatabaseKeyIndex::new(self.ingredient_index, id)
    }

    pub fn new_struct<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        mut fields: C::Fields<'db>,
    ) -> C::Struct<'db> {
        let identity_hash = IdentityHash {
            ingredient_index: self.ingredient_index,
            hash: crate::hash::hash(&C::untracked_fields(&fields)),
        };

        let (current_deps, entry) = TrackedStructEntry::reserve(zalsa_local, identity_hash);

        if let Some(id) = entry.existing_id {
            crate::tracing::trace!(
                "Reuse tracked struct {id:?}",
                id = self.database_key_index(id)
            );

            if entry.mode == IdentityMode::Replay {
                let slot = Self::data_raw(zalsa.table(), id);
                // SAFETY: The revision borrow pins read-locked fields. A replacement gets
                // its own slot so existing references stay valid until the revision ends.
                if unsafe { (*slot).updated_at.load() } == Some(zalsa.current_revision())
                    // Assignments and queries that read them are cached on this ID. Even equal
                    // struct fields cannot establish whether the retry will repeat the assignment.
                    && (entry.previously_specified
                        // SAFETY: The current revision's read lock keeps the fields alive.
                        || !C::fields_equal(unsafe { (&*slot).fields() }, &fields))
                {
                    let replacement = self.allocate(zalsa, zalsa_local, &current_deps, fields);
                    let owner = entry.query_key;
                    entry.insert(zalsa_local, replacement);
                    zalsa.defer_stale_output(owner, self.database_key_index(id));
                    return FromId::from_id(replacement);
                }
            }
            fields = match self.update(zalsa, id, &current_deps, fields) {
                Ok(updated_id) if updated_id != id => {
                    entry.insert(zalsa_local, updated_id);
                    return FromId::from_id(updated_id);
                }
                Ok(id) => return FromId::from_id(id),
                // Failed to perform the update, we are forced to allocate a new slot.
                Err(fields) => fields,
            };
        }

        // We failed to perform the update, or this is a new tracked struct, so allocate a new entry
        // in the struct map.
        let id = self.allocate(zalsa, zalsa_local, &current_deps, fields);
        crate::tracing::trace!(
            "Allocated new tracked struct {key:?}",
            key = self.database_key_index(id)
        );
        entry.insert(zalsa_local, id);
        FromId::from_id(id)
    }

    fn allocate<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        current_deps: &Stamp,
        fields: C::Fields<'db>,
    ) -> Id {
        let current_revision = zalsa.current_revision();

        // SAFETY: Guaranteed by `Configuration` and retained only in this tracked value.
        let fields = unsafe { std::mem::transmute::<C::Fields<'db>, C::Fields<'static>>(fields) };

        while let Some(id) = self.free_list.pop() {
            // Increment the ID generation before reusing it, as if we have allocated a new
            // slot in the table.
            //
            // If the generation would overflow, we are forced to leak the slot. Note that this
            // shouldn't be a problem in general as sufficient bits are reserved for the generation.
            let Some(id) = id.next_generation() else {
                crate::tracing::info!(
                    "leaking tracked struct {:?} due to generation overflow",
                    self.database_key_index(id)
                );

                continue;
            };

            let data = Self::data_raw(zalsa.table(), id);

            // SAFETY: Deletion cleared the memos and left the slot write-locked.
            // We have exclusive access to the fields and durability, but readers
            // can still load `updated_at` and the field revisions atomically.
            unsafe {
                let Value {
                    ref updated_at,
                    ref mut durability,
                    ref revisions,
                    fields: ref mut slot_fields,
                    memos: _,
                } = *data;
                debug_assert!(
                    updated_at.load().is_none(),
                    "free list entry for `{id:?}` does not have `None` for `updated_at`"
                );

                *slot_fields = fields;
                *durability = current_deps.durability;
                for i in 0..C::TRACKED_FIELD_INDICES.len() {
                    revisions[i].store(current_deps.changed_at);
                }

                updated_at.swap(Some(current_revision));
            }
            return id;
        }

        // `new_revisions` can allocate another tracked struct. Run it before
        // the page selects a slot so the nested allocation cannot take it.
        let revisions = C::new_revisions(current_deps.changed_at);
        let value = |_| Value {
            updated_at: OptionalAtomicRevision::new(Some(current_revision)),
            durability: current_deps.durability,
            revisions,
            fields,
            memos: MemoTable::default(),
        };
        let (id, _) = zalsa_local.allocate::<Value<C>>(zalsa, self.ingredient_index, value);

        id
    }

    /// Update the slot for `id` under a write lock. If the slot was already updated
    /// or read-locked in this revision, return `Ok(id)` without changing its fields.
    ///
    /// # Panics
    ///
    /// * If `id` is out of bounds or the slot does not have type `Value<C>`.
    /// * If the slot is deleted or write-locked.
    /// * If another thread changes the lock while we acquire it.
    fn update<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        mut id: Id,
        current_deps: &Stamp,
        fields: C::Fields<'db>,
    ) -> Result<Id, C::Fields<'db>> {
        let data_raw = Self::data_raw(zalsa.table(), id);

        // The protocol is:
        //
        // * When we begin updating, we store `None` in the `updated_at` field
        // * When completed, we store `Some(current_revision)` in `updated_at`
        //
        // No matter what mischief users get up to, it should be impossible for us to
        // observe `None` in `updated_at`. The `id` should only be associated with one
        // query and that query can only be running in one thread at a time.
        //
        // We *can* observe `Some(current_revision)` however, which means that this
        // tracked struct has already been updated or read-locked in this revision.
        // In that case we should not modify or touch it because there may be
        // `&`-references to its contents floating around.
        //
        // Observing `Some(current_revision)` can happen in two scenarios:
        // - leaks, see tests\preverify-struct-with-leaked-data.rs and tests\preverify-struct-with-leaked-data-2.rs
        // - or the following scenario (FIXME verify this? There is no test that covers this behavior):
        //
        // * Revision 1:
        //   * Tracked function F creates tracked struct S
        //   * F reads input I
        // * Revision 2: I is changed, F is re-executed
        //
        // When F is re-executed in rev 2, we first try to validate F's inputs/outputs,
        // which is the list [output: S, input: I]. As no inputs have changed by the time
        // we reach S, we mark it as verified. But then input I is seen to have changed,
        // and so we re-execute F. Note that we *know* that S will have the same value
        // (barring program bugs).
        //
        // Further complicating things: it is possible that F calls F2
        // and gives it (e.g.) S as one of its arguments. Validating F2 may cause F2 to
        // re-execute which means that it may indeed have read from S's fields
        // during the current revision and thus obtained an `&` reference to those fields
        // that is still live.

        {
            // SAFETY: `updated_at` is never exclusively borrowed, so borrowing it is sound
            let last_updated_at = unsafe { (*data_raw).updated_at.load() };
            assert!(
                last_updated_at.is_some(),
                "two concurrent writers to {id:?}, should not be possible"
            );

            // The value is already read-locked, but we can reuse it safely as per above.
            if last_updated_at == Some(zalsa.current_revision()) {
                return Ok(id);
            }

            // Updating the fields may make it necessary to increment the generation of the ID. In
            // the unlikely case that the ID is already at its maximum generation, we are forced to leak
            // the previous slot and allocate a new value.
            if id.generation() == u32::MAX {
                crate::tracing::info!(
                    "leaking tracked struct {:?} due to generation overflow",
                    self.database_key_index(id)
                );

                return Err(fields);
            }

            // Acquiring the write lock can fail if another thread read-locks this
            // slot between the load and the swap.
            // SAFETY: `updated_at` is never exclusively borrowed, so borrowing it is sound
            let swapped = unsafe { (*data_raw).updated_at.swap(None) };
            if last_updated_at != swapped {
                panic!(
                    "failed to acquire write lock, id `{id:?}` \
                    must have been leaked across threads"
                );
            }
        }

        // SAFETY: We have claimed mutable access by swapping `None` into
        // `updated_at`, so the retained fields are exclusively borrowed.
        // `Configuration` guarantees that restoring the database lifetime is valid.
        let old_fields = unsafe {
            std::mem::transmute::<&mut C::Fields<'static>, &mut C::Fields<'_>>(
                &mut (*data_raw).fields,
            )
        };

        // SAFETY: `revisions` contains `AtomicRevision` values which can be safely accessed
        // concurrently with `tracked_field::maybe_changed_after`.
        let revisions = unsafe { &(*data_raw).revisions };

        let identity_fields_changed =
            C::update_fields(current_deps.changed_at, revisions, old_fields, fields);

        if identity_fields_changed {
            // Consider this a new tracked struct when any identity field changed.
            // This should be rare and only ever happen if there's a hash collision.
            //
            // Note that we hold the lock and have exclusive access to the tracked struct data,
            // so there should be no live instances of IDs from the previous generation. We clear
            // the memos and return a new ID here as if we have allocated a new slot.
            // SAFETY: We have acquired the write lock by swapping `None` into `updated_at`
            let memo_table = unsafe { &mut (*data_raw).memos };

            // SAFETY: We hold the slot's write lock. Its memos were inserted
            // using this ingredient's type list.
            unsafe { self.clear_memos(zalsa, memo_table, id) };

            id = id
                .next_generation()
                .expect("already verified that generation is not maximum");
        }

        // SAFETY: We have acquired the write lock by swapping `None` into `updated_at`
        let durability = unsafe { &mut (*data_raw).durability };
        if current_deps.durability < *durability {
            for i in 0..C::TRACKED_FIELD_INDICES.len() {
                revisions[i].store(current_deps.changed_at);
            }
        }
        *durability = current_deps.durability;
        // SAFETY: `updated_at` is never exclusively borrowed, so borrowing it is sound
        // release the lock
        let swapped_out = unsafe { (*data_raw).updated_at.swap(Some(zalsa.current_revision())) };
        assert!(
            swapped_out.is_none(),
            "two concurrent writers to {id:?}, should not be possible"
        );

        Ok(id)
    }

    /// Locate the slot without borrowing any fields that a writer may be changing.
    fn data_raw(table: &Table, id: Id) -> *mut Value<C> {
        table.get_raw(id)
    }

    /// Lock before borrowing any fields. The same database borrow supplies the
    /// slot, the revision that pins it, and the lifetime of the result.
    #[inline]
    fn read_lock(zalsa: &Zalsa, id: Id) -> (IngredientIndex, &Value<C>) {
        let (index, data) = zalsa.table().get_raw_with_ingredient_index::<Value<C>>(id);
        // SAFETY: The table checks the slot's type and initialization. Even during
        // reuse, writers leave the atomic in place and update it atomically.
        acquire_read_lock(unsafe { &(*data).updated_at }, zalsa.current_revision());
        // SAFETY: The read lock prevents writes and reuse for this revision.
        (index, unsafe { &*data })
    }

    /// Deletes the given entities. This is used after a query `Q` executes and we can compare
    /// the entities `E_now` that it produced in this revision vs the entities
    /// `E_prev` it produced in the last revision. Any missing entities `E_prev - E_new` can be
    /// deleted.
    ///
    /// # Warning
    ///
    /// Using this method on an entity id that MAY be used in the current revision will lead to
    /// unspecified results (but not UB). See [`InternedIngredient::delete_index`] for more
    /// discussion and important considerations.
    pub(crate) fn delete_entity(&self, zalsa: &Zalsa, id: Id, on_remove: &dyn Fn()) {
        zalsa.event(&|| {
            Event::new(crate::EventKind::DidDiscard {
                key: self.database_key_index(id),
            })
        });

        let data = Self::data_raw(zalsa.table(), id);

        // We want to set `updated_at` to `None`, signalling that other field values
        // cannot be read. The current value should be `Some(R0)` for some older revision.
        // SAFETY: `updated_at` is never exclusively borrowed, so borrowing it is sound
        match unsafe { (*data).updated_at.swap(None) } {
            None => {
                panic!("cannot delete write-locked id `{id:?}`; value leaked across threads");
            }
            Some(r) if r == zalsa.current_revision() => panic!(
                "cannot delete read-locked id `{id:?}`; value leaked across threads or user functions not deterministic"
            ),
            Some(_) => (),
        }

        on_remove();
        // SAFETY: We have acquired the write lock by swapping `None` into `updated_at`
        let memo_table = unsafe { &mut (*data).memos };

        // SAFETY: We hold the slot's write lock. Its memos were inserted
        // using this ingredient's type list.
        unsafe { self.clear_memos(zalsa, memo_table, id) };

        // now that all cleanup has occurred, make available for re-use
        self.free_list.push(id);
    }

    /// Clears the given memo table.
    ///
    /// # Safety
    ///
    /// The caller must hold the write lock on the slot at `id`, which owns `memo_table`.
    ///
    /// `self.memo_table_types` must be the same immutable list used to populate
    /// `memo_table`. Its entries determine how to drop each memo, and its length
    /// determines the size of the allocation to free.
    pub(crate) unsafe fn clear_memos(&self, zalsa: &Zalsa, memo_table: &mut MemoTable, id: Id) {
        // SAFETY: The caller guarantees these are the types used for insertion.
        let mut table = unsafe { self.memo_table_types.attach_memos_mut(memo_table) };

        // SAFETY: We have `&mut MemoTable`, so no more references to these memos exist and we are good
        // to drop them.
        unsafe {
            table.take_memos(|memo_ingredient_index, memo| {
                let ingredient_index =
                    zalsa.ingredient_index_for_memo(self.ingredient_index, memo_ingredient_index);

                let executor = DatabaseKeyIndex::new(ingredient_index, id);

                zalsa.event(&|| Event::new(EventKind::DidDiscard { key: executor }));

                memo.remove_outputs(zalsa, executor);
            })
        };
    }

    /// Return reference to the field data ignoring dependency tracking.
    /// Used for debugging.
    pub fn leak_fields<'db>(zalsa: &'db Zalsa, s: C::Struct<'db>) -> &'db C::Fields<'db> {
        Self::untracked_field(zalsa, s)
    }

    /// Access to this tracked field.
    ///
    /// Note that this function returns the entire tuple of value fields.
    /// The caller is responsible for selecting the appropriate element.
    pub fn tracked_field<'db>(
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        s: C::Struct<'db>,
        relative_tracked_index: usize,
    ) -> &'db C::Fields<'db> {
        let id = AsId::as_id(&s);
        let (ingredient_index, value) = Self::read_lock(zalsa, id);
        let field_ingredient_index = ingredient_index.successor(relative_tracked_index);
        zalsa_local.report_tracked_read_simple(
            DatabaseKeyIndex::new(field_ingredient_index, id),
            value.durability,
            value.revisions[relative_tracked_index].load(),
        );
        value.fields()
    }

    /// Access to this untracked field.
    ///
    /// Note that this function returns the entire tuple of value fields.
    /// The caller is responsible for selecting the appropriate element.
    pub fn untracked_field<'db>(zalsa: &'db Zalsa, s: C::Struct<'db>) -> &'db C::Fields<'db> {
        let id = AsId::as_id(&s);

        // Note that we do not need to add a dependency on the tracked struct
        // as IDs that are reused increment their generation, invalidating any
        // dependent queries directly.
        Self::read_lock(zalsa, id).1.fields()
    }

    /// Enumerate live entries without read-locking their fields.
    pub fn entries<'db>(&'db self, zalsa: &'db Zalsa) -> impl Iterator<Item = StructEntry<'db, C>> {
        let current_revision = zalsa.current_revision();
        Self::live_slots(zalsa).map(move |(id, slot, updated_at)| StructEntry {
            key: self.database_key_index(id),
            // SAFETY: `live_slots` observed the initialized slot's revision with an
            // acquire load. A current slot cannot be updated or reused until this
            // database borrow ends. Older slots may still have their fields replaced.
            value: (updated_at == current_revision).then(|| unsafe { &*slot }),
        })
    }

    fn live_slots(zalsa: &Zalsa) -> impl Iterator<Item = (Id, *const Value<C>, Revision)> + '_ {
        zalsa
            .table()
            .raw_slots_of::<Value<C>>()
            .filter_map(|(id, slot)| {
                // Deleted values remain allocated for reuse with `updated_at == None`.
                // SAFETY: The slot is initialized. Even during updates and reuse, writers
                // leave the atomic in place. Borrow only that field to check the revision.
                let updated_at = unsafe { &(*slot).updated_at }.load()?;
                Some((id, slot, updated_at))
            })
    }
}

/// A tracked struct entry.
pub struct StructEntry<'db, C>
where
    C: Configuration,
{
    #[cfg_attr(not(feature = "salsa_unstable"), allow(dead_code))]
    value: Option<&'db Value<C>>,
    key: DatabaseKeyIndex,
}

impl<'db, C> StructEntry<'db, C>
where
    C: Configuration,
{
    /// Returns the `DatabaseKeyIndex` for this entry.
    pub fn key(&self) -> DatabaseKeyIndex {
        self.key
    }

    /// Returns the tracked struct.
    ///
    /// This does not validate the producing query. Reading fields through the
    /// returned handle can read-lock a stale slot and prevent an update.
    pub fn as_struct(&self) -> C::Struct<'_> {
        FromId::from_id(self.key.key_index())
    }

    /// Returns the stored value if the slot was already updated or read-locked
    /// in the current revision when this entry was enumerated.
    ///
    /// Inspecting a stale slot must leave the producer free to update or delete it.
    /// To see a value produced later in this revision, enumerate the entries again.
    #[cfg(feature = "salsa_unstable")]
    pub fn try_value(&self) -> Option<&'db Value<C>> {
        self.value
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
        self.ingredient_index
    }

    unsafe fn maybe_changed_after(
        &self,
        _zalsa: &Zalsa,
        _db: crate::database::RawDatabase<'_>,
        _input: Id,
        _revision: Revision,
    ) -> VerifyResult {
        // Any change to a tracked struct results in a new ID generation, so there
        // are no direct dependencies on the struct, only on its tracked fields.
        panic!("nothing should ever depend on a tracked struct directly")
    }

    unsafe fn collect_minimum_serialized_edges(
        &self,
        _zalsa: &Zalsa,
        _edge: QueryEdge,
        _serialized_edges: &mut FxIndexSet<QueryEdge>,
        _visited_edges: &mut FxHashSet<QueryEdge>,
    ) {
        // Note that tracked structs are referenced by the identity map, but that
        // only matters if we are serializing the creating query, in which case
        // the dependency edge will be serialized directly.
        //
        // TODO: We could flatten the identity map here if the tracked struct is being
        // persisted, in order to more aggressively preserve the tracked struct IDs if
        // the transitive query is re-executed.
        panic!("nothing should ever depend on a tracked struct directly")
    }

    fn flatten_cycle_head_dependencies(
        &self,
        _zalsa: &Zalsa,
        _id: Id,
        _flattened_input_outputs: &mut FxIndexSet<QueryEdge>,
        _seen: &mut FxHashSet<DatabaseKeyIndex>,
    ) {
        panic!("nothing should ever depend on a tracked struct directly")
    }

    fn remove_stale_output(
        &self,
        zalsa: &Zalsa,
        _executor: DatabaseKeyIndex,
        stale_output_key: crate::Id,
        on_remove: &dyn Fn(),
    ) {
        // This method is called when, in prior revisions,
        // `executor` creates a tracked struct `salsa_output_key`,
        // but it did not in the current revision.
        // In that case, we can delete `stale_output_key` and any data associated with it.
        self.delete_entity(zalsa, stale_output_key, on_remove)
    }

    fn debug_name(&self) -> &'static str {
        C::DEBUG_NAME
    }

    fn jar_kind(&self) -> JarKind {
        JarKind::Struct
    }

    fn memo_table_types(&self) -> &MemoTableTypes {
        &self.memo_table_types
    }

    fn initialize_memo_types(&mut self, types: MemoTableTypes) {
        self.memo_table_types.initialize(types);
    }

    /// Returns memory usage information about any tracked structs.
    #[cfg(feature = "salsa_unstable")]
    unsafe fn memory_usage(
        &self,
        db: &dyn crate::Database,
    ) -> Option<Vec<crate::database::SlotInfo>> {
        let memory_usage = Self::live_slots(db.zalsa())
            // SAFETY: Each value's memos were inserted using this ingredient's
            // type list. The caller guarantees exclusive database access, so the
            // initialized slots cannot be updated or reused during reporting.
            .map(|(_, slot, _)| unsafe { (*slot).memory_usage(&self.memo_table_types) })
            .collect();

        Some(memory_usage)
    }

    fn is_persistable(&self) -> bool {
        C::PERSIST
    }

    #[cfg(feature = "persistence")]
    fn should_serialize(&self, zalsa: &Zalsa) -> bool {
        C::PERSIST
            && self
                .entries(zalsa)
                .any(|entry| zalsa.snapshot_includes(entry.key().key_index()))
    }

    #[cfg(feature = "persistence")]
    unsafe fn serialize<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        f: &mut dyn FnMut(&dyn erased_serde::Serialize),
    ) {
        f(&persistence::SerializeIngredient(|| {
            // SAFETY: The caller keeps storage exclusive until the callback returns.
            // Each slot is initialized and cannot change during serialization.
            Self::live_slots(zalsa)
                .filter(|(id, _, _)| zalsa.snapshot_includes(*id))
                .map(|(id, slot, _)| {
                    // SAFETY: Exclusive storage access keeps all selected slots initialized.
                    (id, unsafe { &*slot })
                })
        }))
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

impl<C> std::fmt::Debug for IngredientImpl<C>
where
    C: Configuration,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(std::any::type_name::<Self>())
            .field("ingredient_index", &self.ingredient_index)
            .finish()
    }
}

impl<C> Value<C>
where
    C: Configuration,
{
    /// Fields of this tracked struct.
    ///
    /// They can change across revisions, but they do not change within
    /// a particular revision.
    #[cfg_attr(not(feature = "salsa_unstable"), doc(hidden))]
    pub fn fields(&self) -> &C::Fields<'_> {
        // SAFETY: Guaranteed by `Configuration`; the restored lifetime is
        // bounded by the borrow of this value.
        unsafe { std::mem::transmute::<&C::Fields<'static>, &C::Fields<'_>>(&self.fields) }
    }
}

#[inline]
fn acquire_read_lock(updated_at: &OptionalAtomicRevision, current_revision: Revision) {
    if updated_at.load() != Some(current_revision) {
        acquire_read_lock_slow(updated_at, current_revision);
    }
}

#[cold]
fn acquire_read_lock_slow(updated_at: &OptionalAtomicRevision, current_revision: Revision) {
    loop {
        match updated_at.load() {
            None => panic!(
                "write lock taken; value leaked across threads or user functions not deterministic"
            ),
            // the read lock was taken by someone else, so we also succeed
            Some(r) if r == current_revision => return,
            Some(r) => {
                if updated_at
                    .compare_exchange(Some(r), Some(current_revision))
                    .is_ok()
                {
                    break;
                }
            }
        }
    }
}

#[cfg(feature = "salsa_unstable")]
impl<C> Value<C>
where
    C: Configuration,
{
    /// Returns memory usage information about the tracked struct.
    ///
    /// # Safety
    ///
    /// `memo_table_types` must be the same immutable list used to populate
    /// this value's memo table. We use its length to read the array as a slice
    /// and its entries to recover each memo's concrete type.
    /// The caller must have exclusive access to the database's storage.
    unsafe fn memory_usage(&self, memo_table_types: &MemoTableTypes) -> crate::database::SlotInfo {
        let heap_size = C::heap_size(self.fields());
        // SAFETY: The caller guarantees these are the types used for insertion.
        let memos = unsafe { memo_table_types.attach_memos(&self.memos) };
        // SAFETY: The caller guarantees exclusive access to the database's storage.
        let (memo_array_bytes, memos) = unsafe { memos.memory_usage() };

        crate::database::SlotInfo {
            debug_name: C::DEBUG_NAME,
            size_of_metadata: mem::size_of::<Self>() - mem::size_of::<C::Fields<'static>>()
                + memo_array_bytes,
            size_of_fields: mem::size_of::<C::Fields<'static>>(),
            heap_size_of_fields: heap_size,
            memos,
        }
    }
}

// SAFETY: `Value<C>` is our private type branded over the unique configuration `C`.
unsafe impl<C> Slot for Value<C>
where
    C: Configuration,
{
    #[inline(always)]
    unsafe fn memos(
        this: *const Self,
        current_revision: Revision,
    ) -> *const crate::table::memo::MemoTable {
        // Acquiring the read lock here with the current revision to ensure that there
        // is no danger of a race when deleting a tracked struct.
        // SAFETY: `this` is a valid pointer given the caller obligation
        unsafe { acquire_read_lock(&(*this).updated_at, current_revision) };
        // SAFETY: `this` is valid, and the read lock prevents slot reuse and deletion.
        unsafe { Self::memos_unchecked(this) }
    }

    #[inline(always)]
    unsafe fn memos_unchecked(this: *const Self) -> *const crate::table::memo::MemoTable {
        // SAFETY: The caller provides an initialized slot and prevents reuse and deletion.
        unsafe { &raw const (*this).memos }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disambiguators_are_per_ingredient_and_hash() {
        let mut map = IdentityMap::default();
        let keys = [(0, 0), (0, 1), (1, 0), (1, 1)].map(|(ingredient, hash)| IdentityHash {
            ingredient_index: IngredientIndex::new(ingredient),
            hash,
        });
        let mut expected = Vec::new();
        for n in 0..2 {
            for key in keys {
                let identity = Identity::new(key, Disambiguator(n));
                let id = Id::from_bits(expected.len() as u64 + 1);
                assert_eq!(map.identify(key), (identity, None));
                expected.push((key, identity, id));
            }
        }

        let mut map = IdentityMap::default();
        for &(_, identity, id) in &expected {
            map.seed(&[(identity, id)]);
        }
        for (key, identity, id) in expected {
            assert_eq!(map.identify(key), (identity, Some(id)));
        }
    }

    #[test]
    fn iteration_reserves_active_identities_and_reuses_the_next_stale_id() {
        let hash = IdentityHash {
            ingredient_index: IngredientIndex::new(0),
            hash: 17,
        };
        let ids = [0, 1, 2, 3].map(|n| {
            (
                Identity::new(hash, Disambiguator(n)),
                Id::from_bits(u64::from(n) + 1),
            )
        });
        let mut map = IdentityMap::default();

        // The previous iteration recreated the first two of four structs. A
        // hash table drain can return disambiguator one before zero.
        map.seed(&ids[2..]);
        map.seed(&ids[..2]);
        map.mark_all_active(&[ids[1], ids[0]]);
        assert_eq!(map.identify(hash), (ids[2].0, Some(ids[2].1)));
        let (active, stale) = map.drain();
        assert_eq!(active.len(), 3);
        assert_eq!(stale, [ids[3]]);

        // A new revision starts at zero.
        map.seed(&active);
        assert_eq!(map.identify(hash), (ids[0].0, Some(ids[0].1)));
        assert_eq!(map.identify(hash), (ids[1].0, Some(ids[1].1)));
    }

    #[test]
    #[cfg(not(feature = "shuttle"))]
    fn tracked_struct_entries_can_be_dropped_or_finish_out_of_order() {
        let zalsa_local = ZalsaLocal::new();
        let hash = IdentityHash {
            ingredient_index: IngredientIndex::new(0),
            hash: 17,
        };
        let frame = zalsa_local.push_query(DatabaseKeyIndex::new(
            IngredientIndex::new(1),
            Id::from_bits(1),
        ));
        let old = Id::from_bits(1);
        frame.seed_tracked_struct_ids(&[(Identity::new(hash, Disambiguator(0)), old)]);
        let (_, first) = TrackedStructEntry::reserve(&zalsa_local, hash);
        assert_eq!(first.existing_id, Some(old));
        let replacement = old.next_generation().unwrap();
        first.insert(&zalsa_local, replacement);

        // Replacing ID zero must preserve the counter. Abandon reservation one.
        let _ = TrackedStructEntry::reserve(&zalsa_local, hash);

        // Nested creations can grow the table before an outer one finishes.
        let entries: Vec<_> = (2..32)
            .map(|i| {
                (
                    TrackedStructEntry::reserve(&zalsa_local, hash).1,
                    Id::from_bits(i),
                )
            })
            .collect();
        for (entry, id) in entries.into_iter().rev() {
            entry.insert(&zalsa_local, id);
        }

        let completed = frame.pop(Default::default());
        assert!(completed.stale_tracked_structs.is_empty());
        let ids = completed.revisions.tracked_struct_ids();
        assert_eq!(ids.len(), 31);
        for &(identity, id) in ids {
            match identity.disambiguator.0 {
                0 => assert_eq!(id, replacement),
                1 => panic!("abandoned identity was published"),
                n => assert_eq!(u64::from(n), id.as_bits()),
            }
        }
    }
}

#[cfg(feature = "persistence")]
mod persistence {
    use std::fmt;

    use serde::ser::{SerializeMap, SerializeStruct};
    use serde::{Deserialize, de};

    use super::{Configuration, IngredientImpl, Value};
    use crate::plumbing::Ingredient;
    use crate::revision::OptionalAtomicRevision;
    use crate::table::Table;
    use crate::table::memo::MemoTable;
    use crate::{Durability, Id};

    pub(super) struct SerializeIngredient<F>(pub(super) F);

    impl<'db, C, F, I> serde::Serialize for SerializeIngredient<F>
    where
        C: Configuration,
        F: Fn() -> I,
        I: Iterator<Item = (Id, &'db Value<C>)>,
    {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let Self(slots) = self;
            let mut map = serializer.serialize_map(Some(slots().count()))?;
            for (id, value) in slots() {
                map.serialize_entry(&id.as_bits(), value)?;
            }
            map.end()
        }
    }

    impl<C> serde::Serialize for Value<C>
    where
        C: Configuration,
    {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut value = serializer.serialize_struct("Value", 4)?;

            let Value {
                durability,
                updated_at,
                revisions,
                fields: _,
                memos: _,
            } = self;

            value.serialize_field("durability", &durability)?;
            value.serialize_field("updated_at", &updated_at)?;
            value.serialize_field("revisions", &revisions)?;
            value.serialize_field("fields", &SerializeFields(self))?;

            value.end()
        }
    }

    struct SerializeFields<'db, C: Configuration>(&'db Value<C>);

    impl<C> serde::Serialize for SerializeFields<'_, C>
    where
        C: Configuration,
    {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            C::serialize(self.0.fields(), serializer)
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

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a map")
        }

        fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
        where
            M: de::MapAccess<'de>,
        {
            let DeserializeIngredient { table, ingredient } = self;

            while let Some((id, value)) = access.next_entry::<u64, DeserializeValue<C>>()? {
                let id = Id::from_bits(id);
                let (page_idx, _) = crate::table::split_id(id);

                let value = Value::<C> {
                    updated_at: value.updated_at,
                    durability: value.durability,
                    revisions: value.revisions,
                    fields: value.fields.0,
                    memos: MemoTable::default(),
                };

                // Force initialize the relevant page.
                table.force_page::<Value<C>>(
                    page_idx,
                    ingredient.ingredient_index(),
                    ingredient.memo_table_types(),
                );

                // Initialize the slot.
                //
                // SAFETY: The exclusive table borrow makes us the only writer to this page.
                let (allocated_id, _) = unsafe {
                    table
                        .page::<Value<C>>(page_idx)
                        .allocate(page_idx, |_| value)
                        .unwrap_or_else(|_| panic!("serialized an invalid `Id`: {id:?}"))
                };

                assert_eq!(
                    allocated_id, id,
                    "values are serialized in allocation order"
                );
            }

            Ok(())
        }
    }

    #[derive(Deserialize)]
    #[serde(rename = "Value")]
    pub struct DeserializeValue<C: Configuration> {
        durability: Durability,
        updated_at: OptionalAtomicRevision,
        revisions: C::Revisions,
        #[serde(bound = "C: Configuration")]
        fields: DeserializeFields<C>,
    }

    struct DeserializeFields<C: Configuration>(C::Fields<'static>);

    impl<'de, C> serde::Deserialize<'de> for DeserializeFields<C>
    where
        C: Configuration,
    {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            C::deserialize(deserializer)
                .map(DeserializeFields)
                .map_err(de::Error::custom)
        }
    }
}
