#![cfg(all(feature = "inventory", feature = "salsa_unstable"))]

//! Tests for the SIEVE eviction policy.

mod common;
use common::LogDatabase;

use salsa::Database as _;
use test_log::test;

#[salsa::input]
struct MyInput {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked]
impl MyInput {
    #[salsa::tracked(returns(copy), eviction(policy = sieve, capacity = 2))]
    fn read(self, db: &dyn LogDatabase) -> u32 {
        db.push_log(format!("read({})", self.field(db)));
        self.field(db)
    }
}

#[test]
fn sieve_wraps_to_the_oldest_visited_entry() {
    let mut db = common::LoggerDatabase::default();
    let [a, b, c] = [0, 1, 2].map(|field| MyInput::new(&db, field));
    a.read(&db);
    b.read(&db);
    b.read(&db);
    a.read(&db);
    c.read(&db);
    db.assert_logs_len(3);

    // Both entries get a second chance. The hand wraps to A before C joins the queue.
    db.trigger_eviction();
    b.read(&db);
    db.assert_logs_len(0);
    a.read(&db);
    db.assert_logs_len(1);
}

#[test]
fn sieve_skips_stale_pending_evictions() {
    let mut db = common::LoggerDatabase::default();
    let [a, b, c] = [0, 1, 2].map(|field| MyInput::new(&db, field));
    a.read(&db);
    b.read(&db);
    c.read(&db);

    // C displaced A. Reading A before the sweep re-admits it and displaces B.
    a.read(&db);
    db.assert_logs_len(3);

    db.synthetic_write(salsa::Durability::HIGH);
    a.read(&db);
    db.assert_logs_len(0);
    b.read(&db);
    db.assert_logs_len(1);
}

#[cfg(feature = "accumulator")]
#[test]
fn changing_capacity_preserves_accumulated_values_for_interned_keys() {
    use salsa::Accumulator;

    #[salsa::accumulator]
    #[derive(Debug, PartialEq)]
    struct Seen(u32);

    #[salsa::tracked(returns(copy), eviction(policy = sieve, capacity = 1))]
    fn read(db: &dyn salsa::Database, input: MyInput, offset: u32) -> u32 {
        let value = input.field(db) + offset;
        Seen(value).accumulate(db);
        value
    }

    let mut db = salsa::DatabaseImpl::new();
    let input = MyInput::new(&db, 40);
    read::set_eviction_capacity(&mut db, 2);
    assert_eq!(read(&db, input, 2), 42);
    assert_eq!(read(&db, input, 3), 43);

    read::set_eviction_capacity(&mut db, 0);
    assert_eq!(read::accumulated::<Seen>(&db, input, 2), [&Seen(42)]);
    assert_eq!(read::accumulated::<Seen>(&db, input, 3), [&Seen(43)]);
}
