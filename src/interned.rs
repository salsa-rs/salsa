use std::any::TypeId;
use std::borrow::Cow;
use std::cell::UnsafeCell;
use std::fmt;
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;

use crossbeam_utils::CachePadded;
use intrusive_collections::{LinkedList, LinkedListLink, UnsafeRef, intrusive_adapter};
use rustc_hash::FxBuildHasher;

use crate::durability::{AtomicDurability, Durability};
use crate::function::VerifyResult;
use crate::hash::{FxHashSet, FxIndexSet};
use crate::id::{AsId, FromId};
use crate::ingredient::Ingredient;
use crate::plumbing::{self, Jar, ZalsaLocal};
use crate::revision::AtomicRevision;
use crate::sync::{Arc, Mutex, max_parallelism};
use crate::table::Slot;
use crate::table::memo::{MemoTable, MemoTableTypes};
use crate::zalsa::{IngredientIndex, JarKind, Zalsa, Zalsas};
use crate::zalsa_local::QueryEdge;
use crate::{DatabaseKeyIndex, Event, EventKind, Id, Revision};

#[cfg(not(test))]
const DEFAULT_REVISIONS: usize = 3;

// More aggressive garbage collection by default when testing.
#[cfg(test)]
const DEFAULT_REVISIONS: usize = 1;

/// Trait that defines the key properties of an interned struct.
///
/// Implemented for `#[salsa::interned]` structs and for `#[salsa::tracked]`
/// functions that intern their arguments.
///
/// # Safety
///
/// For every lifetime `'db`, `Fields<'db>` must be safe for Salsa to retain
/// as `Fields<'static>` and later expose with the lifetime of a database
/// borrow. Both types must have identical layouts and validity invariants.
/// `ingredient` must return the ingredient registered for `Self` in the
/// supplied storage. Its key map retains pointers into that storage's table.
pub unsafe trait Configuration: Sized + 'static {
    const LOCATION: crate::ingredient::Location;
    const DEBUG_NAME: &'static str;

    /// Whether this struct should be persisted with the database.
    const PERSIST: bool;

    // The minimum number of revisions that must pass before a stale value is garbage collected.
    const REVISIONS: NonZeroUsize = NonZeroUsize::new(DEFAULT_REVISIONS).unwrap();

    /// Determines how the interner stores its active revisions.
    type Revisions: RevisionQueueConfiguration;

    /// The fields of the struct being interned.
    type Fields<'db>: InternedData;

    /// The end user struct
    type Struct<'db>: Copy + FromId + AsId;

    /// Look up the ingredient for this interned struct or tracked function's arguments.
    fn ingredient(zalsa: &Zalsa) -> &IngredientImpl<Self>;

    /// Returns the size of any heap allocations in the output value, in bytes.
    fn heap_size(_value: &Self::Fields<'_>) -> Option<usize> {
        None
    }

    /// Serialize the fields using `serde`.
    ///
    /// Panics if the value is not persistable, i.e. `Configuration::PERSIST` is `false`.
    fn serialize<S>(_value: &Self::Fields<'_>, _serializer: S) -> Result<S::Ok, S::Error>
    where
        S: plumbing::serde::Serializer,
    {
        panic!("attempted to serialize value not marked with `persist` attribute")
    }

    /// Deserialize the fields using `serde`.
    ///
    /// Panics if the value is not persistable, i.e. `Configuration::PERSIST` is `false`.
    fn deserialize<'de, D>(_deserializer: D) -> Result<Self::Fields<'static>, D::Error>
    where
        D: plumbing::serde::Deserializer<'de>,
    {
        panic!("attempted to deserialize value not marked with `persist` attribute")
    }
}

pub trait InternedData: Sized + Eq + Hash + Clone + Sync + Send {}
impl<T: Eq + Hash + Clone + Sync + Send> InternedData for T {}

pub struct JarImpl<C: Configuration> {
    phantom: PhantomData<C>,
}

/// The interned ingredient hashes values of type `C::Fields` to produce an `Id`.
///
/// It used to store interned structs but also to store the ID fields of a tracked struct.
/// Interned values are garbage collected and their memory reused based on an LRU heuristic.
// Keep `shift` next to `shards` because `intern_id` reads both to select the shard.
#[repr(C)]
pub struct IngredientImpl<C: Configuration> {
    /// Index of this ingredient in the database (used to construct database-IDs, etc).
    ingredient_index: IngredientIndex,

    /// A hasher for the sharded ID maps.
    hasher: FxBuildHasher,

    /// A shift used to determine the shard for a given hash.
    shift: u32,

    /// Sharded data that can only be accessed through a lock.
    shards: Box<[CachePadded<Mutex<IngredientShard>>]>,

    /// A queue of recent revisions in which values were interned.
    revision_queue: RevisionQueue<C::Revisions>,

    memo_table_types: MemoTableTypes,

    _marker: PhantomData<fn() -> C>,
}

struct IngredientShard {
    /// Maps from data to the existing interned value for that data.
    ///
    /// The pointer is stable for the lifetime of the database. Storing it directly avoids a table
    /// lookup when hashing or comparing an existing entry.
    key_map: hashbrown::HashTable<ValueKey>,

    /// An intrusive linked list for LRU.
    lru: LinkedList<LruEntryAdapter>,
}

impl Default for IngredientShard {
    fn default() -> Self {
        Self {
            lru: LinkedList::default(),
            key_map: hashbrown::HashTable::new(),
        }
    }
}

// SAFETY: `IngredientShard` is only accessed through its mutex. Its LRU contains pointers to live,
// stable values from this ingredient, and those pointers and their links are accessed only while
// holding that mutex.
unsafe impl Send for IngredientShard {}

// SAFETY: `shard` is immutable. LRU links and IDs are protected by the shard lock.
// Revision and durability are atomic and only published after the fields and memos are ready.
// `fields` is mutated only while holding that lock after stale-slot reuse guarantees no references
// remain, and is read only while holding the lock or after `assert_validated` prevents reuse.
// `memos` supports concurrent shared access, and is mutated only with
// exclusive access or after stale-slot reuse guarantees no shared references remain.
unsafe impl<C: Configuration> Sync for Value<C> {}

intrusive_adapter!(LruEntryAdapter = UnsafeRef<LruEntry>: LruEntry { link => LinkedListLink });

/// Struct storing the interned fields.
pub struct Value<C>
where
    C: Configuration,
{
    /// The index of the shard containing this value.
    ///
    /// This is immutable after construction and may be read to locate the protecting shard lock.
    shard: u16,

    /// Type-erased state used by the LRU scan.
    lru: LruEntry,

    /// The interned fields for this value.
    ///
    /// These are valid for read-only access as long as the lock is held
    /// or the value has been validated in the current revision.
    fields: UnsafeCell<C::Fields<'static>>,

    /// Memos attached to this interned value.
    ///
    /// This is valid for read-only access as long as the lock is held
    /// or the value has been validated in the current revision.
    memos: UnsafeCell<MemoTable>,

    /// The minimum durability of all inputs consumed by the creator query.
    ///
    /// Only low-durability values whose generation can still advance enter the LRU.
    /// Keeping this byte outside `LruEntry` lets it occupy padding in the outer value;
    /// adding it to the already aligned entry would increase the entry's size.
    /// Writers hold the shard lock. Readers may observe non-reusable durability without the
    /// lock, so it must only be published after initializing the fields and memos and removing
    /// the value from the LRU. A non-reusable value never becomes reusable again.
    durability: AtomicDurability,
}

/// Type-erased state stored in the intrusive LRU list.
struct LruEntry {
    /// Intrusive links, accessed only while holding the owning shard lock.
    link: LinkedListLink,

    /// The interned ID for this value.
    ///
    /// Storing this on the value itself is necessary to identify slots
    /// from the LRU list, as well as keep track of the generation.
    ///
    /// Values that are reused increment the ID generation, as if they had
    /// allocated a new slot. This eliminates the need for dependency edges
    /// on queries that *read* from an interned value, as any memos dependent
    /// on the previous value will not match the new ID.
    ///
    /// However, reusing a slot invalidates the previous ID, so queries that
    /// *create* a reusable interned value record dependency edges to ensure the
    /// value is re-interned with a new ID.
    /// Only accessed while holding the shard lock or with exclusive database access.
    id: UnsafeCell<Id>,

    /// The revision the value was most recently interned in. Writers hold the shard lock
    /// and release-publish this only after the fields and memos are ready to read.
    last_interned_at: AtomicRevision,
}

