#![cfg(feature = "inventory")]
#![forbid(unsafe_code)]

use std::any::Any;

use salsa::{Database, DatabaseImpl, Durability};

#[salsa::db]
trait Db: Database {}

#[salsa::db]
impl<T: Database> Db for T {}

#[salsa::db]
trait ParentDb: Db {}

#[salsa::db]
impl<T: Db> ParentDb for T {}

#[salsa::db]
#[derive(Default)]
struct OtherDatabase {
    storage: salsa::Storage<Self>,
    value: u32,
}

#[salsa::db]
impl Database for OtherDatabase {}

#[salsa::tracked(returns(copy))]
fn child(db: &dyn Db) -> Option<u32> {
    db.report_untracked_read();
    (db as &dyn Any)
        .downcast_ref::<OtherDatabase>()
        .map(|db| db.value)
}

#[salsa::tracked(returns(copy))]
fn parent(db: &dyn ParentDb) -> Option<u32> {
    child(db)
}

#[test]
fn validation_restores_the_child_view_for_each_database_type() {
    let mut a = OtherDatabase::default();
    let mut b = DatabaseImpl::default();

    assert_eq!(parent(&a), Some(0));
    assert_eq!(parent(&b), None);

    // Validating the parent re-executes the child through its cached cast.
    a.value = 42;
    a.synthetic_write(Durability::HIGH);
    b.synthetic_write(Durability::HIGH);
    assert_eq!(parent(&a), Some(42));
    assert_eq!(parent(&b), None);
}

#[cfg(feature = "accumulator")]
#[test]
fn accumulation_restores_the_view_for_each_database_type() {
    use salsa::Accumulator;

    #[salsa::accumulator]
    #[derive(Debug, PartialEq)]
    struct Seen(Option<u32>);

    #[salsa::tracked(returns(copy))]
    fn record(db: &dyn Db) {
        Seen(child(db)).accumulate(db);
    }

    let a = OtherDatabase::default();
    let b = DatabaseImpl::default();

    assert_eq!(record::accumulated::<Seen>(&a), [&Seen(Some(0))]);
    assert_eq!(record::accumulated::<Seen>(&b), [&Seen(None)]);
}
