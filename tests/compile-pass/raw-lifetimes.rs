#[salsa::interned]
struct Word<'db> {
    text: String,
}

#[salsa::tracked]
fn word<'db>(db: &'db dyn salsa::Database) -> Word<'r#db> {
    Word::new(db, "salsa")
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, salsa::Supertype)]
enum Key<'r#db> {
    Word(Word<'db>),
}

#[salsa::tracked]
impl Word<'_> {
    // The generated database lifetime must leave `'r#db` free for the binder.
    #[salsa::tracked(no_eq)]
    fn measure(_db: &dyn salsa::Database) -> for<'r#db> fn(&'r#db str) -> usize {
        str::len
    }
}

fn main() {
    let db = salsa::DatabaseImpl::new();
    let _ = Key::Word(*word(&db));
}