impl LruEntry {
    /// Returns a pointer to `value.lru` with provenance derived from `value`.
    #[inline]
    fn ptr_from_value<C: Configuration>(value: &Value<C>) -> *const Self {
        // Retain the enclosing value's provenance for `value_from_ptr`.
        std::ptr::from_ref(value)
            .wrapping_byte_add(std::mem::offset_of!(Value<C>, lru))
            .cast()
    }

    /// Recovers a value from its LRU entry.
    ///
    /// # Safety
    ///
    /// `entry` must have been produced by `Self::ptr_from_value` for the same configuration, and
    /// its value must remain live for the returned lifetime.
    #[inline]
    unsafe fn value_from_ptr<'a, C: Configuration>(entry: *const Self) -> &'a Value<C> {
        // SAFETY: `ptr_from_value` derives `entry` from the enclosing `Value<C>` pointer, so
        // subtracting the same field offset recovers that pointer. The other requirements are
        // guaranteed by the caller.
        unsafe {
            &*entry
                .cast::<u8>()
                .sub(std::mem::offset_of!(Value<C>, lru))
                .cast::<Value<C>>()
        }
    }
}

/// Returns `true` if the interner configuration and durability allow slot reuse.
///
/// This intentionally remains generic so the compiler specializes the immortal and reusable
/// configurations instead of branching on `REVISIONS` at runtime.
fn is_reusable<C: Configuration>(durability: Durability) -> bool {
    // Garbage collection is disabled.
    if C::REVISIONS == IMMORTAL {
        return false;
    }

    // Collecting higher durability values requires invalidating the revision for their
    // durability (see `Database::synthetic_write`, which requires a mutable reference to
    // the database) to avoid short-circuiting calls to `maybe_changed_after`. This is
    // necessary because `maybe_changed_after` for interned values is not "pure"; it updates
    // the `last_interned_at` field before validating a given value to ensure that it is not
    // reused after read in the current revision.
    durability == Durability::LOW
}

/// A slot at its final generation stays in the key map but cannot be reused.
fn should_link_in_lru<C: Configuration>(id: Id, durability: Durability) -> bool {
    is_reusable::<C>(durability) && id.next_generation().is_some()
}

/// Record a dependency on this value if its slot can be reused.
fn report_tracked_read_if_reusable<C: Configuration>(
    zalsa_local: &ZalsaLocal,
    index: DatabaseKeyIndex,
    current_revision: Revision,
    durability: Durability,
) {
    if is_reusable::<C>(durability) {
        zalsa_local.report_tracked_read_simple(index, durability, current_revision);
    } else {
        // The value cannot be reused, so the dependency edge is unnecessary. Its durability
        // is derived from the active query, but its revision must still contribute to the
        // query's stamp because the interned ID may have changed due to reuse.
        zalsa_local.report_tracked_read_revision(current_revision);
    }
}

struct ReusableSlot {
    entry: *const LruEntry,
    old_id: Id,
    new_id: Id,
}

impl<C> Value<C>
where
    C: Configuration,
{
    /// Fields of this interned struct.
    #[cfg(feature = "salsa_unstable")]
    pub fn fields<'db>(&'db self) -> &'db C::Fields<'db> {
        // SAFETY: The fact that this function is safe is technically unsound. However, interned
        // values are only exposed if they have been validated in the current revision, which
        // ensures that they are not reused while being accessed.
        // SAFETY: Guaranteed by `Configuration`; the restored lifetime is
        // bounded by the borrow of this interned value.
        unsafe { std::mem::transmute::<&C::Fields<'static>, &C::Fields<'db>>(&*self.fields.get()) }
    }

    /// Returns memory usage information about the interned value.
    ///
    /// # Safety
    ///
    /// `memo_table_types` must be the same immutable list used to populate
    /// this value's memo table. We use its length to read the array as a slice
    /// and its entries to recover each memo's concrete type.
    /// The caller must have exclusive access to the database's storage.
    #[cfg(all(not(feature = "shuttle"), feature = "salsa_unstable"))]
    unsafe fn memory_usage(&self, memo_table_types: &MemoTableTypes) -> crate::database::SlotInfo {
        let heap_size = C::heap_size(self.fields());
        // SAFETY: The caller guarantees exclusive access to the database's storage,
        // so the value's memos cannot be modified while we read them.
        let memos = unsafe { &*self.memos.get() };
        // SAFETY: The caller guarantees these are the types used for insertion.
        let memos = unsafe { memo_table_types.attach_memos(memos) };
        // SAFETY: The caller guarantees exclusive access to the database's storage.
        let (memo_array_bytes, memos) = unsafe { memos.memory_usage() };

        crate::database::SlotInfo {
            debug_name: C::DEBUG_NAME,
            size_of_metadata: std::mem::size_of::<Self>()
                - std::mem::size_of::<C::Fields<'static>>()
                + memo_array_bytes,
            size_of_fields: std::mem::size_of::<C::Fields<'static>>(),
            heap_size_of_fields: heap_size,
            memos,
        }
    }
}

impl<C: Configuration> Default for JarImpl<C> {
    fn default() -> Self {
        Self {
            phantom: PhantomData,
        }
    }
}

impl<C: Configuration> Jar for JarImpl<C> {
    fn create_ingredients(
        _zalsa: &mut Zalsa,
        first_index: IngredientIndex,
    ) -> Vec<Box<dyn Ingredient>> {
        vec![Box::new(IngredientImpl::<C>::new(first_index)) as _]
    }

    fn id_struct_type_id() -> TypeId {
        TypeId::of::<C::Struct<'static>>()
    }
}

/// Intern `key` using the ingredient and local state of the same database handle.
#[inline]
pub fn intern<'db, C: Configuration, Key>(zalsas: Zalsas<'db>, key: Key) -> C::Struct<'db>
where
    Key: Hash,
    C::Fields<'db>: HashEqLike<Key>,
    Key: Lookup<C::Fields<'db>>,
{
    FromId::from_id(intern_id::<C, _>(zalsas, key))
}

