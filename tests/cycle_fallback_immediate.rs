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

mod eviction {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        recursive: bool,
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1, lru = 1)]
    fn a(db: &dyn Database, input: Input) -> u32 {
        if input.recursive(db) {
            b(db, input) + 2
        } else {
            2
        }
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn b(db: &dyn Database, input: Input) -> u32 {
        a(db, input) + 10
    }

    #[test]
    fn rematerializing_evicted_fallback_rediscovers_cycle() {
        for start_at_b in [false, true] {
            let mut db = salsa::DatabaseImpl::new();
            let input = Input::new(&db, true);
            let other = Input::new(&db, false);
            let warm = if start_at_b {
                b(&db, input)
            } else {
                a(&db, input)
            };
            assert_eq!(warm, 1);
            assert_eq!(a(&db, other), 2);
            db.trigger_lru_eviction();
            // A's payload is gone. If A reuses B's public fallback instead
            // of discovering the back edge, A returns 1 + 2 rather than 1.
            assert_eq!(b(&db, input), 1);
            assert_eq!(a(&db, input), 1);

            input.set_recursive(&mut db).to(false);
            assert_eq!(a(&db, input), 2);
            assert_eq!(b(&db, input), 12);
        }
    }
}
