//! While head validates its old history, side re-executes and returns
//! an equal result. Tail concurrently validates its prefix, which stops
//! at middle's seed, and starts executing. Head's verification finishes
//! before tail calls middle. Reusing the now-valid middle from the old
//! solve would hide the recursive edge that selects tail's fallback.

use salsa::Setter;

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: u32,
    #[returns(copy)]
    edited: bool,
}

#[salsa::tracked(returns(copy), cycle_result = |db, _, input: Input| input.value(db))]
fn head(db: &dyn KnobsDatabase, input: Input) -> u32 {
    // Also release the barriers if head needs a full execution.
    db.signal(3);
    let result = middle(db, input);
    side(db, input);
    result
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| ())]
fn side(db: &dyn KnobsDatabase, input: Input) {
    if input.edited(db) {
        db.signal(1);
        db.wait_for(2);
    }
}

#[salsa::tracked(returns(copy), cycle_result = |db, _, input: Input| input.value(db))]
fn middle(db: &dyn KnobsDatabase, input: Input) -> u32 {
    tail(db, input);
    head(db, input)
}

#[salsa::tracked(returns(copy), cycle_result = |db, _, input: Input| input.value(db))]
fn tail(db: &dyn KnobsDatabase, input: Input) -> u32 {
    db.signal(2);
    db.wait_for(3);
    middle(db, input) + 2
}

#[test_log::test]
fn concurrently_validating_a_sibling_preserves_the_fallback() {
    crate::sync::check(|| {
        let mut db = Knobs::default();
        let input = Input::new(&db, 1, false);
        assert_eq!(head(&db, input), 1);
        assert_eq!(tail(&db, input), 1);

        input.set_edited(&mut db).to(true);
        db.signal.reset();
        let other = db.clone();
        db.signal_on_will_block(3);
        let worker = thread::spawn(move || {
            let result = head(&other, input);
            other.signal(3);
            result
        });

        db.wait_for(1);
        let result = tail(&db, input);
        db.signal(2);
        assert_eq!(worker.join().unwrap(), 1);
        assert_eq!(result, 1);
    });
}
