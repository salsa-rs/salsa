//! `B` waits for `X`, whose lock belongs to `A`. While `A` recovers from
//! the cycle, it releases `X`. By the time `A` tries to transfer its lock
//! to `B`, `B` can run independently or may already have returned.

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::input(singleton)]
struct Settings {
    #[returns(copy)]
    pause_b: bool,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0, cycle_fn = recover)]
fn a(db: &dyn KnobsDatabase) -> u32 {
    if a(db) == 0 {
        // On the first iteration, `X` reads `A` through `Y` and transfers its lock to `A`.
        let value = x(db);
        db.signal(1);
        value
    } else {
        // Wait for `B` to block on `X`. The first call to `B` returns its initial
        // value of 0. Once `B` finishes, the same call returns 1.
        db.wait_for(2);
        let value = b(db) + 1;
        y(db);
        value
    }
}

fn recover(db: &dyn KnobsDatabase, _: &salsa::Cycle, previous: &u32, value: u32) -> u32 {
    if *previous != 0 {
        // Salsa has already chosen `B` as the transfer target. `Y` is now
        // final, so `X` finishes and wakes `B`.
        x(db);
        db.wait_for(3);
    }
    value
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn x(db: &dyn KnobsDatabase) -> u32 {
    y(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn y(db: &dyn KnobsDatabase) -> u32 {
    if y(db) == 0 {
        a(db);
    }
    1
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn b(db: &dyn KnobsDatabase) -> u32 {
    let value = x(db);
    if Settings::get(db).pause_b(db) {
        db.wait_for(4);
    }
    value
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn transfer_target_resumed() {
    let db = Knobs::default();
    Settings::new(&db, true);
    let db_a = db.clone();
    let db_b = db.clone();
    db.signal_on_will_block(2);

    let ta = thread::spawn(move || a(&db_a));
    db.wait_for(1);
    let tb = thread::spawn(move || b(&db_b));
    db.wait_for(2);

    // Let `A` finish recovery. Keep `B` running until `A` retries and waits
    // for `B`, or until `A` returns an incorrect provisional value.
    db.signal_on_will_block(4);
    db.signal(3);
    let result = ta.join();
    db.signal(4);

    assert_eq!(tb.join().unwrap(), 1);
    assert_eq!(result.unwrap(), 2);
    assert_eq!(a(&db), 2);
}

#[test]
fn transfer_target_finished() {
    crate::sync::check(|| {
        let db = Knobs::default();
        Settings::new(&db, false);
        let db_a = db.clone();
        db.signal_on_will_block(2);

        let ta = thread::spawn(move || a(&db_a));
        db.wait_for(1);
        assert_eq!(b(&db), 1);
        db.signal(3);
        assert_eq!(ta.join().unwrap(), 2);
    });
}
