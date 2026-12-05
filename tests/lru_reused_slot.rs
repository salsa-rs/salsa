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
