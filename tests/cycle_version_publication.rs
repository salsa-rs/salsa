#![cfg(feature = "inventory")]
use salsa::{Database, Setter};
use std::cell::Cell;
thread_local! {
 static BODIES:Cell<usize>=const{Cell::new(0)};
 static CONSUMERS:Cell<usize>=const{Cell::new(0)};
 static INTERRUPT: Cell<bool>=const{Cell::new(false)};
}
#[salsa::input]
struct Input {
    #[returns(copy)]
    early: u32,
    #[returns(copy)]
    late: u32,
}

#[salsa::tracked(returns(copy), cycle_initial = |_,_,_,_| 0)]
fn a(db: &dyn Database, i: Input) -> u32 {
    BODIES.set(BODIES.get() + 1);
    if b(db, i) == 0 {
        i.early(db)
    } else {
        assert!(!INTERRUPT.replace(false), "interrupted after B returned");
        i.late(db)
    }
}
#[salsa::tracked(returns(copy), cycle_initial = |_,_,_,_| 0)]
fn b(db: &dyn Database, i: Input) -> u32 {
    BODIES.set(BODIES.get() + 1);
    a(db, i)
}

#[salsa::tracked(returns(copy))]
fn consumer(db: &dyn Database, i: Input) -> u32 {
    CONSUMERS.set(CONSUMERS.get() + 1);
    b(db, i)
}

#[test]
fn decision_read_after_b_returns_invalidates_b() {
    for demand_b in [false, true] {
        let mut db = salsa::DatabaseImpl::new();
        let i = Input::new(&db, 1, 1);
        assert_eq!(a(&db, i), 1);
        if demand_b {
            assert_eq!(b(&db, i), 1);
        }
        i.set_late(&mut db).to(2);
        assert_eq!(b(&db, i), 2);
    }
}

#[test]
fn verify_through_b_after_unrelated_write() {
    let mut db = salsa::DatabaseImpl::new();
    let i = Input::new(&db, 1, 1);
    assert_eq!(a(&db, i), 1);
    db.synthetic_write(salsa::Durability::LOW);
    BODIES.set(0);
    assert_eq!(b(&db, i), 1);
    assert_eq!(BODIES.get(), 0);
}

#[test]
fn compare_to_committed_b_across_entry_change() {
    let mut db = salsa::DatabaseImpl::new();
    let i = Input::new(&db, 1, 1);
    assert_eq!(a(&db, i), 1);
    CONSUMERS.set(0);
    assert_eq!(consumer(&db, i), 1);
    i.set_early(&mut db).to(2);
    assert_eq!(consumer(&db, i), 1);
    assert_eq!(CONSUMERS.get(), 1);
    i.set_late(&mut db).to(3);
    assert_eq!(consumer(&db, i), 3);
    assert_eq!(CONSUMERS.get(), 2);
}

#[test]
fn aborted_edit_retries_from_b_in_same_revision() {
    let mut db = salsa::DatabaseImpl::new();
    let i = Input::new(&db, 1, 1);
    assert_eq!(a(&db, i), 1);
    i.set_late(&mut db).to(2);
    INTERRUPT.set(true);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| a(&db, i))).is_err());
    assert_eq!(b(&db, i), 2);
    assert_eq!(a(&db, i), 2);
}
