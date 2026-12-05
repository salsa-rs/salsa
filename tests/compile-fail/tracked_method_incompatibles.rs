#[salsa::tracked]
struct Tracked<'db> {
    field: u32,
}

#[salsa::tracked]
impl<'db> Tracked<'db> {
    #[salsa::tracked]
    fn ref_self(&self, db: &salsa::Storage) {}
}

#[salsa::tracked]
impl<'db> Tracked<'db> {
    #[salsa::tracked]
    fn ref_mut_self(&mut self, db: &salsa::Storage) {}
}

#[salsa::tracked]
impl<'db> Tracked<'db> {
    #[salsa::tracked]
    fn multiple_lifetimes<'db1>(&mut self, db: &'db1 salsa::Storage) {}
}

#[salsa::tracked]
impl<'db> Tracked<'db> {
    #[salsa::tracked]
    fn type_generics<T>(&mut self, db: &salsa::Storage) -> T {
        panic!()
    }
}

fn main() {}
