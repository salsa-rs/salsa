#![cfg(feature = "inventory")]

use salsa::{Database, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    early: u32,
    #[returns(copy)]
    late: u32,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn head(db: &dyn Database, input: Input) -> u32 {
    if participant(db, input) == 0 {
        input.early(db)
    } else {
        input.late(db)
    }
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn participant(db: &dyn Database, input: Input) -> u32 {
    head(db, input)
}

#[test]
fn participant_depends_on_read_from_first_round() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, 1, 1);
    assert_eq!(head(&db, input), 1);
    assert_eq!(participant(&db, input), 1);

    // The final execution of head only read late, but the new value
    // of early makes it converge immediately.
    input.set_early(&mut db).to(0);
    assert_eq!(participant(&db, input), 0);
    assert_eq!(head(&db, input), 0);
}

thread_local! {
    static CURRENT: std::cell::Cell<u32> = const { std::cell::Cell::new(1) };
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn reads_untracked(db: &dyn Database) -> u32 {
    observes_untracked(db);
    db.report_untracked_read();
    CURRENT.get()
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn observes_untracked(db: &dyn Database) -> u32 {
    reads_untracked(db)
}

#[test]
fn late_untracked_read_reaches_participant() {
    CURRENT.set(1);
    let mut db = salsa::DatabaseImpl::new();
    assert_eq!(reads_untracked(&db), 1);
    assert_eq!(observes_untracked(&db), 1);

    CURRENT.set(2);
    db.synthetic_write(salsa::Durability::LOW);
    assert_eq!(observes_untracked(&db), 2);
}
