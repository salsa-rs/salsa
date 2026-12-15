#![cfg(feature = "inventory")]

//! Test that a `tracked` fn on a `salsa::input`
//! compiles and executes successfully.
#![allow(warnings)]

use common::LogDatabase as _;
use expect_test::expect;

mod common;

trait TrackedTrait {
    fn tracked_trait_fn(self, db: &dyn salsa::Database) -> &u32;
}

#[salsa::input]
struct MyInput {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked]
impl MyInput {
    fn ordinary(self, db: &dyn salsa::Database) -> u32 {
        #[salsa::tracked(returns(copy))]
        fn nested(db: &dyn salsa::Database, input: MyInput) -> u32 {
            *input.tracked_fn(db) + 1
        }

        nested(db, self)
    }

    #[salsa::tracked]
    fn tracked_fn(self, db: &dyn salsa::Database) -> u32 {
        self.field(db) * 2
    }

    #[salsa::tracked(returns(ref))]
    fn tracked_fn_ref(self, db: &dyn salsa::Database) -> u32 {
        self.field(db) * 3
    }

    #[salsa::tracked]
    fn tracked_unit(self, _db: &dyn salsa::Database) {}
}

#[salsa::tracked]
impl TrackedTrait for MyInput {
    #[salsa::tracked]
    fn tracked_trait_fn(self, db: &dyn salsa::Database) -> u32 {
        self.field(db) * 4
    }
}

#[test]
fn execute() {
    let mut db = salsa::DatabaseImpl::new();
    let object = MyInput::new(&mut db, 22);
    assert_eq!(object.ordinary(&db), 45);
    assert_eq!(*object.tracked_fn(&db), 44);
    assert_eq!(*object.tracked_fn_ref(&db), 66);
    assert_eq!(*object.tracked_trait_fn(&db), 88);
    let _: &() = object.tracked_unit(&db);
}

#[test]
fn debug_name() {
    let mut db = common::ExecuteValidateLoggerDatabase::default();
    let object = MyInput::new(&mut db, 22);

    assert_eq!(*object.tracked_trait_fn(&db), 88);
    db.assert_logs(expect![[r#"
        [
            "salsa_event(WillExecute { database_key: MyInput::tracked_trait_fn_(Id(0)) })",
        ]"#]]);
}

// The macro hides the reference to `read_` from the tracked method. The
// ordinary method still reserves that name for the module-level helper.
fn read_(db: &dyn salsa::Database, input: MyInput) -> u32 {
    input.field(db)
}

macro_rules! invoke {
    ($db:expr, $input:expr) => {
        read_($db, $input)
    };
}

#[salsa::tracked]
impl MyInput {
    fn ordinary_read(self, db: &dyn salsa::Database) -> u32 {
        read_(db, self)
    }

    #[salsa::tracked(returns(copy))]
    fn read(self, db: &dyn salsa::Database) -> u32 {
        invoke!(db, self)
    }
}

#[test]
fn ordinary_method_reserves_helper_name() {
    let db = salsa::DatabaseImpl::new();
    let input = MyInput::new(&db, 42);
    assert_eq!(input.ordinary_read(&db), 42);
    assert_eq!(input.read(&db), 42);
}

macro_rules! double_queries {
    ($expr:expr) => {
        #[salsa::tracked(returns(copy))]
        fn double(_db: &dyn salsa::Database) -> u32 {
            //! Double the argument.
            2 * $expr
        }

        #[salsa::tracked]
        impl MyInput {
            #[salsa::tracked(returns(copy))]
            fn double(self, _db: &dyn salsa::Database) -> u32 {
                //! Double the argument.
                2 * $expr
            }
        }
    };
}

double_queries!(1 + 2);

#[test]
fn inner_docs_preserve_expression_grouping() {
    let db = salsa::DatabaseImpl::new();
    let input = MyInput::new(&db, 0);
    assert_eq!((double(&db), input.double(&db)), (6, 6));
}
