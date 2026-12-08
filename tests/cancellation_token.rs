#![cfg(feature = "inventory")]
//! Test that `DeriveWithDb` is correctly derived.

mod common;

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Barrier,
    thread,
};

use expect_test::expect;
use salsa::{Cancelled, Database};

use crate::common::LogDatabase;

#[salsa::input(debug)]
struct MyInput {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked(returns(copy))]
fn a(db: &dyn Database, input: MyInput) -> u32 {
    BARRIER.wait();
    BARRIER2.wait();
    b(db, input)
}
#[salsa::tracked(returns(copy))]
fn b(db: &dyn Database, input: MyInput) -> u32 {
    input.field(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn panicking_cycle_query(_db: &dyn Database) -> u32 {
    panic!("boom")
}

#[salsa::tracked(returns(copy))]
fn uncancelled_query(_db: &dyn Database) -> u32 {
    1
}

#[salsa::tracked(returns(copy))]
fn cancel_after_cycle_panic(db: &dyn Database) -> u32 {
    assert!(catch_unwind(AssertUnwindSafe(|| panicking_cycle_query(db))).is_err());
    db.cancellation_token().cancel();
    uncancelled_query(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn cancel_before_nested_cycle_panic(db: &dyn Database) -> u32 {
    db.cancellation_token().cancel();
    let panic = catch_unwind(AssertUnwindSafe(|| panicking_cycle_query(db))).unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"boom"));
    uncancelled_query(db)
}

static BARRIER: Barrier = Barrier::new(2);
static BARRIER2: Barrier = Barrier::new(2);

#[test]
fn cancellation_token() {
    let db = common::EventLoggerDatabase::default();
    let token = db.cancellation_token();
    let input = MyInput::new(&db, 22);
    let res = Cancelled::catch(|| {
        thread::scope(|s| {
            s.spawn(|| {
                BARRIER.wait();
                token.cancel();
                BARRIER2.wait();
            });
            a(&db, input)
        })
    });
    assert!(matches!(res, Err(Cancelled::Local)), "{res:?}");
    drop(res);
    db.assert_logs(expect![[r#"
        [
            "WillCheckCancellation",
            "WillExecute { database_key: a(Id(0)) }",
            "WillCheckCancellation",
        ]"#]]);
    thread::spawn(|| {
        BARRIER.wait();
        BARRIER2.wait();
    });
    a(&db, input);
    db.assert_logs(expect![[r#"
        [
            "WillCheckCancellation",
            "WillExecute { database_key: a(Id(0)) }",
            "WillCheckCancellation",
            "WillExecute { database_key: b(Id(0)) }",
        ]"#]]);
}

#[test]
fn reattaching_the_same_database_preserves_cancellation() {
    let db = common::LoggerDatabase::default();
    let token = db.cancellation_token();

    salsa::attach(&db, || {
        salsa::attach_allow_change(&db as &dyn LogDatabase, || token.cancel());
        assert!(token.is_cancelled());
    });
    assert!(!token.is_cancelled());
}

#[salsa::db]
#[derive(Default)]
#[repr(C)]
struct Outer {
    inner: common::LoggerDatabase,
    storage: salsa::Storage<Self>,
}

#[salsa::db]
impl Database for Outer {}

#[test]
#[should_panic(expected = "Cannot change database mid-query")]
fn attach_rejects_a_different_database_at_the_same_address() {
    let outer = Outer::default();
    salsa::attach(&outer, || salsa::attach(&outer.inner, || ()));
}

#[test]
#[should_panic(expected = "Cannot change database mid-query")]
fn memo_hit_rejects_a_different_database_at_the_same_address() {
    let outer = Outer::default();
    uncancelled_query(&outer.inner);
    salsa::attach(&outer, || uncancelled_query(&outer.inner));
}

#[test]
fn cancelled_switch_restores_the_outer_query_handle() {
    let outer = common::LoggerDatabase::default();
    let inner = outer.clone();

    salsa::attach(&outer, || {
        let result = Cancelled::catch(|| {
            salsa::attach_allow_change(&inner, || {
                inner.cancellation_token().cancel();
                uncancelled_query(&inner)
            })
        });
        assert!(matches!(result, Err(Cancelled::Local)));
        assert!(!inner.cancellation_token().is_cancelled());
        assert_eq!(uncancelled_query(&outer), 1);
    });
}

#[test]
fn switching_to_a_database_at_the_same_address() {
    let outer = Outer::default();
    let inner = &outer.inner;
    assert!(std::ptr::addr_eq(&outer, inner));

    let attached_token = || salsa::with_attached_database(|db| db.cancellation_token()).unwrap();
    salsa::attach(&outer, || {
        outer.cancellation_token().cancel();
        salsa::attach_allow_change(inner, || {
            attached_token().cancel();
            assert!(inner.cancellation_token().is_cancelled());
        });
        assert!(!inner.cancellation_token().is_cancelled());
        assert!(attached_token().is_cancelled());
    });
}

#[test]
fn cancellation_is_restored_after_cycle_panic() {
    let db = common::LoggerDatabase::default();
    let result = Cancelled::catch(|| cancel_after_cycle_panic(&db));
    assert!(matches!(result, Err(Cancelled::Local)), "{result:?}");
}

#[test]
fn nested_cycle_panic_defers_cancellation_until_outer_query_returns() {
    let db = common::LoggerDatabase::default();
    salsa::attach(&db, || {
        assert_eq!(cancel_before_nested_cycle_panic(&db), 1);
        let result = Cancelled::catch(|| uncancelled_query(&db));
        assert!(matches!(result, Err(Cancelled::Local)), "{result:?}");
    });
}

#[test]
fn nested_attachment_keeps_cancellation_until_outer_detach() {
    let db = common::LoggerDatabase::default();
    let view: &dyn LogDatabase = &db;
    let token = db.cancellation_token();

    salsa::attach(view, || {
        salsa::attach(&db as &dyn Database, || {
            salsa::attach_allow_change(view, || token.cancel());
            assert!(token.is_cancelled());
        });
        assert!(token.is_cancelled());
    });

    assert!(!token.is_cancelled());
    assert!(salsa::with_attached_database(|_| ()).is_none());
}

#[test]
#[should_panic(expected = "Cannot change database mid-query")]
fn nested_attachment_rejects_another_database() {
    let db = common::LoggerDatabase::default();
    let other = common::LoggerDatabase::default();
    let view: &dyn LogDatabase = &db;

    salsa::attach(view, || salsa::attach(&other as &dyn Database, || ()));
}
