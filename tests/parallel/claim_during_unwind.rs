//! A query called by a destructor can complete normally during unwinding.
#![cfg(not(feature = "shuttle"))]

use crate::{Knobs, KnobsDatabase};

#[salsa::tracked(returns(copy))]
fn value(db: &dyn KnobsDatabase) -> u32 {
    db.signal(1);
    db.wait_for(2);
    42
}

#[test]
fn successful_query_wakes_readers_normally() {
    struct ReadOnDrop(Knobs);

    impl Drop for ReadOnDrop {
        fn drop(&mut self) {
            value(&self.0);
        }
    }

    let db = Knobs::default();
    let other = db.clone();
    db.signal_on_will_block(2);
    let owner = std::thread::spawn(move || {
        let _read = ReadOnDrop(other);
        std::panic::resume_unwind(Box::new("unrelated panic"));
    });

    db.wait_for(1);
    let result = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| value(&db)));
    assert_eq!(result.unwrap(), 42);
    assert!(owner.join().is_err());
}
