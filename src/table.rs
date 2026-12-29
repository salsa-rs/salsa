use std::alloc::Layout;
use std::any::{Any, TypeId};
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};
use std::slice;

use memo::MemoTable;
use rustc_hash::FxHashMap;

use crate::sync::Mutex;
use crate::sync::atomic::{AtomicU32, Ordering};
use crate::table::memo::{MemoTableTypes, MemoTableWithTypes, MemoTableWithTypesMut};
use crate::{Id, IngredientIndex, Revision};

pub(crate) mod memo;

const PAGE_LEN_BITS: usize = 7;
const PAGE_LEN_MASK: usize = PAGE_LEN - 1;
const PAGE_LEN: usize = 1 << PAGE_LEN_BITS;
const _: () = assert!(PAGE_LEN <= u32::MAX as usize);
const MAX_PAGES: usize = Id::MAX_USIZE / PAGE_LEN;

/// A typed [`Page`] view.
pub(crate) struct PageView<'p, T: Slot>(&'p Page, PhantomData<&'p T>);

pub struct Table {
    pages: boxcar::Vec<Page>,
    /// Map from ingredient to non-full pages that are up for grabs
    non_full_pages: Mutex<FxHashMap<IngredientIndex, Vec<PageIndex>>>,
}

/// # Safety
///
/// Implementors of this trait need to make sure that their type is unique with respect to
/// their owning ingredient as the allocation strategy relies on this.
pub unsafe trait Slot: Any + Send + Sync {
    /// Return a pointer to the [`MemoTable`] for `slot`.
    ///
    /// The caller may borrow the memo table as `&MemoTable` for the lifetime
    /// of the database borrow in `current_revision`.
    ///
    /// # Safety
    ///
    /// `slot` must point to an initialized slot of this type in a live database.
    /// `current_revision` must be that database's current revision.
    unsafe fn memos(slot: *const Self, current_revision: Revision) -> *const MemoTable;

    /// Return a pointer to the [`MemoTable`] without borrowing the whole slot.
    ///
    /// If `slot` permits writes to the memo table, the returned pointer must too.
    ///
    /// # Safety
    ///
    /// `slot` must be initialized and remain alive without reuse or destruction of its memo
    /// storage for the entire lifetime of any references obtained through the returned pointer.
    unsafe fn memos_unchecked(slot: *const Self) -> *const MemoTable;
}

/// A slot that can be borrowed directly from a shared [`Table`].
///
/// # Safety
///
/// It must be sound to borrow any initialized slot of this type as `&Self`
/// for the lifetime of the table borrow. Any mutation during that time must
/// use interior mutability.
pub(crate) unsafe trait SharedSlot: Slot {}

struct SlotVTable {
    layout: Layout,
    /// Caller supplies an initialized slot of the page's type and its current revision.
    memos: unsafe fn(*const (), Revision) -> *const MemoTable,
    /// Caller also prevents reuse for the lifetime of the returned memo references.
    memos_unchecked: unsafe fn(*const ()) -> *const MemoTable,
    /// The type name of what is stored as entries in data.
    type_name: fn() -> &'static str,
    /// A drop impl to call when the own page drops
    /// SAFETY: The caller is required to supply a valid pointer to a `Box<PageDataEntry<T>>`, and
    /// the correct initialized length and memo types.
    drop_impl: unsafe fn(data: *mut (), initialized: usize, memo_types: &MemoTableTypes),
}

impl SlotVTable {
    const fn of<T: Slot>() -> &'static Self {
        const {
            &Self {
                drop_impl: |data, initialized, memo_types| {
                    // SAFETY: The caller is required to provide a valid data pointer.
                    let data = unsafe { Box::from_raw(data.cast::<PageData<T>>()) };
                    for i in 0..initialized {
                        let item = data[i].get().cast::<T>();
                        // SAFETY: The caller provides the initialized length and exclusive
                        // access to the page and its memo tables during destruction.
                        unsafe {
                            let memos = &mut *T::memos_unchecked(item).cast_mut();
                            memo_types.attach_memos_mut(memos).drop();
                            ptr::drop_in_place(item);
                        }
                    }
                },
                layout: Layout::new::<T>(),
                type_name: std::any::type_name::<T>,
                // SAFETY: The page installs these callbacks for slots of type T.
                // The caller supplies an initialized slot and its current revision.
                memos: |slot, revision| unsafe { T::memos(slot.cast(), revision) },
                // SAFETY: The caller keeps the initialized slot alive without reuse.
                memos_unchecked: |slot| unsafe { T::memos_unchecked(slot.cast()) },
            }
        }
    }
}

