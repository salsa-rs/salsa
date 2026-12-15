#![cfg(all(feature = "inventory", feature = "accumulator"))]

use salsa::plumbing::{HasJar, JarKind, ZalsaDatabase, accumulator::JarImpl};

#[salsa::db]
#[derive(Default)]
struct Db {
    storage: salsa::Storage<Self>,
}

#[salsa::db]
impl salsa::Database for Db {}

// Registering an accumulator manually shifts the input's index in just one database.
struct Extra<const N: usize>;

impl<const N: usize> salsa::Accumulator for Extra<N> {
    const DEBUG_NAME: &'static str = "Extra";

    fn accumulate<D: ?Sized + salsa::Database>(self, _: &D) {
        unreachable!()
    }
}

impl<const N: usize> HasJar for Extra<N> {
    type Jar = JarImpl<Self>;
    const KIND: JarKind = JarKind::Struct;
}

#[salsa::input(singleton)]
struct Input {
    #[returns(copy)]
    value: u32,
}

#[test]
fn input_cache_respects_manual_registration() {
    let extended = Db {
        storage: salsa::Storage::builder().ingredient::<Extra<0>>().build(),
    };
    let regular = Db::default();
    let twice = Db {
        storage: salsa::Storage::builder()
            .ingredient::<Extra<0>>()
            .ingredient::<Extra<1>>()
            .build(),
    };
    let index = |db: &Db| db.zalsa().lookup_jar_by_type::<<Input as HasJar>::Jar>();
    assert_ne!(index(&regular), index(&extended));
    assert_ne!(index(&extended), index(&twice));

    // A manual registration must neither populate the shared cache nor use its index.
    Input::new(&extended, 1);
    Input::new(&regular, 2);
    Input::new(&twice, 3);
    assert_eq!(Input::get(&extended).value(&extended), 1);
    assert_eq!(Input::get(&regular).value(&regular), 2);
    assert_eq!(Input::get(&twice).value(&twice), 3);
}
