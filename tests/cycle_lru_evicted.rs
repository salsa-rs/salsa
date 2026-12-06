#![cfg(feature = "inventory")]

//! A fixpoint query whose value the LRU evicted is executed again, not
//! mistaken for a cycle head that panicked earlier in the revision.

use salsa::{Database, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: u32,
}

#[salsa::input]
struct Other {
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(lru = 1, cycle_initial = initial, returns(copy))]
fn fixpoint(db: &dyn Database, input: Input) -> u32 {
    input.value(db)
}

fn initial(_db: &dyn Database, _id: salsa::Id, _previous: Option<&u32>, _input: Input) -> u32 {
    0
}

#[salsa::tracked(returns(copy))]
fn dependent(db: &dyn Database, input: Input, other: Other) -> u32 {
    fixpoint(db, input) + other.value(db)
}

#[test]
fn evicted_fixpoint_value_is_recomputed() {
    let mut db = salsa::DatabaseImpl::new();
    let a = Input::new(&db, 1);
    let b = Input::new(&db, 2);
    let other = Other::new(&db, 10);
    assert_eq!(dependent(&db, a, other), 11);

    // A second memo pushes `fixpoint(a)` past the LRU capacity.
    assert_eq!(fixpoint(&db, b), 2);

    // The new revision evicts the value of `fixpoint(a)`. Re-validating
    // `dependent` marks `fixpoint(a)` verified in this revision, still
    // without a value, and `dependent` then executes again because `other`
    // changed and fetches it.
    other.set_value(&mut db).to(20);
    assert_eq!(dependent(&db, a, other), 21);
}