type PageDataEntry<T> = UnsafeCell<MaybeUninit<T>>;
type PageData<T> = [PageDataEntry<T>; PAGE_LEN];

struct Page {
    /// The ingredient for elements on this page.
    ingredient: IngredientIndex,

    /// Number of elements of `data` that are initialized.
    allocated: AtomicU32,

    /// The potentially uninitialized data of this page. As we initialize new entries, we increment `allocated`.
    /// This is a box allocated `PageData<SlotType>`
    data: NonNull<()>,

    /// A vtable for the slot type stored in this page.
    slot_vtable: &'static SlotVTable,
    /// The type id of what is stored as entries in data.
    // FIXME: Move this into SlotVTable once const stable
    slot_type_id: TypeId,

    memo_types: MemoTableTypes,
}

// SAFETY: `Page` is `Send` as we make sure to only ever store `Slot` types in it which
// requires `Send`.`
unsafe impl Send for Page /* where for<M: Memo> M: Send */ {}
// SAFETY: `Page` is `Sync` as we make sure to only ever store `Slot` types in it which
// requires `Sync`.`
unsafe impl Sync for Page /* where for<M: Memo> M: Sync */ {}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PageIndex(usize);

impl PageIndex {
    #[inline]
    fn new(idx: usize) -> Self {
        debug_assert!(idx < MAX_PAGES);
        Self(idx)
    }

    #[allow(dead_code)]
    pub fn as_usize(&self) -> usize {
        self.0
    }
}

#[derive(Copy, Clone, Debug)]
pub struct SlotIndex(usize);

impl SlotIndex {
    #[inline]
    fn new(idx: usize) -> Self {
        debug_assert!(idx < PAGE_LEN);
        Self(idx)
    }
}

impl Default for Table {
    fn default() -> Self {
        Self {
            pages: boxcar::Vec::new(),
            non_full_pages: Default::default(),
        }
    }
}

impl Table {
    /// Returns the [`IngredientIndex`] for an [`Id`].
    #[inline]
    pub fn ingredient_index(&self, id: Id) -> IngredientIndex {
        let (page_idx, _) = split_id(id);
        self.pages[page_idx.0].ingredient
    }

    /// Get a reference to the data for `id`, which must have been allocated from this table with type `T`.
    ///
    /// # Panics
    ///
    /// If `id` is out of bounds or the slot does not have type `T`.
    pub(crate) fn get<T: SharedSlot>(&self, id: Id) -> &T {
        self.get_with_ingredient_index(id).1
    }

    /// Returns the owning ingredient index together with the result of [`Self::get`].
    #[inline]
    pub(crate) fn get_with_ingredient_index<T: SharedSlot>(&self, id: Id) -> (IngredientIndex, &T) {
        let (ingredient, slot) = self.get_raw_with_ingredient_index::<T>(id);
        // SAFETY: The lookup checks that the slot is initialized and has type `T`.
        // `SharedSlot` allows us to borrow it for the lifetime of the table borrow.
        (ingredient, unsafe { &*slot })
    }

    /// Get a raw pointer to the data for `id`, which must have been allocated from this table.
    ///
    /// # Panics
    ///
    /// If `id` is out of bounds or the slot does not have type `T`.
    pub(crate) fn get_raw<T: Slot>(&self, id: Id) -> *mut T {
        self.get_raw_with_ingredient_index(id).1
    }

    /// Returns the owning ingredient index together with the result of [`Self::get_raw`].
    #[inline]
    pub(crate) fn get_raw_with_ingredient_index<T: Slot>(
        &self,
        id: Id,
    ) -> (IngredientIndex, *mut T) {
        let (page, slot) = split_id(id);
        let page_ref = self.page::<T>(page);
        (page_ref.0.ingredient, page_ref.get_raw(slot))
    }

    /// Returns the number of pages that have been allocated.
    pub fn page_count(&self) -> usize {
        self.pages.count()
    }

