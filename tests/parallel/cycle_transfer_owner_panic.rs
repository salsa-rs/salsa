use std::panic::catch_unwind;

use salsa::{Cancelled, Setter};

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::input]
struct Input {
    #[returns(copy)]
    epoch: u32,
    #[returns(copy)]
    nested: bool,
}

#[derive(Clone, Debug, Eq)]
struct Value {
    epoch: u32,
    value: u32,
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        // Fixpoint comparisons stay within one epoch. Comparing against the old
        // memo during backdating panics after the participant has finalized.
        if self.epoch != other.epoch {
            panic!("panic during backdating after convergence");
        }
        self.value == other.value
    }
}

#[salsa::tracked(returns(clone), cycle_initial = initial_owner)]
fn owner(db: &dyn KnobsDatabase, input: Input) -> Value {
    Value {
        epoch: input.epoch(db),
        value: participant(db, input),
    }
}

fn initial_owner(
    db: &dyn KnobsDatabase,
    _: salsa::Id,
    _last_provisional_value: Option<&Value>,
    input: Input,
) -> Value {
    Value {
        epoch: input.epoch(db),
        value: 0,
    }
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn participant(db: &dyn KnobsDatabase, input: Input) -> u32 {
    if input.epoch(db) == 1 {
        db.signal(1);
        db.wait_for(2);
    }
    let mut value = owner(db, input).value;
    if input.nested(db) {
        value = value.max(inner(db, input));
    }
    (value + 1).min(3)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn inner(db: &dyn KnobsDatabase, input: Input) -> u32 {
    participant(db, input)
}

// Regression test for panic propagation when two threads evaluate mutually
// recursive queries. The test first caches their results, changes an input, then
// starts one thread evaluating `participant` and another evaluating `owner`.
// The cycle converges, but `owner` panics when comparing its new result with the
// cached result from the previous revision. The waiting participant thread must
// also report a panic, rather than successfully returning a value.
//
// Internally, `participant` transfers its claim to `owner` and waits for it.
// Previously, this wait discarded `WaitResult::Panicked` and retried the fetch,
// which returned the already-finalized participant memo. It must instead
// propagate `Cancelled::PropagatedPanic`.
#[test]
fn transfer_wait_propagates_panic_after_convergence() {
    crate::sync::check(|| check_transfer_wait_propagates_panic(false));
}

#[test]
fn nested_transfer_wait_propagates_panic_after_convergence() {
    // In addition to owner -> participant -> owner, form participant -> inner ->
    // participant so that a cycle head transfers through try_complete_cycle_head.
    crate::sync::check(|| check_transfer_wait_propagates_panic(true));
}

fn check_transfer_wait_propagates_panic(nested: bool) {
    let mut db = Knobs::default();
    let input = Input::new(&db, 0, nested);
    assert_eq!(owner(&db, input).value, 3);

    input.set_epoch(&mut db).to(1);
    let db_waiter = db.clone();
    let db_owner = db.clone();
    db_owner.signal_on_will_block(2);

    // Start the participant first, then make the owner block on it. The
    // participant closes the cycle and transfers its claim to the owner.
    let waiter = thread::spawn(move || Cancelled::catch(|| participant(&db_waiter, input)));
    db.wait_for(1);
    let owner = thread::spawn(move || catch_unwind(|| owner(&db_owner, input)));

    let owner_result = owner
        .join()
        .unwrap()
        .map_err(|err| *err.downcast::<&str>().unwrap());
    let waiter_result = waiter.join().unwrap();

    // If the participant becomes the cycle head, the owner can finalize
    // without backdating. In that case both readers must succeed.
    assert_outcome!(
        (owner_result, waiter_result),
        (Err("panic during backdating after convergence"), Err(Cancelled::PropagatedPanic)),
        without_signals: (Ok(Value { epoch: 1, value: 3 }), Ok(3)),
    );
}
