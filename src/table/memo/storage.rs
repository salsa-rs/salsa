//! Storage for query memos attached to Salsa structs.
//!
//! For example, if `File` is a Salsa input and `parse` is a tracked function,
//! Salsa stores the memo for `parse(db, file)` in that file's memo table.

use std::mem;
use std::ptr::{self, NonNull};

use super::{DummyMemo, Memo, MemoEntry, MemoTableWithTypes, MemoTableWithTypesMut};
use crate::sync::atomic::{AtomicPtr, Ordering};
use crate::zalsa::MemoIngredientIndex;

#[derive(Default)]
pub(super) struct MemoEntries {
    /// - Null means the table is empty.
    /// - An odd address encodes one memo pointer and its index (see [`InlineMemo`]).
    /// - A nonzero even address points to an array of [`MemoEntry`]s, one per memo index.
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

    /// Allocate a memo pointer array and try to install it in the table.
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

        // Copy the inline pointer to its own index, say 3.
        if let Some(inline) = previous {
            *entries[inline.index()].atomic_memo.get_mut() = inline.memo_ptr();
        }

        // Inserting at 5 leaves entry 3 alone. Replacing 3 with a pointer
        // we can't encode returns the pointer we just copied.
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

    /// Compare the index and address so promotion can't undo a concurrent replacement.
    /// Replaced memos stay alive until the next revision, preventing address reuse.
    ///
    /// On failure, `Relaxed` suffices because the retry reloads with `Acquire`.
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
    /// Another writer updated the table. Reload it and retry.
    Retry,

    /// Allocate an array, retaining the inline memo (if any) for comparison in `publish`.
    Promote(Option<InlineMemo>),
}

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
    /// Drain the table in memo index order. If `f` panics, drop the remaining memos.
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
        // SAFETY: We detached the pointer array from the table. `promote`
        // allocated it as a boxed slice with one entry per registered type.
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

const TAG_BITS: u32 = if cfg!(target_pointer_width = "32") {
    4
} else {
    8
};
const TAG_MASK: usize = (1 << TAG_BITS) - 1;
const MAX_INLINE_INDEX: usize = (1 << (TAG_BITS - 1)) - 1;

/// A memo pointer tagged with its index and a low bit of 1.
///
/// ```text
/// 64-bit  [ address bits 55..0 ][ index 0..=127 ][ 1 ]
/// 32-bit  [ address bits 31..4 ][ index 0..=7   ][ 1 ]
/// ```
///
/// On 64-bit targets we shift the address left by 8 if the top byte is zero.
/// On 32-bit targets that would limit addresses to 16 MiB, so we use the
/// low four bits of 16-byte-aligned addresses.
///
/// `with_addr` and `map_addr` preserve provenance. We restore the original
/// address before dereferencing the pointer.
#[derive(Clone, Copy)]
pub(super) struct InlineMemo {
    tagged_ptr: *mut MemoEntry,
}

impl InlineMemo {
    #[inline]
    fn from_storage_ptr(ptr: *mut MemoEntry) -> Option<Self> {
        // Alignment keeps bit 0 clear on array pointers, so a set bit marks an inline memo.
        const _: () = assert!(mem::align_of::<MemoEntry>() >= 2);

        (ptr.addr() & 1 != 0).then_some(Self { tagged_ptr: ptr })
    }

