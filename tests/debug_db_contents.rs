#![cfg(feature = "inventory")]

#[salsa::interned(debug)]
struct InternedStruct<'db> {
    name: String,
}

#[salsa::input(debug)]
struct InputStruct {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked(debug)]
struct TrackedStruct<'db> {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked(returns(copy))]
fn tracked_fn(db: &dyn salsa::Database, input: InputStruct) -> TrackedStruct<'_> {
    TrackedStruct::new(db, input.field(db) * 2)
}

#[test]
fn execute() {
    use salsa::plumbing::ZalsaDatabase;
    let db = salsa::DatabaseImpl::new();

    let interned1 = InternedStruct::new(&db, "Salsa".to_string());
    let interned2 = InternedStruct::new(&db, "Salsa2".to_string());

    // test interned structs
    let interned = InternedStruct::ingredient(db.zalsa())
        .entries(db.zalsa())
        .collect::<Vec<_>>();

    assert_eq!(interned.len(), 2);
    assert_eq!(interned[0].as_struct(), interned1);
    assert_eq!(interned[1].as_struct(), interned2);
    assert_eq!(interned[0].value().fields().0, "Salsa");
    assert_eq!(interned[1].value().fields().0, "Salsa2");

    // test input structs
    let input1 = InputStruct::new(&db, 22);

    let inputs = InputStruct::ingredient(&db)
        .entries(db.zalsa())
        .collect::<Vec<_>>();

    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].as_struct(), input1);
    assert_eq!(inputs[0].value().fields().0, 22);

    // test tracked structs
    let tracked1 = tracked_fn(&db, input1);
    assert_eq!(tracked1.field(&db), 44);

    let tracked = TrackedStruct::ingredient(&db)
        .entries(db.zalsa())
        .collect::<Vec<_>>();

    assert_eq!(tracked.len(), 1);
    assert_eq!(tracked[0].as_struct(), tracked1);
    assert_eq!(
        tracked[0].try_value().unwrap().fields().0,
        tracked1.field(&db)
    );
}

#[salsa::tracked]
struct Output<'db> {
    #[tracked]
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy))]
fn output(db: &dyn salsa::Database, input: InputStruct) -> Output<'_> {
    Output::new(db, input.field(db))
}

#[test]
fn enumerating_keys_does_not_lock_tracked_fields() {
    use salsa::Setter;
    use salsa::plumbing::{AsId, ZalsaDatabase};

    let mut db = salsa::DatabaseImpl::new();
    let input = InputStruct::new(&db, 1);
    output(&db, input);
    input.set_field(&mut db).to(2);

    let entry = Output::ingredient(&db).entries(db.zalsa()).next().unwrap();
    let key = entry.key();
    let handle = entry.as_struct();
    let updated = output(&db, input);
    assert_eq!(key.key_index(), updated.as_id());
    assert_eq!(handle.as_id(), updated.as_id());
    assert_eq!(updated.value(&db), 2);
}

#[test]
fn inspecting_a_stale_entry_does_not_prevent_updates() {
    use salsa::plumbing::ZalsaDatabase;
    use salsa::{Database, Durability, Setter};

    let mut db = salsa::DatabaseImpl::new();
    let input = InputStruct::new(&db, 1);
    output(&db, input);
    input.set_field(&mut db).to(2);

    let entry = Output::ingredient(&db).entries(db.zalsa()).next().unwrap();
    assert!(entry.try_value().is_none());

    let updated = output(&db, input);
    assert_eq!(updated.value(&db), 2);
    assert!(entry.try_value().is_none());
    let current = Output::ingredient(&db).entries(db.zalsa()).next().unwrap();
    assert_eq!(current.try_value().unwrap().fields().0, 2);

    db.synthetic_write(Durability::LOW);
    assert_eq!(output(&db, input).value(&db), 2);
}
