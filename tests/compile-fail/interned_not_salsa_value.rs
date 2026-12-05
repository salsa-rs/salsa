#[salsa::input]
struct MyInput {}

#[salsa::tracked]
fn tracked_fn<'db>(_db: &'db salsa::Storage, _: (), _: &'db str) {}

#[salsa::interned]
struct Interned<'db> {
    _field: &'db str,
}

fn main() {}
