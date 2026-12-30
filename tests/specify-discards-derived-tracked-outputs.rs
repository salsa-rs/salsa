#![cfg(feature = "inventory")]

mod common;

use common::{DiscardLoggerDatabase, LogDatabase};
use salsa::{Database, Setter};

#[salsa::tracked]
struct Owner<'db> {
    #[returns(copy)]
    value: u32,
}

#[salsa::input]
struct Input {
    #[returns(copy)]
    specify: bool,
}

#[salsa::tracked]
struct Child<'db> {
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy), specify)]
fn overridable<'db>(db: &'db dyn Database, owner: Owner<'db>) -> Child<'db> {
    Child::new(db, owner.value(db) + 10)
}

#[salsa::tracked(returns(copy))]
fn specify_over_derived_memo(db: &dyn Database, input: Input) -> Child<'_> {
    let owner = Owner::new(db, 1);
    if input.specify(db) {
        let replacement = Child::new(db, 99);
        overridable::specify(db, owner, replacement);
        replacement
    } else {
        overridable(db, owner)
    }
}

#[test]
fn specify_discards_tracked_outputs_of_derived_memo() {
    let mut db = DiscardLoggerDatabase::default();
    let input = Input::new(&db, false);

    assert_eq!(specify_over_derived_memo(&db, input).value(&db), 11);
    db.assert_logs_len(0);

    input.set_specify(&mut db).to(true);

    assert_eq!(specify_over_derived_memo(&db, input).value(&db), 99);
    db.assert_logs_len(1);
}

#[salsa::tracked(returns(copy), specify)]
fn value<'db>(_db: &'db dyn Database, _owner: Owner<'db>) -> u32 {
    0
}

#[salsa::tracked(returns(copy))]
fn make_owner(db: &dyn Database, input: Input) -> Owner<'_> {
    let owner = Owner::new(db, 1);
    if input.specify(db) {
        value::specify(db, owner, 99);
    }
    owner
}

#[test]
fn stale_assignment_is_recomputed_without_discarding_the_owner() {
    let mut db = DiscardLoggerDatabase::default();
    let input = Input::new(&db, true);
    assert_eq!(value(&db, make_owner(&db, input)), 99);

    input.set_specify(&mut db).to(false);
    assert_eq!(value(&db, make_owner(&db, input)), 0);
    db.assert_logs_len(0);
}
