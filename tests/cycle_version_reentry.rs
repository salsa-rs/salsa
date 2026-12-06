#![cfg(feature = "inventory")]

use salsa::{Database, DatabaseImpl, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    linked: bool,
}

mod nested_commit {
    use super::*;

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn a(db: &dyn Database, input: Input) -> u8 {
        b(db, input)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn b(db: &dyn Database, input: Input) -> u8 {
        a(db, input);
        c(db, input);
        if !input.linked(db) {
            return 0;
        }
        (b(db, input) + 1).min(2)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn c(db: &dyn Database, input: Input) -> bool {
        if input.linked(db) && !c(db, input) {
            b(db, input);
        }
        true
    }

    #[test]
    fn committing_c_preserves_the_executing_b_round() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, false);
        assert_eq!(a(&db, input), 0);
        input.set_linked(&mut db).to(true);
        assert_eq!(a(&db, input), 2);
        assert_eq!(b(&db, input), 2);

        let fresh = DatabaseImpl::new();
        let linked = Input::new(&fresh, true);
        assert_eq!(a(&fresh, linked), 2);
    }
}

// Reduced from #1338.
mod obsolete_branch {
    use super::*;

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn a(db: &dyn Database, i: Input) -> bool {
        b(db, i) || ordinary(db, i)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn b(db: &dyn Database, i: Input) -> bool {
        if !i.linked(db) {
            return false;
        }
        a(db, i);
        true
    }

    #[salsa::tracked(returns(copy))]
    fn ordinary(db: &dyn Database, i: Input) -> bool {
        a(db, i);
        false
    }

    // The only exported call. While disabled, ordinary can only be a participant.
    // When enabled, B makes A short-circuit before the call to ordinary.
    fn entry(db: &dyn Database, i: Input) -> bool {
        if i.linked(db) {
            ordinary(db, i)
        } else {
            a(db, i)
        }
    }

    #[test]
    fn validation_changes_the_entry() {
        let fresh = salsa::DatabaseImpl::new();
        let x = Input::new(&fresh, true);
        assert!(!entry(&fresh, x));
        let mut db = salsa::DatabaseImpl::new();
        let x = Input::new(&db, false);
        assert!(!entry(&db, x));
        x.set_linked(&mut db).to(true);
        assert!(!entry(&db, x));
    }
}

mod ordinary_participant {
    use super::*;

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn a(db: &dyn Database, i: Input) -> bool {
        ordinary(db, i);
        b(db, i);
        false
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn b(db: &dyn Database, i: Input) -> bool {
        a(db, i)
    }

    #[salsa::tracked(returns(copy))]
    fn ordinary(db: &dyn Database, i: Input) -> bool {
        i.linked(db) && a(db, i)
    }

    // The only exported call. In every real execution the backedges target
    // A or B, since the sole call to ordinary is from inside A.
    fn entry(db: &dyn Database, i: Input) -> bool {
        if i.linked(db) { b(db, i) } else { a(db, i) }
    }

    #[test]
    fn validation_changes_the_head() {
        let fresh = salsa::DatabaseImpl::new();
        let x = Input::new(&fresh, true);
        assert!(!entry(&fresh, x));
        let mut db = salsa::DatabaseImpl::new();
        let x = Input::new(&db, false);
        assert!(!entry(&db, x));
        x.set_linked(&mut db).to(true);
        assert!(!entry(&db, x));
    }
}

// Reduced from #1411, history 7224.
mod conflicting_rounds {
    use super::*;
    #[salsa::tracked(returns(copy), cycle_initial=|_,_,_,_|0)]
    fn top(db: &dyn Database, i: Input) -> u8 {
        a(db, i)
    }

    #[salsa::tracked(returns(copy), cycle_initial=|_,_,_,_|0)]
    fn a(db: &dyn Database, i: Input) -> u8 {
        let last = a(db, i);
        if last == 1 {
            wrap(db, i);
        }
        (last + 1).min(2)
    }

