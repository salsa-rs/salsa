#![cfg(feature = "inventory")]

//! Regression test for <https://github.com/salsa-rs/salsa/issues/1337>.
//!
//! Cycle recovery can retain a previous iteration's result even when the current
//! body no longer reads its inputs. Passing that result to recovery must record
//! its dependencies, just as an ordinary query read would.
//!
//! For a fixed input, the literal queries range over `None < Some(payload)`.
//! When `a` is the head, recovery supplies the literal on its first iteration.
//! Later, `b` retroactively makes `a` a cycle head without a direct read of
//! its previous result. Recovery keeps the literal and must retain its inputs.
//! When entered through `b` or `c`, `c` can supply the same literal instead.

use salsa::Setter;

#[salsa::input]
struct Input {
    #[returns(copy)]
    phase: u32,
    #[returns(copy)]
    payload: u32,
    #[returns(copy)]
    read_previous_in_recovery: bool,
}

#[salsa::interned]
struct Literal<'db> {
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn u(db: &dyn salsa::Database, input: Input) -> u32 {
    let w = w(db, input);
    if w == 1 {
        c(db, input);
    }
    input.phase(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn w(db: &dyn salsa::Database, input: Input) -> u32 {
    u(db, input).max(1)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| None)]
fn c(db: &dyn salsa::Database, input: Input) -> Option<Literal<'_>> {
    if input.phase(db) == 3 {
        // b finishes before c discovers its dependency on the outer a.
        b(db, input);
        a(db, input).or_else(|| payload(db, input))
    } else {
        None
    }
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| None)]
fn b(db: &dyn salsa::Database, input: Input) -> Option<Literal<'_>> {
    c(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| None, cycle_fn = recover)]
fn a(db: &dyn salsa::Database, input: Input) -> Option<Literal<'_>> {
    // choose advances from 0 to 1 to 2. Start at the bottom, then forward b.
    if choose(db, input) < 2 {
        a(db, input);
        None
    } else {
        // w's old dependencies validate c, but its fresh execution omits c.
        // b then adds a as a cycle head without carrying a's previous inputs.
        w(db, input);
        b(db, input)
    }
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn choose(db: &dyn salsa::Database, input: Input) -> u32 {
    if choose(db, input) == 0 {
        a(db, input);
        1
    } else {
        2
    }
}

fn recover<'db>(
    db: &'db dyn salsa::Database,
    cycle: &salsa::Cycle,
    previous: &Option<Literal<'db>>,
    current: Option<Literal<'db>>,
    input: Input,
) -> Option<Literal<'db>> {
    if input.read_previous_in_recovery(db)
        && let Some(previous) = previous
    {
        read_previous_literal(db, input, *previous);
    }
    current.or(*previous).or_else(|| {
        // Recreating the literal in a later iteration would hide a missing previous result.
        let literal = payload(db, input)?;
        assert_eq!(cycle.iteration(), 0);
        Some(literal)
    })
}

fn payload(db: &dyn salsa::Database, input: Input) -> Option<Literal<'_>> {
    (input.phase(db) == 3).then(|| Literal::new(db, input.payload(db)))
}

#[salsa::tracked(returns(copy))]
fn read_previous_literal<'db>(
    db: &'db dyn salsa::Database,
    input: Input,
    literal: Literal<'db>,
) -> u32 {
    // Changing the payload forces this query to execute during validation. The
    // previous result's dependencies must be validated before it reads the literal.
    input.payload(db);
    literal.value(db)
}

#[test]
fn recovery_retains_inputs_with_retroactive_cycle_heads() {
    check_recovery_retains_inputs(false);
}

#[test]
fn recovery_validates_previous_inputs_before_tracked_reads() {
    check_recovery_retains_inputs(true);
}

fn check_recovery_retains_inputs(read_previous_in_recovery: bool) {
    let mut db = salsa::DatabaseImpl::default();
    let input = Input::new(&db, 1, 666, read_previous_in_recovery);

    // Warm from u, then enter the old cycle from w through a.
    u(&db, input);
    input.set_phase(&mut db).to(3);
    assert_eq!(a(&db, input).unwrap().value(&db), 666);

    // Recovery retained the old literal; its dependency must be revalidated.
    input.set_payload(&mut db).to(444);
    let result = a(&db, input).map(|literal| literal.value(&db));
    assert_eq!(result, Some(444));
}

#[test]
fn recovery_agrees_with_other_cycle_entries() {
    let db = salsa::DatabaseImpl::default();
    let from_a = Input::new(&db, 3, 444, false);
    assert_eq!(a(&db, from_a).unwrap().value(&db), 444);

    let from_choose = Input::new(&db, 3, 444, false);
    choose(&db, from_choose);
    assert_eq!(a(&db, from_choose).unwrap().value(&db), 444);

    let from_b = Input::new(&db, 3, 444, false);
    b(&db, from_b);
    assert_eq!(a(&db, from_b).unwrap().value(&db), 444);
}
