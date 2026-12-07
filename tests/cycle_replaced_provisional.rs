#![cfg(feature = "inventory")]

//! Keep the dependencies of every provisional value consumed by a query.

use salsa::{Database, Setter};

#[salsa::interned]
struct Value<'db> {
    #[returns(copy)]
    value: u32,
}

#[salsa::input]
struct Input {
    #[returns(copy)]
    enabled: bool,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn outer(db: &dyn Database, input: Input) -> bool {
    if participant(db, input) {
        consumer(db, input);
    }
    true
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn participant(db: &dyn Database, input: Input) -> bool {
    outer(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| None)]
fn consumer<'db>(db: &'db dyn Database, input: Input) -> Option<Value<'db>> {
    if let Some(value) = consumer(db, input) {
        return Some(value);
    }
    // After the input changes, these fetches return Some(value), then None.
    // Keep the first value while the second fetch replaces the producer's memo.
    let first = producer(db, input);
    inner(db, input);
    producer(db, input);
    first
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| None)]
fn producer<'db>(db: &'db dyn Database, input: Input) -> Option<Value<'db>> {
    if !inner(db, input) {
        input.enabled(db);
        Some(Value::new(db, 432))
    } else {
        if !input.enabled(db) {
            outer(db, input);
        }
        None
    }
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn inner(db: &dyn Database, input: Input) -> bool {
    if input.enabled(db) && !outer(db, input) {
        producer(db, input);
    }
    true
}

#[test]
fn retains_dependencies_of_first_provisional_value() {
    let mut db = salsa::DatabaseImpl::default();
    let input = Input::new(&db, false);
    assert!(outer(&db, input));
    input.set_enabled(&mut db).to(true);
    assert!(outer(&db, input));
    assert_eq!(
        consumer(&db, input).map(|value| value.value(&db)),
        Some(432)
    );

    // This must validate the retained interned value through its original edge.
    db.synthetic_write(salsa::Durability::LOW);
    assert_eq!(
        consumer(&db, input).map(|value| value.value(&db)),
        Some(432)
    );
}
