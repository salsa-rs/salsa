#![forbid(unsafe_code)]

use std::any::TypeId;

use salsa::plumbing::{IngredientIndices, SalsaStructInDb, Zalsa};
use salsa::{DatabaseKeyIndex, Id};

#[salsa::input]
struct Input {
    value: u32,
}

struct Key(Input);

// A key must not be able to select a lookup that holds another database's storage.
struct ForeignLookup(&'static Zalsa);

impl SalsaStructInDb for Key {
    type MemoSlotLookup = ForeignLookup;
    const LEAF_TYPE_IDS: &'static [TypeId] = Input::LEAF_TYPE_IDS;

    fn lookup_ingredient_index(zalsa: &Zalsa) -> IngredientIndices {
        Input::lookup_ingredient_index(zalsa)
    }

    fn entries(zalsa: &Zalsa) -> impl Iterator<Item = DatabaseKeyIndex> + '_ {
        Input::entries(zalsa)
    }

    fn cast(id: Id, ty: TypeId) -> Option<Self> {
        Input::cast(id, ty).map(Self)
    }
}

fn main() {}