/// Return the existing ID for `key` or allocate one in the same database.
#[inline]
pub fn intern_id<'db, C: Configuration, Key>(zalsas: Zalsas<'db>, key: Key) -> crate::Id
where
    Key: Hash,
    C::Fields<'db>: HashEqLike<Key>,
    Key: Lookup<C::Fields<'db>>,
{
    C::ingredient(zalsas.zalsa()).intern_id(zalsas, key)
}

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    pub(crate) fn new(ingredient_index: IngredientIndex) -> Self {
        let shards = new_shards();
        let shift = usize::BITS - shards.len().trailing_zeros();

        Self {
            ingredient_index,
            hasher: FxBuildHasher,
            memo_table_types: MemoTableTypes::default(),
            revision_queue: RevisionQueue::new(C::REVISIONS),
            shift,
            shards,
            _marker: PhantomData,
        }
    }
    /// Returns the shard for a given hash.
    ///
    /// Note that this value is guaranteed to be in-bounds for `self.shards`.
    #[inline]
    fn shard(&self, hash: u64) -> usize {
        // https://github.com/xacrimon/dashmap/blob/366ce7e7872866a06de66eb95002fa6cf2c117a7/src/lib.rs#L421
        ((hash as usize) << 7) >> self.shift
    }

    /// # Safety
    ///
    /// The `from_internal_data` function must be called to restore the correct lifetime
    /// before access.
    unsafe fn to_internal_data<'db>(&'db self, data: C::Fields<'db>) -> C::Fields<'static> {
        // SAFETY: Guaranteed by `Configuration` and retained in this ingredient.
        unsafe { std::mem::transmute::<C::Fields<'db>, C::Fields<'static>>(data) }
    }

    fn from_internal_data<'db>(data: &'db C::Fields<'static>) -> &'db C::Fields<'db> {
        // SAFETY: Guaranteed by `Configuration`; the restored lifetime is
        // bounded by the borrow of the retained data.
        unsafe { std::mem::transmute::<&'db C::Fields<'static>, &'db C::Fields<'db>>(data) }
    }

    fn intern_id<'db, Key>(&'db self, zalsas: Zalsas<'db>, key: Key) -> crate::Id
    where
        Key: Hash,
        C::Fields<'db>: HashEqLike<Key>,
        Key: Lookup<C::Fields<'db>>,
    {
        let (zalsa, zalsa_local) = zalsas.into_tuple();

        // Record the current revision as active.
        let current_revision = zalsa.current_revision();
        if C::REVISIONS != IMMORTAL {
            self.revision_queue.record(current_revision);
        }

        // Hash the value before acquiring the lock.
        let hash = self.hasher.hash_one(&key);

        let shard_index = self.shard(hash);
        // SAFETY: `shard_index` is guaranteed to be in-bounds for `self.shards`.
        let shard = unsafe { &mut *self.shards.get_unchecked(shard_index).lock() };

        // SAFETY: We hold the lock for the shard containing the value.
        let eq = |value: &ValueKey| unsafe { Self::value_eq(value.value::<C>(), &key) };

        // Attempt a fast-path lookup of already interned data.
        if let Some(value) = shard.key_map.find(hash, eq) {
            // SAFETY: Values remain allocated for the lifetime of the database.
            let value = unsafe { value.value::<C>() };

            // SAFETY: We hold the lock for the shard containing the value.
            let id = unsafe { *value.lru.id.get() };
            let mut durability = value.durability.load();
            let index = self.database_key_index(id);

            // Validate the value in this revision to avoid reuse.
            if value.lru.last_interned_at.load() < current_revision {
                value.lru.last_interned_at.store(current_revision);

                zalsa.event(&|| {
                    Event::new(EventKind::DidValidateInternedValue {
                        key: index,
                        revision: current_revision,
                    })
                });

                if C::REVISIONS != IMMORTAL && value.lru.link.is_linked() {
                    // SAFETY: The owning shard is locked and the entry is linked. Keep
                    // the enclosing value's provenance when recovering the list pointer.
                    let entry = unsafe {
                        shard
                            .lru
                            .cursor_mut_from_ptr(LruEntry::ptr_from_value(value))
                    }
                    .remove()
                    .expect("linked LRU entry");
                    shard.lru.push_front(entry);
                }
            }

            // Non-reusable slots need only contribute their revision to the active query.
            if !is_reusable::<C>(durability) {
                if let Some(query_durability) =
                    zalsa_local.report_tracked_read_revision(current_revision)
                    && query_durability > durability
                {
                    value.durability.store(query_durability);
                }
                return id;
            }

            if let Some((_, stamp)) = zalsa_local.active_query()
                && stamp.durability > durability
            {
                // Record the maximum durability across all queries that intern this value.
                durability = stamp.durability;

                // Remove the value from the LRU before publishing a non-reusable durability.
                if !is_reusable::<C>(durability) && value.lru.link.is_linked() {
                    // SAFETY: We hold the owning shard's lock and checked that the entry is linked.
                    unsafe { shard.lru.cursor_mut_from_ptr(&value.lru).remove() };
                }
                value.durability.store(durability);
            }

            // Record a dependency on the value if its slot can be reused.
            //
            // See `intern_id_cold` for why we need to use `current_revision` here. Note that just
            // because this value was previously interned does not mean it was previously interned
            // by *our query*, so the same considerations apply.
            report_tracked_read_if_reusable::<C>(zalsa_local, index, current_revision, durability);

            return id;
        }

        // Check IMMORTAL explicitly so the compiler can eliminate the slot reuse path.
        if C::REVISIONS == IMMORTAL || !self.revision_queue.is_primed() {
            return self.intern_id_cold(zalsas, key, shard, shard_index, hash);
        }

        // Otherwise, try to reuse a stale slot.
        // SAFETY: We hold the lock for this ingredient's shard, and `current_revision` is the
        // database's current revision.
        let Some((slot, value)) = (unsafe { self.find_reusable_slot(current_revision, shard) })
        else {
            // If we could not find a stale slot, we are forced to allocate a new one.
            return self.intern_id_cold(zalsas, key, shard, shard_index, hash);
        };

        // Record the durability of the current query on the interned value.
        let (durability, last_interned_at) = zalsa_local
            .active_query()
            .map(|(_, stamp)| (stamp.durability, current_revision))
            // If there is no active query this durability does not actually matter.
            // `last_interned_at` needs to be `Revision::MAX`, see the `intern_access_in_different_revision` test.
            .unwrap_or((Durability::MAX, Revision::max()));

        // Assemble and hash the replacement before mutating the existing slot. Both operations
        // can invoke user code and panic.
        // SAFETY: We call `from_internal_data` to restore the correct lifetime before access.
        let new_fields = unsafe { self.to_internal_data(key.into_owned()) };

        // SAFETY: We hold the lock for the shard containing the value.
        let old_hash = self.hasher.hash_one(unsafe { &*value.fields.get() });

        let index = self.database_key_index(slot.new_id);

        // Record a dependency on the new value if its slot can be reused.
        //
        // See `intern_id_cold` for why we need to use `current_revision` here.
        report_tracked_read_if_reusable::<C>(zalsa_local, index, current_revision, durability);

        // Reserve space while the old slot is still intact. Resizing can invoke user hashing, so
        // doing it before mutating the slot leaves the old value reachable if that panics. Once
        // capacity is available, replacing the pointer entry cannot invoke user code.
        // SAFETY: We hold the lock for the shard containing every value passed to `hasher`.
        let hasher = |value: &ValueKey| unsafe { self.value_hash(value.value::<C>()) };
        shard.key_map.reserve(1, hasher);

        // Clear the old memos before publishing either a current revision or a non-reusable
        // durability. If a callback panics, the old fields, ID and key-map entry remain intact;
        // `clear_memos` drops the remaining memos during unwinding.
        // SAFETY: The slot is stale and we hold its shard lock. Its memos were
        // inserted using this ingredient's type list.
        unsafe { self.clear_memos(zalsa, &mut *value.memos.get(), slot.old_id) };

        // Remove the previous value from the key map.
        //
        // The pointer stays the same when a slot is reused, but the fields and thus the hash can
        // change, so we need to re-insert it. The old and new hashes map to the same shard, because
        // we selected the LRU list based on the new fields.
        let value_key = ValueKey::new(value);
        shard
            .key_map
            .find_entry(old_hash, |found_value| found_value.0 == value_key.0)
            .unwrap_or_else(|_| panic!("interned value in LRU so must be in key_map"))
            .remove();

        // If the old key's hash changed and the lookup above panics, a later cache hit
        // still needs the value to be linked in the LRU.
        // We selected the tail and have held the shard lock ever since.
        let entry = shard.lru.pop_back().expect("stale slot must be in the LRU");
        debug_assert!(std::ptr::eq(&*entry, &value.lru));

        // Replace the fields without dropping the previous value until the slot is consistent.
        //
        // SAFETY: `find_reusable_slot` guarantees that the value is reusable and stale, so no
        // references to its fields remain. We still hold the shard lock.
        let old_fields = unsafe { std::mem::replace(&mut *value.fields.get(), new_fields) };

        // SAFETY: We hold the shard lock, which protects the ID.
        unsafe { *value.lru.id.get() = slot.new_id };

        shard.key_map.insert_unique(hash, value_key, hasher);

        if should_link_in_lru::<C>(slot.new_id, durability) {
            shard.lru.push_front(entry);
        }

        // Either atomic can allow a reader to access the slot without locking. Publish only
        // after the new fields, empty memo table and LRU membership are consistent. Doing this
        // before dropping the old fields also leaves a valid slot if their destructor panics.
        value.durability.store(durability);
        value.lru.last_interned_at.store(last_interned_at);

        drop(old_fields);

        zalsa.event(&|| {
            Event::new(EventKind::DidReuseInternedValue {
                key: index,
                revision: current_revision,
            })
        });

        slot.new_id
    }

    /// Allocate a new slot for `key` and return its ID.
    fn intern_id_cold<'db, Key>(
        &'db self,
        zalsas: Zalsas<'db>,
        key: Key,
        shard: &mut IngredientShard,
        shard_index: usize,
        hash: u64,
    ) -> crate::Id
    where
        Key: Hash,
        C::Fields<'db>: HashEqLike<Key>,
        Key: Lookup<C::Fields<'db>>,
    {
        let (zalsa, zalsa_local) = zalsas.into_tuple();
        let current_revision = zalsa.current_revision();

        // Record the durability of the current query on the interned value.
        let (durability, last_interned_at) = zalsa_local
            .active_query()
            .map(|(_, stamp)| (stamp.durability, current_revision))
            // If there is no active query this durability does not actually matter.
            // `last_interned_at` needs to be `Revision::MAX`, see the `intern_access_in_different_revision` test.
            .unwrap_or((Durability::MAX, Revision::max()));

        // Converting a borrowed key can call user code. Finish before the page selects
        // a slot so that a reentrant allocation cannot select the same slot.
        let fields = key.into_owned();

        let slot = ZalsaLocal::vacant_slot(zalsas, self.ingredient_index);
        let value = Value::<C> {
            shard: u16::try_from(shard_index).expect("shard index must fit in u16"),
            lru: LruEntry {
                link: LinkedListLink::new(),
                id: UnsafeCell::new(slot.id()),
                last_interned_at: AtomicRevision::new(last_interned_at),
            },
            // SAFETY: We call `from_internal_data` to restore the correct lifetime before access.
            fields: UnsafeCell::new(unsafe { self.to_internal_data(fields) }),
            memos: UnsafeCell::new(MemoTable::default()),
            durability: AtomicDurability::new(durability),
        };
        let (id, value) = slot.insert(value);

        // Insert the newly allocated value.
        // SAFETY: We hold this ingredient's shard lock, and `value` is the live, stable value that
        // we just allocated in that shard.
        unsafe { self.insert_value(shard, hash, value) };

        let index = self.database_key_index(id);

        // Record a dependency on the newly interned value if its slot can be reused.
        //
        // Note that the ID is unique to this use of the interned slot, so it seems logical to use
        // `Revision::start()` here. However, it is possible that the ID we read is different from
        // the previous execution of this query if the previous slot has been reused. In that case,
        // the query has changed without a corresponding input changing. Using `current_revision`
        // for dependencies on interned values encodes the fact that interned IDs are not stable
        // across revisions.
        report_tracked_read_if_reusable::<C>(zalsa_local, index, current_revision, durability);

        zalsa.event(&|| {
            Event::new(EventKind::DidInternValue {
                key: index,
                revision: current_revision,
            })
        });

        id
    }

    /// Inserts a value into the key map and, if reusable, the LRU.
    ///
    /// # Safety
    ///
    /// `shard` must be a locked shard from this ingredient, and `value` must be the live, stable
    /// `Value<C>` allocated in that shard.
    unsafe fn insert_value(&self, shard: &mut IngredientShard, hash: u64, value: &Value<C>) {
        /// Inserts a newly allocated value without depending on `C`.
        ///
        /// # Safety
        ///
        /// The caller must hold `shard`'s lock. `value_key` and `entry` must have been produced
        /// from the same live value in this shard,
        /// `reusable` must reflect whether that value is reusable, and `hasher` must hash values
        /// while that lock is held.
        unsafe fn inner(
            shard: &mut IngredientShard,
            hash: u64,
            value_key: ValueKey,
            entry: *const LruEntry,
            reusable: bool,
            hasher: &dyn Fn(&ValueKey) -> u64,
        ) {
            if reusable {
                // SAFETY: The caller guarantees that `entry` points to a live `LruEntry` and was
                // derived from its enclosing value.
                unsafe { shard.lru.push_front(UnsafeRef::from_raw(entry)) };
            }

            insert_unique_erased(shard, hash, value_key, hasher);

            debug_assert_eq!(hash, hasher(&value_key));
        }

        let durability = value.durability.load();
        // SAFETY: We hold the shard lock, which protects the ID.
        let id = unsafe { *value.lru.id.get() };
        let reusable = should_link_in_lru::<C>(id, durability);
        let value_key = ValueKey::new(value);

        // SAFETY: We hold the lock for the shard containing every value passed to `hasher`.
        let hasher = |value: &ValueKey| unsafe { self.value_hash(value.value::<C>()) };

        // SAFETY: We hold the lock for `shard`; `value_key` and `ptr_from_value` were derived from
        // the same live value in that shard, and `reusable` was read from that value.
        unsafe {
            inner(
                shard,
                hash,
                value_key,
                LruEntry::ptr_from_value(value),
                reusable,
                &hasher,
            )
        };
    }

    /// Finds a reusable slot and reconstructs its typed value.
    ///
    /// # Safety
    ///
    /// `shard` must be a locked shard from this ingredient, and `current_revision` must be the
    /// database's current revision. Every LRU entry pointer must have been derived from its live
    /// enclosing `Value<C>` using `LruEntry::ptr_from_value`, so subtracting the field offset
    /// recovers that value. Those values must remain stable for the ingredient's lifetime.
    ///
    /// The LRU contains only reusable values. Therefore, a slot returned as stale has no
    /// outstanding references to its fields or memos and may be mutated while the lock is held.
    unsafe fn find_reusable_slot(
        &self,
        current_revision: Revision,
        shard: &IngredientShard,
    ) -> Option<(ReusableSlot, &Value<C>)> {
        /// Finds the least-recently-used stale slot whose generation can be incremented.
        ///
        /// # Safety
        ///
        /// The caller must hold `shard`'s lock, and every pointer in its LRU must refer to a live
        /// `LruEntry` belonging to the shard.
        unsafe fn inner<R: RevisionQueueConfiguration>(
            revision_queue: &RevisionQueue<R>,
            current_revision: Revision,
            shard: &IngredientShard,
        ) -> Option<ReusableSlot> {
            let entry = shard.lru.back().clone_pointer()?;
            let last_interned_at = entry.last_interned_at.load();

            // Only reuse the tail once it falls outside the retention window.
            if !revision_queue.is_stale(last_interned_at) {
                return None;
            }

            // We should never reuse a value that was accessed in the current revision.
            assert!(last_interned_at < current_revision);

            // SAFETY: We hold the shard lock, which protects the ID.
            let old_id = unsafe { *entry.id.get() };
            let new_id = old_id.next_generation().expect("exhausted slot in LRU");
            Some(ReusableSlot {
                entry: UnsafeRef::into_raw(entry),
                old_id,
                new_id,
            })
        }

        // SAFETY: Guaranteed by the caller.
        let slot = unsafe { inner(&self.revision_queue, current_revision, shard) }?;

        // SAFETY: The caller guarantees that this is a shard from `self`. Its LRU contains only
        // entries produced by `LruEntry::ptr_from_value` for stable values allocated by this
        // ingredient.
        let value = unsafe { LruEntry::value_from_ptr::<C>(slot.entry) };

        Some((slot, value))
    }

    /// Clears the given memo table.
    ///
    /// # Safety
    ///
    /// The caller must have exclusive access to `memo_table`, which belongs to
    /// this ingredient's slot at `id`.
    ///
    /// `self.memo_table_types` must be the same immutable list used to populate
    /// `memo_table`. Its entries determine how to drop each memo, and its length
    /// determines the size of the allocation to free.
    pub(crate) unsafe fn clear_memos(&self, zalsa: &Zalsa, memo_table: &mut MemoTable, id: Id) {
        /// Clears the given memo table without depending on `C`.
        ///
        /// # Safety
        ///
        /// The caller must have exclusive access to `memo_table` for `id` in
        /// `ingredient_index` and pass the same `memo_table_types` used for insertion.
        unsafe fn inner(
            zalsa: &Zalsa,
            ingredient_index: IngredientIndex,
            memo_table_types: &MemoTableTypes,
            memo_table: &mut MemoTable,
            id: Id,
        ) {
            // SAFETY: The caller guarantees these are the types used for insertion.
            let mut table = unsafe { memo_table_types.attach_memos_mut(memo_table) };

            // SAFETY: We have `&mut MemoTable`, so no more references to these memos exist and we are good
            // to drop them.
            unsafe {
                table.take_memos(|memo_ingredient_index, memo| {
                    let ingredient_index =
                        zalsa.ingredient_index_for_memo(ingredient_index, memo_ingredient_index);

                    let executor = DatabaseKeyIndex::new(ingredient_index, id);

                    zalsa.event(&|| Event::new(EventKind::DidDiscard { key: executor }));

                    memo.remove_outputs(zalsa, executor);
                })
            };
        }

        // SAFETY: The caller guarantees exclusive access to this slot's memos
        // and that they were inserted using `self.memo_table_types`.
        unsafe {
            inner(
                zalsa,
                self.ingredient_index,
                &self.memo_table_types,
                memo_table,
                id,
            )
        }
    }

    // Hashes the value by its fields.
    //
    // # Safety
    //
    // The lock must be held for the shard containing the value.
    unsafe fn value_hash(&self, value: &Value<C>) -> u64 {
        // SAFETY: We hold the lock for the shard containing the value.
        unsafe { self.hasher.hash_one(&*value.fields.get()) }
    }

    // Compares the value by its fields to the given key.
    //
    // # Safety
    //
    // The lock must be held for the shard containing the value.
    unsafe fn value_eq<'db, Key>(value: &'db Value<C>, key: &Key) -> bool
    where
        C::Fields<'db>: HashEqLike<Key>,
    {
        // SAFETY: We hold the lock for the shard containing the value.
        let fields = unsafe { &*value.fields.get() };

        HashEqLike::eq(Self::from_internal_data(fields), key)
    }

    /// Returns the database key index for an interned value with the given id.
    #[inline]
    fn database_key_index(&self, id: Id) -> DatabaseKeyIndex {
        DatabaseKeyIndex::new(self.ingredient_index, id)
    }

    /// Lookup the data for an interned value based on its ID.
    #[inline]
    pub fn data<'db>(&'db self, zalsa: &'db Zalsa, id: Id) -> &'db C::Fields<'db> {
        Self::fields_by_id(zalsa, id)
    }

    /// Lookup the fields from an interned struct.
    ///
    /// Note that this is not "leaking" since no dependency edge is required.
    #[inline]
    pub fn fields<'db>(zalsa: &'db Zalsa, s: C::Struct<'db>) -> &'db C::Fields<'db> {
        Self::fields_by_id(zalsa, AsId::as_id(&s))
    }

    #[inline]
    fn fields_by_id(zalsa: &Zalsa, id: Id) -> &C::Fields<'_> {
        let value = zalsa.table().get::<Value<C>>(id);
        value.assert_validated(zalsa.current_revision());

        debug_assert_eq!(
            id,
            // SAFETY: Validation prevents reuse, so the slot's ID cannot change while it is read.
            unsafe { *value.lru.id.get() },
            "Interned ID for `{}` refers to a reused slot",
            C::DEBUG_NAME,
        );

        // SAFETY: Reusable interned values are only exposed if they have been validated
        // in the current revision, as checked by the assertion above, which ensures that
        // they are not reused while being accessed. Non-reusable values are never reused.
        unsafe { Self::from_internal_data(&*value.fields.get()) }
    }

    pub fn reset(&mut self, zalsa_mut: &mut Zalsa) {
        _ = zalsa_mut;

        for shard in self.shards.iter_mut() {
            // We can clear the key maps now that we have cancelled all other handles.
            shard.get_mut().key_map.clear();
        }
    }

    /// Returns all data corresponding to the interned struct.
    pub fn entries<'db>(&'db self, zalsa: &'db Zalsa) -> impl Iterator<Item = StructEntry<'db, C>> {
        // The shard locks must protect this table's slots. Check the local
        // index directly, since another database can have a different layout.
        let local = zalsa
            .lookup_ingredient(self.ingredient_index)
            .assert_type::<Self>();
        assert!(
            std::ptr::eq(self, local),
            "interner belongs to a different database"
        );

        // SAFETY: `should_lock` is `true`
        unsafe { self.entries_inner(true, zalsa) }
    }

    /// Returns all data corresponding to the interned struct.
    ///
    /// # Safety
    ///
    /// If `should_lock` is `false`, the caller must hold the locks for all shards
    /// of the key map or ensure exclusive access to the database's storage while
    /// consuming the iterator.
    unsafe fn entries_inner<'db>(
        &'db self,
        should_lock: bool,
        zalsa: &'db Zalsa,
    ) -> impl Iterator<Item = StructEntry<'db, C>> {
        // TODO: Grab all locks eagerly.
        zalsa.table().slots_of::<Value<C>>().map(move |(_, value)| {
            let id = if should_lock {
                let _shard =
                    // SAFETY: `value.shard` is guaranteed to be in-bounds for `self.shards`.
                    unsafe { self.shards.get_unchecked(value.shard as usize) }.lock();

                // Entries expose borrowed fields, so keep the slot alive for this revision.
                // Preserve the maximum revision used by values interned outside queries.
                // TODO: Ideally, enumeration would keep entries alive without marking them as
                // interned in this revision, which can hide missing dependency validation.
                let last_interned_at = value.lru.last_interned_at.load();
                value
                    .lru
                    .last_interned_at
                    .store(last_interned_at.max(zalsa.current_revision()));
                // SAFETY: We hold the lock for the shard containing the value.
                unsafe { *value.lru.id.get() }
            } else {
                // SAFETY: The caller guarantees the shard is locked or the database's
                // storage is exclusively accessible, so the ID cannot be modified.
                unsafe { *value.lru.id.get() }
            };

            StructEntry {
                value,
                key: self.database_key_index(id),
            }
        })
    }
}

