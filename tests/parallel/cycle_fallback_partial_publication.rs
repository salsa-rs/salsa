//! Thread 2 owns tail and middle, and thread 1 blocks in head on
//! middle. Middle reads the seeds for tail and head, and tail transfers
//! its claim to head. When head resumes, its path via middle contains
//! only the seed for tail. Publishing this round can leave the completed
//! tail behind without a proof. Reexecuting it using a final middle
//! would then hide the cycle and produce 3.

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::tracked(returns(copy), cycle_result = |_, _| 1)]
fn head(db: &dyn KnobsDatabase) -> u32 {
    middle(db)
}

#[salsa::tracked(returns(copy), cycle_result = |_, _| 1)]
fn middle(db: &dyn KnobsDatabase) -> u32 {
    db.signal(1);
    db.wait_for(2);
    tail(db);
    head(db)
}

#[salsa::tracked(returns(copy), cycle_result = |_, _| 1)]
fn tail(db: &dyn KnobsDatabase) -> u32 {
    middle(db) + 2
}

#[test_log::test]
fn fallback_across_threads() {
    crate::sync::check(|| {
        let db = Knobs::default();
        let db2 = db.clone();
        db.signal_on_will_block(2);
        let worker = thread::spawn(move || tail(&db2));
        db.wait_for(1);
        assert_eq!(head(&db), 1);
        assert_eq!(worker.join().unwrap(), 1);
        assert_eq!(tail(&db), 1);
    });
}
