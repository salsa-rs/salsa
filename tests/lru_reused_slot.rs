#![cfg(feature = "inventory")]

//! A tracked struct slot that is freed and reused gets a new `Id` generation. The LRU must
//! track the slot, otherwise the stale entry evicts the memo of the slot's new, live occupant.

mod common;
use common::LogDatabase;

use salsa::{Database as _, Setter as _};
use test_log::test;

#[salsa::input]
struct MyInput {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked]
struct Node<'db> {
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy))]
fn make<'db>(db: &'db dyn LogDatabase, input: MyInput) -> Node<'db> {
    Node::new(db, input.field(db))
}

#[salsa::tracked(returns(copy), lru = 2)]
fn eval<'db>(db: &'db dyn LogDatabase, node: Node<'db>) -> u32 {
    db.push_log(format!("eval({})", node.value(db)));
    node.value(db)
}

#[test]
fn lru_does_not_evict_live_value_through_stale_generation() {
    let mut db = common::LoggerDatabase::default();
    let input = MyInput::new(&db, 1);

    // Each change replaces the node; the third reuses the first node's slot.
    for value in 1..=3 {
        input.set_field(&mut db).to(value);
        assert_eq!(eval(&db, make(&db, input)), value);
    }
    db.clear_logs();

    // Only one node is live and the capacity is two, so nothing may be evicted.
    db.trigger_eviction();
    assert_eq!(eval(&db, make(&db, input)), 3);
    db.assert_logs_len(0);
}

#[test]
fn lru_evicts_reused_slot_not_a_recent_value() {
    let mut db = common::LoggerDatabase::default();
    let input = MyInput::new(&db, 1);
    let a = MyInput::new(&db, 100);
    let b = MyInput::new(&db, 200);

    for value in 1..=3 {
        input.set_field(&mut db).to(value);
        eval(&db, make(&db, input));
    }
    eval(&db, make(&db, a));
    eval(&db, make(&db, b));
    db.clear_logs();

    // Three live values, capacity two: only the least recently used one may go.
    db.trigger_eviction();
    eval(&db, make(&db, a));
    eval(&db, make(&db, b));
    eval(&db, make(&db, input));
    db.assert_logs(expect_test::expect![[r#"
        [
            "eval(3)",
        ]"#]]);
}