/// Creates the sharded storage outside of the generic [`IngredientImpl::new`] context.
///
/// Keeping this helper non-generic avoids monomorphizing the iterator machinery for every interned
/// struct configuration.
fn new_shards() -> Box<[CachePadded<Mutex<IngredientShard>>]> {
    let shard_count = shard_count(max_parallelism());
    (0..shard_count).map(|_| Default::default()).collect()
}

fn shard_count(parallelism: usize) -> usize {
    // Readers use `Value::shard` to acquire the same lock as the writer.
    // Every zero-based shard index must fit in a u16.
    const MAX_SHARDS: usize = 1 << u16::BITS;
    parallelism
        .saturating_mul(4)
        .min(MAX_SHARDS)
        .next_power_of_two()
}

/// A stable pointer to an interned value allocated in the database table.
#[repr(transparent)]
#[derive(Clone, Copy)]
struct ValueKey(NonNull<()>);

impl ValueKey {
    fn new<C: Configuration>(value: &Value<C>) -> Self {
        Self(NonNull::from(value).cast())
    }

    /// # Safety
    ///
    /// The database table containing this value must still be alive.
    unsafe fn value<'db, C: Configuration>(&self) -> &'db Value<C> {
        // SAFETY: Guaranteed by the caller. The erased pointer was created from a `Value<C>`.
        unsafe { &*self.0.as_ptr().cast::<Value<C>>() }
    }
}

