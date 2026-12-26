#![cfg(feature = "inventory")]

//! Test that a `tracked` fn with lru options
//! compiles and executes successfully.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

mod common;
use common::LogDatabase;

use salsa::Database as _;
use test_log::test;

#[derive(Debug, PartialEq, Eq)]
struct HotPotato(u32);

thread_local! {
    static N_POTATOES: AtomicUsize = const { AtomicUsize::new(0) }
}

impl HotPotato {
    fn new(id: u32) -> HotPotato {
        N_POTATOES.with(|n| n.fetch_add(1, Ordering::SeqCst));
        HotPotato(id)
    }
}

impl Drop for HotPotato {
    fn drop(&mut self) {
        N_POTATOES.with(|n| n.fetch_sub(1, Ordering::SeqCst));
    }
}

#[salsa::input]
struct MyInput {
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked(returns(clone), lru = 8)]
fn get_hot_potato(db: &dyn LogDatabase, input: MyInput) -> Arc<HotPotato> {
    db.push_log(format!("get_hot_potato({:?})", input.field(db)));
    Arc::new(HotPotato::new(input.field(db)))
}

#[salsa::tracked(returns(copy))]
fn get_hot_potato2(db: &dyn LogDatabase, input: MyInput) -> u32 {
    db.push_log(format!("get_hot_potato2({:?})", input.field(db)));
    get_hot_potato(db, input).0
}

fn load_n_potatoes() -> usize {
    N_POTATOES.with(|n| n.load(Ordering::SeqCst))
}

#[test]
fn lru_works() {
    let mut db = common::LoggerDatabase::default();
    assert_eq!(load_n_potatoes(), 0);

    for i in 0..32u32 {
        let input = MyInput::new(&db, i);
        let p = get_hot_potato(&db, input);
        assert_eq!(p.0, i);
    }

    assert_eq!(load_n_potatoes(), 32);
    // trigger the GC
    db.synthetic_write(salsa::Durability::HIGH);
    assert_eq!(load_n_potatoes(), 8);
}

#[test]
fn lru_can_be_changed_at_runtime() {
    let mut db = common::LoggerDatabase::default();
    assert_eq!(load_n_potatoes(), 0);

    let inputs: Vec<(u32, MyInput)> = (0..32).map(|i| (i, MyInput::new(&db, i))).collect();

    for &(i, input) in inputs.iter() {
        let p = get_hot_potato(&db, input);
        assert_eq!(p.0, i);
    }

    assert_eq!(load_n_potatoes(), 32);
    // trigger the GC
    db.synthetic_write(salsa::Durability::HIGH);
    assert_eq!(load_n_potatoes(), 8);

    get_hot_potato::set_lru_capacity(&mut db, 16);
    assert_eq!(load_n_potatoes(), 8);
    for &(i, input) in inputs.iter() {
        let p = get_hot_potato(&db, input);
        assert_eq!(p.0, i);
    }

    assert_eq!(load_n_potatoes(), 32);
    // trigger the GC
    db.synthetic_write(salsa::Durability::HIGH);
    assert_eq!(load_n_potatoes(), 16);

    // Special case: setting capacity to zero disables LRU
    get_hot_potato::set_lru_capacity(&mut db, 0);
    assert_eq!(load_n_potatoes(), 16);
    for &(i, input) in inputs.iter() {
        let p = get_hot_potato(&db, input);
        assert_eq!(p.0, i);
    }

    assert_eq!(load_n_potatoes(), 32);
    // trigger the GC
    db.synthetic_write(salsa::Durability::HIGH);
    assert_eq!(load_n_potatoes(), 32);

    drop(db);
    assert_eq!(load_n_potatoes(), 0);
}

#[test]
fn lru_keeps_dependency_info() {
    let mut db = common::LoggerDatabase::default();
    let capacity = 8;

    // Invoke `get_hot_potato2` 33 times. This will (in turn) invoke
    // `get_hot_potato`, which will trigger LRU after 8 executions.
    let inputs: Vec<MyInput> = (0..(capacity + 1))
        .map(|i| MyInput::new(&db, i as u32))
        .collect();

    for (i, input) in inputs.iter().enumerate() {
        let x = get_hot_potato2(&db, *input);
        assert_eq!(x as usize, i);
    }

    db.synthetic_write(salsa::Durability::HIGH);

    // We want to test that calls to `get_hot_potato2` are still considered
    // clean. Check that no new executions occur as we go here.
    db.assert_logs_len((capacity + 1) * 2);

    // calling `get_hot_potato2(0)` has to check that `get_hot_potato(0)` is still valid;
    // even though we've evicted it (LRU), we find that it is still good
    let p = get_hot_potato2(&db, *inputs.first().unwrap());
    assert_eq!(p, 0);
    db.assert_logs_len(0);
}

#[test]
fn eviction_preserves_interned_keys() {
    #[salsa::interned]
    struct Name<'db> {
        text: String,
    }

    #[salsa::tracked(returns(copy), lru = 1)]
    fn length<'db>(db: &'db dyn LogDatabase, name: Name<'db>) -> usize {
        let text = name.text(db);
        db.push_log(text.clone());
        text.len()
    }

    let mut db = common::LoggerDatabase::default();
    assert_eq!(length(&db, Name::new(&db, "x")), 1);
    assert_eq!(length(&db, Name::new(&db, "yy")), 2);
    db.clear_logs();

    // The interner uses its pointer to the slot for "x" again after eviction.
    db.trigger_lru_eviction();
    assert_eq!(length(&db, Name::new(&db, "x")), 1);
    db.assert_logs_len(1);
}

