#![cfg(feature = "inventory")]

use salsa::{Database, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    enabled: bool,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn entry(db: &dyn Database, input: Input) -> bool {
    choose(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn choose(db: &dyn Database, input: Input) -> bool {
    forward(db, input, false) || forward(db, input, true)
}

#[salsa::tracked(returns(copy))]
fn forward(db: &dyn Database, input: Input, use_gate: bool) -> bool {
    if use_gate {
        gate(db, input)
    } else {
        entry(db, input)
    }
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn gate(db: &dyn Database, input: Input) -> bool {
    input.enabled(db) && choose(db, input)
}

// Checking the old forward(true) dependency could re-execute gate and
// choose while forward still holds its validation claim. Only the real
// entry points know how to supply a seed for that cycle.
#[test]
fn verification_avoids_creating_a_head_without_recovery() {
    let mut db = salsa::DatabaseImpl::default();
    let input = Input::new(&db, false);
    assert!(!entry(&db, input));
    input.set_enabled(&mut db).to(true);
    assert!(!entry(&db, input));
}