// SAFETY: Values remain allocated until after the ingredient and its key map are dropped.
// Access to their mutable state is synchronized by the corresponding shard lock.
unsafe impl Send for ValueKey {}
// SAFETY: See the `Send` implementation above.
unsafe impl Sync for ValueKey {}

/// Inserts a value pointer while keeping the hasher and rehashing logic independent of `C`.
fn insert_unique_erased(
    shard: &mut IngredientShard,
    hash: u64,
    value: ValueKey,
    hasher: &dyn Fn(&ValueKey) -> u64,
) {
    shard.key_map.insert_unique(hash, value, hasher);
}

/// An interned struct entry.
pub struct StructEntry<'db, C>
where
    C: Configuration,
{
    #[allow(dead_code)]
    value: &'db Value<C>,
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

    /// Returns the interned struct.
    pub fn as_struct(&self) -> C::Struct<'_> {
        FromId::from_id(self.key.key_index())
    }

    #[cfg(feature = "salsa_unstable")]
    pub fn value(&self) -> &'db Value<C> {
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
        zalsa: &crate::zalsa::Zalsa,
        _db: crate::database::RawDatabase<'_>,
        input: Id,
        _revision: Revision,
    ) -> VerifyResult {
        // Record the current revision as active.
        let current_revision = zalsa.current_revision();
        if C::REVISIONS != IMMORTAL {
            self.revision_queue.record(current_revision);
        }

        let value = zalsa.table().get::<Value<C>>(input);

        // SAFETY: `value.shard` is guaranteed to be in-bounds for `self.shards`.
        let _shard = unsafe { self.shards.get_unchecked(value.shard as usize) }.lock();

        // SAFETY: We hold the lock for the shard containing the value.
        let id = unsafe { *value.lru.id.get() };

        // The slot was reused.
        if id.generation() > input.generation() {
            return VerifyResult::changed();
        }

        // Validate the value for the current revision to avoid reuse.
        value.lru.last_interned_at.store(current_revision);

        zalsa.event(&|| {
            let index = self.database_key_index(input);

            Event::new(EventKind::DidValidateInternedValue {
                key: index,
                revision: current_revision,
            })
        });

        // Any change to an interned value results in a new ID generation.
        VerifyResult::unchanged()
    }

    unsafe fn collect_minimum_serialized_edges(
        &self,
        _zalsa: &Zalsa,
        edge: QueryEdge,
        serialized_edges: &mut FxIndexSet<QueryEdge>,
        _visited_edges: &mut FxHashSet<QueryEdge>,
    ) {
        if C::PERSIST && C::REVISIONS != IMMORTAL {
            // If the interned struct is being persisted, it may be reachable through transitive queries.
            // Additionally, interned struct dependencies are impure in that garbage collection can
            // invalidate a dependency without a base input necessarily being updated. Thus, we must
            // preserve the transitive dependency on the interned struct, if garbage collection is
            // enabled.
            serialized_edges.insert(edge);
        }

        // Otherwise, the dependency is covered by the base inputs.
    }

    fn flatten_cycle_head_dependencies(
        &self,
        _zalsa: &Zalsa,
        id: Id,
        flattened_input_outputs: &mut FxIndexSet<QueryEdge>,
        _seen: &mut FxHashSet<DatabaseKeyIndex>,
    ) {
        flattened_input_outputs.insert(QueryEdge::input(self.database_key_index(id)));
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

    /// Returns memory usage information about any interned values.
    #[cfg(all(not(feature = "shuttle"), feature = "salsa_unstable"))]
    unsafe fn memory_usage(
        &self,
        db: &dyn crate::Database,
    ) -> Option<Vec<crate::database::SlotInfo>> {
        // SAFETY: The caller guarantees exclusive access to the database's storage.
        let entries = unsafe { self.entries_inner(false, db.zalsa()) };

        let memory_usage = entries
            // SAFETY: Each value's memos were inserted using this ingredient's
            // type list. The caller guarantees exclusive database access.
            .map(|entry| unsafe { entry.value.memory_usage(&self.memo_table_types) })
            .collect();

        Some(memory_usage)
    }

    fn is_persistable(&self) -> bool {
        C::PERSIST
    }

    fn should_serialize(&self, zalsa: &Zalsa) -> bool {
        C::PERSIST && zalsa.table().slots_of::<Value<C>>().next().is_some()
    }

    #[cfg(feature = "persistence")]
    unsafe fn serialize<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        f: &mut dyn FnMut(&dyn erased_serde::Serialize),
    ) {
        f(&persistence::SerializeIngredient {
            zalsa,
            _ingredient: self,
        })
    }

    #[cfg(feature = "persistence")]
    unsafe fn deserialize(
        &mut self,
        table: &mut crate::table::Table,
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
            .field("index", &self.ingredient_index)
            .finish()
    }
}

