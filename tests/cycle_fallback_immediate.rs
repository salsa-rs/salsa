#![cfg(feature = "inventory")]

//! It is possible to omit the `cycle_fn`, only specifying `cycle_result` in which case
//! an immediate fallback value is used as the cycle handling opposed to doing a fixpoint resolution.

#[salsa::tracked(returns(copy), cycle_result=db_)]
fn one_o_one(db: &dyn salsa::Database) -> u32 {
    let val = one_o_one(db);
    val + 1
}

// These callback names must not be shadowed by generated adapter parameters.
fn db_(_db: &dyn salsa::Database, _id: salsa::Id) -> u32 {
    100
}

#[test_log::test]
fn simple() {
    let db = salsa::DatabaseImpl::default();

    assert_eq!(one_o_one(&db), 100);
}

#[salsa::tracked(returns(copy), cycle_result=id_)]
fn two_queries1(db: &dyn salsa::Database) -> i32 {
    two_queries2(db) + 1
}

#[salsa::tracked(returns(copy), cycle_result=id_)]
fn two_queries2(db: &dyn salsa::Database) -> i32 {
    two_queries1(db)
}

fn id_(_db: &dyn salsa::Database, _id: salsa::Id) -> i32 {
    1
}

#[test]
fn two_queries() {
    let db = salsa::DatabaseImpl::default();

    assert_eq!(two_queries1(&db), 1);
    assert_eq!(two_queries2(&db), 1);
}

#[salsa::input]
struct Key {
    #[returns(copy)]
    cyclic: bool,
}

#[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1, lru = 1)]
fn a(db: &dyn salsa::Database, key: Key) -> u32 {
    if key.cyclic(db) { b(db, key) + 2 } else { 0 }
}

#[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
fn b(db: &dyn salsa::Database, key: Key) -> u32 {
    a(db, key)
}

#[test]
fn evicted_head_still_uses_its_fallback() {
    use salsa::{Database, Setter};

    let mut db = salsa::DatabaseImpl::default();
    let x = Key::new(&db, true);
    let y = Key::new(&db, false);
    assert_eq!(a(&db, x), 1);
    a(&db, y);
    db.trigger_lru_eviction();

    // B's cached 1 would let the body of A return 3 without hitting the cycle.
    assert_eq!(a(&db, x), 1);

    x.set_cyclic(&mut db).to(false);
    assert_eq!(a(&db, x), 0);
}

#[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1, lru = 1)]
fn fallback(db: &dyn salsa::Database, key: Key) -> u32 {
    if key.cyclic(db) {
        sibling(db, key) + 2
    } else {
        0
    }
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0, cycle_fn = |_, _, _, _, _| 0, lru = 1)]
fn sibling(db: &dyn salsa::Database, key: Key) -> u32 {
    if key.cyclic(db) { fallback(db, key) } else { 0 }
}

#[test]
fn restoring_a_sibling_then_the_fallback_preserves_the_solve() {
    use salsa::{Durability, Setter};
    let mut db = salsa::DatabaseImpl::new();
    let x = Key::builder(true).durability(Durability::HIGH).new(&db);
    let y = Key::new(&db, false);
    assert_eq!(fallback(&db, x), 1);

    sibling(&db, y);
    y.set_cyclic(&mut db).to(false); // Evict sibling(x).
    // The sibling can reconstruct 1 from fallback(x). Starting a new
    // solve through sibling(x) would select its recovery value (0).
    assert_eq!(sibling(&db, x), 1);

    fallback(&db, y);
    y.set_cyclic(&mut db).to(false); // Evict fallback(x).
    // Reusing the restored sibling here would mask the recursion.
    assert_eq!(fallback(&db, x), 1);

    x.set_cyclic(&mut db).to(false);
    assert_eq!(fallback(&db, x), 0);
}
