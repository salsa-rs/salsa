#![cfg(feature = "inventory")]
#![forbid(unsafe_code)]

use std::sync::OnceLock;

use salsa::DatabaseImpl;
use salsa::plumbing::DatabaseDownCaster;

#[salsa::db]
trait Db: salsa::Database {}

#[salsa::db]
#[derive(Default)]
struct OtherDatabase {
    storage: salsa::Storage<Self>,
}

#[salsa::db]
impl salsa::Database for OtherDatabase {}

#[salsa::db]
impl Db for OtherDatabase {}

impl Db for DatabaseImpl {
    fn zalsa_register_downcaster(&self) -> &DatabaseDownCaster<dyn Db> {
        // Simulate a cache shared by implementations for different concrete types.
        static CASTER: OnceLock<DatabaseDownCaster<dyn Db>> = OnceLock::new();
        CASTER.get_or_init(|| *Db::zalsa_register_downcaster(&OtherDatabase::default()))
    }

    fn downcast(&self) -> &dyn Db {
        self
    }
}

#[salsa::tracked(returns(copy), lru = 1)]
fn read(_db: &dyn Db, a: u32, b: u32) -> u32 {
    a + b
}

#[test]
#[should_panic(expected = "wrong database type for view")]
fn query_rejects_a_foreign_downcaster() {
    read(&DatabaseImpl::default(), 20, 22);
}

#[test]
#[should_panic(expected = "wrong database type for view")]
fn capacity_setter_rejects_a_foreign_downcaster() {
    read::set_lru_capacity(&mut DatabaseImpl::default(), 2);
}
