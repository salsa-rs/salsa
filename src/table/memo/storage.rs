//! Stores the memos attached to one Salsa struct instance.
//!
//! Suppose the tracked functions `parse` and `line_count` have memo indices
//! 3 and 5 for the Salsa struct type `File`. Each file has its own memo
//! table. After `parse(db, file)`, the table can store the memo pointer
//! and index 3 inline. If either doesn't fit, it uses a pointer array.
//!
//! When `line_count(db, file)` also stores a memo, Salsa needs the array.
//! If the `parse` pointer was inline, Salsa copies it to entry 3 and puts
//! the `line_count` pointer in entry 5. This promotion preserves the
//! address of the boxed `parse` memo so readers can keep borrowing it.
//!
//! Clearing the table requires exclusive access and transfers ownership
//! of each boxed memo to the caller.

use std::mem;
use std::ptr::{self, NonNull};

use super::{DummyMemo, Memo, MemoEntry, MemoTableWithTypes, MemoTableWithTypesMut};
use crate::sync::atomic::{AtomicPtr, Ordering};
use crate::zalsa::MemoIngredientIndex;

#[derive(Default)]
pub(super) struct MemoEntries {
    /// A null pointer means the table is empty. A non-null pointer with bit 0
    /// clear points to an array with one entry per registered memo index. Array
    /// pointers are at least two-byte aligned, so bit 0 is always clear.
    ///
    /// With bit 0 set, the pointer encodes a boxed memo's address and memo index.
    /// The most significant bits are on the left.
    ///
    /// ```text
    /// 64-bit  [ address bits 55..0 ][ index bits 6..0 ][ 1 ]
    /// 32-bit  [ address bits 31..4 ][ index bits 2..0 ][ 1 ]
    /// ```
    ///
    /// On 64-bit targets the index must be at most 127 and the memo pointer's
    /// top byte must be zero. Heap pointers on [x86-64 Linux] and
    /// [x64 Windows] normally have a zero top byte because user-space
    /// addresses fit in 56 bits.
    ///
    /// [AArch64 Linux] allows a tag in the top byte. [Android] uses this
    /// for heap pointers on supported devices. [Apple's hardware memory tagging]
    /// also uses high pointer bits when enabled.
    ///
    /// On 32-bit targets the index must be at most 7 and the pointer must
    /// be 16-byte aligned so its low four bits are zero.
    ///
    /// We check each pointer and index before encoding them. If either
    /// doesn't fit, the array stores the original pointer, including any tag.
    ///
    /// For example, index 3 and address `0x1230` encode as `0x123007` on
    /// 64-bit and `0x1237` on 32-bit.
    ///
    /// [x86-64 Linux]: https://docs.kernel.org/arch/x86/x86_64/5level-paging.html#user-space-and-large-virtual-address-space
    /// [x64 Windows]: https://learn.microsoft.com/en-us/windows-hardware/drivers/gettingstarted/virtual-address-spaces
    /// [AArch64 Linux]: https://docs.kernel.org/arch/arm64/tagged-pointers.html
    /// [Android]: https://source.android.com/docs/security/test/tagged-pointers
    /// [Apple's hardware memory tagging]: https://developer.apple.com/videos/play/meet-with-apple/206/
    storage_ptr: AtomicPtr<MemoEntry>,
}

