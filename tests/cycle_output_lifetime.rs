#![cfg(feature = "inventory")]

use salsa::{Database, DatabaseImpl, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    enabled: bool,
    #[returns(copy)]
    keep: bool,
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

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn head(db: &dyn Database, input: Input) -> bool {
    if input.enabled(db) {
        return true;
    }
    member(db, input);
    false
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn member(db: &dyn Database, input: Input) -> bool {
    let value = read(db, Report::new(db, input.keep(db)));
    head(db, input) && value
}

#[test]
fn fewer_rounds_discard_reports_created_before_the_back_edge() {
    let mut db = DatabaseImpl::new();
    let input = Input::new(&db, false, true);
    assert!(!head(&db, input));

    // The second round used a distinct report. Replaying its accessor
    // here would lock the slot that the single new execution must discard.
    input.set_enabled(&mut db).to(true);
    assert!(member(&db, input));
}

#[test]
fn discard_report_created_from_provisional_identity() {
    #[salsa::tracked]
    struct Report<'db> {
        #[returns(copy)]
        input: Input,
        #[returns(copy)]
        value: bool,
    }

    #[salsa::tracked(returns(copy))]
    fn read<'db>(db: &'db dyn Database, report: Report<'db>) -> bool {
        report.input(db).keep(db) || report.value(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |db, _, _, input: Input| input.keep(db))]
    fn head(db: &dyn Database, input: Input) -> bool {
        input.enabled(db) || participant(db, input)
    }

    #[salsa::tracked(returns(copy))]
    fn participant(db: &dyn Database, input: Input) -> bool {
        let value = head(db, input);
        read(db, Report::new(db, input, value))
    }

    let fresh = DatabaseImpl::new();
    assert!(participant(&fresh, Input::new(&fresh, true, false)));

    let mut db = DatabaseImpl::new();
    let input = Input::new(&db, false, false);
    assert!(!head(&db, input));

    // The old report had 'false' in its identity, from head's seed.
    // Replaying read(old_report) locks the ID that participant must discard.
    input.set_enabled(&mut db).to(true);
    assert!(participant(&db, input));
}

#[test]
fn a_call_after_a_provisional_output_can_be_specified_in_a_later_revision() {
    #[salsa::tracked]
    struct Key<'db> {
        #[returns(copy)]
        input: Input,
    }

    #[salsa::tracked(returns(copy))]
    fn key(db: &dyn Database, input: Input) -> Key<'_> {
        let key = Key::new(db, input);
        if input.enabled(db) {
            value::specify(db, key, true);
        }
        key
    }

    #[salsa::tracked(specify, returns(copy))]
    fn value(db: &dyn Database, key: Key<'_>) -> bool {
        key.input(db).keep(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn cycle(db: &dyn Database, key: Key<'_>) -> bool {
        let previous = cycle(db, key);
        Report::new(db, previous);
        value(db, key)
    }

    let mut db = DatabaseImpl::new();
    let input = Input::new(&db, false, false);
    assert!(!cycle(&db, key(&db, input)));

    // The key has the same identity and keep hasn't changed. The assignment
    // replaces the derived memo whose only dependency was keep.
    input.set_enabled(&mut db).to(true);
    assert!(cycle(&db, key(&db, input)));
}
