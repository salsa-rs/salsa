#![cfg(feature = "inventory")]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};

#[salsa::input]
struct Key {}

static DROPS: AtomicUsize = AtomicUsize::new(0);

#[derive(PartialEq, salsa::SalsaValue)]
struct Value;

impl Drop for Value {
    fn drop(&mut self) {
        if DROPS.fetch_add(1, Ordering::Relaxed) == 0 {
            panic!("dropping a query result");
        }
    }
}

#[salsa::tracked(returns(ref))]
fn first(_db: &dyn salsa::Database, _key: Key) -> Value {
    Value
}

#[salsa::tracked(returns(ref))]
fn second(_db: &dyn salsa::Database, _key: Key) -> Value {
    Value
}

#[test]
fn database_drop_cleans_up_memos_on_unwind() {
    let db = salsa::DatabaseImpl::new();
    let key = Key::new(&db);
    first(&db, key);
    second(&db, key);

    // Whichever result drops first panics. The other must still drop,
    // and Miri checks that the two-slot array is freed as well.
    assert!(catch_unwind(AssertUnwindSafe(|| drop(db))).is_err());
    assert_eq!(DROPS.load(Ordering::Relaxed), 2);
}