    #[cfg(feature = "salsa_unstable")]
    pub(crate) fn page_capacity(&self) -> usize {
        PAGE_LEN
    }

    #[cfg(feature = "salsa_unstable")]
    pub(crate) fn page_infos(&self) -> FxHashMap<IngredientIndex, crate::database::PageInfo> {
        let mut page_fills: FxHashMap<IngredientIndex, Vec<usize>> = FxHashMap::default();

        for (_, page) in self.pages.iter() {
            let fill = page.allocated.load(Ordering::Acquire) as usize;
            if fill > 0 {
                page_fills.entry(page.ingredient).or_default().push(fill);
            }
        }

        page_fills
            .into_iter()
            .filter_map(|(ingredient, fills)| {
                crate::database::PageInfo::from_page_fills(PAGE_LEN, fills)
                    .map(|page_info| (ingredient, page_info))
            })
            .collect()
    }

    /// Gets a reference to the page which has slots of type `T`
    ///
    /// # Panics
    ///
    /// If `page` is out of bounds or the type `T` is incorrect.
    #[inline]
    pub(crate) fn page<T: Slot>(&self, page: PageIndex) -> PageView<'_, T> {
        self.pages[page.0].assert_type::<T>()
    }

    /// Force initialize the page at the given index.
    ///
    /// If the page at the provided index was created using `push_uninit_page`, it
    /// will be initialized using the provided ingredient data.
    ///
    /// Otherwise, the page will be allocated.
    ///
    /// # Panics
    ///
    /// If `page` is out of bounds or the type `T` is incorrect.
    #[inline]
    #[allow(dead_code)]
    pub(crate) fn force_page<T: Slot>(
        &mut self,
        page_idx: PageIndex,
        ingredient: IngredientIndex,
        memo_types: &MemoTableTypes,
    ) {
        let page = self.pages.get_mut(page_idx.0);

        match page {
            Some(page) => {
                // Initialize the page if was created using `push_uninit_page`.
                if page.slot_type_id == TypeId::of::<DummySlot>() {
                    *page = Page::new::<T>(ingredient, memo_types.shared());
                }

                // Ensure the page has the correct type.
                page.assert_type::<T>();
            }

            None => {
                // Create dummy pages until we reach the page we want.
                while self.page_count() < page_idx.as_usize() {
                    // We make sure not to claim any intermediary pages for ourselves, as they may
                    // be required by a different ingredient when it is deserialized.
                    self.push_uninit_page();
                }

                let allocated_idx = self.push_page::<T>(ingredient, memo_types.shared());
                assert_eq!(
                    allocated_idx, page_idx,
                    "allocated index does not match requested index"
                );
            }
        };
    }

    /// Allocate a new page for the given ingredient and with slots of type `T`
    #[inline]
    pub(crate) fn push_page<T: Slot>(
        &self,
        ingredient: IngredientIndex,
        memo_types: MemoTableTypes,
    ) -> PageIndex {
        PageIndex::new(self.pages.push(Page::new::<T>(ingredient, memo_types)))
    }

    /// Allocate an uninitialized page.
    #[inline]
    #[allow(dead_code)]
    pub(crate) fn push_uninit_page(&self) -> PageIndex {
        // Note that `DummySlot` is a ZST, so the memory wasted by any pages of ingredients
        // that were not serialized should be negligible.
        PageIndex::new(self.pages.push(Page::new::<DummySlot>(
            IngredientIndex::new(0),
            MemoTableTypes::default(),
        )))
    }

    /// Get the memo table associated with `id` for the concrete type `T`.
    ///
    /// # Safety
    ///
    /// The database owning this table must stay at `current_revision` for the
    /// lifetime of the returned borrow.
    ///
    /// # Panics
    ///
    /// If `page` is out of bounds or the type `T` is incorrect.
    #[inline]
    pub(crate) unsafe fn memos<T: Slot>(
        &self,
        id: Id,
        current_revision: Revision,
    ) -> MemoTableWithTypes<'_> {
        let (page, slot) = split_id(id);
        let page = self.page::<T>(page);
        let slot = page.get_raw(slot);

        // SAFETY: The page type and bounds checks give us an initialized slot of
        // type `T`. The caller supplies the current revision for this table.
        let memos = unsafe { &*T::memos(slot, current_revision) };

        // SAFETY: The `Page` keeps the correct memo types.
        unsafe { page.0.memo_types.attach_memos(memos) }
    }

    /// Get the owning ingredient and memo table associated with `id`.
    ///
    /// Unlike `Table::memos`, this does not require a concrete type, and instead uses dynamic
    /// dispatch.
    ///
    /// # Safety
    ///
    /// The database owning this table must stay at `current_revision` for the
    /// lifetime of the returned borrow.
    pub(crate) unsafe fn dyn_memos(
        &self,
        id: Id,
        current_revision: Revision,
    ) -> (IngredientIndex, MemoTableWithTypes<'_>) {
        let (page, slot) = split_id(id);
        let page = &self.pages[page.0];
        // SAFETY: The page checks initialization and supplies the matching vtable.
        // The caller supplies the current revision for this table.
        let memos = unsafe { &*(page.slot_vtable.memos)(page.get(slot), current_revision) };
        // SAFETY: The `Page` keeps the correct memo types.
        let memos = unsafe { page.memo_types.attach_memos(memos) };
        (page.ingredient, memos)
    }

    /// Get the owning ingredient and memo table without validating or locking its slot.
    ///
    /// # Safety
    ///
    /// The slot must remain alive without reuse or destruction of its memo storage for the
    /// entire lifetime of the returned table and any references obtained from it.
    pub(crate) unsafe fn dyn_memos_unchecked(
        &self,
        id: Id,
    ) -> (IngredientIndex, MemoTableWithTypes<'_>) {
        let (page, slot) = split_id(id);
        let page = &self.pages[page.0];
        // SAFETY: `Page::get` checks initialization, and the caller prevents reuse and destruction.
        let memos = unsafe { &*(page.slot_vtable.memos_unchecked)(page.get(slot)) };
        // SAFETY: The `Page` keeps the correct memo types.
        let memos = unsafe { page.memo_types.attach_memos(memos) };
        (page.ingredient, memos)
    }

    /// Get the ingredient index and memo table associated with `id`.
    pub(crate) fn ingredient_and_memos_mut(
        &mut self,
        id: Id,
    ) -> (IngredientIndex, MemoTableWithTypesMut<'_>) {
        let (page, slot) = split_id(id);
        let page_index = page.0;
        let page = self
            .pages
            .get_mut(page_index)
            .unwrap_or_else(|| panic!("index `{page_index}` is uninitialized"));
        let ingredient = page.ingredient;
        // Borrow only the memos so pointers retained by the interner stay valid.
        // SAFETY: `Page::get` checks initialization, and we have exclusive
        // access to the table for the duration of the mutable borrow.
        let memos = unsafe { &mut *(page.slot_vtable.memos_unchecked)(page.get(slot)).cast_mut() };
        // SAFETY: The `Page` keeps the correct memo types.
        (ingredient, unsafe {
            page.memo_types.attach_memos_mut(memos)
        })
    }

    /// Visit initialized slots of type `T` without borrowing fields that may be changing.
    pub(crate) fn raw_slots_of<T: Slot>(&self) -> impl Iterator<Item = (Id, *const T)> + '_ {
        ErasedSlots {
            pages: self.pages.iter(),
            current_page: None,
            slot_type_id: TypeId::of::<T>(),
        }
        .map(|(id, slot)| (id, slot.cast::<T>().cast_const()))
    }

    pub(crate) fn slots_of<T: SharedSlot>(&self) -> impl Iterator<Item = (Id, &T)> + '_ {
        self.raw_slots_of::<T>().map(|(id, slot)| {
            // SAFETY: `ErasedSlots` only visits pages whose `TypeId` matches `T` and only returns
            // pointers to initialized slots. `SharedSlot` permits sharing them for the lifetime
            // of the table borrow.
            (id, unsafe { &*slot })
        })
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn fetch_or_push_page<T: Slot>(
        &self,
        ingredient: IngredientIndex,
        memo_types: impl FnOnce() -> MemoTableTypes,
    ) -> PageIndex {
        if let Some(page) = self.take_non_full_page(ingredient) {
            return page;
        }

        self.push_page::<T>(ingredient, memo_types())
    }

    fn take_non_full_page(&self, ingredient: IngredientIndex) -> Option<PageIndex> {
        self.non_full_pages
            .lock()
            .get_mut(&ingredient)
            .and_then(Vec::pop)
    }

    pub(crate) fn record_unfilled_page(&self, ingredient: IngredientIndex, page: PageIndex) {
        self.non_full_pages
            .lock()
            .entry(ingredient)
            .or_default()
            .push(page);
    }
}

