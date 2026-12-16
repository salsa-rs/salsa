use std::fmt::Debug;
use std::hash::{Hash, Hasher};
use std::num::NonZeroU32;

use crate::zalsa::Zalsa;

/// The `Id` of a salsa struct in the database [`Table`](`crate::table::Table`).
///
/// The high-order bits of an `Id` store a 32-bit generation counter, while
/// the low-order bits pack a [`PageIndex`](`crate::table::PageIndex`) and
/// [`SlotIndex`](`crate::table::SlotIndex`) within the page.
///
/// The index is in `0..Id::INDEX_LIMIT` and is stored as `index + 1`.
/// This leaves zero as a niche so that `Option<Id>` is the same size as an `Id`.
///
/// As an end-user of `Salsa` you will generally not use `Id` directly,
/// it is wrapped in new types.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Id {
    index: NonZeroU32,
    generation: u32,
}

impl Id {
    /// Salsa reserves indices at or above this limit for sentinel values.
    /// For example, rust-analyzer uses them for root syntax contexts.
    pub const INDEX_LIMIT: u32 = u32::MAX - 0xFF;

    pub const MAX_U32: u32 = Self::INDEX_LIMIT;
    pub const MAX_USIZE: usize = Self::INDEX_LIMIT as usize;

    /// Create a `salsa::Id` from a u32 value, without a generation.
    ///
    /// In general, you should not need to create salsa ids yourself,
    /// but it can be useful if you are using the type as a general
    /// purpose "identifier" internally.
    ///
    /// # Panics
    ///
    /// Panics if `index` is at or above [`Self::INDEX_LIMIT`].
    #[track_caller]
    #[inline]
    pub const fn from_index(index: u32) -> Self {
        assert!(index < Self::INDEX_LIMIT, "Salsa ID index out of range");
        // SAFETY: We just checked the index.
        unsafe { Self::from_index_unchecked(index) }
    }

    /// # Safety
    ///
    /// `index` must be less than [`Self::INDEX_LIMIT`].
    #[inline]
    pub(crate) const unsafe fn from_index_unchecked(index: u32) -> Self {
        debug_assert!(index < Self::INDEX_LIMIT);

        Id {
            // SAFETY: The index is below `INDEX_LIMIT`, so adding one cannot wrap to zero.
            index: unsafe { NonZeroU32::new_unchecked(index + 1) },
            generation: 0,
        }
    }

    /// Create a `salsa::Id` from a `u64` value.
    ///
    /// This should only be used to recreate an `Id` together with `Id::as_bits`.
    ///
    /// # Safety
    ///
    /// The data bits of the supplied value must represent a valid `Id` returned
    /// by `Id::as_bits`.
    #[doc(hidden)]
    #[track_caller]
    #[inline]
    pub const unsafe fn from_bits_unchecked(bits: u64) -> Self {
        // SAFETY: Caller obligation.
        let index = unsafe { NonZeroU32::new_unchecked(bits as u32) };
        let generation = (bits >> 32) as u32;

        Id { index, generation }
    }

    /// Create a `salsa::Id` from a `u64` value.
    ///
    /// This should only be used to recreate an `Id` together with `Id::as_bits`,
    /// and panics if the `Id` is invalid.
    #[track_caller]
    #[inline]
    pub const fn from_bits(bits: u64) -> Self {
        Self::try_from_bits(bits).expect("attempted to create invalid `Id`")
    }

    /// Returns `None` if the encoded index is zero or greater than [`Self::INDEX_LIMIT`].
    #[inline]
    pub const fn try_from_bits(bits: u64) -> Option<Self> {
        let Some(index) = NonZeroU32::new(bits as u32) else {
            return None;
        };
        if index.get() > Self::INDEX_LIMIT {
            return None;
        }
        let generation = (bits >> 32) as u32;

        Some(Id { index, generation })
    }