// SAFETY: All parts of an interned slot that can change under shared access
// use interior mutability. Borrowing the slot does not borrow its fields or memos.
unsafe impl<C: Configuration> crate::table::SharedSlot for Value<C> {}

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
        // SAFETY: The caller provides a valid slot pointer and its database's current revision.
        unsafe { (*this).assert_validated(current_revision) };
        // SAFETY: The assertion ensures the slot cannot be reused while its memos are borrowed.
        unsafe { Self::memos_unchecked(this) }
    }

    #[inline(always)]
    unsafe fn memos_unchecked(this: *const Self) -> *const crate::table::memo::MemoTable {
        // SAFETY: The caller provides an initialized slot and prevents reuse.
        unsafe { (*this).memos.get() }
    }
}

impl<C> Value<C>
where
    C: Configuration,
{
    /// Assert that this slot cannot be reused while its fields or memos are borrowed.
    #[inline]
    fn assert_validated(&self, current_revision: Revision) {
        // Either acquire load independently establishes that initialization and memo cleanup
        // finished: a current revision prevents reuse until the next revision, and a
        // non-reusable durability prevents reuse permanently. No atomic snapshot is needed.
        if C::REVISIONS != IMMORTAL
            && self.lru.last_interned_at.load() < current_revision
            && is_reusable::<C>(self.durability.load())
        {
            panic_unvalidated(C::DEBUG_NAME);
        }
    }
}

#[cold]
#[track_caller]
fn panic_unvalidated(name: &'static str) -> ! {
    panic!(
        "Data for reusable `{name}` was not interned in the latest revision for its durability."
    );
}

/// The interner macro supplies a fixed array length and chooses whether to box it.
/// This lets the compiler resolve both ends of the queue without a runtime length check.
pub struct RevisionArray<const LEN: usize, const BOXED: bool>;

/// Defines how a revision queue stores and accesses its active revisions.
pub trait RevisionQueueConfiguration {
    type Storage: Send + Sync;
    fn new_revisions() -> Self::Storage;
    fn as_slice(storage: &Self::Storage) -> &[AtomicRevision];
}

impl<const N: usize> RevisionQueueConfiguration for RevisionArray<N, false> {
    type Storage = [AtomicRevision; N];

    fn new_revisions() -> Self::Storage {
        std::array::from_fn(|_| AtomicRevision::start())
    }

    fn as_slice(storage: &Self::Storage) -> &[AtomicRevision] {
        storage
    }
}

impl<const N: usize> RevisionQueueConfiguration for RevisionArray<N, true> {
    type Storage = Box<[AtomicRevision; N]>;

    fn new_revisions() -> Self::Storage {
        // Collect on the heap to avoid constructing a potentially large array on the stack.
        // Converting the boxed slice to a boxed array reuses the allocation.
        (0..N)
            .map(|_| AtomicRevision::start())
            .collect::<Box<[_]>>()
            .try_into()
            .expect("collected exactly N revisions")
    }

    fn as_slice(storage: &Self::Storage) -> &[AtomicRevision] {
        storage.as_slice()
    }
}

pub const fn history_len(revisions: NonZeroUsize) -> usize {
    if revisions.get() == IMMORTAL.get() {
        0
    } else {
        revisions.get()
    }
}

// Limit the inline history to 64 bytes on 64-bit targets.
pub const fn needs_box(revisions: NonZeroUsize) -> bool {
    history_len(revisions) > 8
}

pub type DefaultRevisions = RevisionArray<DEFAULT_REVISIONS, false>;

/// Keep track of revisions in which interned values were read, to determine staleness.
///
/// An interned value is considered stale if it has not been read in the past `REVS`
/// revisions. However, we only consider revisions in which interned values were actually
/// read, as revisions may be created in bursts.
struct RevisionQueue<R: RevisionQueueConfiguration> {
    lock: Mutex<()>,
    revisions: R::Storage,
}

// `#[salsa::interned(revisions = usize::MAX)]` disables garbage collection.
const IMMORTAL: NonZeroUsize = NonZeroUsize::MAX;

impl<R: RevisionQueueConfiguration> RevisionQueue<R> {
    fn new(capacity: NonZeroUsize) -> Self {
        let queue = Self {
            lock: Mutex::new(()),
            revisions: R::new_revisions(),
        };
        assert_eq!(queue.revisions().len(), history_len(capacity));
        queue
    }

    #[inline]
    fn revisions(&self) -> &[AtomicRevision] {
        R::as_slice(&self.revisions)
    }

    /// Record the given revision as active.
    #[inline]
    fn record(&self, revision: Revision) {
        let revisions = self.revisions();
        debug_assert!(
            !revisions.is_empty(),
            "cannot record revisions when interned garbage collection is disabled"
        );

        // Fast-path: We already recorded this revision.
        if revisions[0].load() >= revision {
            return;
        }

        self.record_cold(revision);
    }

    #[cold]
    fn record_cold(&self, revision: Revision) {
        let _lock = self.lock.lock();
        let revisions = self.revisions();

        // Another thread may have recorded this revision while we waited for the lock.
        if revisions[0].load() >= revision {
            return;
        }

        // Otherwise, update the queue, maintaining sorted order.
        //
        // Note that this should only happen once per revision.
        for i in (1..revisions.len()).rev() {
            revisions[i].store(revisions[i - 1].load());
        }

        revisions[0].store(revision);
    }

    /// Returns `true` if the given revision is old enough to be considered stale.
    #[inline]
    fn is_stale(&self, revision: Revision) -> bool {
        let Some(oldest) = self.revisions().last() else {
            return false;
        };
        let oldest = oldest.load();

        // If we have not recorded `REVS` revisions yet, nothing can be stale.
        if oldest == Revision::start() {
            return false;
        }

        revision < oldest
    }

    /// Returns `true` if the configured number of revisions have been recorded as active,
    /// i.e. enough data has been recorded to start garbage collection.
    #[inline]
    fn is_primed(&self) -> bool {
        self.revisions()
            .last()
            .is_some_and(|oldest| oldest.load() > Revision::start())
    }
}

/// A trait for types that hash and compare like `O`.
pub trait HashEqLike<O> {
    fn eq(&self, data: &O) -> bool;
}

/// The `Lookup` trait is a more flexible variant on [`std::borrow::Borrow`]
/// and [`std::borrow::ToOwned`].
///
/// It is implemented by "some type that can be used as the lookup key for `O`".
/// This means that `self` can be hashed and compared for equality with values
/// of type `O` without actually creating an owned value. It `self` needs to be interned,
/// it can be converted into an equivalent value of type `O`.
///
/// The canonical example is `&str: Lookup<String>`. However, this example
/// alone can be handled by [`std::borrow::Borrow`][]. In our case, we may have
/// multiple keys accumulated into a struct, like `ViewStruct: Lookup<(K1, ...)>`,
/// where `struct ViewStruct<L1: Lookup<K1>...>(K1...)`. The `Borrow` trait
/// requires that `&(K1...)` be convertible to `&ViewStruct` which just isn't
/// possible. `Lookup` instead offers direct `hash` and `eq` methods.
pub trait Lookup<O> {
    fn into_owned(self) -> O;
}

impl<T> Lookup<T> for T {
    fn into_owned(self) -> T {
        self
    }
}

impl<T> HashEqLike<T> for T
where
    T: Hash + Eq,
{
    fn eq(&self, data: &T) -> bool {
        self == data
    }
}

impl<T> HashEqLike<T> for &T
where
    T: Hash + Eq,
{
    fn eq(&self, data: &T) -> bool {
        **self == *data
    }
}

impl<T> HashEqLike<&T> for T
where
    T: Hash + Eq,
{
    fn eq(&self, data: &&T) -> bool {
        *self == **data
    }
}

