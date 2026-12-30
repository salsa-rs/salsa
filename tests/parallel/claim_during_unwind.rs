//! A query called by a destructor can complete normally during unwinding.
#![cfg(not(feature = "shuttle"))]

use crate::{Knobs, KnobsDatabase};
use salsa::Setter;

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

#[salsa::input]
struct Input {
    #[returns(copy)]
    revision: u32,
}

#[salsa::tracked(returns(copy))]
fn leaf(db: &dyn KnobsDatabase, key: Input) -> u32 {
    if key.revision(db) == 1 {
        db.signal(1);
        db.wait_for(2);
    }
    42
}

#[salsa::tracked(returns(copy))]
fn middle(db: &dyn KnobsDatabase, key: Input) -> u32 {
    leaf(db, key)
}

#[salsa::tracked(returns(copy))]
fn outer(db: &dyn KnobsDatabase, key: Input) -> u32 {
    middle(db, key)
}

#[test]
fn verified_dependency_wakes_readers_normally() {
    struct ReadOnDrop(Knobs, Input);

    impl Drop for ReadOnDrop {
        fn drop(&mut self) {
            outer(&self.0, self.1);
        }
    }

    // The destructor reads `outer` again after the edit. `leaf` returns the
    // same value, so Salsa can verify `middle` without executing it.
    let mut db = Knobs::default();
    let key = Input::new(&db, 0);
    assert_eq!(outer(&db, key), 42);
    key.set_revision(&mut db).to(1);

    let other = db.clone();
    db.signal_on_will_block(2);
    let owner = std::thread::spawn(move || {
        let _read = ReadOnDrop(other, key);
        std::panic::resume_unwind(Box::new("unrelated panic"));
    });

    // Wait for `middle` while the other thread is still checking its memo.
    db.wait_for(1);
    let result = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| middle(&db, key)));
    assert_eq!(result.unwrap(), 42);
    assert!(owner.join().is_err());
}
