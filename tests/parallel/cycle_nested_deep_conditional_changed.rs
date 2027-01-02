//! Test a deeply nested-cycle scenario where cycles have changing query dependencies.
//!
//! The trick is that different threads call into the same cycle from different entry queries and
//! the cycle heads change over different iterations
//!
//! * Thread 1: `a` -> `b` -> `c`
//! * Thread 2: `b`
//! * Thread 3: `d` -> `c`
//! * Thread 4: `e` -> `c`
//!
//! `c` calls:
//! * `d` and `a` in the first few iterations
//! * `d`, `b` and `e` in the last iterations
//!
//! Specifically, the maybe_changed_after flow.
use salsa::{DatabaseImpl, Setter as _};

use crate::sync::{self, thread};

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Clone, Copy)]
struct CycleValue(u32);

const MIN: CycleValue = CycleValue(0);
const MAX: CycleValue = CycleValue(3);

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn query_a(db: &dyn salsa::Database, input: Input) -> CycleValue {
    query_b(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn query_b(db: &dyn salsa::Database, input: Input) -> CycleValue {
    let c_value = query_c(db, input);
    CycleValue(c_value.0 + input.value(db).max(1)).min(MAX)
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn query_c(db: &dyn salsa::Database, input: Input) -> CycleValue {
    let d_value = query_d(db, input);

    if d_value > CycleValue(0) {
        let e_value = query_e(db, input);
        let b_value = query_b(db, input);
        CycleValue(d_value.0.max(e_value.0).max(b_value.0))
    } else {
        let a_value = query_a(db, input);
        // The other branch returns at least 1 when d increases.
        a_value.min(CycleValue(1))
    }
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn query_d(db: &dyn salsa::Database, input: Input) -> CycleValue {
    query_c(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn query_e(db: &dyn salsa::Database, input: Input) -> CycleValue {
    query_c(db, input)
}

fn initial(
    _db: &dyn salsa::Database,
    _id: salsa::Id,
    _last_provisional_value: Option<&CycleValue>,
    _input: Input,
) -> CycleValue {
    MIN
}

#[test_log::test]
fn the_test() {
    sync::check(|| {
        tracing::debug!("Starting new run");

        // Let the first worker choose the entry point into the cycle in each execution.
        let shared = sync::Mutex::new(None);
        let run = |query: fn(&dyn salsa::Database, Input) -> CycleValue| {
            let (db, input) = shared
                .lock()
                .unwrap()
                .get_or_insert_with(|| {
                    let mut db = DatabaseImpl::default();
                    let input = Input::new(&db, 0);
                    query(&db, input);
                    input.set_value(&mut db).to(1);
                    (db, input)
                })
                .clone();

            query(&db, input)
        };

        thread::scope(|scope| {
            let t1 = scope.spawn(|| {
                let _span =
                    tracing::info_span!("t1", thread_id = ?thread::current().id()).entered();
                run(query_a)
            });
            let t2 = scope.spawn(|| {
                let _span =
                    tracing::info_span!("t2", thread_id = ?thread::current().id()).entered();
                run(query_b)
            });
            let t3 = scope.spawn(|| {
                let _span =
                    tracing::info_span!("t3", thread_id = ?thread::current().id()).entered();
                run(query_d)
            });
            let t4 = scope.spawn(|| {
                let _span =
                    tracing::info_span!("t4", thread_id = ?thread::current().id()).entered();
                run(query_e)
            });

            assert_eq!(t1.join().unwrap(), MAX);
            assert_eq!(t2.join().unwrap(), MAX);
            assert_eq!(t3.join().unwrap(), MAX);
            assert_eq!(t4.join().unwrap(), MAX);
        });
    });
}
