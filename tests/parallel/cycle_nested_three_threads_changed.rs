//! Test a nested-cycle scenario across three threads:
//!
//! ```text
//! Thread T1          Thread T2         Thread T3
//! ---------          ---------         ---------
//!    |                  |                  |
//!    v                  |                  |
//! query_a()             |                  |
//!  ^  |                 v                  |
//!  |  +------------> query_b()             |
//!  |                  ^   |                v
//!  |                  |   +------------> query_c()
//!  |                  |                    |
//!  +------------------+--------------------+
//! ```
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

// Signal 1: T1 has entered `query_a`
// Signal 2: T2 has entered `query_b`
// Signal 3: T3 has entered `query_c`

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn query_a(db: &dyn salsa::Database, input: Input) -> CycleValue {
    query_b(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn query_b(db: &dyn salsa::Database, input: Input) -> CycleValue {
    let c_value = query_c(db, input);
    CycleValue(c_value.0 + input.value(db)).min(MAX)
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn query_c(db: &dyn salsa::Database, input: Input) -> CycleValue {
    let a_value = query_a(db, input);
    let b_value = query_b(db, input);
    CycleValue(a_value.0.max(b_value.0))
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
        // Let the first worker choose the entry point into the cycle in each execution.
        let shared = sync::Mutex::new(None);
        let run = |query: fn(&dyn salsa::Database, Input) -> CycleValue| {
            let (db, input) = shared
                .lock()
                .unwrap()
                .get_or_insert_with(|| {
                    let mut db = DatabaseImpl::default();
                    let input = Input::new(&db, 1);
                    query(&db, input);
                    input.set_value(&mut db).to(2);
                    (db, input)
                })
                .clone();

            query(&db, input)
        };

        thread::scope(|scope| {
            let t1 = scope.spawn(|| run(query_a));
            let t2 = scope.spawn(|| run(query_b));
            let t3 = scope.spawn(|| run(query_c));

            assert_eq!(t1.join().unwrap(), MAX);
            assert_eq!(t2.join().unwrap(), MAX);
            assert_eq!(t3.join().unwrap(), MAX);
        });
    });
}
