//! Identity of a result whose value will not be written to disk.

#[cfg(feature = "persistence")]
use crate::Id;
#[cfg(feature = "persistence")]
use thin_vec::ThinVec;

/// Only fingerprinted queries carry this data. A reference to an input or tracked
/// struct is nominal, so its ID must keep denoting that object on every rewrite.
#[doc(hidden)]
#[derive(Debug)]
#[cfg_attr(feature = "persistence", derive(serde::Serialize, serde::Deserialize))]
pub struct Fingerprint {
    #[cfg(feature = "persistence")]
    hash: [u8; 16],
    #[cfg(feature = "persistence")]
    pub(super) anchors: ThinVec<Id>,
}

#[cfg(feature = "persistence")]
mod hashing {
    use super::Fingerprint;
    use crate::hash::FxHashMap;
    use crate::{Id, zalsa::Zalsa};
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;
    use thin_vec::ThinVec;

    // A fingerprint callback can serialize arbitrary nested types. Only the ID
    // representation in that callback changes. Normal serialization still uses
    // the actual slot and generation, including when writing the anchor list.
    scoped_tls::scoped_thread_local!(static DATABASE: Zalsa);
    scoped_tls::scoped_thread_local!(static CONTEXT: RefCell<Context>);

    #[derive(Default)]
    struct Context {
        ids: FxHashMap<Id, u128>,
        depth: usize,
        anchors: ThinVec<Id>,
    }

    impl Fingerprint {
        pub(crate) fn compute(
            zalsa: &Zalsa,
            previous: Option<&Self>,
            hash: impl FnOnce() -> u128,
        ) -> (Self, Option<bool>) {
            let context = RefCell::new(Context::default());
            let hash = DATABASE.set(zalsa, || CONTEXT.set(&context, hash));
            let Context { ids, anchors, .. } = context.into_inner();
            let hash = hash.to_le_bytes();
            // Structural equality alone cannot revive an old generation of a
            // reusable handle. A cached caller might still hold that exact ID.
            // Check against all IDs we just visited, even if a slot has since
            // acquired higher durability and no longer needs to be retained.
            let unchanged = previous
                .map(|old| old.hash == hash && old.anchors.iter().all(|id| ids.contains_key(id)));
            (Self { hash, anchors }, unchanged)
        }

        pub(crate) fn for_id(id: Id) -> Option<u128> {
            if !CONTEXT.is_set() {
                return None;
            }
            Some(CONTEXT.with(|context| {
                if let Some(&cached) = context.borrow().ids.get(&id) {
                    return cached;
                }
                // An iteratively constructed list of interned keys can be much
                // deeper than the query stack. Keep the tail by identity.
                const MAX_DEPTH: usize = 32;
                context.borrow_mut().depth += 1;
                let hash = DATABASE.with(|zalsa| {
                    let index = zalsa.table().ingredient_index(id);
                    let ingredient = zalsa.lookup_ingredient(index);
                    let mut digest = Sha256::new();
                    digest.update(index.as_u32().to_le_bytes());
                    let depth = context.borrow().depth;
                    if depth <= MAX_DEPTH
                        && let Some((fields, reusable)) = ingredient.interned_key(zalsa, id)
                    {
                        // Serializing the key recursively resolves any nested IDs.
                        if reusable {
                            context.borrow_mut().anchors.push(id);
                        }
                        digest.update([0]);
                        digest.update(fields);
                    } else {
                        context.borrow_mut().anchors.push(id);
                        digest.update([1]);
                        digest.update(id.as_bits().to_le_bytes());
                    }
                    u128::from_le_bytes(digest.finalize()[..16].try_into().unwrap())
                });
                let mut context = context.borrow_mut();
                context.depth -= 1;
                context.ids.insert(id, hash);
                hash
            }))
        }
    }
}

/// Uninhabited for ordinary queries, so Option<StoredFingerprint> occupies no space.
#[doc(hidden)]
pub trait StoredFingerprint: std::fmt::Debug + Send + Sync + 'static {
    fn new(value: Fingerprint) -> Self;
    fn get(&self) -> &Fingerprint;
}

impl StoredFingerprint for Fingerprint {
    fn new(value: Fingerprint) -> Self {
        value
    }
    fn get(&self) -> &Fingerprint {
        self
    }
}

impl StoredFingerprint for std::convert::Infallible {
    fn new(_: Fingerprint) -> Self {
        unreachable!("this query does not persist a fingerprint")
    }
    fn get(&self) -> &Fingerprint {
        match *self {}
    }
}
