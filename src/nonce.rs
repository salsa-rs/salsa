use crate::sync::atomic::{AtomicU32, Ordering};
use std::marker::PhantomData;
use std::num::NonZeroU32;

/// A type to generate nonces. Store it in a static and each nonce it produces will be unique from other nonces.
/// The type parameter `T` just serves to distinguish different kinds of nonces.
pub(crate) struct NonceGenerator<T> {
    value: AtomicU32,
    phantom: PhantomData<T>,
}

/// A "nonce" is a value that gets created exactly once.
/// We use it to mark the database storage so we can be sure we're seeing the same database.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Nonce<T>(NonZeroU32, PhantomData<T>);

impl<T> NonceGenerator<T> {
    pub(crate) const fn new() -> Self {
        Self {
            // Zero is reserved for permanent exhaustion.
            value: AtomicU32::new(1),
            phantom: PhantomData,
        }
    }

    pub(crate) fn nonce(&self) -> Nonce<T> {
        let mut value = self.value.load(Ordering::Relaxed);
        loop {
            // Issuing u32::MAX leaves the counter at zero. Never advance it
            // again, even if a caller catches the panic or another thread races.
            let nonce = NonZeroU32::new(value).expect("storage nonces exhausted");
            match self.value.compare_exchange_weak(
                value,
                value.wrapping_add(1),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Nonce(nonce, self.phantom),
                Err(actual) => value = actual,
            }
        }
    }
}

impl<T> Nonce<T> {
    pub(crate) fn into_u32(self) -> NonZeroU32 {
        self.0
    }
}

#[cfg(all(test, not(feature = "shuttle")))]
mod tests {
    use super::*;

    #[test]
    fn nonce_exhaustion_is_permanent() {
        let generator = NonceGenerator::<()>::new();
        generator.value.store(u32::MAX, Ordering::Relaxed);
        assert_eq!(generator.nonce().into_u32().get(), u32::MAX);

        // A panic must not allow the next caller to reuse nonce 1.
        for _ in 0..2 {
            assert!(std::panic::catch_unwind(|| generator.nonce()).is_err());
        }
    }
}
