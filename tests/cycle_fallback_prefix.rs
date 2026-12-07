#![cfg(feature = "inventory")]

use salsa::{Database, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: u32,
}

// Only the publishing head has a tuple key. Tail's first read stops
// at the seed for middle, before it encounters the tuple argument.
#[salsa::tracked(returns(copy), cycle_result = |db, _, input: Input, _| input.value(db))]
fn head(db: &dyn Database, input: Input, _tag: ()) -> u32 {
    middle(db, input)
}

#[salsa::tracked(returns(copy), cycle_result = |db, _, input: Input| input.value(db))]
fn middle(db: &dyn Database, input: Input) -> u32 {
    tail(db, input);
    head(db, input, ())
}

#[salsa::tracked(returns(copy), cycle_result = |db, _, input: Input| input.value(db))]
fn tail(db: &dyn Database, input: Input) -> u32 {
    middle(db, input) + 2
}

#[test]
fn revalidating_a_prefix_preserves_its_fallback() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, 1);
    let other = Input::new(&db, 0);

    assert_eq!(head(&db, input, ()), 1);
    assert_eq!(tail(&db, input), 1);

    // Validation re-enters tail to establish the publishing head's
    // argument. Reusing middle's cached 1 here would hide the backedge
    // to tail and let its body produce 3.
    other.set_value(&mut db).to(1);
    assert_eq!(tail(&db, input), 1);

    input.set_value(&mut db).to(2);
    assert_eq!(tail(&db, input), 2);
}