#[test]
fn eviction_defaults_to_lru() {
    #[salsa::tracked(returns(copy), eviction(capacity = 1))]
    fn read(db: &dyn LogDatabase, input: MyInput) -> u32 {
        db.push_log(format!("read({})", input.field(db)));
        input.field(db)
    }

    let mut db = common::LoggerDatabase::default();
    let [a, b, c] = [0, 1, 2].map(|field| MyInput::new(&db, field));
    read::set_eviction_capacity(&mut db, 2);
    read(&db, a);
    read(&db, b);
    read(&db, b);
    read(&db, a);
    read(&db, c);
    db.assert_logs_len(3);

    // Both A and B were revisited. LRU keeps A because it was read last.
    db.trigger_lru_eviction();
    read(&db, a);
    db.assert_logs_len(0);
    read(&db, b);
    db.assert_logs_len(1);
}

#[cfg(feature = "accumulator")]
#[test]
fn lru_capacity_uses_the_local_jar_index() {
    use salsa::plumbing::{HasJar, JarKind, ZalsaDatabase, accumulator::JarImpl};

    #[salsa::db]
    #[derive(Default)]
    struct Db {
        storage: salsa::Storage<Self>,
    }

    #[salsa::db]
    impl salsa::Database for Db {}

    // Using #[salsa::accumulator] would register Extra in both databases.
    struct Extra;

    impl salsa::Accumulator for Extra {
        const DEBUG_NAME: &'static str = "Extra";

        fn accumulate<D: ?Sized + salsa::Database>(self, _: &D) {
            unreachable!()
        }
    }

    impl HasJar for Extra {
        type Jar = JarImpl<Self>;
        const KIND: JarKind = JarKind::Struct;
    }

    #[salsa::tracked(returns(copy), lru = 1)]
    fn read(_db: &dyn salsa::Database, a: u32, b: u32) -> u32 {
        a + b
    }

    let mut a = Db::default();
    let mut b = Db {
        storage: salsa::Storage::builder().ingredient::<Extra>().build(),
    };

    assert_ne!(
        a.zalsa().lookup_jar_by_type::<read>(),
        b.zalsa().lookup_jar_by_type::<read>(),
    );
    read::set_lru_capacity(&mut a, 2);
    read::set_lru_capacity(&mut b, 3);

    // The argument interner lives at a different index in each database too.
    assert_eq!(read(&a, 20, 22), 42);
    assert_eq!(read(&b, 20, 22), 42);
    assert_eq!(read(&a, 20, 22), 42);
}

#[cfg(feature = "accumulator")]
#[test]
fn lru_capacity_uses_the_returned_downcaster() {
    use std::sync::OnceLock;

    use salsa::plumbing::{DatabaseDownCaster, views};
    use salsa::{Accumulator, DatabaseImpl};

    #[salsa::db]
    trait Db: salsa::Database {}

    impl Db for DatabaseImpl {
        fn zalsa_register_downcaster(&self) -> &DatabaseDownCaster<dyn Db> {
            // All DatabaseImpl instances can use the same cast. Only the first
            // instance registers it in its own views.
            static CASTER: OnceLock<DatabaseDownCaster<dyn Db>> = OnceLock::new();
            CASTER.get_or_init(|| *views(self).add::<Self, dyn Db>(|db| db))
        }

        fn downcast(&self) -> &dyn Db {
            self
        }
    }

    #[salsa::accumulator]
    #[derive(Debug, PartialEq)]
    struct Seen(u32);

    #[salsa::tracked(returns(copy), lru = 1)]
    fn read(db: &dyn Db, a: u32, b: u32) -> u32 {
        Seen(a + b).accumulate(db);
        a + b
    }

    for _ in 0..2 {
        let mut db = DatabaseImpl::default();
        read::set_lru_capacity(&mut db, 2);
        assert_eq!(read::accumulated::<Seen>(&db, 20, 22), [&Seen(42)]);
    }
}

#[cfg(feature = "persistence")]
#[test]
fn lru_capacity_initializes_the_view_for_a_restored_dependency() {
    use salsa::{Database, Setter};

    #[salsa::db]
    trait ParentDb: LogDatabase {}

    #[salsa::db]
    impl ParentDb for common::LoggerDatabase {}

    #[salsa::input(persist)]
    struct Input {
        #[returns(copy)]
        value: u32,
    }

    #[salsa::tracked(returns(copy), persist, lru = 1)]
    fn read(db: &dyn LogDatabase, input: Input) -> u32 {
        input.value(db)
    }

    #[salsa::tracked(returns(copy), persist)]
    fn parent(db: &dyn ParentDb, input: Input) -> u32 {
        db.push_log("parent".to_owned());
        read(db, input) + 1
    }

    let mut db = common::LoggerDatabase::default();
    let input = Input::new(&db, 1);
    let unrelated = Input::new(&db, 4);
    assert_eq!(parent(&db, input), 2);
    let json = serde_json::to_string(&<dyn Database>::as_serialize(&mut db)).unwrap();

    let mut db = common::LoggerDatabase::default();
    <dyn Database>::deserialize(&mut db, &mut serde_json::Deserializer::from_str(&json)).unwrap();
    read::set_lru_capacity(&mut db, 2);

    // The setter supplies read's view before parent validates its restored dependency.
    // An unrelated edit should leave the parent's memo valid.
    unrelated.set_value(&mut db).to(5);
    assert_eq!(parent(&db, input), 2);
    db.assert_logs_len(0);

    input.set_value(&mut db).to(2);
    assert_eq!(parent(&db, input), 3);
    db.assert_logs_len(1);
}