impl MemoTableWithTypes<'_> {
    #[inline]
    pub(super) fn entries(&self) -> Entries<'_> {
        let storage_ptr = self.memos.entries.storage_ptr.load(Ordering::Acquire);

        if storage_ptr.is_null() {
            Entries::Empty
        } else if let Some(inline) = InlineMemo::from_storage_ptr(storage_ptr) {
            Entries::Inline(inline)
        } else {
            // SAFETY: Acquire observes the initialized array. Its length is
            // fixed by the type list and it stays allocated under shared access.
            Entries::Array(unsafe { std::slice::from_raw_parts(storage_ptr, self.types.len()) })
        }
    }

    pub(super) fn store(&self, index: usize, memo: NonNull<DummyMemo>) -> *mut DummyMemo {
        match self.try_store(index, memo) {
            Ok(old) => old,
            Err(reason) => self.store_slow(index, memo, reason),
        }
    }

    /// Try an array swap or one inline compare-exchange.
    #[inline]
    fn try_store(
        &self,
        index: usize,
        memo: NonNull<DummyMemo>,
    ) -> Result<*mut DummyMemo, SlowStore> {
        let previous = match self.entries() {
            Entries::Empty => None,
            Entries::Inline(inline) if inline.index() == index => Some(inline),
            Entries::Inline(inline) => return Err(SlowStore::Promote(Some(inline))),
            Entries::Array(entries) => {
                return Ok(entries[index]
                    .atomic_memo
                    .swap(memo.as_ptr(), Ordering::AcqRel));
            }
        };

        let new = InlineMemo::encode(index, memo).ok_or(SlowStore::Promote(previous))?;

        // Keep the first insertion separate so it can return null without
        // decoding a displaced memo.
        if let Some(inline) = previous {
            if self.publish(Some(inline), new.tagged_ptr) {
                return Ok(inline.memo_ptr());
            }
        } else if self.publish(None, new.tagged_ptr) {
            return Ok(ptr::null_mut());
        }

        Err(SlowStore::Retry)
    }

    /// Keep allocation and retries off the uncontended inline and array paths.
    #[cold]
    fn store_slow(
        &self,
        index: usize,
        memo: NonNull<DummyMemo>,
        mut reason: SlowStore,
    ) -> *mut DummyMemo {
        loop {
            if let SlowStore::Promote(previous) = reason
                && let Ok(old) = self.promote(previous, index, memo)
            {
                return old;
            }

            match self.try_store(index, memo) {
                Ok(old) => return old,
                Err(next) => reason = next,
            }
        }
    }

    #[cold]
    fn promote(
        &self,
        previous: Option<InlineMemo>,
        index: usize,
        memo: NonNull<DummyMemo>,
    ) -> Result<*mut DummyMemo, ()> {
        let len = self.types.len();

        // Allocate first, then initialize the entries. The compiler can turn
        // `(0..len).map(|_| MemoEntry::default()).collect::<Box<[MemoEntry]>>()`
        // into a request for zeroed memory, which is slower for small tables with jemalloc.
        let mut entries = Vec::with_capacity(len);
        entries.resize_with(len, MemoEntry::default);

        // All array entries start out null. If the table holds the pointer
        // to memo A inline at index 3, copy it to entry 3 (`inline.index()`).
        if let Some(inline) = previous {
            *entries[inline.index()].atomic_memo.get_mut() = inline.memo_ptr();
        }

        // Write the pointer to the new memo B at the requested `index`.
        // If `index` is 5, entry 3 still points to A and `old` is null.
        // If `index` is 3 but B's address can't be encoded inline,
        // `mem::replace` returns the pointer to A that we just copied.
        let old = mem::replace(entries[index].atomic_memo.get_mut(), memo.as_ptr());
        let array = Box::into_raw(entries.into_boxed_slice());

        if self.publish(previous, array.cast()) {
            return Ok(old);
        }

        // SAFETY: This array was never published. Dropping its atomic
        // pointers frees the array without dropping either boxed memo.
        unsafe { drop(Box::from_raw(array)) };
        Err(())
    }

    /// Install `new` only if the table still matches `previous` (`None` means empty).
    ///
    /// Suppose we copy A's pointer into entry 3 of a new array. Another writer
    /// then replaces A with C. Publishing our array would put A back at index 3
    /// and lose C. The comparison checks both the memo index and A's address.
    /// The function ingredient keeps A allocated until the next revision, so
    /// neither C nor a later replacement can reuse A's address and pass that check.
    ///
    /// On failure we ignore the pointer returned by `compare_exchange`, so
    /// `Relaxed` suffices. On retry, `try_store` calls `entries`, whose `Acquire`
    /// load makes the other writer's initialization visible.
    fn publish(&self, previous: Option<InlineMemo>, new: *mut MemoEntry) -> bool {
        let expected = previous.map_or(ptr::null_mut(), |inline| inline.tagged_ptr);
        self.memos
            .entries
            .storage_ptr
            .compare_exchange(expected, new, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }
}

