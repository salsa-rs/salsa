//! `D`'s first iteration calls `Q`, which calls `A`. The lock tree is `A -> Q -> D`.
//! The next iteration reverses the calls to `D -> A -> Q`. `Q` transfers to `B`
//! while `D` is still executing `A`, so `A` must no longer move with `Q`.

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn d(db: &dyn KnobsDatabase) -> u32 {
    if d(db) == 0 {
        q(db)
    } else {
        a(db);
        1
    }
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
        // Let `B` block on `Q` before closing the cycle with `B`.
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

    // `D` is waiting for `B`. Wait for `C` to block on `A` before transferring
    // `B` to `C`. This must wake `D` and leave `C` waiting for `D` to finish `A`.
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

    assert_eq!(td.join().unwrap(), 1);
    assert_eq!(tb.join().unwrap(), 1);
    assert_eq!(tc.join().unwrap(), 1);
}
