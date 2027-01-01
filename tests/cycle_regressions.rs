#![cfg(feature = "inventory")]
//! Reproducers of issues with cycles. The modules are named after the issue.
mod i1310 {
    use salsa::Setter;
    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn a(db: &dyn salsa::Database, i: Input) -> u32 {
        if i.linked(db) { b(db, i) } else { 0 }
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn b(db: &dyn salsa::Database, i: Input) -> u32 {
        a(db, i)
    }
    #[test]
    fn broken_cycle() {
        let mut db = salsa::DatabaseImpl::new();
        let i = Input::new(&db, false);
        a(&db, i);
        b(&db, i);
        i.set_linked(&mut db).to(true);
        a(&db, i);
        b(&db, i);
        i.set_linked(&mut db).to(false);
        a(&db, i);
        assert_eq!(b(&db, i), 0);
    }
}
