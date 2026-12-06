//! Three workers start at root, child and nested. Child sees nested's seed,
//! while nested's body calls key() and then sees root's seed. All three
//! agree with their seeds, so the first round is also the published round.

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};
use salsa::Database;

#[salsa::input]
struct Input {
    #[returns(copy)]
    anchor: bool,
}

#[salsa::interned]
struct Key<'db> {
    #[returns(copy)]
    input: Input,
}

#[salsa::tracked(returns(copy))]
fn key(db: &dyn KnobsDatabase, input: Input) -> Key<'_> {
    input.anchor(db); // Keep the interned slot reusable.
    Key::new(db, input)
}

#[salsa::tracked(returns(copy))]
fn consume<'db>(db: &'db dyn KnobsDatabase, k: Key<'db>) -> bool {
    k.input(db).anchor(db)
}

#[salsa::tracked(returns(copy), cycle_initial=|db, _, _, k: Key<'_>| !k.input(db).anchor(db))]
fn root<'db>(db: &'db dyn KnobsDatabase, k: Key<'db>) -> bool {
    let value = consume(db, k);
    child(db, k.input(db));
    !value
}

fn seed(db: &dyn KnobsDatabase, _: salsa::Id, _: Option<&bool>, input: Input) -> bool {
    input.anchor(db)
}

#[salsa::tracked(returns(copy), cycle_initial=seed)]
fn child(db: &dyn KnobsDatabase, input: Input) -> bool {
    db.signal(1);
    db.wait_for(3);
    nested(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial=seed)]
fn nested(db: &dyn KnobsDatabase, input: Input) -> bool {
    (child(db, input) || root(db, key(db, input))) && input.anchor(db)
}

#[test]
fn recheck_from_participant_without_original_callers_key() {
    crate::sync::check(|| {
        let mut db = Knobs::default();
        let db_child = db.clone();
        let db_nested = db.clone();
        let input = Input::new(&db, false);
        db.signal_on_will_block(2);
        let first = thread::spawn(move || child(&db_child, input));
        let second = thread::spawn(move || {
            db_nested.wait_for(1);
            nested(&db_nested, input)
        });
        db.wait_for(2);
        db.signal_on_will_block(3);
        assert!(root(&db, key(&db, input)));
        assert!(!first.join().unwrap());
        assert!(!second.join().unwrap());

        db.synthetic_write(salsa::Durability::LOW);
        // Child only saw the seed, so replaying its reads does not reach key().
        // Root received its key from the original caller and immediately used
        // it in consume(). That slot may now be reused.
        assert!(!child(&db, input));
    });
}
