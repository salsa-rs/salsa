#![cfg(feature = "inventory")]

use salsa::{Database, Setter};

#[salsa::input]
struct Source {
    n: u32,
}

#[salsa::tracked]
struct Row<'db> {
    #[tracked]
    value: u32,
}

#[salsa::tracked]
fn make<'db>(db: &'db dyn Database, src: Source) -> Row<'db> {
    Row::new(db, *src.n(db))
}

// Looking up the memo is enough to trigger the race, even with an empty body.
#[salsa::tracked]
fn touch<'db>(_db: &'db dyn Database, _row: Row<'db>) {}

#[test]
fn lookup_during_neighbor_update() {
    let mut db = salsa::DatabaseImpl::default();
    let x = Source::new(&db, 1);
    let y = Source::new(&db, 2);

    // Allocate two tracked rows on the same page before the edit.
    let _ = make(&db, x);
    let _ = make(&db, y);

    x.set_n(&mut db).to(3);
    let other = db.clone();

    // Under Miri, borrowing the whole page for y races with the write to x.
    std::thread::scope(|s| {
        s.spawn(move || {
            touch(&other, *make(&other, y));
        });
        let _ = make(&db, x);
    });
}

#[test]
fn discard_memos_on_identity_change_and_deletion() {
    use std::hash::{Hash, Hasher};
    use std::sync::Arc;

    use salsa::plumbing::AsId;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, salsa::SalsaValue)]
    struct Key(u32);

    impl Hash for Key {
        fn hash<H: Hasher>(&self, state: &mut H) {
            // A collision makes the producer change the identity in place.
            0u8.hash(state);
        }
    }

    #[salsa::tracked]
    struct Entity<'db> {
        #[returns(copy)]
        key: Key,
    }

    #[salsa::tracked(returns(copy))]
    fn produce(db: &dyn Database, src: Source) -> Option<Entity<'_>> {
        let n = *src.n(db);
        (n != 0).then(|| Entity::new(db, Key(n)))
    }

    #[salsa::tracked(returns(ref))]
    fn number<'db>(db: &'db dyn Database, entity: Entity<'db>) -> Arc<u32> {
        Arc::new(entity.key(db).0)
    }

    #[salsa::tracked(returns(ref))]
    fn text<'db>(db: &'db dyn Database, entity: Entity<'db>) -> Arc<str> {
        entity.key(db).0.to_string().into()
    }

    let mut db = salsa::DatabaseImpl::default();
    let src = Source::new(&db, 1);
    let first = produce(&db, src).unwrap();
    let id = first.as_id();

    // Two differently typed memos force the table to allocate an array.
    let old_number = Arc::downgrade(number(&db, first));
    let old_text = Arc::downgrade(text(&db, first));
    assert_eq!(old_number.strong_count(), 1);
    assert_eq!(old_text.strong_count(), 1);
    src.set_n(&mut db).to(2);
    let second = produce(&db, src).unwrap();
    assert_eq!(second.as_id(), id.next_generation().unwrap());
    assert_eq!(old_number.strong_count(), 0);
    assert_eq!(old_text.strong_count(), 0);

    // Repopulate just one memo, then delete the tracked output entirely.
    assert_eq!(**number(&db, second), 2);
    let remaining = Arc::downgrade(number(&db, second));
    src.set_n(&mut db).to(0);
    assert!(produce(&db, src).is_none());
    assert_eq!(remaining.strong_count(), 0);
}
