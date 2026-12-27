#[salsa::db]
trait HasName {
    fn name(&self) -> &'static str;
}

#[salsa::db]
trait Db: HasName + salsa::Database {}

#[salsa::tracked]
fn name_len(db: &dyn Db) -> usize {
    db.name().len()
}

fn main() {}
