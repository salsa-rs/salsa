#![cfg(feature = "inventory")]

mod fallback_after_equal_read {
    use salsa::{Database, DatabaseImpl, Setter};

    #[salsa::input]
    struct Input {
        value: bool,
    }

    #[salsa::tracked(returns(copy))]
    fn side(db: &dyn Database, i: Input) -> u32 {
        i.value(db);
        1
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn head(db: &dyn Database, i: Input) -> u32 {
        member(db, i)
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn member(db: &dyn Database, i: Input) -> u32 {
        side(db, i);
        head(db, i) + 2
    }

    #[test]
    fn changed_sibling() {
        let mut db = DatabaseImpl::new();
        let i = Input::new(&db, false);
        assert_eq!(head(&db, i), 1);
        assert_eq!(member(&db, i), 1);
        i.set_value(&mut db).to(true);
        assert_eq!(member(&db, i), 1);
    }
}

mod fallback_with_output {
    use salsa::{Database, DatabaseImpl, Setter};

    thread_local! {
        static BODIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        value: u32,
    }

    #[salsa::tracked]
    struct Output<'db> {
        #[tracked]
        value: u32,
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _, _| 1)]
    fn head(db: &dyn Database, i: Input, _tag: ()) -> u32 {
        BODIES.set(BODIES.get() + 1);
        member(db, i)
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn member(db: &dyn Database, i: Input) -> u32 {
        BODIES.set(BODIES.get() + 1);
        Output::new(db, i.value(db));
        head(db, i, ()) + 2
    }

    #[test]
    fn unrelated_write() {
        let mut db = DatabaseImpl::new();
        let i = Input::new(&db, 1);
        let y = Input::new(&db, 0);
        assert_eq!(head(&db, i, ()), 1);
        assert_eq!(member(&db, i), 1);
        y.set_value(&mut db).to(1);
        BODIES.set(0);
        assert_eq!(member(&db, i), 1);
        assert_eq!(BODIES.get(), 0);
    }
}

mod output_reader {
    use salsa::{Database, Setter};

    thread_local! {
        static BODIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[salsa::input]
    struct I {
        #[returns(copy)]
        seed: bool,
        #[returns(copy)]
        spare: bool,
    }

    #[salsa::tracked]
    struct Report<'db> {
        #[tracked]
        #[returns(copy)]
        value: bool,
    }

    #[salsa::tracked(returns(copy))]
    fn read<'db>(db: &'db dyn Database, r: Report<'db>) -> bool {
        r.value(db)
    }

    #[salsa::tracked(returns(copy),cycle_initial=|_,_,_,_,_|false)]
    fn node(db: &dyn Database, i: I, is_a: bool) -> bool {
        BODIES.set(BODIES.get() + 1);
        let seed = i.seed(db);
        let child = node(db, i, !is_a);
        let v = if is_a { seed } else { child };
        if !is_a {
            read(db, Report::new(db, v))
        } else {
            v
        }
    }

    #[salsa::tracked(returns(copy))]
    fn watch(db: &dyn Database, i: I) -> bool {
        node(db, i, false)
    }

    #[test]
    fn unrelated() {
        for wrapped in [false, true] {
            let member = |db: &dyn Database, i| {
                if wrapped {
                    watch(db, i)
                } else {
                    node(db, i, false)
                }
            };
            let fresh = salsa::DatabaseImpl::new();
            let x = I::new(&fresh, true, true);
            assert!(member(&fresh, x));
            let mut db = salsa::DatabaseImpl::new();
            let x = I::new(&db, true, false);
            assert!(node(&db, x, true));
            assert!(member(&db, x));
            x.set_spare(&mut db).to(true);
            BODIES.set(0);
            assert!(member(&db, x));
            assert_eq!(BODIES.get(), 0);
        }
    }
}

mod stopped_assignment {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
        #[returns(copy)]
        base: u8,
    }

    #[salsa::tracked]
    struct Key<'db> {
        #[returns(copy)]
        input: Input,
    }

    #[salsa::tracked(returns(copy), specify)]
    fn producer<'db>(db: &'db dyn Database, key: Key<'db>) -> u8 {
        key.input(db).base(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial=|_,_,_,_|None)]
    fn create(db: &dyn Database, i: Input) -> Option<Key<'_>> {
        let key = Key::new(db, i);
        if i.linked(db) {
            gate(db, i);
            producer::specify(db, key, 0);
        }
        Some(key)
    }

    #[salsa::tracked(returns(copy), cycle_initial=|_,_,_,_|false)]
    fn gate(db: &dyn Database, i: Input) -> bool {
        create(db, i);
        false
    }

    #[salsa::tracked(returns(copy))]
    fn caller(db: &dyn Database, i: Input) -> u8 {
        producer(db, create(db, i).unwrap()) + 10
    }

    fn pair(db: &dyn Database, i: Input) -> (u8, u8) {
        (caller(db, i), producer(db, create(db, i).unwrap()))
    }

    fn history(base: u8) {
        let expected = (base + 10, base);
        let fresh = salsa::DatabaseImpl::new();
        let oracle = pair(&fresh, Input::new(&fresh, false, base));
        assert_eq!(oracle, expected);
        let mut db = salsa::DatabaseImpl::new();
        let i = Input::new(&db, false, base);
        assert_eq!(pair(&db, i), expected);

        i.set_linked(&mut db).to(true);
        gate(&db, i);
        assert_eq!(pair(&db, i), (10, 0));

        i.set_linked(&mut db).to(false);
        let actual = pair(&db, i);

        assert_eq!(actual, oracle);
    }

    #[test]
    fn changed() {
        history(1);
    }

    #[test]
    fn equal() {
        history(0);
    }
}

