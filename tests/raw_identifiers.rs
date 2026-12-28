#![cfg(feature = "inventory")]

//! Test that salsa structs accept fields named with raw identifiers.

use salsa::Setter;

#[salsa::input]
struct MyInput {
    r#type: u32,
}

#[salsa::interned]
struct MyInterned<'db> {
    r#match: u32,
}

#[salsa::tracked]
struct MyTracked<'db> {
    r#ref: u32,
}

#[salsa::tracked]
fn create_tracked<'db>(db: &'db dyn salsa::Database, input: MyInput) -> MyTracked<'db> {
    MyTracked::new(db, *input.r#type(db))
}

#[test]
fn raw_identifier_field_names() {
    let mut db = salsa::DatabaseImpl::new();
    let input = MyInput::new(&db, 1);
    input.set_type(&mut db).to(2);

    assert_eq!(*create_tracked(&db, input).r#ref(&db), 2);
    assert_eq!(*MyInterned::new(&db, 3).r#match(&db), 3);
}
