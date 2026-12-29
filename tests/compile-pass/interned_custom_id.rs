use std::marker::PhantomData;

use salsa::plumbing::{AsId, FromId};

#[derive(Clone, Copy, PartialEq, Eq, Hash, salsa::SalsaValue)]
struct NameId<'db>(salsa::Id, PhantomData<&'db ()>);

impl AsId for NameId<'_> {
    fn as_id(&self) -> salsa::Id {
        self.0
    }
}

impl FromId for NameId<'_> {
    fn from_id(id: salsa::Id) -> Self {
        Self(id, PhantomData)
    }
}

#[salsa::interned(id = NameId<'db>)]
struct Name<'db> {
    value: u8,
}

#[salsa::tracked]
fn name<'db>(db: &'db dyn salsa::Database) -> Name<'db> {
    Name::new(db, 0u8)
}

fn main() {}
