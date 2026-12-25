#![cfg(feature = "inventory")]
#![forbid(unsafe_code)]

use std::any::TypeId;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};

use salsa::plumbing::{
    self, ErasedJar, HasJar, Ingredient, IngredientCache, Jar, JarKind, Zalsa, ZalsaDatabase,
};

#[salsa::input]
struct Alpha {
    x: u32,
}

#[salsa::input]
struct Beta {
    x: u32,
}

type A = plumbing::input::IngredientImpl<Alpha>;
type B = plumbing::input::IngredientImpl<Beta>;

// Both databases register the same jar at the same index, but the second
// database stores an ingredient of a different concrete type there.
struct ChangeType;

static REGISTER_BETA: AtomicBool = AtomicBool::new(false);

impl HasJar for ChangeType {
    type Jar = Self;
    const KIND: JarKind = JarKind::Struct;
}

impl Jar for ChangeType {
    fn create_ingredients(
        _: &mut Zalsa,
        index: salsa::IngredientIndex,
    ) -> Vec<Box<dyn Ingredient>> {
        if REGISTER_BETA.load(Ordering::SeqCst) {
            vec![Box::new(B::new(index))]
        } else {
            vec![Box::new(A::new(index))]
        }
    }

    fn id_struct_type_id() -> TypeId {
        TypeId::of::<Self>()
    }
}

plumbing::register_jar! { ErasedJar::erase::<ChangeType>() }

#[test]
fn same_indices_different_types() {
    let a = salsa::DatabaseImpl::default();
    let cache = IngredientCache::<A, ChangeType>::new();
    let correct = cache.get(a.zalsa());
    assert!(std::ptr::eq(correct, cache.get(a.zalsa())));

    REGISTER_BETA.store(true, Ordering::SeqCst);
    let b = salsa::DatabaseImpl::default();
    assert_eq!(
        a.zalsa().lookup_jar_by_type::<ChangeType>(),
        b.zalsa().lookup_jar_by_type::<ChangeType>()
    );
    assert!(catch_unwind(AssertUnwindSafe(|| cache.get(b.zalsa()))).is_err());
    assert!(std::ptr::eq(correct, cache.get(a.zalsa())));

    let beta = IngredientCache::<B, ChangeType>::new();
    assert!(catch_unwind(AssertUnwindSafe(|| beta.get(a.zalsa()))).is_err());
    let _ = beta.get(b.zalsa());

    let wrong = IngredientCache::<A, plumbing::input::JarImpl<Alpha>, 1>::new();
    assert!(catch_unwind(AssertUnwindSafe(|| wrong.get(a.zalsa()))).is_err());
    let huge = IngredientCache::<A, plumbing::input::JarImpl<Alpha>, { u32::MAX }>::new();
    assert!(catch_unwind(AssertUnwindSafe(|| huge.get(a.zalsa()))).is_err());
}
