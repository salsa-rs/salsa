#![cfg(feature = "inventory")]

//! Cancellation must not restore an identity from before a hash-colliding update.

use salsa::{Cancelled, Database, Setter};
use std::sync::atomic::{AtomicBool, Ordering};

static CANCEL: AtomicBool = AtomicBool::new(false);

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, salsa::SalsaValue)]
struct Collision(u32);

impl std::hash::Hash for Collision {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u8(0);
    }
}

#[salsa::tracked]
struct Tracked<'db> {
    value: Collision,
}

#[salsa::tracked(returns(copy))]
fn read(db: &dyn Database, input: Input) -> u32 {
    create(db, input).value(db).0
}

#[salsa::tracked(returns(copy))]
fn create(db: &dyn Database, input: Input) -> Tracked<'_> {
    let tracked = Tracked::new(db, Collision(input.value(db)));
    if CANCEL.swap(false, Ordering::SeqCst) {
        db.cancellation_token().cancel();
        db.unwind_if_revision_cancelled();
    }
    tracked
}

#[test]
fn cancelled_identity_update_is_not_backdated() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, 1);
    assert_eq!(read(&db, input), 1);

    input.set_value(&mut db).to(2);
    CANCEL.store(true, Ordering::SeqCst);
    assert!(matches!(
        Cancelled::catch(|| create(&db, input)),
        Err(Cancelled::Local)
    ));

    // Retry in the same revision, after the slot changed but before its creator
    // recorded the new generation in a completed memo.
    assert_eq!(read(&db, input), 2);
}