impl<T> Lookup<T> for &T
where
    T: Clone,
{
    fn into_owned(self) -> T {
        Clone::clone(self)
    }
}

impl<'a, T> HashEqLike<&'a T> for Box<T>
where
    T: ?Sized + Hash + Eq,
    Box<T>: From<&'a T>,
{
    fn eq(&self, data: &&T) -> bool {
        **self == **data
    }
}

impl<'a, T> Lookup<Box<T>> for &'a T
where
    T: ?Sized + Hash + Eq,
    Box<T>: From<&'a T>,
{
    fn into_owned(self) -> Box<T> {
        Box::from(self)
    }
}

impl<'a, T> HashEqLike<&'a T> for Arc<T>
where
    T: ?Sized + Hash + Eq,
    Arc<T>: From<&'a T>,
{
    fn eq(&self, data: &&T) -> bool {
        **self == **data
    }
}

impl<'a, T> Lookup<Arc<T>> for &'a T
where
    T: ?Sized + Hash + Eq,
    Arc<T>: From<&'a T>,
{
    fn into_owned(self) -> Arc<T> {
        Arc::from(self)
    }
}

#[cfg(feature = "triomphe")]
impl<'a, T> HashEqLike<&'a T> for triomphe::Arc<T>
where
    T: ?Sized + Hash + Eq,
    triomphe::Arc<T>: From<&'a T>,
{
    fn eq(&self, data: &&T) -> bool {
        **self == **data
    }
}

#[cfg(feature = "triomphe")]
impl<'a, T> Lookup<triomphe::Arc<T>> for &'a T
where
    T: ?Sized + Hash + Eq,
    triomphe::Arc<T>: From<&'a T>,
{
    fn into_owned(self) -> triomphe::Arc<T> {
        triomphe::Arc::from(self)
    }
}

impl Lookup<String> for &str {
    fn into_owned(self) -> String {
        self.to_owned()
    }
}

#[cfg(feature = "compact_str")]
impl Lookup<compact_str::CompactString> for &str {
    fn into_owned(self) -> compact_str::CompactString {
        compact_str::CompactString::new(self)
    }
}

#[cfg(feature = "compact_str")]
impl HashEqLike<&str> for compact_str::CompactString {
    fn eq(&self, data: &&str) -> bool {
        self == *data
    }
}

#[cfg(feature = "compact_str")]
impl HashEqLike<Cow<'_, str>> for compact_str::CompactString {
    fn eq(&self, data: &Cow<'_, str>) -> bool {
        self.as_str() == data.as_ref()
    }
}

#[cfg(feature = "compact_str")]
impl Lookup<compact_str::CompactString> for Cow<'_, str> {
    fn into_owned(self) -> compact_str::CompactString {
        compact_str::CompactString::new(Cow::into_owned(self))
    }
}

impl HashEqLike<&str> for String {
    fn eq(&self, data: &&str) -> bool {
        self == *data
    }
}

impl<A, T: Hash + Eq + PartialEq<A>> HashEqLike<&[A]> for Vec<T> {
    fn eq(&self, data: &&[A]) -> bool {
        self.len() == data.len() && data.iter().enumerate().all(|(i, a)| &self[i] == a)
    }
}

impl<A: Hash + Eq + PartialEq<T> + Clone + Lookup<T>, T> Lookup<Vec<T>> for &[A] {
    fn into_owned(self) -> Vec<T> {
        self.iter().map(|a| Lookup::into_owned(a.clone())).collect()
    }
}

impl<const N: usize, A, T: Hash + Eq + PartialEq<A>> HashEqLike<[A; N]> for Vec<T> {
    fn eq(&self, data: &[A; N]) -> bool {
        self.len() == data.len() && data.iter().enumerate().all(|(i, a)| &self[i] == a)
    }
}

impl<const N: usize, A: Hash + Eq + PartialEq<T> + Clone + Lookup<T>, T> Lookup<Vec<T>> for [A; N] {
    fn into_owned(self) -> Vec<T> {
        self.into_iter()
            .map(|a| Lookup::into_owned(a.clone()))
            .collect()
    }
}

impl HashEqLike<&Path> for PathBuf {
    fn eq(&self, data: &&Path) -> bool {
        self == data
    }
}

impl Lookup<PathBuf> for &Path {
    fn into_owned(self) -> PathBuf {
        self.to_owned()
    }
}

impl<T: Hash + Eq + Clone> HashEqLike<Cow<'_, T>> for T {
    fn eq(&self, data: &Cow<'_, T>) -> bool {
        self == data.as_ref()
    }
}

impl<T: Clone> Lookup<T> for Cow<'_, T> {
    fn into_owned(self) -> T {
        Cow::into_owned(self)
    }
}

impl HashEqLike<Cow<'_, str>> for String {
    fn eq(&self, data: &Cow<'_, str>) -> bool {
        self.as_str() == data.as_ref()
    }
}

impl Lookup<String> for Cow<'_, str> {
    fn into_owned(self) -> String {
        Cow::into_owned(self)
    }
}

impl HashEqLike<Cow<'_, Path>> for PathBuf {
    fn eq(&self, data: &Cow<'_, Path>) -> bool {
        self.as_path() == data.as_ref()
    }
}

impl Lookup<PathBuf> for Cow<'_, Path> {
    fn into_owned(self) -> PathBuf {
        Cow::into_owned(self)
    }
}

impl<T: Hash + Eq + Clone> HashEqLike<Cow<'_, [T]>> for Box<[T]> {
    fn eq(&self, data: &Cow<'_, [T]>) -> bool {
        self.as_ref() == data.as_ref()
    }
}

impl<T: Clone> Lookup<Box<[T]>> for Cow<'_, [T]> {
    fn into_owned(self) -> Box<[T]> {
        Cow::into_owned(self).into_boxed_slice()
    }
}

impl<T: Hash + Eq + Clone> HashEqLike<Cow<'_, [T]>> for Vec<T> {
    fn eq(&self, data: &Cow<'_, [T]>) -> bool {
        self.as_slice() == data.as_ref()
    }
}

impl<T: Clone> Lookup<Vec<T>> for Cow<'_, [T]> {
    fn into_owned(self) -> Vec<T> {
        Cow::into_owned(self)
    }
}

#[cfg(feature = "persistence")]
mod persistence {
    use std::cell::UnsafeCell;
    use std::fmt;
    use std::hash::BuildHasher;

    use intrusive_collections::LinkedListLink;
    use serde::ser::{SerializeMap, SerializeStruct};
    use serde::{Deserialize, de};

    use super::{AtomicDurability, AtomicRevision, Configuration, IngredientImpl, LruEntry, Value};
    use crate::plumbing::Ingredient;
    use crate::table::Table;
    use crate::table::memo::MemoTable;
    use crate::zalsa::Zalsa;
    use crate::{Durability, Id, Revision};

    pub struct SerializeIngredient<'db, C>
    where
        C: Configuration,
    {
        pub zalsa: &'db Zalsa,
        pub _ingredient: &'db IngredientImpl<C>,
    }

    impl<C> serde::Serialize for SerializeIngredient<'_, C>
    where
        C: Configuration,
    {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let Self { zalsa, .. } = *self;

            // Counting slots does not access shard metadata or interned fields. The exclusive
            // storage access acquired by `SerializeDatabase::new` keeps the count stable.
            let count = zalsa.table().slots_of::<Value<C>>().count();
            let mut map = serializer.serialize_map(Some(count))?;

            for (_, value) in zalsa.table().slots_of::<Value<C>>() {
                // SAFETY: The safety invariant of `Ingredient::serialize` ensures we have exclusive access
                // to the database.
                let id = unsafe { *value.lru.id.get() };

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
            let mut value = serializer.serialize_struct("Value,", 3)?;

            let Value {
                fields,
                lru,
                durability,
                shard: _,
                memos: _,
            } = self;
            let LruEntry {
                link: _,
                id: _,
                last_interned_at,
            } = lru;

            // SAFETY: The safety invariant of `Ingredient::serialize` ensures we have exclusive access
            // to the database.
            let fields = unsafe { &*fields.get() };

            let durability = durability.load();
            let last_interned_at = last_interned_at.load();

            value.serialize_field("durability", &durability)?;
            value.serialize_field("last_interned_at", &last_interned_at)?;
            value.serialize_field("fields", &SerializeFields::<C>(fields))?;

            value.end()
        }
    }

    struct SerializeFields<'db, C: Configuration>(&'db C::Fields<'static>);

