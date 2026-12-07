#![cfg(feature = "inventory")]

mod caller_first {
    use salsa::{Database, DatabaseImpl, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        mode: u32,
        #[returns(copy)]
        use_eq: bool,
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn inner(db: &dyn Database, i: Input) -> u32 {
        match i.mode(db) {
            0 => outer(db, i),
            _ => inner(db, i),
        }
    }

    #[salsa::tracked(no_eq, returns(copy), cycle_result = |_, _, _| 1)]
    fn middle(db: &dyn Database, i: Input) -> u32 {
        inner(db, i) + 1
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn middle_eq(db: &dyn Database, i: Input) -> u32 {
        inner(db, i) + 1
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn outer(db: &dyn Database, i: Input) -> u32 {
        producer(db, i);
        outer(db, i)
    }

    #[salsa::tracked(returns(copy))]
    fn watch(db: &dyn Database, i: Input) -> u32 {
        outer(db, i);
        producer(db, i)
    }

    fn producer(db: &dyn Database, i: Input) -> u32 {
        if i.use_eq(db) {
            middle_eq(db, i)
        } else {
            middle(db, i)
        }
    }

    #[test]
    fn caller_first_without_equality() {
        check(false);
    }

    #[test]
    fn caller_first_with_equality() {
        check(true);
    }

    fn check(use_eq: bool) {
        let mut db = DatabaseImpl::new();
        let i = Input::new(&db, 0, use_eq);
        assert_eq!(watch(&db, i), 1);
        // The producer leaves the cycle and changes to 2. Watch still has 1.
        i.set_mode(&mut db).to(1);
        assert_eq!(outer(&db, i), 1);
        // Inner backdates to R1. Watch must still observe the producer's R2 change.
        i.set_mode(&mut db).to(2);
        let observed = (watch(&db, i), producer(&db, i));
        let fresh = DatabaseImpl::new();
        let j = Input::new(&fresh, 2, use_eq);
        assert_eq!((watch(&fresh, j), producer(&fresh, j)), (2, 2));
        assert_eq!(observed, (2, 2));
    }
}

mod retiring_argument {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        enabled: bool,
        #[returns(copy)]
        plain: bool,
    }

    #[salsa::tracked]
    struct Slot<'db> {
        #[returns(copy)]
        input: Input,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, input: Input) -> bool {
        let slot = Slot::new(db, input);
        if input.plain(db) {
            ordinary(db, slot)
        } else {
            read(db, slot)
        }
    }

    #[salsa::tracked(returns(copy))]
    fn ordinary<'db>(db: &'db dyn Database, slot: Slot<'db>) -> bool {
        inner(db, slot.input(db));
        false
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn read<'db>(db: &'db dyn Database, slot: Slot<'db>) -> bool {
        read(db, slot);
        inner(db, slot.input(db));
        false
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn inner(db: &dyn Database, input: Input) -> bool {
        if !input.enabled(db) {
            return false;
        }
        if !inner(db, input) {
            outer(db, input);
        }
        true
    }

    #[test]
    fn published_reader() {
        check(false);
    }

    #[test]
    fn ordinary_reader() {
        check(true);
    }

    fn check(plain: bool) {
        let fresh = salsa::DatabaseImpl::new();
        assert!(!outer(&fresh, Input::new(&fresh, false, plain)));

        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, true, plain);
        assert!(!outer(&db, input));
        // This solve finishes earlier and discards the second round's slot.
        input.set_enabled(&mut db).to(false);
        assert!(!outer(&db, input));
    }
}

mod assigned_default {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        enabled: bool,
    }

    #[salsa::tracked]
    struct Key<'db> {
        unit: (),
    }

    #[salsa::tracked(returns(copy), specify)]
    fn value<'db>(_db: &'db dyn Database, _key: Key<'db>) -> u32 {
        0
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn result(db: &dyn Database, i: Input) -> u32 {
        let key = Key::new(db, ());
        result(db, i);
        if i.enabled(db) {
            value::specify(db, key, 1);
        }
        value(db, key)
    }

    #[test]
    fn default_then_specify() {
        let fresh = salsa::DatabaseImpl::new();
        let enabled = Input::new(&fresh, true);
        assert_eq!(result(&fresh, enabled), 1);

        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        assert_eq!(result(&db, input), 0);
        input.set_enabled(&mut db).to(true);
        assert_eq!(result(&db, input), 1);
    }
}

mod transitive_owner {
    use salsa::Database;

    #[salsa::input]
    struct Input {
        unused: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, i: Input) -> bool {
        inner(db, i);
        reader(db, i)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn inner(db: &dyn Database, i: Input) -> bool {
        outer(db, i);
        member(db, i);
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn member(db: &dyn Database, i: Input) -> bool {
        inner(db, i)
    }

    #[salsa::tracked(returns(copy))]
    fn reader(db: &dyn Database, i: Input) -> bool {
        member(db, i)
    }

    #[test]
    fn cold_read() {
        let db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        assert!(outer(&db, input));
    }
}

mod two_edits {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
        #[returns(copy)]
        stable: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, input: Input) -> bool {
        input.stable(db);
        outer(db, input);
        branch(db, input);
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn branch(db: &dyn Database, input: Input) -> bool {
        if branch(db, input) {
            participant(db, input);
        } else {
            outer(db, input);
        }
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn participant(db: &dyn Database, input: Input) -> bool {
        if edited(db, input) {
            outer(db, input);
        }
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn edited(db: &dyn Database, input: Input) -> bool {
        if input.linked(db) && !outer(db, input) {
            participant(db, input);
        }
        true
    }

    #[test]
    fn incremental() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false, false);
        assert!(branch(&db, input));
        // Change the deciding query from branch to outer before adding the back edge.
        input.set_linked(&mut db).to(false);
        assert!(outer(&db, input));
        input.set_linked(&mut db).to(true);
        assert!(outer(&db, input));
    }

    #[test]
    fn fresh() {
        let db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, true, false);
        assert!(outer(&db, input));
    }
}
