#![cfg(feature = "inventory")]

//! Regression for https://github.com/salsa-rs/salsa/issues/1411.
//!
//! After the edit, the entry switches from `c` to `d`. Reexecuting dirty
//! dependencies while validating the previous run can encounter a head
//! that has already been finalized.

use salsa::{Database, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    linked: bool,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn a(db: &dyn Database, input: Input) -> bool {
    if g(db, input) {
        c(db, input);
    }
    if e(db, input) {
        a(db, input);
    }
    true
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn b(db: &dyn Database, input: Input) -> bool {
    a(db, input);
    true
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn c(db: &dyn Database, input: Input) -> bool {
    b(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn d(db: &dyn Database, input: Input) -> bool {
    if e(db, input) {
        b(db, input);
    }
    true
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| true)]
fn e(db: &dyn Database, input: Input) -> bool {
    d(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn f(db: &dyn Database, input: Input) -> bool {
    if input.linked(db) && !f(db, input) {
        b(db, input);
    }
    true
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| true)]
fn g(db: &dyn Database, input: Input) -> bool {
    f(db, input)
}

#[test]
fn non_provisional_head() {
    let mut db = salsa::DatabaseImpl::default();
    let input = Input::new(&db, false);
    assert!(c(&db, input));
    input.set_linked(&mut db).to(true);
    assert!(d(&db, input));
}
