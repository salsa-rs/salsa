#![forbid(unsafe_code)]

use salsa::Database as Db;

// A stateful macro could expand to a different type in the retention check.
macro_rules! pick {
    ($lt:lifetime) => {
        u32
    };
}

#[salsa::input]
struct Input {}

#[salsa::tracked]
fn query<'db>(_db: &'db dyn Db, _input: Input) -> pick!('db) {
    0
}

#[salsa::tracked]
fn with_lifetime<'db>(_db: &'db dyn Db, _input: Input) -> Option<(InternedKey<'db>, pick!('db))> {
    None
}

#[salsa::interned]
struct InternedKey<'db> {
    value: u32,
}

#[salsa::tracked]
fn with_interned_key<'db>(_db: &'db dyn Db, _input: Input, _value: pick!('db)) {}

#[salsa::interned]
struct Interned<'db> {
    key: InternedKey<'db>,
    value: pick!('db),
}

#[salsa::tracked]
struct Tracked<'db> {
    key: InternedKey<'db>,
    value: pick!('db),
}

fn main() {}
