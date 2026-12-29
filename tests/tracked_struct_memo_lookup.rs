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
