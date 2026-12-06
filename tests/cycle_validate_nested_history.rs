#![cfg(feature = "inventory")]

//! A small example of incompatible rounds during validation, as in
//! https://github.com/salsa-rs/salsa/issues/1411.
//!
//! On the edit, validation can execute `dependency` before executing
//! `head`, and `member` can observe the seed of `dependency` before it
//! records a dependency on `head`. In the next round the live stamp of
//! `head` advances. `member` can still be reused, while `bridge` discovers
//! the stale transitive stamp through `dependency` and runs on every read.

use salsa::{Database, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    linked: bool,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn outer(db: &dyn Database, input: Input) -> bool {
    head(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn head(db: &dyn Database, input: Input) -> bool {
    if head(db, input) {
        for _ in 0..250 {
            bridge(db, input);
        }
    }
    true
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn bridge(db: &dyn Database, input: Input) -> bool {
    member(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn member(db: &dyn Database, input: Input) -> bool {
    if dependency(db, input) {
        head(db, input);
    }
    true
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn dependency(db: &dyn Database, input: Input) -> bool {
    if input.linked(db) && !head(db, input) {
        member(db, input);
    }
    true
}

#[test]
fn edit_under_an_active_caller() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, false);
    assert!(head(&db, input));
    input.set_linked(&mut db).to(true);
    assert!(outer(&db, input));
}

#[test]
fn edit_with_entry_at_member() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, false);
    assert!(head(&db, input));
    input.set_linked(&mut db).to(true);
    assert!(member(&db, input));
}
