#![cfg(feature = "inventory")]

use salsa::Database;

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: bool,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn outer(db: &dyn Database, input: Input) -> bool {
    (outer(db, input) && inner(db, input)) || input.value(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn inner(db: &dyn Database, input: Input) -> bool {
    participant(db, input) || bridge(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn bridge(db: &dyn Database, input: Input) -> bool {
    outer(db, input) || input.value(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn participant(db: &dyn Database, input: Input) -> bool {
    inner(db, input)
}

// An old dependency can start an inner cycle during validation; its
// participant observes the initial false seed. A second call to the inner
// head must advance its iteration before reusing that participant.
#[test]
fn validation_reenters_inner_head_after_seed_changed() {
    let mut db = salsa::DatabaseImpl::default();
    let input = Input::new(&db, true);
    assert!(outer(&db, input));
    db.synthetic_write(salsa::Durability::LOW);
    assert!(outer(&db, input));
    assert!(participant(&db, input));
}
