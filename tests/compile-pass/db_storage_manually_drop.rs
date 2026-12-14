use std::mem::ManuallyDrop;

type Storage<Db> = ManuallyDrop<salsa::Storage<Db>>;

#[salsa::db]
struct Db {
    storage: Storage<Self>,
}

#[salsa::db]
impl salsa::Database for Db {}

fn main() {}
