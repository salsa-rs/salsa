#![cfg(feature = "inventory")]

//! Test that re-creating a `tracked` struct after it was deleted in a previous
//! revision doesn't panic.
#![allow(warnings)]

use salsa::Setter;

#[salsa::input]
struct MyInput {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked(debug)]
struct TrackedStruct<'db> {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked(returns(copy))]
fn tracked_fn(db: &dyn salsa::Database, input: MyInput) -> Option<TrackedStruct<'_>> {
    if input.field(db) == 1 {
        Some(TrackedStruct::new(db, 1))
    } else {
        None
    }
}

#[test]
fn execute() {
    let mut db = salsa::DatabaseImpl::new();
    let input = MyInput::new(&db, 1);
    assert!(tracked_fn(&db, input).is_some());
    input.set_field(&mut db).to(0);
    assert_eq!(tracked_fn(&db, input), None);
    input.set_field(&mut db).to(1);
    assert!(tracked_fn(&db, input).is_some());
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn read_during_slot_reuse() {
    use salsa::plumbing::{AsId, FromId};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let mut db = salsa::DatabaseImpl::default();
    let input = MyInput::new(&db, 1);
    let id = tracked_fn(&db, input).unwrap().as_id();

    input.set_field(&mut db).to(0);
    assert!(tracked_fn(&db, input).is_none());
    input.set_field(&mut db).to(1);

    let other = db.clone();
    std::thread::scope(|s| {
        s.spawn(move || {
            // A stale handle may panic, but checking the lock must not race with reuse.
            let stale = TrackedStruct::from_id(id);
            let _ = catch_unwind(AssertUnwindSafe(|| stale.field(&other)));
        });

        let replacement = tracked_fn(&db, input).unwrap();
        assert_eq!(replacement.as_id(), id.next_generation().unwrap());
        assert_eq!(replacement.field(&db), 1);
    });
}