    /// Returns `None` if encoding would lose bits. The array stores the original pointer.
    ///
    /// Heap pointers normally have a zero top byte on [x86-64 Linux] and [x64 Windows].
    /// [AArch64 Linux] permits tags there, as used on [Android].
    /// [Apple's hardware memory tagging] also uses high bits when enabled.
    ///
    /// [x86-64 Linux]: https://docs.kernel.org/arch/x86/x86_64/5level-paging.html#user-space-and-large-virtual-address-space
    /// [x64 Windows]: https://learn.microsoft.com/en-us/windows-hardware/drivers/gettingstarted/virtual-address-spaces
    /// [AArch64 Linux]: https://docs.kernel.org/arch/arm64/tagged-pointers.html
    /// [Android]: https://source.android.com/docs/security/test/tagged-pointers
    /// [Apple's hardware memory tagging]: https://developer.apple.com/videos/play/meet-with-apple/206/
    #[inline]
    fn encode(index: usize, memo: NonNull<DummyMemo>) -> Option<Self> {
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
    use super::super::{MemoEntryType, MemoTable, MemoTableTypes};
    use super::*;
    use crate::DatabaseKeyIndex;
    use crate::zalsa::Zalsa;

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
            types: vec![MemoEntryType::of::<TestMemo>(); len],
        }
    }

    fn memo(value: usize) -> NonNull<TestMemo> {
        NonNull::new(Box::into_raw(Box::new(TestMemo(value)))).unwrap()
    }

    #[test]
    fn promotion_preserves_memo_addresses_and_iteration_order() {
        let types = types(MAX_INLINE_INDEX + 2);
        let mut memos = MemoTable::default();
        let first = MemoIngredientIndex::from_usize(MAX_INLINE_INDEX);
        let zero = MemoIngredientIndex::from_usize(0);
        let original = memo(1);

        // SAFETY: Every access uses the same immutable list of memo types.
        let table = || unsafe { types.attach_memos(&memos) };
        assert_eq!(table().insert(first, original), None);
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        assert!(matches!(table().entries(), Entries::Inline(_)));
        assert_eq!(table().get::<TestMemo>(zero), None);

        assert_eq!(table().insert(zero, memo(2)), None);
        assert_eq!(table().get(first), Some(original));

        let mut order = Vec::new();
        // SAFETY: No readers remain.
        unsafe {
            types
                .attach_memos_mut(&mut memos)
                .take_memos(|index, _| order.push(index));
        }
        assert_eq!(order, [zero, first]);

        // Reuse the empty table with an index that requires an array.
        let large = MemoIngredientIndex::from_usize(MAX_INLINE_INDEX + 1);
        let next = memo(3);
        // SAFETY: Reuse the same list of memo types after draining.
        let table = || unsafe { types.attach_memos(&memos) };
        assert!(matches!(table().entries(), Entries::Empty));
        assert_eq!(table().insert(large, next), None);
        assert!(matches!(table().entries(), Entries::Array(_)));
        assert_eq!(table().get(large), Some(next));

        // SAFETY: No readers remain.
        unsafe { types.attach_memos_mut(&mut memos).drop() };
    }

    #[test]
    fn concurrent_replacement_and_promotion_keep_all_memos() {
        let types = types(3);
        let mut memos = MemoTable::default();
        let index = MemoIngredientIndex::from_usize;
        // SAFETY: All threads share the same immutable type list for `memos`.
        let table = || unsafe { types.attach_memos(&memos) };
        let first = memo(0);
        assert_eq!(table().insert(index(1), first), None);

        let start = std::sync::Barrier::new(3);
        let write = |i| {
            let new = memo(i);
            start.wait();
            table().insert(index(i), new)
        };
        std::thread::scope(|scope| {
            scope.spawn(|| assert_eq!(write(0), None));
            scope.spawn(|| assert_eq!(write(2), None));
            assert_eq!(write(1), Some(first));
        });

        let value = |i| {
            let memo = table().get::<TestMemo>(index(i)).unwrap();
            // SAFETY: The table owns the memo and all writers have joined.
            unsafe { memo.as_ref().0 }
        };
        assert_eq!([value(0), value(1), value(2)], [0, 1, 2]);

        // SAFETY: Replacement returned ownership of the first memo. No readers remain.
        unsafe {
            drop(Box::from_raw(first.as_ptr()));
            types.attach_memos_mut(&mut memos).drop();
        }
    }

    #[test]
    fn inline_encoding_limits() {
        let pointer = |address| NonNull::new(ptr::without_provenance_mut(address)).unwrap();
        let (max_index, max_address) = if cfg!(target_pointer_width = "32") {
            (7, usize::MAX & !0xf)
        } else {
            (127, usize::MAX >> 8)
        };

        let memo = pointer(max_address);
        let encoded = InlineMemo::encode(max_index, memo).unwrap();
        let inline = InlineMemo::from_storage_ptr(encoded.tagged_ptr).unwrap();
        assert_eq!(inline.index(), max_index);
        assert_eq!(inline.memo_ptr(), memo.as_ptr());

        assert!(InlineMemo::encode(max_index + 1, memo).is_none());
        assert!(InlineMemo::encode(0, pointer(max_address + 1)).is_none());
    }
}