    impl<C> serde::Serialize for SerializeFields<'_, C>
    where
        C: Configuration,
    {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            C::serialize(IngredientImpl::<C>::from_internal_data(self.0), serializer)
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

                // Determine the value shard.
                let hash = ingredient.hasher.hash_one(&value.fields.0);
                let shard_index = ingredient.shard(hash);

                // SAFETY: `shard_index` is guaranteed to be in-bounds for `self.shards`.
                let shard = unsafe { &mut *ingredient.shards.get_unchecked(shard_index).lock() };

                let value = Value::<C> {
                    shard: u16::try_from(shard_index).expect("shard index must fit in u16"),
                    lru: LruEntry {
                        link: LinkedListLink::new(),
                        id: UnsafeCell::new(id),
                        last_interned_at: AtomicRevision::new(value.last_interned_at),
                    },
                    fields: UnsafeCell::new(value.fields.0),
                    memos: UnsafeCell::new(MemoTable::default()),
                    durability: AtomicDurability::new(value.durability),
                };

                // Force initialize the relevant page.
                table.force_page::<Value<C>>(
                    page_idx,
                    ingredient.ingredient_index(),
                    ingredient.memo_table_types(),
                );

                // Initialize the slot.
                //
                // SAFETY: We have exclusive access to the table and insert
                // immediately after selecting the slot.
                let (allocated_id, value) = unsafe {
                    table
                        .page(page_idx)
                        .next_slot(page_idx)
                        .unwrap_or_else(|| panic!("serialized an invalid `Id`: {id:?}"))
                        .insert(value)
                };

                assert_eq!(
                    allocated_id.index(),
                    id.index(),
                    "values are serialized in allocation order"
                );

                // Insert the newly allocated value into our ingredient.
                //
                // SAFETY: We hold this ingredient's shard lock, and `value` is the live, stable
                // value that we just allocated in that shard.
                unsafe { ingredient.insert_value(shard, hash, value) };
            }

            Ok(())
        }
    }

    #[derive(Deserialize)]
    #[serde(rename = "Value")]
    pub struct DeserializeValue<C: Configuration> {
        durability: Durability,
        last_interned_at: Revision,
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

#[cfg(all(not(feature = "shuttle"), target_pointer_width = "64"))]
mod _static_assertions {
    use std::mem;

    use super::{Configuration, DefaultRevisions, IngredientImpl, LruEntry, Value, Zalsa};
    use crate::{Id, plumbing};

    const _: [(); mem::size_of::<LruEntry>()] = [(); mem::size_of::<[usize; 4]>()];

    const _: [(); mem::size_of::<Value<DummyConfiguration>>()] = [(); mem::size_of::<[usize; 6]>()];

    struct DummyConfiguration;

    // SAFETY: The fields are `[u8; 1]` for every database lifetime.
    unsafe impl Configuration for DummyConfiguration {
        const LOCATION: crate::ingredient::Location =
            crate::ingredient::Location { file: "", line: 0 };
        const DEBUG_NAME: &'static str = "";
        const PERSIST: bool = false;

        type Revisions = DefaultRevisions;
        type Fields<'db> = [u8; 1];
        type Struct<'db> = Id;

        fn ingredient(_: &Zalsa) -> &IngredientImpl<Self> {
            unreachable!("layout checks never intern values")
        }

        fn serialize<S>(_: &Self::Fields<'_>, _: S) -> Result<S::Ok, S::Error>
        where
            S: plumbing::serde::Serializer,
        {
            unimplemented!()
        }

        fn deserialize<'de, D>(_: D) -> Result<Self::Fields<'static>, D::Error>
        where
            D: plumbing::serde::Deserializer<'de>,
        {
            unimplemented!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_indices_fit_in_u16() {
        assert_eq!(shard_count(3), 16);
        assert_eq!(shard_count(16_384), 65_536);
        assert_eq!(shard_count(16_385), 65_536);
        assert_eq!(shard_count(usize::MAX), 65_536);
    }

    fn queue<const N: usize, const BOXED: bool>() -> RevisionQueue<RevisionArray<N, BOXED>>
    where
        RevisionArray<N, BOXED>: RevisionQueueConfiguration,
    {
        let capacity = NonZeroUsize::new(N).unwrap();
        assert_eq!(needs_box(capacity), BOXED);
        RevisionQueue::new(capacity)
    }

    #[test]
    #[cfg(not(feature = "shuttle"))]
    fn final_generation_stays_in_key_map_but_out_of_lru() {
        use crate::storage::HasStorage;
        use crate::zalsa::{HasJar, ZalsaDatabase};

        struct Name;

        // SAFETY: The fields are an owned u32 for every database lifetime.
        // `names` looks up the interner in the supplied storage.
        unsafe impl Configuration for Name {
            const LOCATION: crate::ingredient::Location = crate::ingredient::Location {
                file: file!(),
                line: line!(),
            };
            const DEBUG_NAME: &'static str = "Name";
            const PERSIST: bool = false;
            const REVISIONS: NonZeroUsize = NonZeroUsize::MIN;

            type Revisions = RevisionArray<1, false>;
            type Fields<'db> = u32;
            type Struct<'db> = Id;

            fn ingredient(db: &Zalsa) -> &IngredientImpl<Self> {
                names(db)
            }
        }

        impl HasJar for Name {
            type Jar = JarImpl<Self>;
            const KIND: JarKind = JarKind::Struct;
        }

        // Keep the same ingredient layout as the other unit tests.
        crate::zalsa::register_jar! { crate::zalsa::ErasedJar::erase::<Name>() }

        fn names(db: &Zalsa) -> &IngredientImpl<Name> {
            db.lookup_ingredient(db.lookup_jar_by_type::<JarImpl<Name>>())
                .assert_type()
        }

        let mut db = crate::DatabaseImpl::new();
        *db.storage_mut() = crate::Storage::builder().ingredient::<Name>().build();
        let query = DatabaseKeyIndex::new(names(db.zalsa()).ingredient_index(), Id::from_bits(1));
        let intern = |db: &crate::DatabaseImpl, key: u32, durability: Durability| {
            let zalsas = db.zalsas();
            let (zalsa, local) = zalsas.into_tuple();
            let _frame = local.push_query(query);
            if durability == Durability::LOW {
                local.report_untracked_read(zalsa.current_revision());
            }
            super::intern_id::<Name, _>(zalsas, key)
        };

        // Choose two keys in the same shard so they can reuse a slot.
        let shard = |key: u32| names(db.zalsa()).shard(FxBuildHasher.hash_one(key));
        let shard_index = shard(0);
        let other = (1..).find(|&key| shard(key) == shard_index).unwrap();

        // Start one reuse short of exhaustion.
        let first = intern(&db, 0, Durability::LOW);
        {
            let _guard = names(db.zalsa()).shards[shard_index].lock();
            let value = db.zalsa().table().get::<Value<Name>>(first);
            // SAFETY: We hold the shard lock, and no other query has used the slot.
            unsafe { *value.lru.id.get() = first.with_generation(u32::MAX - 1) };
        }

        db.zalsa_mut().into_inner().new_revision();
        let last = intern(&db, other, Durability::LOW);
        assert_eq!(last, first.with_generation(u32::MAX));
        assert!(names(db.zalsa()).shards[shard_index].lock().lru.is_empty());

        db.zalsa_mut().into_inner().new_revision();
        assert_ne!(intern(&db, 0, Durability::LOW).index(), first.index());
        assert_eq!(intern(&db, other, Durability::LOW), last);

        // A higher-durability hit in the same revision must not unlink the slot either.
        assert_eq!(intern(&db, other, Durability::MAX), last);
    }

    #[test]
    fn revision_queue_records_each_revision_once() {
        let queue = queue::<2, false>();
        let revision = Revision::start().next();

        // Simulate two threads that both passed the fast-path check before taking the lock.
        queue.record_cold(revision);
        queue.record_cold(revision);

        assert_eq!(queue.revisions[0].load(), revision);
        assert_eq!(queue.revisions[1].load(), Revision::start());
    }

    #[test]
    fn only_active_revisions_advance_the_cutoff() {
        fn check<const N: usize, const BOXED: bool>()
        where
            RevisionArray<N, BOXED>: RevisionQueueConfiguration,
        {
            let queue = queue::<N, BOXED>();
            assert!(!queue.is_primed());
            for i in 1..=N * 2 {
                let revision = Revision::from(i * 5);
                queue.record(revision);
                queue.record(revision);

                assert_eq!(queue.is_primed(), i >= N);
                if i < N {
                    assert!(!queue.is_stale(Revision::start()));
                } else {
                    let cutoff = (i + 1 - N) * 5;
                    assert!(queue.is_stale(Revision::from(cutoff - 1)));
                    assert!(!queue.is_stale(Revision::from(cutoff)));
                }
            }
        }

        check::<1, false>();
        check::<3, false>();
        check::<8, false>();
        check::<9, true>();
    }
}
