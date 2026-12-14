//! D's first iteration calls Q, which calls A. The lock tree is A -> Q -> D.
//! The next iteration reverses the calls to D -> A -> Q. Q transfers to B
//! while D is still executing A, so A must no longer move with Q.

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn d(db: &dyn KnobsDatabase) -> u32 {
    if d(db) == 0 { q(db) } else { a(db) }
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn a(db: &dyn KnobsDatabase) -> u32 {
    q(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn q(db: &dyn KnobsDatabase) -> u32 {
    if q(db) == 0 {
        a(db);
        d(db);
    } else {
        // Let B block on Q before closing the cycle with B.
        db.signal(1);
        db.wait_for(2);
        b(db);
    }
    1
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn b(db: &dyn KnobsDatabase) -> u32 {
    db.wait_for(1);
    q(db);

    // D is waiting for B. Wait for C to block on A before transferring
    // B to C. This must wake D and leave C waiting for D to finish A.
    db.signal(3);
    db.wait_for(4);
    c(db);
    1
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn c(db: &dyn KnobsDatabase) -> u32 {
    a(db)
}

#[test_log::test]
fn reexecuting_query_stays_with_its_thread() {
    crate::sync::check(|| run(Knobs::default()));
}

fn run(db: Knobs) {
    let db_b = db.clone();
    let db_d = db.clone();
    let db_c = db.clone();

    db.signal_on_will_block(2);
    let tb = thread::spawn(move || b(&db_b));
    let td = thread::spawn(move || d(&db_d));

    db.wait_for(3);
    db.signal_on_will_block(4);
    let tc = thread::spawn(move || c(&db_c));

    for t in [td, tb, tc] {
        assert_eq!(t.join().unwrap(), 1);
    }
}

#[cfg(not(feature = "shuttle"))]
mod will_execute {
    use super::Knobs;
    use salsa::Database;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn run_with_callback(run: fn(Knobs), on_second_a: fn(&Knobs)) {
        let executions = Arc::new(AtomicUsize::new(0));
        let count = executions.clone();
        let db = Knobs::with_will_execute(move |key| {
            salsa::with_attached_database(|db| {
                if db.ingredient_debug_name(key.ingredient_index()) == "a"
                    && count.fetch_add(1, Ordering::Relaxed) == 1
                {
                    on_second_a((db as &dyn std::any::Any).downcast_ref::<Knobs>().unwrap());
                }
            })
            .unwrap();
        });
        run(db);
        assert!(executions.load(Ordering::Relaxed) >= 2);
    }

    #[test]
    fn nested_read_records_cycle_heads_on_a() {
        // Run the same transfer from A's callback. Q's cycle heads must
        // be recorded on A, even though A's body hasn't started yet.
        run_with_callback(super::run, |db| {
            super::q(db);
        });
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
    fn d(db: &dyn Database) -> u32 {
        if d(db) == 0 { q(db) } else { a(db) }
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
    fn a(db: &dyn Database) -> u32 {
        if q(db) == 1 {
            d(db);
        }
        1
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
    fn q(db: &dyn Database) -> u32 {
        let old = q(db);
        a(db);
        if old == 0 {
            d(db);
        }
        1
    }

    #[test]
    fn callback_can_read_q_twice_on_one_thread() {
        // Initially A -> Q -> D. The first read transfers Q to A. If A
        // still points at Q, the second read loops looking for Q's owner.
        run_with_callback(
            |db| assert_eq!(d(&db), 1),
            |db| {
                q(db);
                q(db);
            },
        );
    }
}
