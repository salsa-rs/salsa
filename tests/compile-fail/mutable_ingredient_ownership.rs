#![forbid(unsafe_code)]

use salsa::Database;

#[salsa::input]
struct Input {
    value: u32,
}

fn exclusive(db: &mut dyn Database) {
    let _ = Input::ingredient_mut(db.zalsa_mut());
    let _: &mut salsa::plumbing::Zalsa = db.zalsa_mut();
}

fn generic<T: Database>(db: &mut T) {
    let _ = db.zalsa_mut();
}

fn main() {}