struct ErasedSlots<'db> {
    pages: boxcar::vec::Iter<'db, Page>,
    current_page: Option<(PageIndex, &'db Page, std::ops::Range<usize>)>,
    slot_type_id: TypeId,
}

impl Iterator for ErasedSlots<'_> {
    type Item = (Id, *mut ());

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((page_index, page, slots)) = &mut self.current_page
                && let Some(slot_index) = slots.next()
            {
                let slot_index = SlotIndex::new(slot_index);
                let id = make_id(*page_index, slot_index);

                // SAFETY: `slot_index` is below the initialized length captured when the page
                // became current, so the resulting pointer is within the page allocation.
                let slot = unsafe {
                    page.data
                        .as_ptr()
                        .byte_add(slot_index.0 * page.slot_vtable.layout.size())
                };

                return Some((id, slot));
            }

            self.current_page = self.pages.find_map(|(page_index, page)| {
                (page.slot_type_id == self.slot_type_id).then(|| {
                    (
                        PageIndex::new(page_index),
                        page,
                        0..page.allocated.load(Ordering::Acquire) as usize,
                    )
                })
            });
            self.current_page.as_ref()?;
        }
    }
}

impl<'db, T: Slot> PageView<'db, T> {
    /// Return a pointer to the requested slot without borrowing any values on the page.
    #[inline]
    fn get_raw(&self, slot: SlotIndex) -> *mut T {
        let len = self.0.allocated.load(Ordering::Acquire) as usize;
        let data = self.0.data.cast::<PageDataEntry<T>>();
        // SAFETY: The page contains `len` initialized entries of the checked type.
        // Slicing the `UnsafeCell`s leaves their contents unborrowed. Creating
        // a `&[T]` would conflict with mutable borrows of neighboring slots.
        let entries = unsafe { slice::from_raw_parts(data.as_ptr(), len) };
        entries[slot.0].get().cast()
    }

