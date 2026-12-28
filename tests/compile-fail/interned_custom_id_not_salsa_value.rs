#![forbid(unsafe_code)]

use salsa::plumbing::{AsId, FromId};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LocalId<'db>(salsa::Id, Option<&'db str>);

impl AsId for LocalId<'_> {
    fn as_id(&self) -> salsa::Id {
        self.0
    }
}

impl FromId for LocalId<'_> {
    fn from_id(id: salsa::Id) -> Self {
        Self(id, None)
    }
}

#[salsa::interned(id = LocalId<'db>)]
struct Name<'db> {
    value: u8,
}

fn main() {}
