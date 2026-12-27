//! Test for panic in cycle recovery function, in cross-thread cycle.
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::setup::{Knobs, KnobsDatabase};
use crate::sync::thread;

#[salsa::tracked(returns(copy), cycle_fn=cycle_fn, cycle_initial=initial)]
fn query_a(db: &dyn KnobsDatabase) -> u32 {
    db.signal(1);
    db.wait_for(2);
    query_b(db)
}

#[salsa::tracked(returns(copy), cycle_fn=cycle_fn, cycle_initial=initial)]
fn query_b(db: &dyn KnobsDatabase) -> u32 {
    db.wait_for(1);
    db.signal(2);
    query_a(db) + 1
}

fn cycle_fn(
    _db: &dyn KnobsDatabase,
    _cycle: &salsa::Cycle,
    _last_provisional_value: &u32,
    _value: u32,
) -> u32 {
    panic!("cancel!")
}

fn initial(_db: &dyn KnobsDatabase, _id: salsa::Id, _last_provisional_value: Option<&u32>) -> u32 {
    0
}

#[test]
fn execute() {
    crate::sync::check(|| {
        let db = Knobs::default();

        let db_t1 = db.clone();
        let t1 = thread::spawn(move || catch_unwind(AssertUnwindSafe(|| query_a(&db_t1))));

        let db_t2 = db.clone();
        let t2 = thread::spawn(move || catch_unwind(AssertUnwindSafe(|| query_b(&db_t2))));

        // The main thing here is that we don't deadlock.
        let (r1, r2) = (t1.join().unwrap(), t2.join().unwrap());
        assert!(r1.is_err());
        assert!(r2.is_err());
    });
}
