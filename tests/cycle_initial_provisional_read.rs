#![cfg(feature = "inventory")]

//! Initializers can depend on provisional results from an already established cycle.
//!
//! This pattern is strongly discouraged, but occurs in real-world code, including ty's annotation
//! inference. This test preserves support for that existing usage.
//!
//! `outer` calls itself first, installing an initial value read from `input.value`, then calls
//! `inner`. `inner` also calls itself; its initializer reads the provisional value of `outer`.
//! This records a dependency inside an initializer while the outer query is still running.
//!
//! The initializer depends on the earlier execution of `outer` that produced the
//! provisional value. Re-entering `outer` by key would walk back into its current memo.
//!
//! A synthetic write advances the revision without changing the input. Following the
//! earlier execution validates both results and the log stays empty.

use salsa::{Database, Durability};

use crate::common::LogDatabase;

mod common;

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, input: Input| input.value(db))]
fn outer(db: &dyn LogDatabase, input: Input) -> u32 {
    db.push_log("outer".to_owned());
    // Establish a provisional value before entering the inner cycle.
    outer(db, input);
    inner(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, input| outer(db, input))]
fn inner(db: &dyn LogDatabase, input: Input) -> u32 {
    db.push_log("inner".to_owned());
    inner(db, input)
}

#[test]
fn initializer_can_read_an_existing_provisional_value() {
    let mut db = common::LoggerDatabase::default();
    let input = Input::new(&db, 42);
    assert_eq!(outer(&db, input), 42);

    db.clear_logs();
    db.synthetic_write(Durability::LOW);
    assert_eq!(outer(&db, input), 42);
    db.assert_logs(expect_test::expect![[r"[]"]]);
}
