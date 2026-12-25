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
    pub fn empty() -> Self {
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

pub trait NewMemoIngredientIndices {
    fn create(
        zalsa: &mut Zalsa,
        struct_indices: IngredientIndices,
        ingredient: IngredientIndex,
    ) -> Self;
}

impl NewMemoIngredientIndices for MemoIngredientIndices {
    fn create(
        zalsa: &mut Zalsa,
        struct_indices: IngredientIndices,
        ingredient: IngredientIndex,
    ) -> Self {
        let Some(&last) = struct_indices.indices.last() else {
            unreachable!("Attempting to construct struct memo mapping for non tracked function?")
        };

        let mut indices = Vec::new();
        indices.resize(
            (last.as_u32() as usize) + 1,
            MemoIngredientIndex::from_usize((u32::MAX - 1) as usize),
        );

        for &struct_ingredient in &struct_indices.indices {
            let memo_ingredient_index =
                zalsa.next_memo_ingredient_index(struct_ingredient, ingredient);
            indices[struct_ingredient.as_u32() as usize] = memo_ingredient_index;
        }

        MemoIngredientIndices {
            indices: indices.into_boxed_slice(),
        }
    }
}

/// Maps each concrete [`IngredientIndex`] of a supertype to its memo slot.
///
/// Variants can store the same function's memo at different indices. A dense
/// slice gives constant-time lookup and needs one entry per index through
/// the largest variant index, including gaps.
pub struct MemoIngredientIndices {
    indices: Box<[MemoIngredientIndex]>,
}

impl MemoIngredientMap for MemoIngredientIndices {
    #[inline(always)]
    fn get_zalsa_id(&self, zalsa: &Zalsa, id: Id) -> MemoIngredientIndex {
        self.get(zalsa.ingredient_index(id))
    }
    #[inline(always)]
    fn get(&self, index: IngredientIndex) -> MemoIngredientIndex {
        self.indices[index.as_u32() as usize]
    }
}

#[derive(Debug)]
pub struct MemoIngredientSingletonIndex(MemoIngredientIndex);

impl MemoIngredientMap for MemoIngredientSingletonIndex {
    #[inline(always)]
    fn get_zalsa_id(&self, _: &Zalsa, _: Id) -> MemoIngredientIndex {
        self.0
    }
    #[inline(always)]
    fn get(&self, _: IngredientIndex) -> MemoIngredientIndex {
        self.0
    }
}

impl NewMemoIngredientIndices for MemoIngredientSingletonIndex {
    #[inline]
    fn create(zalsa: &mut Zalsa, indices: IngredientIndices, ingredient: IngredientIndex) -> Self {
        let &[struct_ingredient] = &*indices.indices else {
            unreachable!("Attempting to construct struct memo mapping from enum?")
        };

        let memo_ingredient_index = zalsa.next_memo_ingredient_index(struct_ingredient, ingredient);
        Self(memo_ingredient_index)
    }
}

pub trait MemoIngredientMap: Send + Sync {
    fn get_zalsa_id(&self, zalsa: &Zalsa, id: Id) -> MemoIngredientIndex;
    fn get(&self, index: IngredientIndex) -> MemoIngredientIndex;
}