    /// Return a `u64` representation of this `Id`.
    #[inline]
    pub const fn as_bits(self) -> u64 {
        self.index.get() as u64 | ((self.generation as u64) << 32)
    }

    /// Returns a new `Id` with same index, but the generation incremented by one.
    ///
    /// Returns `None` if the generation would overflow, i.e. the current generation
    /// is `u32::MAX`.
    #[inline]
    pub fn next_generation(self) -> Option<Id> {
        self.generation()
            .checked_add(1)
            .map(|generation| self.with_generation(generation))
    }

    /// Mark the `Id` with a generation.
    ///
    /// This `Id` will refer to the same page and slot in the database,
    /// but will differ from other identifiers of the slot based on the
    /// provided generation.
    #[inline]
    pub const fn with_generation(self, generation: u32) -> Id {
        Id {
            index: self.index,
            generation,
        }
    }

    /// Return the index portion of this `Id`.
    #[inline]
    pub const fn index(self) -> u32 {
        self.index.get() - 1
    }

    /// Return the generation of this `Id`.
    #[inline]
    pub const fn generation(self) -> u32 {
        self.generation
    }
}

impl Hash for Id {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Convert to a `u64` to avoid dispatching multiple calls to `H::write`.
        state.write_u64(self.as_bits());
    }
}

#[cfg(feature = "persistence")]
impl serde::Serialize for Id {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serde::Serialize::serialize(&self.as_bits(), serializer)
    }
}

#[cfg(feature = "persistence")]
impl<'de> serde::Deserialize<'de> for Id {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        serde::Deserialize::deserialize(deserializer).map(Self::from_bits)
    }
}

impl Debug for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.generation() == 0 {
            write!(f, "Id({:x})", self.index())
        } else {
            write!(f, "Id({:x}g{:x})", self.index(), self.generation())
        }
    }
}

/// Internal salsa trait for types that can be represented as a salsa id.
pub trait AsId: Sized {
    fn as_id(&self) -> Id;
}

/// Internal Salsa trait for types that are just a newtype'd [`Id`][].
pub trait FromId {
    fn from_id(id: Id) -> Self;
}

impl AsId for Id {
    #[inline]
    fn as_id(&self) -> Id {
        *self
    }
}

impl FromId for Id {
    #[inline]
    fn from_id(id: Id) -> Self {
        id
    }
}

/// Enums cannot use [`FromId`] because they need access to the DB to tell the `TypeId` of the variant,
/// so they use this trait instead, that has a blanket implementation for `FromId`.
pub trait FromIdWithDb {
    fn from_id(id: Id, zalsa: &Zalsa) -> Self;
}

impl<T: FromId> FromIdWithDb for T {
    #[inline]
    fn from_id(id: Id, _zalsa: &Zalsa) -> Self {
        FromId::from_id(id)
    }
}

#[cfg(test)]
mod tests {
    use super::Id;

    #[test]
    fn id_encoding_boundaries() {
        assert_eq!(Id::MAX_U32, 0xffff_ff00);
        for generation in [0, u32::MAX] {
            let high = u64::from(generation) << 32;
            assert_eq!(Id::try_from_bits(high), None);
            for index in [0, Id::INDEX_LIMIT - 1] {
                let id = Id::from_index(index).with_generation(generation);
                assert_eq!(id.as_bits(), high | (u64::from(index) + 1));
                assert_eq!(Id::try_from_bits(id.as_bits()), Some(id));
            }
            for sentinel in Id::INDEX_LIMIT + 1..=u32::MAX {
                assert_eq!(Id::try_from_bits(high | u64::from(sentinel)), None);
            }
        }
    }

    #[test]
    #[should_panic(expected = "Salsa ID index out of range")]
    fn rejects_first_reserved_index() {
        Id::from_index(Id::INDEX_LIMIT);
    }

    #[test]
    #[should_panic(expected = "attempted to create invalid `Id`")]
    fn rejects_reserved_encoding() {
        Id::from_bits(u64::from(u32::MAX));
    }
}