enum SlowStore {
    /// Another writer inserted or replaced an inline memo, or installed an
    /// array. Read the table again to decide how to store the new memo.
    Retry,

    /// The new memo has a different index or can't be encoded inline.
    /// For `Some(inline)`, copy the existing memo pointer to the same index
    /// in the array. Install the array only if that memo is still inline.
    /// For `None`, install the array only if the table is still empty.
    Promote(Option<InlineMemo>),
}

/// A borrowed view of the entries obtained by loading the memo table's atomic pointer.
pub(super) enum Entries<'a> {
    Empty,
    Inline(InlineMemo),
    Array(&'a [MemoEntry]),
}

impl Entries<'_> {
    #[inline]
    pub(super) fn get(&self, index: usize) -> Option<NonNull<DummyMemo>> {
        match *self {
            Self::Inline(inline) if index == inline.index() => NonNull::new(inline.memo_ptr()),
            Self::Empty | Self::Inline(..) => None,
            Self::Array(entries) => {
                NonNull::new(entries.get(index)?.atomic_memo.load(Ordering::Acquire))
            }
        }
    }

    #[cfg(feature = "salsa_unstable")]
    pub(super) fn iter(&self) -> impl Iterator<Item = (usize, NonNull<DummyMemo>)> {
        let (inline, array): (_, &[MemoEntry]) = match *self {
            Self::Empty => (None, &[]),
            Self::Inline(inline) => {
                let memo = NonNull::new(inline.memo_ptr()).unwrap();
                (Some((inline.index(), memo)), &[])
            }
            Self::Array(entries) => (None, entries),
        };

        inline
            .into_iter()
            .chain(array.iter().enumerate().filter_map(|(index, entry)| {
                let memo = NonNull::new(entry.atomic_memo.load(Ordering::Acquire))?;
                Some((index, memo))
            }))
    }

    #[cfg(feature = "salsa_unstable")]
    pub(super) fn heap_size(&self) -> usize {
        match self {
            Self::Empty | Self::Inline(..) => 0,
            Self::Array(entries) => mem::size_of_val(*entries),
        }
    }
}

impl MemoTableWithTypesMut<'_> {
    /// Clears the table and passes each boxed memo to `f` in memo index order.
    /// If `f` panics, drops the remaining memos without invoking `f` again.
    ///
    /// # Safety
    ///
    /// There must be no outstanding references to the memos.
    pub(crate) unsafe fn take_memos(
        &mut self,
        mut f: impl FnMut(MemoIngredientIndex, Box<dyn Memo>),
    ) {
        let storage_ptr = mem::replace(self.memos.entries.storage_ptr.get_mut(), ptr::null_mut());
        if storage_ptr.is_null() {
            return;
        }

        if let Some(inline) = InlineMemo::from_storage_ptr(storage_ptr) {
            let index = inline.index();
            let type_ = &self.types.types[index];
            let memo = NonNull::new(inline.memo_ptr()).unwrap();
            // SAFETY: We detached the original box. Insertion checked its type
            // and the caller guarantees that no reader still borrows it.
            let memo = unsafe { Box::from_raw((type_.to_dyn_fn)(memo).as_ptr()) };
            f(MemoIngredientIndex::from_usize(index), memo);
            return;
        }

        let array = ptr::slice_from_raw_parts_mut(storage_ptr, self.types.len());
        // SAFETY: We detached the boxed slice with its original length.
        let mut entries = unsafe { Box::from_raw(array) };
        let memos = entries
            .iter_mut()
            .zip(&self.types.types)
            .enumerate()
            .filter_map(|(index, (entry, type_))| {
                // SAFETY: The registered type matches and no readers remain.
                let memo = unsafe { entry.take(type_) }?;
                Some((MemoIngredientIndex::from_usize(index), memo))
            });

        // The box frees the array on unwind, but its entries hold raw pointers.
        // Finish taking and dropping those memos if a callback or destructor panics.
        struct DropRemaining<I: Iterator>(I);

        impl<I: Iterator> Drop for DropRemaining<I> {
            fn drop(&mut self) {
                self.0.by_ref().for_each(drop);
            }
        }

        let mut remaining = DropRemaining(memos);
        for (index, memo) in &mut remaining.0 {
            f(index, memo);
        }
    }
}

