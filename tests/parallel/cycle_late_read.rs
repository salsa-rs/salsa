//! Three workers start simultaneously. Root asks for child. Child reads
//! nested's seed, while nested observes root's seed and then reads an
//! input. All three agree with their own seeds and can immediately
//! converge. Child must inherit the late input through that decision.
use salsa::Setter;

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::input]
struct Input {
    #[returns(copy)]
    anchor: bool,
    #[returns(copy)]
    late: bool,
}

fn seed(db: &dyn KnobsDatabase, _: salsa::Id, _: Option<&bool>, input: Input) -> bool {
    // Keep the initializer at the same durability as the eventual result,
    // so one round suffices even though the final input arrives later.
    input.anchor(db)
}

#[salsa::tracked(returns(copy), cycle_initial=|db, _, _, input: Input| !input.anchor(db))]
fn root(db: &dyn KnobsDatabase, input: Input) -> bool {
    child(db, input);
    true
}

#[salsa::tracked(returns(copy), cycle_initial=seed)]
fn child(db: &dyn KnobsDatabase, input: Input) -> bool {
    db.signal(1);
    db.wait_for(3);
    nested(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial=seed)]
fn nested(db: &dyn KnobsDatabase, input: Input) -> bool {
    (child(db, input) || root(db, input)) && input.late(db)
}

#[test]
fn captures_nested_completion_after_feedback() {
    crate::sync::check(|| {
        let mut db = Knobs::default();
        let db_child = db.clone();
        let db_nested = db.clone();
        let input = Input::new(&db, false, false);
        db.signal_on_will_block(2);
        let first = thread::spawn(move || child(&db_child, input));
        let second = thread::spawn(move || {
            db_nested.wait_for(1);
            nested(&db_nested, input)
        });
        db.wait_for(2);
        db.signal_on_will_block(3);
        assert!(root(&db, input));
        assert!(!first.join().unwrap());
        assert!(!second.join().unwrap());

        input.set_late(&mut db).to(true);
        assert!(child(&db, input));
    });
}
