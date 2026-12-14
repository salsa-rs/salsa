use std::mem::ManuallyDrop;
use std::ptr;

use salsa::plumbing::HasStorage;

type Storage<Db> = ManuallyDrop<salsa::Storage<Db>>;

#[salsa::db]
struct Db {
    storage: Storage<Self>,
}

#[salsa::db]
impl salsa::Database for Db {}

fn main() {
    let mut db = Db {
        storage: Storage::default(),
    };
    let storage = ptr::from_ref(&*db.storage);
    assert!(ptr::eq(db.storage(), storage));
    assert!(ptr::eq(db.storage_mut(), storage));
    drop(ManuallyDrop::into_inner(db.storage));
}
