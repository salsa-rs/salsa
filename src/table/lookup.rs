use std::marker::PhantomData;

use super::memo::MemoTableWithTypes;
use super::{Slot, split_id};
use crate::zalsa::{MemoIngredientIndex, Zalsa};
use crate::{Id, IngredientIndex};

/// An ingredient has an [ingredient index][IngredientIndex]. However, Salsa also supports
/// enums of salsa structs (and other salsa enums), and those don't have a constant ingredient index,
/// because they are not ingredients by themselves but rather composed of them. However, an enum can
/// be viewed as a *set* of [`IngredientIndex`], where each instance of the enum can belong
/// to one, potentially different, index. This is what this type represents: a set of
/// `IngredientIndex`.
#[derive(Clone)]
pub struct IngredientIndices {
    indices: Box<[IngredientIndex]>,
}

impl From<IngredientIndex> for IngredientIndices {
    #[inline]
    fn from(value: IngredientIndex) -> Self {
        Self {
            indices: Box::new([value]),
        }
    }
}

impl IngredientIndices {
    #[inline]
    pub(crate) fn empty() -> Self {
        Self {
            indices: Box::default(),
        }
    }

    pub fn merge(iter: impl IntoIterator<Item = Self>) -> Self {
        let mut indices = Vec::new();
        for index in iter {
            indices.extend(index.indices);
        }
        indices.sort_unstable();
        indices.dedup();
        Self {
            indices: indices.into_boxed_slice(),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = IngredientIndex> + '_ {
        self.indices.iter().copied()
    }
}

/// Resolves a query's memo slot in the database that owns the query.
///
/// This trait must stay private to Salsa. A key can select a lookup, but it
/// must not be able to redirect a query to another database's memo table.
pub trait MemoSlotLookup: Send + Sync {
    fn new(zalsa: &mut Zalsa, keys: IngredientIndices, function: IngredientIndex) -> Self;

    /// Returns this key's memo table and the query's index within it.
    fn lookup<'db>(
        &self,
        zalsa: &'db Zalsa,
        id: Id,
    ) -> (MemoTableWithTypes<'db>, MemoIngredientIndex);

    /// Returns the query's memo index when the owning ingredient is already known.
    fn index_for_ingredient(&self, index: IngredientIndex) -> MemoIngredientIndex;
}

/// A concrete key has one slot type and a fixed memo index for this query.
pub struct SingleIngredientLookup<T> {
    index: MemoIngredientIndex,
    marker: PhantomData<fn() -> T>,
}

impl<T: Slot> MemoSlotLookup for SingleIngredientLookup<T> {
    fn new(zalsa: &mut Zalsa, indices: IngredientIndices, function: IngredientIndex) -> Self {
        let &[key] = &*indices.indices else {
            panic!("a concrete key must have exactly one ingredient")
        };

        Self {
            index: zalsa.next_memo_ingredient_index(key, function),
            marker: PhantomData,
        }
    }

    #[inline]
    fn lookup<'db>(
        &self,
        zalsa: &'db Zalsa,
        id: Id,
    ) -> (MemoTableWithTypes<'db>, MemoIngredientIndex) {
        let (page, slot) = split_id(id);
        let page = zalsa.table().page::<T>(page);
        let slot = page.get_raw(slot);

        // SAFETY: The page checks the slot's type and initialization.
        // `Slot::memos` permits a shared borrow for the current revision,
        // which the borrow of `zalsa` keeps fixed.
        let memos = unsafe { &*T::memos(slot, zalsa.current_revision()) };
        // SAFETY: The page owns the type list used to populate this slot.
        let memos = unsafe { page.0.memo_types.attach_memos(memos) };
        (memos, self.index)
    }

    #[inline]
    fn index_for_ingredient(&self, _: IngredientIndex) -> MemoIngredientIndex {
        self.index
    }
}

/// A supertype's concrete variants can store the same query at different memo indices.
///
/// Index by the owning ingredient for constant-time lookup. The slice only
/// extends to the largest ingredient index among the variants.
pub struct MultiIngredientLookup {
    indices: Box<[MemoIngredientIndex]>,
}

impl MemoSlotLookup for MultiIngredientLookup {
    fn new(zalsa: &mut Zalsa, indices: IngredientIndices, function: IngredientIndex) -> Self {
        let Some(&last) = indices.indices.last() else {
            panic!("a supertype must have at least one ingredient")
        };

        let mut slots = vec![
            MemoIngredientIndex::from_usize((u32::MAX - 1) as usize);
            last.as_u32() as usize + 1
        ];
        for key in indices.iter() {
            slots[key.as_u32() as usize] = zalsa.next_memo_ingredient_index(key, function);
        }

        Self {
            indices: slots.into_boxed_slice(),
        }
    }

    fn lookup<'db>(
        &self,
        zalsa: &'db Zalsa,
        id: Id,
    ) -> (MemoTableWithTypes<'db>, MemoIngredientIndex) {
        let (page, slot) = split_id(id);
        let page = &zalsa.table().pages[page.0];
        let index = self.index_for_ingredient(page.ingredient);

        // SAFETY: The page checks initialization and supplies the matching vtable.
        // `Slot::memos` permits a shared borrow for the current revision,
        // which the borrow of `zalsa` keeps fixed.
        let memos = unsafe { &*(page.slot_vtable.memos)(page.get(slot), zalsa.current_revision()) };
        // SAFETY: The page owns the type list used to populate this slot.
        let memos = unsafe { page.memo_types.attach_memos(memos) };
        (memos, index)
    }

    #[inline]
    fn index_for_ingredient(&self, index: IngredientIndex) -> MemoIngredientIndex {
        self.indices[index.as_u32() as usize]
    }
}
