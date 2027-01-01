#![cfg(feature = "inventory")]

use salsa::{Database, Setter};
use std::cell::Cell;

#[salsa::input]
struct Input {
    #[returns(copy)]
    linked: bool,
    #[returns(copy)]
    extra: u32,
    #[returns(copy)]
    result: u32,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0, cycle_fn = |_, _, _, _, _| 0)]
fn inner(db: &dyn Database, input: Input) -> u32 {
    gate(db, input) + 1
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn gate(db: &dyn Database, input: Input) -> u32 {
    if input.linked(db) {
        inner(db, input);
    }
    0
}

#[salsa::tracked(returns(copy))]
fn inner_caller(db: &dyn Database, input: Input) -> u32 {
    inner(db, input) + 10
}

#[test]
fn caller_observes_cycle_exit_through_equal_gate() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, false, 0, 1);
    assert_eq!(inner_caller(&db, input), 11);

    input.set_linked(&mut db).to(true);
    assert_eq!(inner(&db, input), 0);
    assert_eq!(inner_caller(&db, input), 10);

    // The gate still returns zero. Exiting the cycle changes inner from
    // its recovery value (0) to its body result (1).
    input.set_linked(&mut db).to(false);
    assert_eq!(inner_caller(&db, input), 11);
    assert_eq!(inner(&db, input), 1);
}

thread_local! {
    static PRODUCER_CALLS: Cell<u32> = const { Cell::new(0) };
    static CALLER_CALLS: Cell<u32> = const { Cell::new(0) };
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0, cycle_fn = |_, _, _, _, _| 0)]
fn producer(db: &dyn Database, input: Input) -> u32 {
    PRODUCER_CALLS.set(PRODUCER_CALLS.get() + 1);
    if inner(db, input) == 0 {
        outer_gate(db, input);
    }
    input.result(db)
}

#[salsa::tracked(cycle_initial = |_, _, _, _| ())]
fn outer_gate(db: &dyn Database, input: Input) {
    if input.linked(db) {
        input.extra(db);
        producer(db, input);
    }
}

#[salsa::tracked(returns(copy))]
fn caller(db: &dyn Database, input: Input) -> u32 {
    CALLER_CALLS.set(CALLER_CALLS.get() + 1);
    producer(db, input) + 10
}

fn exit_nested_cycles(result: u32) -> u32 {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, false, 0, result);
    assert_eq!(inner(&db, input), 1);
    input.set_linked(&mut db).to(true);
    assert_eq!(inner(&db, input), 0);

    // The outer cycle reads extra at R3. After the edit it skips outer_gate,
    // leaving only inner (whose gate last changed at R2) and result (R1).
    input.set_extra(&mut db).to(1);
    assert_eq!(caller(&db, input), 10);
    PRODUCER_CALLS.set(0);
    CALLER_CALLS.set(0);
    input.set_linked(&mut db).to(false);
    assert_eq!(
        (caller(&db, input), producer(&db, input)),
        (10 + result, result)
    );
    assert_eq!(PRODUCER_CALLS.get(), 1);
    CALLER_CALLS.get()
}

#[test]
fn dropping_the_newest_read_invalidates_the_caller() {
    assert_eq!(exit_nested_cycles(1), 1);
}

#[test]
fn equal_result_on_cycle_exit_reuses_the_caller() {
    assert_eq!(exit_nested_cycles(0), 0);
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
            b(db, input)
        } else {
            a(db, input)
        }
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
}
