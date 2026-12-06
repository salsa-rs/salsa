#![cfg(feature = "inventory")]

#[cfg(feature = "persistence")]
mod common;

use salsa::{Database, Setter};

#[cfg_attr(feature = "persistence", salsa::input(persist))]
#[cfg_attr(not(feature = "persistence"), salsa::input)]
struct Input {
    #[returns(copy)]
    early: u32,
    #[returns(copy)]
    late: u32,
}

#[cfg_attr(feature = "persistence", salsa::tracked(persist, returns(copy), cycle_initial = |_, _, _, _| 0))]
#[cfg_attr(not(feature = "persistence"), salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0))]
fn head(db: &dyn Database, input: Input) -> u32 {
    if participant(db, input) == 0 {
        input.early(db)
    } else {
        input.late(db)
    }
}

#[cfg_attr(feature = "persistence", salsa::tracked(persist, returns(copy), cycle_initial = |_, _, _, _| 0))]
#[cfg_attr(not(feature = "persistence"), salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0))]
fn participant(db: &dyn Database, input: Input) -> u32 {
    head(db, input)
}

#[test]
fn participant_depends_on_read_after_it_returned() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, 1, 1);
    assert_eq!(head(&db, input), 1);
    assert_eq!(participant(&db, input), 1);

    // The last participant read head's *previous* result, before head
    // read late. It becomes final only because that read yielded 1.
    input.set_late(&mut db).to(2);
    assert_eq!(participant(&db, input), 2);
    assert_eq!(head(&db, input), 2);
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

#[salsa::interned]
struct Key<'db> {
    value: u32,
}

#[salsa::tracked(returns(copy))]
fn key(db: &dyn Database, input: Input) -> Key<'_> {
    Key::new(db, input.early(db))
}

#[salsa::tracked]
fn consume<'db>(db: &'db dyn Database, key: Key<'db>) {
    key.value(db);
}

#[salsa::tracked(cycle_initial = |_, _, _, _, _| ())]
fn with_key<'db>(db: &'db dyn Database, input: Input, k: Key<'db>) {
    consume(db, k);
    through_input(db, input);
}

#[salsa::tracked(cycle_initial = |_, _, _, _| ())]
fn through_input(db: &dyn Database, input: Input) {
    with_key(db, input, key(db, input));
}

#[test]
fn member_validates_the_head_argument_before_visiting_the_run() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, 1, 1);
    with_key(&db, input, key(&db, input));

    db.synthetic_write(salsa::Durability::LOW);
    // The original entry received k from its caller. This entry must
    // validate its own call to key() before the run can check consume(k).
    through_input(&db, input);
}

#[cfg(feature = "persistence")]
#[test]
fn restored_participant_reuses_the_published_run() {
    use common::LogDatabase;
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, 1, 1);
    assert_eq!(head(&db, input), 1);
    // The participant has been published, but has not been fetched
    // separately. Its memo still has a provisional header.
    let snapshot = serde_json::to_string(&<dyn Database>::as_serialize(&mut db)).unwrap();

    let mut db = common::ExecuteValidateLoggerDatabase::default();
    <dyn Database>::deserialize(&mut db, &mut serde_json::Deserializer::from_str(&snapshot))
        .unwrap();
    db.synthetic_write(salsa::Durability::LOW);
    assert_eq!(participant(&db, input), 1);
    db.assert_logs(expect_test::expect![[r#"
        [
            "salsa_event(DidValidateMemoizedValue { database_key: participant(Id(0)) })",
        ]"#]]);
    input.set_late(&mut db).to(2);
    assert_eq!(participant(&db, input), 2);
    input.set_early(&mut db).to(0);
    assert_eq!(head(&db, input), 0);
}

#[cfg(feature = "persistence")]
#[test]
fn restored_member_requires_the_missing_participant() {
    #[salsa::tracked(persist, returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn saved(db: &dyn Database, input: Input) -> u32 {
        ephemeral(db, input)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn ephemeral(db: &dyn Database, input: Input) -> u32 {
        saved(db, input);
        input.late(db)
    }

    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, 1, 1);
    assert_eq!(saved(&db, input), 1);
    let snapshot = serde_json::to_string(&<dyn Database>::as_serialize(&mut db)).unwrap();

    let mut db = salsa::DatabaseImpl::new();
    <dyn Database>::deserialize(&mut db, &mut serde_json::Deserializer::from_str(&snapshot))
        .unwrap();
    input.set_late(&mut db).to(2);
    assert_eq!(saved(&db, input), 2);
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

/// The first iteration of inner reads head. Later it short-circuits
/// and finishes its own cycle, so head sees both a provisional read
/// and an ordinary read of the same member through the bridge.
#[test]
fn verifies_a_member_read_both_provisionally_and_after_publication() {
    thread_local! {
        static CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn head(db: &dyn Database, input: Input) -> bool {
        CALLS.set(CALLS.get() + 1);
        (bridge(db, input) && inner(db, input)) || input.early(db) != 0
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn bridge(db: &dyn Database, input: Input) -> bool {
        CALLS.set(CALLS.get() + 1);
        inner(db, input)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn inner(db: &dyn Database, input: Input) -> bool {
        CALLS.set(CALLS.get() + 1);
        inner(db, input) || head(db, input)
    }

    let mut db = salsa::DatabaseImpl::default();
    let input = Input::new(&db, 1, 0);
    assert!(head(&db, input));
    db.synthetic_write(salsa::Durability::LOW);
    CALLS.set(0);
    assert!(head(&db, input));
    assert_eq!(CALLS.get(), 0);
    input.set_early(&mut db).to(0);
    assert!(!head(&db, input));
}

/// Inner initially reads outer's seed, then converges without calling outer.
/// Outer subsequently calls consumer, which reads the finished inner. Replaying
/// that later call during inner's proof would try to claim consumer again.
#[test]
fn provisional_read_excludes_a_later_call_to_its_consumer() {
    thread_local! {
        static CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, input: Input) -> bool {
        CALLS.set(CALLS.get() + 1);
        if outer(db, input) {
            consumer(db, input)
        } else {
            inner(db, input)
        }
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn inner(db: &dyn Database, input: Input) -> bool {
        CALLS.set(CALLS.get() + 1);
        inner(db, input) || outer(db, input) || input.early(db) != 0
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn consumer(db: &dyn Database, input: Input) -> bool {
        CALLS.set(CALLS.get() + 1);
        inner(db, input)
    }

    let mut db = salsa::DatabaseImpl::default();
    let input = Input::new(&db, 1, 0);
    assert!(outer(&db, input));
    db.synthetic_write(salsa::Durability::LOW);
    CALLS.set(0);
    assert!(consumer(&db, input));
    assert_eq!(CALLS.get(), 0);
    input.set_early(&mut db).to(0);
    assert!(!consumer(&db, input));
}