// On 64-bit targets, checked multiplication by 256 makes room for the tag
// only if the top byte is zero. Shifting right by 8 restores the address.
// On 32-bit targets, that would limit us to addresses below 16 MiB. Instead,
// we check that the memo is 16-byte aligned so we can use its four low bits
// for the tag and clear them to recover the address.
//
// If the address or index doesn't fit, we allocate an array. The tagged
// pointer may point outside the memo allocation, but `with_addr` and
// `map_addr` preserve its provenance. We only dereference the pointer
// after restoring the original address.
const TAG_BITS: u32 = if cfg!(target_pointer_width = "32") {
    4
} else {
    8
};
const TAG_MASK: usize = (1 << TAG_BITS) - 1;
const MAX_INLINE_INDEX: usize = (1 << (TAG_BITS - 1)) - 1;

/// A tagged memo pointer. Lookup and promotion decode the memo index and
/// address from this pointer. Publication compares the tag and address together.
#[derive(Clone, Copy)]
pub(super) struct InlineMemo {
    tagged_ptr: *mut MemoEntry,
}

impl InlineMemo {
    #[inline]
    fn from_storage_ptr(ptr: *mut MemoEntry) -> Option<Self> {
        (ptr.addr() & 1 != 0).then_some(Self { tagged_ptr: ptr })
    }

    #[inline]
    fn encode(index: usize, memo: NonNull<DummyMemo>) -> Option<Self> {
        const { assert!(mem::align_of::<MemoEntry>() >= 2) };
        if index > MAX_INLINE_INDEX {
            return None;
        }

        let ptr = memo.as_ptr();
        let tag = (index << 1) | 1;
        let address = if cfg!(target_pointer_width = "32") {
            if ptr.addr() & TAG_MASK != 0 {
                return None;
            }
            ptr.addr()
        } else {
            ptr.addr().checked_mul(1 << TAG_BITS)?
        };
        Some(Self {
            tagged_ptr: ptr.with_addr(address | tag).cast(),
        })
    }

    #[inline]
    fn index(self) -> usize {
        (self.tagged_ptr.addr() >> 1) & MAX_INLINE_INDEX
    }

    #[inline]
    fn memo_ptr(self) -> *mut DummyMemo {
        self.tagged_ptr
            .map_addr(|addr| {
                if cfg!(target_pointer_width = "32") {
                    addr & !TAG_MASK
                } else {
                    addr >> TAG_BITS
                }
            })
            .cast()
    }
}

#[cfg(all(test, not(feature = "shuttle")))]
mod tests {
    use super::super::{Memo, MemoEntryType, MemoTable, MemoTableTypes};
    use super::*;
    use crate::DatabaseKeyIndex;
    use crate::zalsa::{MemoIngredientIndex, Zalsa};

    #[cfg_attr(target_pointer_width = "32", repr(align(16)))]
    struct TestMemo(usize);

    impl Memo for TestMemo {
        fn has_value(&self) -> bool {
            true
        }

        fn remove_outputs(&self, _: &Zalsa, _: DatabaseKeyIndex) {}

        #[cfg(feature = "salsa_unstable")]
        fn memory_usage(&self) -> crate::database::MemoInfo {
            unreachable!()
        }
    }

