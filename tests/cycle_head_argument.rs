#![cfg(feature = "inventory")]

use salsa::{Database, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    seed: u32,
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked]
struct Key<'db> {
    #[tracked]
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy))]
fn create_key(db: &dyn Database, input: Input) -> Key<'_> {
    Key::new(db, input.value(db))
}

#[salsa::tracked(returns(copy))]
fn read(db: &dyn Database, key: Key<'_>) -> u32 {
    key.value(db)
}

// With two arguments the head's memo is keyed by an interned tuple.
#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, _, key| read(db, key))]
fn head(db: &dyn Database, input: Input, key: Key<'_>) -> u32 {
    let value = read(db, key);
    bridge(db, input);
    value
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, input: Input| input.seed(db))]
fn bridge(db: &dyn Database, input: Input) -> u32 {
    leaf(db, input);
    head(db, input, create_key(db, input))
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 1)]
fn leaf(db: &dyn Database, input: Input) -> u32 {
    bridge(db, input)
}

#[test]
fn reenter_through_leaf_before_creating_heads_argument() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, 1, 1);
    assert_eq!(head(&db, input, create_key(&db, input)), 1);

    // Leaf only observed bridge's seed. Jumping from there to the
    // publishing head would lock the old field in read() before
    // create_key() could replace it.
    input.set_value(&mut db).to(2);
    assert_eq!(leaf(&db, input), 2);
    assert_eq!(create_key(&db, input).value(&db), 2);
}