    /// Locate the next unpublished slot, if the page has space.
    /// This does not reserve the slot. Repeated calls return the same slot
    /// until a value is inserted.
    #[inline]
    pub(crate) fn next_slot(self, page: PageIndex) -> Option<UninitSlot<'db, T>> {
        let index = self.0.allocated.load(Ordering::Acquire) as usize;
        if index >= PAGE_LEN {
            return None;
        }

        Some(UninitSlot {
            page: self,
            id: make_id(page, SlotIndex::new(index)),
        })
    }
}

/// A slot that was vacant when the page was inspected.
pub(crate) struct UninitSlot<'db, T: Slot> {
    page: PageView<'db, T>,
    id: Id,
}

impl<'db, T: Slot> UninitSlot<'db, T> {
    pub(crate) fn id(&self) -> Id {
        self.id
    }

    /// Initialize the slot and publish it to readers.
    ///
    /// # Safety
    ///
    /// The caller must be the only writer to this page from the call to
    /// [`PageView::next_slot`] until this method returns. No slots may have
    /// been inserted into this page since that call.
    #[inline]
    pub(crate) unsafe fn insert(self, value: T) -> (Id, &'db T) {
        let page = self.page.0;
        let (_, index) = split_id(self.id);
        let data = page.data.cast::<PageDataEntry<T>>();
        // SAFETY: `next_slot` checked the index. The caller has kept the slot
        // unpublished and has exclusive write access to it.
        let value = unsafe {
            let slot = UnsafeCell::raw_get(data.as_ptr().add(index.0)).cast::<T>();
            slot.write(value);
            // Derive `&T` directly from the page pointer. Writes through that
            // pointer to `UnsafeCell` fields can invalidate a reborrow of the
            // `&mut T` returned by `MaybeUninit::write`.
            &*slot
        };
        page.allocated
            .store((index.0 + 1) as u32, Ordering::Release);
        (self.id, value)
    }
}

