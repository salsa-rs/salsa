#![cfg(all(feature = "persistence", feature = "inventory"))]

use std::panic::{AssertUnwindSafe, catch_unwind};

use salsa::plumbing::{Ingredient, ZalsaDatabase};
use salsa::{Database, DatabaseImpl};
use serde::{Deserialize, Deserializer, Serialize};

#[salsa::interned(persist)]
struct Name<'db> {
    key: Key,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, salsa::SalsaValue)]
struct Key(&'static str);

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "panic" => panic!("key deserialization panicked"),
            _ => Err(serde::de::Error::custom("invalid key")),
        }
    }
}

#[test]
fn deserialize_error_preserves_ingredient() {
    let mut db = DatabaseImpl::new();
    let index = Name::ingredient(db.zalsa()).ingredient_index();
    let error = <dyn Database>::deserialize(&mut db, snapshot(Key("error"))).unwrap_err();
    assert!(error.to_string().contains("invalid key"));

    check_ingredient(&db, index);
}

#[test]
fn deserialize_panic_preserves_ingredient() {
    let mut db = DatabaseImpl::new();
    let index = Name::ingredient(db.zalsa()).ingredient_index();
    let snapshot = snapshot(Key("panic"));
    let panic = catch_unwind(AssertUnwindSafe(|| {
        <dyn Database>::deserialize(&mut db, snapshot)
    }))
    .unwrap_err();
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"key deserialization panicked")
    );

    check_ingredient(&db, index);
}

fn snapshot(key: Key) -> serde_json::Value {
    let mut db = DatabaseImpl::new();
    Name::new(&db, key);
    serde_json::to_value(<dyn Database>::as_serialize(&mut db)).unwrap()
}

fn check_ingredient(db: &DatabaseImpl, index: salsa::IngredientIndex) {
    // Check the registry before using the cached index for an unchecked lookup.
    assert_eq!(
        db.zalsa().lookup_ingredient(index).ingredient_index(),
        index
    );
    assert_eq!(Name::new(db, Key("a")).key(db), &Key("a"));
}
