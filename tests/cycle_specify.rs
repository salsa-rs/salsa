#![cfg(feature = "inventory")]

//! A value specified by a fixpoint cycle remains provisional until the cycle converges.

mod common;

use common::{ExecuteValidateLoggerDatabase, LogDatabase};
use expect_test::expect;

#[salsa::tracked]
struct Item<'db> {
    #[returns(copy)]
    value: (),
}

#[salsa::tracked(returns(copy), specify)]
fn specified(db: &dyn salsa::Database, item: Item<'_>) -> u32 {
    item.value(db);
    0
}

#[salsa::tracked(returns(copy))]
fn read_specified(db: &dyn salsa::Database, item: Item<'_>) -> u32 {
    specified(db, item)
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn cycle(db: &dyn salsa::Database) -> Option<Item<'_>> {
    let item = cycle(db).unwrap_or_else(|| Item::new(db, ()));

    specified::specify(db, item, 42);
    assert_eq!(read_specified(db, item), 42);
    Some(item)
}

fn initial<'db>(
    _db: &'db dyn salsa::Database,
    _id: salsa::Id,
    _last_provisional_value: Option<&Option<Item<'db>>>,
) -> Option<Item<'db>> {
    None
}

#[test]
fn specified_value_inherits_cycle_heads() {
    let db = ExecuteValidateLoggerDatabase::default();

    assert!(cycle(&db).is_some());

    db.assert_logs(expect![[r#"
        [
            "salsa_event(WillExecute { database_key: cycle(Id(0)) })",
            "salsa_event(WillExecute { database_key: read_specified(Id(80)) })",
            "salsa_event(WillIterateCycle { database_key: cycle(Id(0)), iteration: 1 })",
            "salsa_event(WillExecute { database_key: read_specified(Id(80)) })",
            "salsa_event(DidFinalizeCycle { database_key: cycle(Id(0)), iteration: 1 })",
        ]"#]]);
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn outer(db: &dyn salsa::Database) -> Option<Item<'_>> {
    inner(db)
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn inner(db: &dyn salsa::Database) -> Option<Item<'_>> {
    outer(db);
    let item = inner(db).unwrap_or_else(|| Item::new(db, ()));
    specified::specify(db, item, 42);
    Some(item)
}

#[test]
fn assignment_can_be_read_before_nested_head_is_fetched_again() {
    use salsa::Database;

    let mut db = salsa::DatabaseImpl::default();
    let item = outer(&db).unwrap();
    assert_eq!(specified(&db, item), 42);
    db.synthetic_write(salsa::Durability::LOW);
    let item = outer(&db).unwrap();
    assert_eq!(specified(&db, item), 42);
}