    #[salsa::tracked(returns(copy), cycle_initial=|_,_,_,_|false)]
    fn wrap(db: &dyn Database, i: Input) -> bool {
        branch(db, i);
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial=|_,_,_,_|false)]
    fn branch(db: &dyn Database, i: Input) -> bool {
        late(db, i);
        top(db, i);
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial=|_,_,_,_|false)]
    fn late(db: &dyn Database, i: Input) -> bool {
        if i.linked(db) {
            a(db, i);
            branch(db, i);
        }
        true
    }

    #[test]
    fn nested_entry_after_edit_does_not_mix_rounds() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        assert_eq!(a(&db, input), 2);
        input.set_linked(&mut db).to(true);
        assert_eq!(top(&db, input), 2);

        let db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, true);
        assert_eq!(top(&db, input), 2);
    }
}

// #1338 with the same entry before and after the edit.
mod same_entry {
    use super::*;
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    enum Node {
        Outer,
        Left,
        Right,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _, _| false)]
    fn query(db: &dyn Database, input: Input, node: Node) -> bool {
        match node {
            Node::Outer => !input.linked(db) || query(db, input, Node::Right),
            Node::Left => {
                query(db, input, Node::Right);
                true
            }
            Node::Right => query(db, input, Node::Left) || participant(db, input),
        }
    }

    #[salsa::tracked(returns(copy))]
    fn participant(db: &dyn Database, input: Input) -> bool {
        query(db, input, Node::Outer)
    }

    #[salsa::tracked(returns(copy))]
    fn observer(db: &dyn Database, input: Input) -> bool {
        query(db, input, Node::Left)
    }

    #[test]
    fn reentering_left_through_an_ordinary_dependency() {
        for wrapped in [false, true] {
            let left = |db: &dyn Database, input| {
                if wrapped {
                    observer(db, input)
                } else {
                    query(db, input, Node::Left)
                }
            };
            let mut db = salsa::DatabaseImpl::new();
            let input = Input::new(&db, false);
            assert!(left(&db, input));
            input.set_linked(&mut db).to(true);
            assert!(left(&db, input));
            assert!(participant(&db, input));
            let fresh = salsa::DatabaseImpl::new();
            let linked = Input::new(&fresh, true);
            assert!(left(&fresh, linked));
            assert!(participant(&fresh, linked));
        }
    }
}

mod stale_field {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        enabled: bool,
        #[returns(copy)]
        report: bool,
    }

    #[salsa::tracked]
    struct Report<'db> {
        #[tracked]
        #[returns(copy)]
        value: bool,
    }

    #[salsa::tracked(returns(copy))]
    fn read<'db>(db: &'db dyn Database, report: Report<'db>) -> bool {
        report.value(db)
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    enum Node {
        Head,
        Middle,
        Tail,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |db, _, _, input: Input, _, _| { input.report(db); false })]
    fn node(db: &dyn Database, input: Input, prune: bool, key: Node) -> bool {
        let get = |key| node(db, input, prune, key);
        match key {
            Node::Head => {
                if input.enabled(db) {
                    return true;
                }
                get(Node::Middle);
                false
            }
            Node::Middle => {
                let value = get(Node::Head);
                if !prune || !value {
                    get(Node::Tail);
                }
                value
            }
            Node::Tail => {
                if !input.report(db) {
                    return false;
                }
                let value = get(Node::Middle);
                read(db, Report::new(db, value))
            }
        }
    }

    fn check(prune: bool) {
        let fresh = salsa::DatabaseImpl::new();
        let x = Input::new(&fresh, true, true);
        assert!(node(&fresh, x, prune, Node::Tail));
        let mut db = salsa::DatabaseImpl::new();
        let x = Input::new(&db, false, true);
        assert!(!node(&db, x, prune, Node::Head));
        x.set_enabled(&mut db).to(true);
        assert!(node(&db, x, prune, Node::Tail));
        // Collect unreferenced historical outputs and revisit the cycle.
        db.synthetic_write(salsa::Durability::LOW);
        assert!(node(&db, x, prune, Node::Tail));
        x.set_enabled(&mut db).to(false);
        assert!(!node(&db, x, prune, Node::Head));
    }

    #[test]
    fn replacing_a_report_after_verifying_its_reader() {
        check(false);
    }

    #[test]
    fn pruning_a_report_after_verifying_its_reader() {
        check(true);
    }
}
