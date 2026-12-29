use salsa::plumbing::{AsId, FromId};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LocalId(salsa::Id, *const ());

impl AsId for LocalId {
    fn as_id(&self) -> salsa::Id {
        self.0
    }
}

impl FromId for LocalId {
    fn from_id(id: salsa::Id) -> Self {
        Self(id, std::ptr::null())
    }
}

#[salsa::interned(id = LocalId)]
struct Interned<'db> {
    value: u32,
}

fn assert_send<T: Send>() {}
fn assert_sync<T: Sync>() {}

fn main() {
    assert_send::<Interned<'_>>();
    assert_sync::<Interned<'_>>();
}
