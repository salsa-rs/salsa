pub use imp::IngredientCache;

mod imp {
    use crate::IngredientIndex;

    use crate::plumbing::{Ingredient, Jar};
    use crate::sync::atomic::{AtomicU64, Ordering};
    use crate::zalsa::Zalsa;

    use std::any::{TypeId, type_name};
    use std::marker::PhantomData;

    const UNINITIALIZED: u64 = 0;

    /// Caches an ingredient index.
    ///
    /// With manual registration, ingredient indices can vary across databases,
    /// but we can retain most of the benefit by optimizing for the the case of
    /// a single database.
    pub struct IngredientCache<I>
    where
        I: Ingredient,
    {
        // A packed representation of `Option<(std::num::NonZeroU32, IngredientIndex)>`.
        //
        // This allows us to replace a lock in favor of an atomic load. This works thanks to `Nonce`
        // having a niche, which means the entire type can fit into an `AtomicU64`.
        cached_data: AtomicU64,
        phantom: PhantomData<fn(I) -> I>,
    }

    impl<I> Default for IngredientCache<I>
    where
        I: Ingredient,
    {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<I> IngredientCache<I>
    where
        I: Ingredient,
    {
        /// Create a new cache
        pub const fn new() -> Self {
            Self {
                cached_data: AtomicU64::new(UNINITIALIZED),
                phantom: PhantomData,
            }
        }

        /// Get a reference to the ingredient in the database.
        ///
        /// If the ingredient is not already in the cache, it will be created.
        ///
        /// # Safety
        ///
        /// Ingredient `OFFSET` in `J` must have type `I`.
        #[inline(always)]
        pub unsafe fn get_or_create<'db, J: Jar, const OFFSET: usize>(
            &self,
            zalsa: &'db Zalsa,
        ) -> &'db I {
            self.lookup::<J, OFFSET>(zalsa)
        }

        #[inline(always)]
        pub(crate) fn lookup<'db, J: Jar, const OFFSET: usize>(&self, zalsa: &'db Zalsa) -> &'db I {
            self.lookup_with_index::<J, OFFSET>(zalsa).1
        }

        #[inline(always)]
        pub(crate) fn lookup_with_index<'db, J: Jar, const OFFSET: usize>(
            &self,
            zalsa: &'db Zalsa,
        ) -> (IngredientIndex, &'db I) {
            let cached = self.cached_data.load(Ordering::Relaxed);
            let nonce = zalsa.nonce().into_u32().get();
            let index = if (cached >> 32) as u32 == nonce {
                // SAFETY: A matching non-zero nonce means fill published a
                // valid index for this engine and the cache's invariant I.
                unsafe { IngredientIndex::new_unchecked(cached as u32) }
            } else {
                fill(
                    &self.cached_data,
                    zalsa,
                    TypeId::of::<J>(),
                    type_name::<J>(),
                    OFFSET,
                    TypeId::of::<I>(),
                )
            };
            // Persistence temporarily removes ingredients during deserialization.
            #[cfg(feature = "persistence")]
            let ingredient = {
                let ingredient = zalsa.lookup_ingredient(index).assert_type::<I>();
                assert_eq!(ingredient.ingredient_index(), index);
                ingredient
            };
            #[cfg(not(feature = "persistence"))]
            // SAFETY: Registration only appends ingredients. Slots retain their type.
            let ingredient = unsafe {
                zalsa
                    .lookup_ingredient_unchecked(index)
                    .assert_type_unchecked::<I>()
            };
            (index, ingredient)
        }
    }

    #[cold]
    #[inline(never)]
    fn fill(
        cache: &AtomicU64,
        zalsa: &Zalsa,
        jar: TypeId,
        name: &'static str,
        offset: usize,
        expected_type: TypeId,
    ) -> IngredientIndex {
        let index = zalsa.lookup_jar_by_type_id(jar, name).at_offset(offset);
        assert_eq!(zalsa.lookup_ingredient(index).type_id(), expected_type);
        let nonce = u64::from(zalsa.nonce().into_u32().get());
        cache.store((nonce << 32) | u64::from(index.as_u32()), Ordering::Relaxed);
        index
    }
}
