use std::marker::PhantomData;

use crate::ingredient::Ingredient;
#[cfg(feature = "inventory")]
use crate::sync::atomic::AtomicU32;
#[cfg(not(feature = "inventory"))]
use crate::sync::atomic::AtomicU64;
use crate::sync::atomic::Ordering;
use crate::zalsa::Zalsa;

type Invariant<T> = PhantomData<fn(T) -> T>;

#[cfg(not(feature = "shuttle"))]
pub use IngredientCache as StaticIngredientCache;

/// Generated statics live across Shuttle executions. A warm cache skips the
/// atomic store on the first lookup, shifting all subsequent scheduling points.
/// Keep one cache per execution, shared by all its threads.
#[cfg(feature = "shuttle")]
pub struct StaticIngredientCache<I>(shuttle::lazy_static::Lazy<IngredientCache<I>>);

#[cfg(feature = "shuttle")]
impl<I> StaticIngredientCache<I> {
    pub const fn new() -> Self {
        Self(shuttle::lazy_static::Lazy::new(IngredientCache::new))
    }

    pub fn get<'db>(&'static self, zalsa: &'db Zalsa) -> &'db I
    where
        I: Ingredient,
    {
        self.0.get().get(zalsa)
    }
}

#[cfg(feature = "shuttle")]
impl<I> Default for StaticIngredientCache<I> {
    fn default() -> Self {
        Self::new()
    }
}

/// Caches the index of the unique ingredient of type `I`.
///
/// With inventory, databases share indices only when their ingredient types
/// match in order. Without inventory, an index is specific to a storage nonce.
pub struct IngredientCache<I> {
    #[cfg(feature = "inventory")]
    index: AtomicU32,
    #[cfg(not(feature = "inventory"))]
    nonce_and_index: AtomicU64,
    // An initialized cache must keep its exact ingredient type.
    marker: Invariant<I>,
}

impl<I> Default for IngredientCache<I> {
    fn default() -> Self {
        Self::new()
    }
}

impl<I> IngredientCache<I> {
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

impl<I: Ingredient> IngredientCache<I> {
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
            // SAFETY: `Self::resolve` checks the type before caching an index. A hit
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
        let index = zalsa.ingredient_index_of::<I>();
        let ingredient = zalsa.lookup_ingredient(index).assert_type::<I>();
        let index = index.as_u32();

        #[cfg(feature = "inventory")]
        if zalsa.can_share_ingredient_index(index) {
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
    use crate::accumulator::IngredientImpl;
    use crate::zalsa::HasJar;

    #[salsa::accumulator]
    struct Item;

    #[test]
    fn duplicate_registrations_share_cached_indices() {
        struct Alias;

        impl HasJar for Alias {
            const JAR: crate::zalsa::Jar = Item::JAR;
        }

        let a = Zalsa::new(None, vec![]);
        let b = Zalsa::new(None, vec![Item::JAR, Alias::JAR]);
        assert_eq!(
            b.lookup_jar_by_type::<Alias>(),
            b.lookup_jar_by_type::<Item>()
        );
        let cache = IngredientCache::<IngredientImpl<Item>>::new();

        let item = cache.get(&b);
        let index = cache.index.load(Ordering::Relaxed);
        assert_eq!(index, item.index().as_u32());
        assert!(a.shared_ingredient(index).is_some());
        assert!(b.shared_ingredient(index).is_some());
        assert!(std::ptr::eq(cache.get(&b), item));
        assert!(!std::ptr::eq(cache.get(&a), item));
    }

    #[test]
    #[should_panic(expected = "duplicate ingredient type")]
    fn duplicate_ingredient_is_rejected() {
        let mut db = Zalsa::new(None, vec![]);
        let index = db.lookup_jar_by_type::<Item>();
        db.register_ingredient(Box::new(IngredientImpl::<Item>::new(index)));
    }
}
