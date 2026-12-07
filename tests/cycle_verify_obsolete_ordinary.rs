#![cfg(feature = "inventory")]

//! Regression for https://github.com/salsa-rs/salsa/issues/1338.
//!
//! Only `a` calls `ordinary`. When the input changes, the new edge
//! `ordinary -> a` should therefore always reach a recovering head.
//! Validating `b` through the old history of `a` can visit `ordinary`
//! before claiming `a`. Executing it there creates an artificial cycle
//! `ordinary -> a -> ordinary`.

use salsa::{Database, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    enabled: bool,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn a(db: &dyn Database, i: Input) -> bool {
    ordinary(db, i);
    b(db, i);
    false
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn b(db: &dyn Database, i: Input) -> bool {
    a(db, i)
}

#[salsa::tracked(returns(copy))]
fn ordinary(db: &dyn Database, i: Input) -> bool {
    i.enabled(db) && a(db, i)
}

fn entry(db: &dyn Database, i: Input) -> bool {
    if i.enabled(db) { b(db, i) } else { a(db, i) }
}

#[test]
fn validation_changes_the_head() {
    let fresh = salsa::DatabaseImpl::new();
    let x = Input::new(&fresh, true);
    assert!(!entry(&fresh, x));
    let mut db = salsa::DatabaseImpl::new();
    let x = Input::new(&db, false);
    assert!(!entry(&db, x));
    x.set_enabled(&mut db).to(true);
    assert!(!entry(&db, x));
}

#[test]
fn validation_keeps_the_head_but_skips_a_claim() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, false);
    assert!(!b(&db, input));
    input.set_enabled(&mut db).to(true);
    assert!(!b(&db, input));
}
