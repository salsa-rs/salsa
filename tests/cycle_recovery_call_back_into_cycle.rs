#![cfg(feature = "inventory")]

//! Calling back into the same cycle from your cycle recovery function _can_ work out, as long as
//! the overall cycle still converges.

mod common;
use common::{DatabaseWithValue, ValueDatabase};

#[salsa::tracked(returns(copy))]
fn fallback_value(db: &dyn ValueDatabase) -> u32 {
    let step = db.get_value();
    // Stop at the first multiple of the step that reaches 5.
    let limit = 5_u32.next_multiple_of(step);
    query(db).saturating_add(step).min(limit)
}

#[salsa::tracked(returns(copy), cycle_fn=cycle_fn, cycle_initial=cycle_initial)]
fn query(db: &dyn ValueDatabase) -> u32 {
    advance(query(db))
}

fn advance(last: u32) -> u32 {
    if last < 5 { last + 1 } else { last }
}

fn cycle_initial(
    _db: &dyn ValueDatabase,
    _id: salsa::Id,
    _last_provisional_value: Option<&u32>,
) -> u32 {
    0
}

fn cycle_fn(
    db: &dyn ValueDatabase,
    _cycle: &salsa::Cycle,
    last_provisional_value: &u32,
    value: u32,
) -> u32 {
    assert_eq!(value, advance(*last_provisional_value));
    value.max(fallback_value(db))
}

#[test]
fn converges_after_one_recovery_step() {
    let db = DatabaseWithValue::new(10);

    assert_eq!(query(&db), 10);
}

#[test]
fn converges_after_multiple_recovery_steps() {
    let db = DatabaseWithValue::new(3);

    assert_eq!(query(&db), 6);
}