mod immediate_assignment {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        edited: bool,
    }

    #[salsa::tracked]
    struct Key<'db> {
        unit: (),
    }

    #[salsa::tracked(returns(copy), specify)]
    fn assigned<'db>(_db: &'db dyn Database, _key: Key<'db>) -> u8 {
        unreachable!()
    }

    fn emit(db: &dyn Database, x: u8) -> u8 {
        let k = Key::new(db, ());
        assigned::specify(db, k, x);
        let observed = assigned(db, k);
        assert_eq!(observed, x);

        observed
    }

    #[salsa::tracked(returns(copy),cycle_initial=|_,_,_,_|0)]
    fn a(db: &dyn Database, i: Input) -> u8 {
        let x = if i.edited(db) {
            a(db, i);
            0
        } else {
            b(db, i)
        };
        emit(db, x)
    }

    #[salsa::tracked(returns(copy),cycle_initial=|_,_,_,_|0)]
    fn b(db: &dyn Database, i: Input) -> u8 {
        b(db, i);
        a(db, i);
        1
    }

    #[test]
    fn edit() {
        let fresh = salsa::DatabaseImpl::new();
        let j = Input::new(&fresh, true);
        assert_eq!(a(&fresh, j), 0);
        let mut db = salsa::DatabaseImpl::new();
        let i = Input::new(&db, false);
        assert_eq!(a(&db, i), 1);
        i.set_edited(&mut db).to(true);
        assert_eq!(a(&db, i), 0);
    }
}

mod cached_watcher {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        enabled: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn a(db: &dyn Database, i: Input) -> bool {
        b(db, i) || ordinary(db, i)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn b(db: &dyn Database, i: Input) -> bool {
        if !i.enabled(db) {
            return false;
        }
        a(db, i);
        true
    }

    #[salsa::tracked(returns(copy))]
    fn ordinary(db: &dyn Database, i: Input) -> bool {
        a(db, i);
        i.enabled(db)
    }

    #[salsa::tracked(returns(copy))]
    fn watcher(db: &dyn Database, i: Input) -> bool {
        ordinary(db, i)
    }

    #[test]
    fn via_caller() {
        let fresh = salsa::DatabaseImpl::new();
        let x = Input::new(&fresh, true);
        assert!(watcher(&fresh, x));
        let mut db = salsa::DatabaseImpl::new();
        let x = Input::new(&db, false);
        assert!(!a(&db, x));
        assert!(!watcher(&db, x));
        x.set_enabled(&mut db).to(true);
        assert!(watcher(&db, x));
    }
}

mod nested_rounds {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn a(db: &dyn Database, i: Input) -> bool {
        if a(db, i) {
            e(db, i);
        }
        d(db, i);
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn b(db: &dyn Database, i: Input) -> bool {
        if b(db, i) {
            a(db, i);
        }
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn d(db: &dyn Database, i: Input) -> bool {
        if i.linked(db) {
            e(db, i);
            b(db, i);
        }
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn e(db: &dyn Database, i: Input) -> bool {
        d(db, i);
        true
    }

    #[test]
    fn edited() {
        let mut db = salsa::DatabaseImpl::new();
        let i = Input::new(&db, false);
        assert!(b(&db, i));
        i.set_linked(&mut db).to(true);
        assert!(b(&db, i));
    }
}

// Reduced from history 165720. The second outer round reads the participant
// before it reclaims the nested head that the participant already observed.
mod reclaim_after_read {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, i: Input) -> bool {
        if outer(db, i) {
            participant(db, i);
            nested(db, i);
        }
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn nested(db: &dyn Database, i: Input) -> bool {
        outer(db, i);
        participant(db, i);
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn participant(db: &dyn Database, i: Input) -> bool {
        link(db, i);
        nested(db, i);
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn link(db: &dyn Database, i: Input) -> bool {
        if i.linked(db) {
            nested(db, i);
        }
        true
    }

    #[test]
    fn reclaim_preserves_the_round_already_read_by_the_caller() {
        let mut db = salsa::DatabaseImpl::new();
        let i = Input::new(&db, false);
        assert!(outer(&db, i));
        i.set_linked(&mut db).to(true);
        assert!(outer(&db, i));

        let fresh = salsa::DatabaseImpl::new();
        assert!(outer(&fresh, Input::new(&fresh, true)));
    }
}
