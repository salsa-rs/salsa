#![cfg(feature = "inventory")]

// A participant becomes a head when a provisional result exposes a new dependency.
// Resetting that participant to zero would make this graph oscillate indefinitely.
// Regression test for https://github.com/salsa-rs/salsa/issues/1349.
#[salsa::tracked(returns(copy), cycle_initial = |_, _, previous: Option<&u8>| previous.copied().unwrap_or(0))]
fn outer(db: &dyn salsa::Database) -> u8 {
    conditional(db).min(1).max(successor(db))
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, previous: Option<&u8>| previous.copied().unwrap_or(0))]
fn successor(db: &dyn salsa::Database) -> u8 {
    (conditional(db) + 1).min(2)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, previous: Option<&u8>| previous.copied().unwrap_or(0))]
fn conditional(db: &dyn salsa::Database) -> u8 {
    let value = outer(db);
    if value >= 2 {
        value.max(successor(db))
    } else {
        value
    }
}

#[test]
fn every_entry_query_converges() {
    for entry in [outer, successor, conditional] {
        let db = salsa::DatabaseImpl::default();
        assert_eq!(entry(&db), 2);
        assert_eq!(outer(&db), 2);
        assert_eq!(successor(&db), 2);
        assert_eq!(conditional(&db), 2);
    }
}

// Seed 582: checking outer after the edit starts the solve at a different
// head. When outer is true, inner becomes a head and sibling reads its
// false initializer. Inner returns true, but reusing sibling makes outer
// false. That hides the back edge, so outer becomes true again.
#[test]
fn repeated_promotion_with_a_constant_initializer_after_edit() {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        base: bool,
        #[returns(copy)]
        enabled: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, input: Input) -> bool {
        inner(db, input) && sibling(db, input)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn inner(db: &dyn Database, input: Input) -> bool {
        (outer(db, input) && input.enabled(db) && sibling(db, input)) || input.base(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn sibling(db: &dyn Database, input: Input) -> bool {
        inner(db, input)
    }

    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, true, false);
    assert!(inner(&db, input));
    assert!(outer(&db, input));
    // The edit enables the inner -> sibling -> inner back edge.
    input.set_enabled(&mut db).to(true);
    assert!(outer(&db, input));
    assert!(sibling(&db, input));
}
