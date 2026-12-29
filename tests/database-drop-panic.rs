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
    // and Miri checks that the pointer array is freed as well.
    assert!(catch_unwind(AssertUnwindSafe(|| drop(db))).is_err());
    assert_eq!(DROPS.load(Ordering::Relaxed), 2);
}

static REPLACED_DROPS: AtomicUsize = AtomicUsize::new(0);

#[derive(salsa::SalsaValue)]
struct Replaced;

impl Drop for Replaced {
    fn drop(&mut self) {
        if REPLACED_DROPS.fetch_add(1, Ordering::Relaxed) == 1 {
            panic!("dropping a replaced result");
        }
    }
}

#[salsa::tracked(returns(ref), no_eq)]
fn replace_each_revision(db: &dyn salsa::Database, _key: Key) -> Replaced {
    db.report_untracked_read();
    Replaced
}

#[test]
fn clear_finishes_dropping_replaced_memos_on_unwind() {
    use salsa::{Database as _, Durability};

    let mut db = salsa::DatabaseImpl::new();
    let keys = [Key::new(&db), Key::new(&db), Key::new(&db)];
    for key in keys {
        replace_each_revision(&db, key);
    }
    db.synthetic_write(Durability::LOW);
    for key in keys {
        replace_each_revision(&db, key);
    }
    assert_eq!(REPLACED_DROPS.load(Ordering::Relaxed), 0);

    // The second destructor panics. The third memo must still be freed.
    assert!(catch_unwind(AssertUnwindSafe(|| db.trigger_lru_eviction())).is_err());
    assert_eq!(REPLACED_DROPS.load(Ordering::Relaxed), 3);

    // Reuse the list after unwinding, then drop the live memos.
    db.synthetic_write(Durability::LOW);
    replace_each_revision(&db, keys[0]);
    db.trigger_lru_eviction();
    assert_eq!(REPLACED_DROPS.load(Ordering::Relaxed), 4);
    drop(db);
    assert_eq!(REPLACED_DROPS.load(Ordering::Relaxed), 7);
}
