use salsa::{Cancelled, Database};

use crate::setup::{Knobs, KnobsDatabase};
use crate::sync::thread;

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: u32,
}

/// A query with cycle recovery that will be interrupted by LRU eviction.
/// This uses `cycle_initial` which gives it `FallbackImmediate` cycle recovery strategy,
/// meaning it goes through `execute_maybe_iterate` and has `PoisonProvisionalIfPanicking`.
#[salsa::tracked(returns(copy), cycle_initial = cycle_initial)]
fn cycle_query(db: &dyn KnobsDatabase, input: Input) -> u32 {
    // Signal that we've started the cycle query
    db.signal(1);
    // Wait for signal that the cancellation flag has been set
    db.wait_for(2);
    // This fetch will check for cancellation and throw PendingWrite
    inner_query(db, input)
}

#[salsa::tracked(returns(copy))]
fn inner_query(db: &dyn KnobsDatabase, input: Input) -> u32 {
    input.value(db)
}

fn cycle_initial(
    _db: &dyn KnobsDatabase,
    _id: salsa::Id,
    _last_provisional_value: Option<&u32>,
    _input: Input,
) -> u32 {
    0
}

fn interrupt_with_eviction() -> (Knobs, Input) {
    let mut db = Knobs::default();
    let input = Input::new(&db, 42);
    let reader = db.clone();
    db.signal_on_did_cancel(2);

    let t1 = thread::spawn(move || Cancelled::catch(|| cycle_query(&reader, input)));
    db.wait_for(1);
    db.trigger_lru_eviction();
    assert_outcome!(t1.join().unwrap(), Err(Cancelled::PendingWrite), without_signals: Ok(42));
    (db, input)
}

#[test]
fn lru_eviction_recomputes_cycle_query() {
    crate::sync::check(|| {
        let (db, input) = interrupt_with_eviction();
        assert_eq!(cycle_query(&db, input), 42);
    });
}

/// Local cancellation is disabled during cycle iteration.
#[test]
fn local_cancellation_does_not_poison_cycle_query() {
    crate::sync::check(|| {
        let db = Knobs::default();
        let input = Input::new(&db, 42);
        let reader = db.clone();
        let token = reader.cancellation_token();
        let t1 = thread::spawn(move || Cancelled::catch(|| cycle_query(&reader, input)));

        db.wait_for(1);
        token.cancel();
        db.signal(2);

        assert_eq!(cycle_query(&db, input), 42);
        assert_outcome!(t1.join().unwrap(), Ok(42), without_signals: Err(Cancelled::Local));
    });
}

#[test]
fn revision_bump_after_cancellation_recomputes_cycle_query() {
    crate::sync::check(|| {
        let (mut db, input) = interrupt_with_eviction();
        assert_eq!(cycle_query(&db, input), 42);
        db.synthetic_write(salsa::Durability::HIGH);
        assert_eq!(cycle_query(&db, input), 42);
    });
}
