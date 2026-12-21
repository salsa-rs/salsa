use std::marker::PhantomData;
use std::ptr::NonNull;

use boxcar::buckets::{Buckets, Index, MaybeZeroable, buckets_for_index_bits};

use crate::function::Configuration;
use crate::function::memo::Memo;
use crate::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

/// Retains displaced memos until exclusive access rules out outstanding readers.
pub(super) struct DeletedEntries<C: Configuration> {
    // Each non-null slot uniquely owns a globally allocated `Memo<C>`.
    entries: Entries,
    // Keep C invariant. Coercing the list to another configuration would
    // change the destructor for memos already in the list.
    marker: PhantomData<fn(C) -> C>,
}

impl<C: Configuration> Default for DeletedEntries<C> {
    fn default() -> Self {
        Self {
            entries: Entries::default(),
            marker: PhantomData,
        }
    }
}

impl<C: Configuration> DeletedEntries<C> {
    /// # Safety
    ///
    /// `memo` must point to a live `Memo<C>` allocated by `Box::new` and retain
    /// the original pointer's provenance so that [`Box::from_raw`] can reclaim
    /// the allocation once all borrows end.
    ///
    /// The caller transfers sole ownership to this list and must ensure that
    /// all borrows end before the list is cleared or dropped.
    pub(super) unsafe fn push(&self, memo: NonNull<Memo<C>>) {
        self.entries.push(memo.cast());
    }

    pub(super) fn clear(&mut self) {
        // SAFETY: `push` transfers ownership of each boxed Memo<C> and its
        // caller guarantees that all borrows have ended by now. The pointer
        // casts preserve provenance, and `drain` takes each pointer once.
        unsafe {
            self.entries
                .drain(|ptr| drop(Box::from_raw(ptr.cast::<Memo<C>>().as_ptr())));
        }
    }
}

impl<C: Configuration> Drop for DeletedEntries<C> {
    fn drop(&mut self) {
        self.clear();
    }
}

const BUCKETS: usize = buckets_for_index_bits(usize::BITS - 1);

/// No reader needs the entries while pushes are in progress.
/// The pointer itself marks an occupied slot, so draining can take the
/// pointer and reset the slot for reuse in a single pass.
#[derive(Default)]
struct Entries {
    slots: Buckets<Slot, BUCKETS>,
    len: AtomicUsize,
}

#[derive(Default)]
struct Slot(AtomicPtr<()>);

// SAFETY: std AtomicPtr has the same valid bit patterns as a raw pointer,
// and zero-initializing a thin raw pointer yields null. Shuttle atomics
// require construction.
unsafe impl MaybeZeroable for Slot {
    fn zeroable() -> bool {
        cfg!(not(feature = "shuttle"))
    }
}

impl Entries {
    fn push(&self, ptr: NonNull<()>) {
        // Relaxed suffices to reserve a unique slot. Only an exclusive drain
        // reads the pointers, after all concurrent pushes have finished.
        let index = self.len.fetch_add(1, Ordering::Relaxed);
        let Some(index) = Index::new(index) else {
            self.len.fetch_sub(1, Ordering::Relaxed);
            panic!("too many deleted memos");
        };
        self.slots
            .get_or_alloc(index)
            .0
            .store(ptr.as_ptr(), Ordering::Relaxed);
    }

    /// # Safety
    ///
    /// `free` must be safe to call once on each non-null pointer in the list.
    unsafe fn drain(&mut self, free: unsafe fn(NonNull<()>)) {
        let len = std::mem::take(self.len.get_mut());
        if len == 0 {
            return;
        }

        struct Drain<'a> {
            slots: std::iter::Take<boxcar::buckets::IterMut<'a, Slot, BUCKETS>>,
            free: unsafe fn(NonNull<()>),
        }

        impl Drain<'_> {
            fn finish(&mut self) {
                for (_, slot) in self.slots.by_ref() {
                    if let Some(ptr) = NonNull::new(std::mem::take(slot.0.get_mut())) {
                        // SAFETY: The caller supplied the matching destructor.
                        // Take the pointer before calling it in case it panics.
                        unsafe { (self.free)(ptr) };
                    }
                }
            }
        }

        impl Drop for Drain<'_> {
            fn drop(&mut self) {
                // Continue with the remaining slots if a destructor panics.
                self.finish();
            }
        }

        Drain {
            slots: self.slots.iter_mut().take(len),
            free,
        }
        .finish();
    }
}
