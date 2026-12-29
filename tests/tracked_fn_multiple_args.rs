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
fn tracked_fn<'db>(db: &'db dyn salsa::Database, input: MyInput, interned: MyInterned<'db>) -> u32 {
    input.field(db) + interned.field(db)
}

#[test]
fn execute() {
    let db = salsa::DatabaseImpl::new();
    let input = MyInput::new(&db, 22);
    let interned = MyInterned::new(&db, 33);
    assert_eq!(tracked_fn(&db, input, interned), 55);
}

#[salsa::tracked(returns(copy))]
fn product<'db>(db: &'db dyn salsa::Database, input: MyInput, interned: MyInterned<'db>) -> u32 {
    input.field(db) * interned.field(db)
}

#[test]
fn same_arguments_have_distinct_query_keys() {
    use salsa::Setter;
    use salsa::plumbing::ZalsaDatabase;

    let mut db = salsa::DatabaseImpl::new();
    let zalsa = db.zalsa();
    let add_args = zalsa.lookup_jar_by_type::<tracked_fn>().successor(0);
    let product_args = zalsa.lookup_jar_by_type::<product>().successor(0);
    assert_ne!(
        zalsa
            .lookup_ingredient(add_args)
            .id_struct_type_id()
            .unwrap(),
        zalsa
            .lookup_ingredient(product_args)
            .id_struct_type_id()
            .unwrap(),
    );

    let input = MyInput::new(&db, 2);
    let interned = MyInterned::new(&db, 3);
    assert_eq!(tracked_fn(&db, input, interned), 5);
    assert_eq!(product(&db, input, interned), 6);
    assert_eq!(tracked_fn(&db, input, interned), 5);

    input.set_field(&mut db).to(4);
    let interned = MyInterned::new(&db, 3);
    assert_eq!(product(&db, input, interned), 12);
    assert_eq!(tracked_fn(&db, input, interned), 7);
}
