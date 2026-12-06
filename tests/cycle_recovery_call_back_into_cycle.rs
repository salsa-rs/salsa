#![cfg(feature = "inventory")]

//! Calling back into the same cycle from your cycle recovery function _can_ work out, as long as
//! the overall cycle still converges.

mod common;

use crate::common::DatabaseWithValue;

#[salsa::tracked(returns(copy))]
fn fallback_value(db: &DatabaseWithValue) -> u32 {
    query(db) + db.get_value()
}

#[salsa::tracked(returns(copy), cycle_fn=cycle_fn, cycle_initial=cycle_initial)]
fn query(db: &DatabaseWithValue) -> u32 {
    let val = query(db);
    if val < 5 { val + 1 } else { val }
}

fn cycle_initial(
    _db: &DatabaseWithValue,
    _id: salsa::Id,
    _last_provisional_value: Option<&u32>,
) -> u32 {
    0
}

fn cycle_fn(
    db: &DatabaseWithValue,
    _cycle: &salsa::Cycle,
    last_provisional_value: &u32,
    value: u32,
) -> u32 {
    if &value == last_provisional_value {
        value
    } else {
        fallback_value(db)
    }
}

#[test]
fn converges() {
    let db = DatabaseWithValue::new(10);

    assert_eq!(query(&db), 10);
}

#[test]
fn diverges() {
    let db = DatabaseWithValue::new(3);

    query(&db);
}
