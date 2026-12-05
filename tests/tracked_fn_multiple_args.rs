#![cfg(feature = "inventory")]

//! Test that a `tracked` fn on multiple salsa struct args
//! compiles and executes successfully.

#[salsa::input]
struct MyInput {
    #[returns(copy)]
    field: u32,
}

#[salsa::interned]
struct MyInterned<'db> {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked(returns(copy))]
fn tracked_fn<'db>(db: &'db salsa::Storage, input: MyInput, interned: MyInterned<'db>) -> u32 {
    input.field(db) + interned.field(db)
}

#[test]
fn execute() {
    let db = salsa::Storage::default();
    let input = MyInput::new(&db, 22);
    let interned = MyInterned::new(&db, 33);
    assert_eq!(tracked_fn(&db, input, interned), 55);
}
