fn borrow_storage(db: &mut dyn salsa::Database) {
    let _storage = &mut *db.zalsa_mut();
}

fn main() {}
