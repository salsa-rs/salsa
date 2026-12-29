#![forbid(unsafe_code)]

use std::marker::PhantomData;

// Simulate a second attribute replacing the generated handle with one that borrows data.
#[salsa::tracked]
#[rustversion::before(1.0)]
struct Row<'db> {
    key: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BorrowedRow<'db>(salsa::Id, Option<&'db str>);

type Row<'db> = BorrowedRow<'db>;

// Match the tuple constructor that Salsa calls in `FromId`.
#[allow(non_snake_case)]
fn Row<'db>(id: salsa::Id, _: PhantomData<fn() -> &'db ()>) -> Row<'db> {
    BorrowedRow(id, None)
}

#[salsa::input]
struct Source {
    text: String,
}

#[salsa::tracked]
fn row<'db>(db: &'db dyn salsa::Database, source: Source) -> Row<'db> {
    let mut row = Row::new(db, 0);
    row.1 = Some(source.text(db));
    row
}

fn main() {}
