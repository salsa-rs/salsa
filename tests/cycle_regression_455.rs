#![cfg(feature = "inventory")]

use salsa::{Database, Setter};

#[salsa::tracked(returns(copy))]
fn memoized(db: &dyn Database, input: MyInput) -> u32 {
    memoized_a(db, MyTracked::new(db, input.field(db)))
}

#[salsa::tracked(returns(copy), cycle_initial=cycle_initial)]
fn memoized_a<'db>(db: &'db dyn Database, tracked: MyTracked<'db>) -> u32 {
    MyTracked::new(db, 0);
    memoized_b(db, tracked)
}

fn cycle_initial(
    _db: &dyn Database,
    _id: salsa::Id,
    _last_provisional_value: Option<&u32>,
    _input: MyTracked,
) -> u32 {
    0
}

// The original bug assigned the tracked output created by a to b during recovery.
// Keep recovery enabled on b as well as the entry query a.
#[salsa::tracked(returns(copy), cycle_initial=cycle_initial)]
fn memoized_b<'db>(db: &'db dyn Database, tracked: MyTracked<'db>) -> u32 {
    increment(db, tracked)
}

// An ordinary participant must also recompute when a advances to the next iteration.
#[salsa::tracked(returns(copy))]
fn increment<'db>(db: &'db dyn Database, tracked: MyTracked<'db>) -> u32 {
    let incr = tracked.field(db);
    let a = memoized_a(db, tracked);
    // With steps 2 and 3 the first multiples above 8 are 10 and 9.
    let limit = 9_u32.next_multiple_of(incr);
    a.saturating_add(incr).min(limit)
}

#[salsa::input]
struct MyInput {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked]
struct MyTracked<'db> {
    #[returns(copy)]
    field: u32,
}

#[test]
fn cycle_memoized() {
    let mut db = salsa::DatabaseImpl::new();
    let input = MyInput::new(&db, 2);
    assert_eq!(memoized(&db, input), 10);
    input.set_field(&mut db).to(3);
    assert_eq!(memoized(&db, input), 9);
}
