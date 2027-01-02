#![cfg(feature = "inventory")]

//! When a participant becomes a cycle head, reusing its previous value in
//! `cycle_initial` must retain the inputs that produced that value.

mod common;

use common::{LogDatabase, LoggerDatabase};
use expect_test::expect;
use salsa::Setter;

#[salsa::input]
struct Input {
    #[returns(copy)]
    visit: bool,
    #[returns(copy)]
    payload: bool,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn choose(db: &dyn LogDatabase, input: Input) -> bool {
    if !choose(db, input) && input.visit(db) {
        value(db, input);
    }
    true
}

#[salsa::tracked(returns(copy), cycle_initial = initial_value)]
fn value(db: &dyn LogDatabase, input: Input) -> bool {
    // Both queries start at false. Once the previous value is true, the
    // disjunction can short-circuit without reading the payload again.
    (choose(db, input) && value(db, input)) || input.payload(db)
}

fn initial_value(
    db: &dyn LogDatabase,
    _id: salsa::Id,
    previous: Option<&bool>,
    _input: Input,
) -> bool {
    db.push_log(format!("initial_value({previous:?})"));
    previous.copied().unwrap_or(false)
}

#[test]
fn initial_value_retains_previous_result_dependencies() {
    let mut db = LoggerDatabase::default();
    let input = Input::new(&db, true, true);

    // As a participant, value reads the payload. As a head it reuses true.
    assert!(choose(&db, input));
    assert!(value(&db, input));

    // Starting from false would read the payload again and mask a lost dependency.
    db.assert_logs(expect![[r#"
        [
            "initial_value(Some(true))",
        ]"#]]);

    // choose still returns true and can be backdated. Only the payload
    // dependency from the previous participant value invalidates value.
    input.set_visit(&mut db).to(false);
    input.set_payload(&mut db).to(false);
    assert!(choose(&db, input));
    assert!(!value(&db, input));

    let fresh_db = LoggerDatabase::default();
    let fresh_input = Input::new(&fresh_db, false, false);
    assert!(!value(&fresh_db, fresh_input));
}

#[test]
fn value_first_reads_the_same_payload() {
    let db = LoggerDatabase::default();
    let input = Input::new(&db, true, true);
    assert!(value(&db, input));
    assert!(choose(&db, input));
}
