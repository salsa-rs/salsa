#![cfg(feature = "inventory")]
#![no_std]
#![forbid(unsafe_code)]

// Intercept even an absolute `::std::array::from_fn` in the generated
// `new_revisions` so we can exercise the allocator independently of macro hygiene.
extern crate alloc;
extern crate self as std;
use alloc::{boxed::Box, vec::Vec};
use core::{convert, fmt, hash, marker, result};

pub mod array {
    use core::sync::atomic::{AtomicBool, Ordering};

    pub fn from_fn<T, const N: usize, F: FnMut(usize) -> T>(f: F) -> [T; N] {
        static ENTERED: AtomicBool = AtomicBool::new(false);
        if !ENTERED.swap(true, Ordering::Relaxed) {
            salsa::with_attached_database(|db| {
                let _ = crate::inner(db);
            })
            .unwrap();
        }
        core::array::from_fn(f)
    }
}

mod row {
    // The macro must also work when a local module shadows `std`.
    mod std {}

    #[salsa::tracked]
    pub(super) struct Row<'db> {
        #[tracked]
        pub(super) value: u32,
    }
}

use row::Row;

#[salsa::tracked]
fn inner(db: &dyn salsa::Database) -> Row<'_> {
    Row::new(db, 1)
}

#[salsa::tracked]
fn outer(db: &dyn salsa::Database) -> Row<'_> {
    Row::new(db, 2)
}

#[test]
fn nested_allocation_uses_a_distinct_slot() {
    let db = salsa::DatabaseImpl::default();
    let outer = outer(&db);
    let inner = inner(&db);
    assert_eq!(*inner.value(&db), 1);
    assert_eq!(*outer.value(&db), 2);
}
