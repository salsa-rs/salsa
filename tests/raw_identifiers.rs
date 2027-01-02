#![cfg(feature = "inventory")]

//! Test that salsa accepts raw identifiers as field, function, and method names.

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

#[salsa::tracked]
fn r#loop(db: &dyn salsa::Database, input: MyInput) -> u32 {
    *input.r#type(db) + 1
}

#[salsa::tracked]
impl MyInput {
    #[salsa::tracked]
    fn r#while(self, db: &dyn salsa::Database) -> u32 {
        *self.r#type(db) + 2
    }
}

#[test]
fn raw_identifier_field_names() {
    let mut db = salsa::DatabaseImpl::new();
    let input = MyInput::new(&db, 1);
    input.set_type(&mut db).to(2);

    assert_eq!(*create_tracked(&db, input).r#ref(&db), 2);
    assert_eq!(*MyInterned::new(&db, 3).r#match(&db), 3);
}

#[test]
fn raw_identifier_function_names() {
    let db = salsa::DatabaseImpl::new();
    let input = MyInput::new(&db, 1);
    assert_eq!(*r#loop(&db, input), 2);
}

#[test]
fn raw_identifier_method_names() {
    let db = salsa::DatabaseImpl::new();
    let input = MyInput::new(&db, 1);
    assert_eq!(*input.r#while(&db), 3);
}

#[test]
#[allow(non_snake_case)]
fn raw_field_does_not_shadow_generated_cache() {
    #[salsa::input]
    struct Input {
        r#CACHE_: u32,
    }

    let db = salsa::DatabaseImpl::new();
    assert_eq!(*Input::new(&db, 7).r#CACHE_(&db), 7);
}

#[test]
fn raw_storage_field() {
    #[salsa::db]
    #[derive(Default)]
    struct Db {
        r#storage: salsa::Storage<Self>,
    }

    #[salsa::db]
    impl salsa::Database for Db {}

    let db = Db::default();
    assert_eq!(*MyInput::new(&db, 7).r#type(&db), 7);
}

#[test]
fn raw_associated_type_in_tracked_method() {
    trait Read {
        type Output;

        fn read(self, db: &dyn salsa::Database) -> Self::Output;
    }

    #[salsa::tracked]
    impl Read for MyInput {
        type Output = u32;

        #[salsa::tracked(returns(copy))]
        fn read(self, db: &dyn salsa::Database) -> Self::r#Output {
            *self.r#type(db)
        }
    }

    let db = salsa::DatabaseImpl::new();
    assert_eq!(MyInput::new(&db, 7).read(&db), 7);
}