impl Page {
    #[inline]
    fn new<T: Slot>(ingredient: IngredientIndex, memo_types: MemoTableTypes) -> Self {
        #[cfg(not(feature = "shuttle"))]
        let data: Box<PageData<T>> =
            Box::new([const { UnsafeCell::new(MaybeUninit::uninit()) }; PAGE_LEN]);

        // Avoid stack overflows when using larger Shuttle types.
        #[cfg(feature = "shuttle")]
        let data: Box<PageData<T>> = (0..PAGE_LEN)
            .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
            .collect::<Box<[_]>>()
            .try_into()
            .expect("collected exactly PAGE_LEN entries");

        Self {
            ingredient,
            memo_types,
            slot_vtable: SlotVTable::of::<T>(),
            slot_type_id: TypeId::of::<T>(),
            allocated: AtomicU32::new(0),
            data: NonNull::from(Box::leak(data)).cast::<()>(),
        }
    }

    /// Retrieves the pointer for the given slot.
    ///
    /// # Panics
    ///
    /// If slot is out of bounds
    fn get(&self, slot: SlotIndex) -> *mut () {
        let len = self.allocated.load(Ordering::Acquire) as usize;
        assert!(
            slot.0 < len,
            "out of bounds access `{slot:?}` (maximum slot `{len}`)"
        );

        // SAFETY: We have checked that the resulting pointer will be within bounds.
        unsafe {
            self.data
                .as_ptr()
                .byte_add(slot.0 * self.slot_vtable.layout.size())
        }
    }

    #[inline]
    fn assert_type<T: Slot>(&self) -> PageView<'_, T> {
        if self.slot_type_id != TypeId::of::<T>() {
            type_assert_failed::<T>(self);
        }

        PageView(self, PhantomData)
    }
}

/// This function is explicitly outlined to avoid debug machinery in the hot-path.
#[cold]
#[inline(never)]
fn type_assert_failed<T: 'static>(page: &Page) -> ! {
    panic!(
        "page has slot type `{:?}` but `{:?}` was expected",
        (page.slot_vtable.type_name)(),
        std::any::type_name::<T>(),
    )
}

impl Drop for Page {
    fn drop(&mut self) {
        let len = *self.allocated.get_mut() as usize;
        // SAFETY: We supply the data pointer and the initialized length
        unsafe { (self.slot_vtable.drop_impl)(self.data.as_ptr(), len, &self.memo_types) };
    }
}

/// A placeholder type representing the slots of an uninitialized `Page`.
struct DummySlot;

// SAFETY: The `DummySlot type is private.
unsafe impl Slot for DummySlot {
    unsafe fn memos(_: *const Self, _: Revision) -> *const MemoTable {
        unreachable!()
    }

    unsafe fn memos_unchecked(_: *const Self) -> *const MemoTable {
        unreachable!()
    }
}

#[inline]
fn make_id(page: PageIndex, slot: SlotIndex) -> Id {
    // Check before narrowing and shifting so an exhausted page index cannot wrap.
    assert!(page.0 < MAX_PAGES, "Salsa page limit exceeded");
    let page = page.0 as u32;
    let slot = slot.0 as u32;
    Id::from_index((page << PAGE_LEN_BITS) | slot)
}

#[inline]
pub fn split_id(id: Id) -> (PageIndex, SlotIndex) {
    let index = id.index() as usize;
    let slot = index & PAGE_LEN_MASK;
    let page = index >> PAGE_LEN_BITS;
    (PageIndex::new(page), SlotIndex::new(slot))
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn a_vacant_slot_excludes_other_reservations() {
    use crate::zalsa::ZalsaDatabase;
    use crate::zalsa_local::ZalsaLocal;

    let db = crate::DatabaseImpl::default();
    let table = db.zalsa().table();
    let index = IngredientIndex::new(0);
    table.record_unfilled_page(index, table.push_uninit_page());
    let reserve = || ZalsaLocal::vacant_slot::<DummySlot>(db.zalsas(), index);

    // A nested reservation must not claim the same unpublished slot.
    let entry = reserve();
    assert!(std::panic::catch_unwind(reserve).is_err());
    let id = entry.id();
    drop(entry);

    // Dropping the reservation leaves the cached slot available.
    let cached = reserve();
    assert_eq!(cached.id(), id);
    assert!(std::panic::catch_unwind(reserve).is_err());
}
