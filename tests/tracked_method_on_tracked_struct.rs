#![cfg(feature = "inventory")]

use salsa::Database;

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Item {}

#[salsa::input]
pub struct Input {
    name: String,
}

#[salsa::tracked]
impl Input {
    #[salsa::tracked(returns(copy))]
    pub fn source_tree(self, db: &dyn Database) -> SourceTree<'_> {
        SourceTree::new(db, self.name(db).clone())
    }
}

#[salsa::tracked]
pub struct SourceTree<'db> {
    name: String,
}

#[salsa::tracked]
impl<'db1> SourceTree<'db1> {
    #[salsa::tracked(returns(ref))]
    pub fn inherent_item_name(self, db: &'db1 dyn Database) -> String {
        self.name(db).clone()
    }
}

trait ItemName<'db1> {
    fn trait_item_name(self, db: &'db1 dyn Database) -> &'db1 String;
}

#[salsa::tracked]
impl<'db1> ItemName<'db1> for SourceTree<'db1> {
    #[salsa::tracked(returns(ref))]
    fn trait_item_name(self, db: &'db1 dyn Database) -> String {
        self.name(db).clone()
    }
}

#[test]
fn test_inherent() {
    salsa::DatabaseImpl::new().attach(|db| {
        let input = Input::new(db, "foo".to_string());
        let source_tree = input.source_tree(db);
        expect_test::expect![[r#"
            "foo"
        "#]]
        .assert_debug_eq(source_tree.inherent_item_name(db));
    })
}

#[test]
fn test_trait() {
    salsa::DatabaseImpl::new().attach(|db| {
        let input = Input::new(db, "foo".to_string());
        let source_tree = input.source_tree(db);
        expect_test::expect![[r#"
            "foo"
        "#]]
        .assert_debug_eq(source_tree.trait_item_name(db));
    })
}

impl<'db> SourceTree<'db> {
    #[salsa::tracked(returns(copy))]
    fn expand_eagerly(self: SourceTree<'db>, db: &'db dyn Database, other: Self) -> Self {
        if self.name(db).is_empty() {
            other
        } else {
            self
        }
    }

    #[salsa::tracked(returns(ref))]
    fn with_suffix(self: SourceTree<'db>, db: &'db dyn Database, suffix: String) -> String {
        format!("{}{suffix}", self.name(db))
    }
}

#[test]
fn explicit_receiver_without_impl_attribute() {
    salsa::DatabaseImpl::new().attach(|db| {
        let tree = Input::new(db, "foo".to_string()).source_tree(db);
        let empty = Input::new(db, String::new()).source_tree(db);
        let same = empty.expand_eagerly(db, tree);
        let name: &String = same.with_suffix(db, ".rs".to_string());
        assert_eq!(name, "foo.rs");
    });
}
