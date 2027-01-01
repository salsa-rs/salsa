#![cfg(feature = "inventory")]
//! Tests that callers see a changed value when a query enters or leaves a cycle,
//! even if nothing that the query read has changed.

mod common;

/// Regression test for <https://github.com/salsa-rs/salsa/issues/1310>.
mod equal_result {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn a(db: &dyn Database, input: Input) -> u32 {
        if input.linked(db) { b(db, input) } else { 0 }
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn b(db: &dyn Database, input: Input) -> u32 {
        a(db, input)
    }

    #[test]
    fn leaving_the_cycle_does_not_panic() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        assert_eq!(b(&db, input), 0);

        input.set_linked(&mut db).to(true);
        assert_eq!(a(&db, input), 0);
        assert_eq!(b(&db, input), 0);

        input.set_linked(&mut db).to(false);
        assert_eq!(b(&db, input), 0);
    }
}

mod changed_entry {
    use salsa::{Database, Durability, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        seed: bool,
        #[returns(copy)]
        low: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |db, _, _, i: Input| i.seed(db))]
    fn a(db: &dyn Database, input: Input) -> bool {
        b(db, input)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn b(db: &dyn Database, input: Input) -> bool {
        a(db, input) || input.low(db)
    }

    #[salsa::tracked(returns(copy))]
    fn observer(db: &dyn Database, input: Input) -> bool {
        a(db, input)
    }

    #[test]
    fn new_entry_drops_the_changed_input() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, true, false);
        assert!(observer(&db, input));

        // Entering through B seeds false and skips A's initializer.
        input.set_seed(&mut db).to(false);
        assert!(!b(&db, input));
        assert!(!observer(&db, input));
    }

    #[test]
    fn equal_result_with_lower_durability_updates_the_observer() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::builder(true, true)
            .seed_durability(Durability::HIGH)
            .new(&db);
        assert!(observer(&db, input));

        // The result stays true, now because of the LOW input.
        input.set_seed(&mut db).to(false);
        assert!(b(&db, input));
        assert!(observer(&db, input));

        input.set_low(&mut db).to(false);
        assert!(!b(&db, input));
        assert!(!observer(&db, input));
    }
}

mod fallback {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 0)]
    fn a(db: &dyn Database, input: Input) -> u32 {
        if input.linked(db) {
            b(db, input);
        }
        a(db, input)
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 0)]
    fn b(db: &dyn Database, input: Input) -> u32 {
        a(db, input) + 1
    }

    #[salsa::tracked(returns(copy))]
    fn caller(db: &dyn Database, input: Input) -> u32 {
        b(db, input) + 10
    }

    #[test]
    fn leaving_the_cycle_replaces_the_fallback() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, true);
        assert_eq!(a(&db, input), 0);
        assert_eq!(caller(&db, input), 10);

        // `a` now only calls itself and still returns its fallback. `b` is no
        // longer in a cycle, so its body result replaces its fallback.
        input.set_linked(&mut db).to(false);
        assert_eq!(a(&db, input), 0);
        assert_eq!(caller(&db, input), 11);
    }

    #[test]
    fn leaving_the_cycle_replaces_the_fallback_of_the_cycle_head() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, true);
        // Unlike above, `b` is the outermost cycle head.
        assert_eq!(caller(&db, input), 10);

        input.set_linked(&mut db).to(false);
        assert_eq!(caller(&db, input), 11);
    }
}

mod new_cycle {
    use crate::common::{LogDatabase, LoggerDatabase};
    use expect_test::expect;
    use salsa::Setter;

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        value: u32,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn a(db: &dyn LogDatabase, input: Input) -> u32 {
        db.push_log("a".to_string());
        b(db, input)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn b(db: &dyn LogDatabase, input: Input) -> u32 {
        a(db, input).max(input.value(db))
    }

    #[test]
    fn iterations_are_not_reported_as_changes() {
        let mut db = LoggerDatabase::default();
        let input = Input::new(&db, 1);
        Input::new(&db, 0).set_value(&mut db).to(1);

        // The second iteration confirms the value. Reporting a change of `b` between the
        // iterations would require a third.
        assert_eq!(a(&db, input), 1);
        db.assert_logs(expect![[r#"
            [
                "a",
                "a",
            ]"#]]);
    }
}
