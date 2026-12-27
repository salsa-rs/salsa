#![cfg(all(feature = "inventory", feature = "accumulator"))]
#![forbid(unsafe_code)]

#[test]
fn cached_ingredient_indices_are_local_to_the_layout() {
    let (a, b) = databases_with_shifted_indices();

    // The index of the argument interner in `a` names the function in `b`.
    assert_eq!(read(&a, 20, 22), 42);
    assert_eq!(read(&b, 20, 22), 42);
    assert_eq!(read(&a, 20, 22), 42);
}

#[salsa::tracked(returns(copy))]
fn read(_db: &dyn salsa::Database, a: u32, b: u32) -> u32 {
    a + b
}

#[salsa::db]
#[derive(Default)]
struct Db {
    storage: salsa::Storage<Self>,
}

#[salsa::db]
impl salsa::Database for Db {}

fn databases_with_shifted_indices() -> (Db, Db) {
    use salsa::plumbing::{HasJar, JarKind, ZalsaDatabase, accumulator::JarImpl};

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

    let a = Db::default();
    let b = Db {
        storage: salsa::Storage::builder().ingredient::<Extra>().build(),
    };

    assert_eq!(
        a.zalsa().lookup_jar_by_type::<read>().successor(0),
        b.zalsa().lookup_jar_by_type::<read>(),
    );
    (a, b)
}
