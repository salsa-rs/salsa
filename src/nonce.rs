use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU32, Ordering};

/// Identifies a shared Salsa storage for the lifetime of the process.
/// Cloning a database preserves its storage ID.
#[derive(Copy, Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct StorageId(pub(crate) NonZeroU32);

pub(crate) struct NonceGenerator {
    value: AtomicU32,
}

impl NonceGenerator {
    pub(crate) const fn new() -> Self {
        Self {
            // Zero is reserved for permanent exhaustion.
            value: AtomicU32::new(1),
        }
    }

    pub(crate) fn nonce(&self) -> StorageId {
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
                Ok(_) => return StorageId(nonce),
                Err(actual) => value = actual,
            }
        }
    }
}

#[cfg(all(test, not(feature = "shuttle")))]
mod tests {
    use super::*;

    #[test]
    fn nonce_exhaustion_is_permanent() {
        let generator = NonceGenerator::new();
        generator.value.store(u32::MAX, Ordering::Relaxed);
        assert_eq!(generator.nonce().0.get(), u32::MAX);

        // A panic must not allow the next caller to reuse nonce 1.
        for _ in 0..2 {
            assert!(std::panic::catch_unwind(|| generator.nonce()).is_err());
        }
    }
}
