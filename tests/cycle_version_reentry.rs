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
