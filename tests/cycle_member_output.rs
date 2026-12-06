#![cfg(feature = "inventory")]

use salsa::{Database, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: bool,
    #[returns(copy)]
    seed: bool,
    #[returns(copy)]
    prune: bool,
}

#[salsa::tracked]
struct Report<'db> {
    #[tracked]
    #[returns(copy)]
    value: bool,
}

#[salsa::tracked(returns(copy))]
fn read<'db>(db: &'db dyn Database, report: Report<'db>) -> bool {
    report.value(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, input: Input| input.seed(db))]
fn member(db: &dyn Database, input: Input) -> bool {
    let value = producer(db, input);
    if value && input.prune(db) {
        return true;
    }
    read(db, Report::new(db, value))
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, input: Input| input.seed(db))]
fn producer(db: &dyn Database, input: Input) -> bool {
    if !input.value(db) {
        member(db, input);
    }
    input.value(db)
}

fn exit_cycle(prune: bool) {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, false, false, prune);
    assert!(!producer(&db, input));

    // The member's first read of the producer was its seed. Replaying
    // read(report) now would lock the old false field for this revision.
    input.set_value(&mut db).to(true);
    assert!(member(&db, input));
    assert!(producer(&db, input));
}

#[test]
fn member_can_update_its_output_on_cycle_exit() {
    exit_cycle(false);
}

#[test]
fn member_can_discard_its_output_on_cycle_exit() {
    exit_cycle(true);
}
