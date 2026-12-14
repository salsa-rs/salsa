use std::ops::{Deref, DerefMut};

#[salsa::db]
struct Db {
    storage: Pair,
}

#[salsa::db]
impl salsa::Database for Db {}

struct Pair {
    primary: salsa::Storage<Db>,
    alternate: salsa::Storage<Db>,
}

impl Deref for Pair {
    type Target = salsa::Storage<Db>;

    fn deref(&self) -> &Self::Target {
        &self.primary
    }
}

impl DerefMut for Pair {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.alternate
    }
}

fn main() {}
