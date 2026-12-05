#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Item {}

#[salsa::tracked]
pub struct SourceTree<'db> {}

#[salsa::tracked]
impl<'db> SourceTree<'db> {
    #[salsa::tracked(returns(ref))]
    pub fn all_items(self, _db: &'db salsa::Storage) -> Vec<Item> {
        todo!()
    }
}

#[salsa::tracked(returns(ref))]
fn use_tree<'db>(_db: &'db salsa::Storage, _tree: SourceTree<'db>) {}

#[allow(unused)]
fn use_it(db: &salsa::Storage, tree: SourceTree) {
    tree.all_items(db);
    use_tree(db, tree);
}