    fn types(len: usize) -> MemoTableTypes {
        MemoTableTypes {
            types: (0..len).map(|_| MemoEntryType::of::<TestMemo>()).collect(),
        }
    }

    fn memo(value: usize) -> NonNull<TestMemo> {
        NonNull::new(Box::into_raw(Box::new(TestMemo(value)))).unwrap()
    }

    #[test]
    fn promotion_preserves_memo_addresses_and_iteration_order() {
        let types = types(129);
        let mut memos = MemoTable::default();
        let index = MemoIngredientIndex::from_usize;
        // Exercise both an inline first insertion and a first index too large
        // to encode. Reuse the same table after draining it.
        for first in [MAX_INLINE_INDEX, MAX_INLINE_INDEX + 1] {
            // SAFETY: This test uses the same type list for every access to `memos`.
            let table = || unsafe { types.attach_memos(&memos) };
            let original = memo(1);
            assert!(table().insert(index(first), original).is_none());
            let state = memos.entries.storage_ptr.load(Ordering::Acquire);
            if let Some(encoded) = InlineMemo::encode(first, original.cast()) {
                assert_eq!(state, encoded.tagged_ptr);
            } else {
                assert!(matches!(table().entries(), Entries::Array(_)));
            }
            assert!(table().get::<TestMemo>(index(0)).is_none());
            assert!(table().insert(index(0), memo(2)).is_none());
            assert_eq!(table().get(index(first)), Some(original));
            let mut order = Vec::new();
            // SAFETY: This table has no outstanding readers.
            unsafe {
                types
                    .attach_memos_mut(&mut memos)
                    .take_memos(|i, _| order.push(i.as_usize()))
            };
            assert_eq!(order, [0, first]);
            assert!(memos.entries.storage_ptr.get_mut().is_null());
        }
    }

    #[test]
    fn concurrent_replacement_and_promotion_keep_all_memos() {
        let types = types(3);
        let mut memos = MemoTable::default();
        let index = MemoIngredientIndex::from_usize;
        // SAFETY: All threads share the same immutable type list for `memos`.
        let table = || unsafe { types.attach_memos(&memos) };
        let first = memo(0);
        assert!(table().insert(index(1), first).is_none());
        let start = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for i in [0, 2] {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    assert!(table().insert(index(i), memo(i)).is_none());
                });
            }
            start.wait();
            assert_eq!(table().insert(index(1), memo(1)), Some(first));
        });
        for i in 0..3 {
            let memo = table().get::<TestMemo>(index(i)).unwrap();
            // SAFETY: The table owns these allocations and all writers have joined.
            assert_eq!(unsafe { memo.as_ref() }.0, i);
        }
        // SAFETY: Replacement returned ownership of the first allocation.
        // All readers and writers have finished using the table.
        unsafe {
            drop(Box::from_raw(first.as_ptr()));
            types.attach_memos_mut(&mut memos).drop();
        }
    }

    #[test]
    fn inline_encoding_is_lossless_or_falls_back() {
        let pointer = |address| NonNull::new(ptr::without_provenance_mut(address)).unwrap();
        let (max_address, invalid_address) = if cfg!(target_pointer_width = "32") {
            (usize::MAX & !TAG_MASK, 4)
        } else {
            let max_address = usize::MAX >> TAG_BITS;
            (max_address, max_address + 1)
        };
        for index in 0..=MAX_INLINE_INDEX {
            let encoded = InlineMemo::encode(index, pointer(max_address)).unwrap();
            let inline = InlineMemo::from_storage_ptr(encoded.tagged_ptr).unwrap();
            assert_eq!(inline.index(), index);
            assert_eq!(inline.memo_ptr(), pointer(max_address).as_ptr());
        }
        assert!(InlineMemo::encode(MAX_INLINE_INDEX + 1, pointer(max_address)).is_none());
        assert!(InlineMemo::encode(0, pointer(invalid_address)).is_none());
    }
}
