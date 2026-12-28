#![cfg(feature = "inventory")]

use std::hash::{Hash, Hasher};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Key(u32);

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        assert!(salsa::with_attached_database(|_| ()).is_some());
        self.0.hash(state);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Value(u32);

impl Clone for Value {
    fn clone(&self) -> Self {
        assert!(salsa::with_attached_database(|_| ()).is_some());
        Self(self.0)
    }
}

#[salsa::tracked(returns(clone))]
fn sum(_db: &dyn salsa::Database, key: Key, extra: u32) -> Value {
    Value(key.0 + extra)
}

#[test]
fn attaches_for_key_interning_and_result_conversion() {
    let db = salsa::DatabaseImpl::default();

    // On a cache miss, `Key::hash` and `Value::clone` check that the database
    // is attached before and after the query body runs.
    assert_eq!(sum(&db, Key(1), 2), Value(3));
    assert!(salsa::with_attached_database(|_| ()).is_none());

    // A cache hit skips the query body, but Salsa must still attach the database
    // while looking up the key and cloning the cached result.
    assert_eq!(sum(&db, Key(1), 2), Value(3));
    assert!(salsa::with_attached_database(|_| ()).is_none());
}
