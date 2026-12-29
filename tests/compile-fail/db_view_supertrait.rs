// Simulate a second attribute replacing the trait and dropping its supertrait.
#[salsa::db]
#[rustversion::before(1.0)]
trait Db: salsa::Database {}

trait Db: salsa::Database {}
impl<T: salsa::Database> Db for T {}

// Without the supertrait, the blanket implementation leaves `dyn Db` uncovered.
impl __SalsaAsDb_ for dyn Db {
    fn database_downcaster(&self) -> salsa::plumbing::DatabaseDownCaster<dyn Db> {
        |ptr| ptr.cast::<salsa::DatabaseImpl>()
    }
}

fn main() {}
