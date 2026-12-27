use std::marker::PhantomData;

use crate::ingredient::{Ingredient, Jar};
#[cfg(feature = "inventory")]
use crate::sync::atomic::AtomicU32;
#[cfg(not(feature = "inventory"))]
use crate::sync::atomic::AtomicU64;
use crate::sync::atomic::Ordering;
use crate::zalsa::Zalsa;

type Invariant<T> = PhantomData<fn(T) -> T>;

/// Caches the index of ingredient `I` at `OFFSET` in jar `J`.
///
/// With inventory, databases share an index only when their jar ranges and
/// ingredient types match. Other databases resolve the jar locally.
/// Without inventory, an index is specific to one storage nonce.
pub struct IngredientCache<I, J, const OFFSET: u32 = 0> {
    #[cfg(feature = "inventory")]
    index: AtomicU32,
    #[cfg(not(feature = "inventory"))]
    nonce_and_index: AtomicU64,
    // An initialized cache must keep its exact ingredient and jar types.
    marker: Invariant<(I, J)>,
}

impl<I, J, const OFFSET: u32> Default for IngredientCache<I, J, OFFSET> {
    fn default() -> Self {
        Self::new()
    }
}

impl<I, J, const OFFSET: u32> IngredientCache<I, J, OFFSET> {
    pub const fn new() -> Self {
        Self {
            #[cfg(feature = "inventory")]
            index: AtomicU32::new(u32::MAX),
            #[cfg(not(feature = "inventory"))]
            nonce_and_index: AtomicU64::new(0),
            marker: PhantomData,
        }
    }
}

impl<I: Ingredient, J: Jar, const OFFSET: u32> IngredientCache<I, J, OFFSET> {
    /// Resolve this ingredient in `zalsa`. Panics on a mismatched registration.
    #[inline]
    pub fn get<'db>(&self, zalsa: &'db Zalsa) -> &'db I {
        #[cfg(feature = "inventory")]
        let cached = zalsa.shared_ingredient(self.index.load(Ordering::Acquire));

        #[cfg(not(feature = "inventory"))]
        let (cached, cache_was_empty) = {
            let packed = self.nonce_and_index.load(Ordering::Acquire);
            let nonce = (packed >> 32) as u32;
            let cached = if nonce == zalsa.nonce().into_u32().get() {
                zalsa.ingredient_at(packed as u32)
            } else {
                None
            };
            (cached, packed == 0)
        };

        if let Some(ingredient) = cached {
            debug_assert!(ingredient.type_id() == std::any::TypeId::of::<I>());
            // SAFETY: resolve checks the type before publishing an index. A hit
            // refers to that storage or an identical sequence of ingredient types.
            // Registered ingredients cannot change type and the cache is invariant in I.
            return unsafe { &*std::ptr::from_ref(ingredient).cast::<I>() };
        }

        self.resolve(
            zalsa,
            #[cfg(not(feature = "inventory"))]
            cache_was_empty,
        )
    }

    #[cold]
    #[inline(never)]
    fn resolve<'db>(
        &self,
        zalsa: &'db Zalsa,
        #[cfg(not(feature = "inventory"))] cache_was_empty: bool,
    ) -> &'db I {
        let (first, count) =
            zalsa.jar_range(std::any::TypeId::of::<J>(), std::any::type_name::<J>());
        assert!(OFFSET < count, "ingredient offset outside the jar");
        let index = first.as_u32() + OFFSET;
        let ingredient = zalsa
            .ingredient_at(index)
            .expect("ingredient index outside the database")
            .assert_type::<I>();

        #[cfg(feature = "inventory")]
        if index < zalsa.shared_ingredient_count() {
            self.index.store(index, Ordering::Release);
        }

        // Once a database has populated the cache, no other database can replace it.
        #[cfg(not(feature = "inventory"))]
        if cache_was_empty {
            let nonce = u64::from(zalsa.nonce().into_u32().get());
            let packed = (nonce << 32) | u64::from(index);
            _ = self.nonce_and_index.compare_exchange(
                0,
                packed,
                Ordering::Release,
                Ordering::Relaxed,
            );
        }

        ingredient
    }
}

#[cfg(all(
    test,
    feature = "inventory",
    feature = "macros",
    feature = "accumulator",
    not(feature = "shuttle")
))]
mod tests {
    use super::*;
    use crate as salsa;
    use crate::accumulator::{IngredientImpl, JarImpl};
    use crate::zalsa::ErasedJar;

    #[salsa::accumulator]
    struct Item;

    #[test]
    fn duplicate_registrations_share_cached_indices() {
        let a = Zalsa::new::<crate::DatabaseImpl>(None, vec![]);
        let b = Zalsa::new::<crate::DatabaseImpl>(None, vec![ErasedJar::erase::<Item>()]);
        let cache = IngredientCache::<IngredientImpl<Item>, JarImpl<Item>>::new();

        let item = cache.get(&b);
        let index = cache.index.load(Ordering::Relaxed);
        assert_eq!(index, item.index().as_u32());
        assert!(a.shared_ingredient(index).is_some());
        assert!(b.shared_ingredient(index).is_some());
        assert!(std::ptr::eq(cache.get(&b), item));
        assert!(!std::ptr::eq(cache.get(&a), item));
    }

    #[test]
    #[should_panic(expected = "is not of type")]
    fn wrong_ingredient_type() {
        #[salsa::accumulator]
        struct Other;

        let db = Zalsa::new::<crate::DatabaseImpl>(None, vec![]);
        IngredientCache::<IngredientImpl<Other>, JarImpl<Item>>::new().get(&db);
    }

    #[test]
    #[should_panic(expected = "ingredient offset outside the jar")]
    fn offset_past_the_end_of_the_jar() {
        let db = Zalsa::new::<crate::DatabaseImpl>(None, vec![]);
        IngredientCache::<IngredientImpl<Item>, JarImpl<Item>, 1>::new().get(&db);
    }

    #[test]
    #[should_panic(expected = "ingredient offset outside the jar")]
    fn offset_cannot_wrap_around() {
        let db = Zalsa::new::<crate::DatabaseImpl>(None, vec![]);
        IngredientCache::<IngredientImpl<Item>, JarImpl<Item>, { u32::MAX }>::new().get(&db);
    }
}
