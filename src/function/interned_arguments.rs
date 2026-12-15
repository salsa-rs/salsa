use std::any::TypeId;
use std::marker::PhantomData;

use crate::id::{AsId, FromId};
use crate::interned;
use crate::memo_ingredient_indices::{IngredientIndices, MemoIngredientSingletonIndex};
use crate::salsa_struct::SalsaStructInDb;
use crate::table::memo::MemoTableWithTypes;
use crate::zalsa::Zalsa;
use crate::{DatabaseKeyIndex, Id, Revision};

/// Access the argument interner created by a tracked function's jar.
pub trait InternedArgumentsConfiguration: interned::Configuration {
    fn interner(zalsa: &Zalsa) -> &interned::IngredientImpl<Self>;
}

/// Key for a tracked function whose inputs need interning. Each function
/// has its own configuration type, so two queries with identical input
/// types still have distinct key types and distinct memo tables.
pub struct InternedArguments<'db, C>(Id, PhantomData<fn() -> &'db C>);

// Deriving these would also require C: Copy + Clone.
impl<C> Copy for InternedArguments<'_, C> {}

impl<C> Clone for InternedArguments<'_, C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C> AsId for InternedArguments<'_, C> {
    #[inline]
    fn as_id(&self) -> Id {
        self.0
    }
}

impl<C> FromId for InternedArguments<'_, C> {
    #[inline]
    fn from_id(id: Id) -> Self {
        Self(id, PhantomData)
    }
}

impl<C: InternedArgumentsConfiguration> SalsaStructInDb for InternedArguments<'_, C> {
    type MemoIngredientMap = MemoIngredientSingletonIndex;
    const LEAF_TYPE_IDS: &'static [TypeId] = &[TypeId::of::<InternedArguments<'static, C>>()];

    fn lookup_ingredient_index(_: &Zalsa) -> IngredientIndices {
        IngredientIndices::empty()
    }

    fn entries(zalsa: &Zalsa) -> impl Iterator<Item = DatabaseKeyIndex> + '_ {
        C::interner(zalsa).entries(zalsa).map(|entry| entry.key())
    }

    #[inline]
    fn cast(id: Id, type_id: TypeId) -> Option<Self> {
        (type_id == TypeId::of::<InternedArguments<'static, C>>()).then_some(Self::from_id(id))
    }

    #[inline]
    unsafe fn memo_table(
        zalsa: &Zalsa,
        id: Id,
        current_revision: Revision,
    ) -> MemoTableWithTypes<'_> {
        // SAFETY: The caller supplies the current revision. The query's own
        // configuration selects the matching interned argument table.
        unsafe {
            zalsa
                .table()
                .memos::<interned::Value<C>>(id, current_revision)
        }
    }
}
