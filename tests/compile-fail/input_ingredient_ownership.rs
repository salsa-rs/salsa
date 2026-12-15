#![forbid(unsafe_code)]

use salsa::Database;

#[salsa::input(singleton)]
struct Input {
    value: u32,
}

fn allocate(a: &dyn Database, b: &dyn Database) {
    let (zalsa, local) = b.zalsas();
    Input::ingredient(a).new_input(
        zalsa,
        local,
        (42,),
        [zalsa.current_revision()],
        [salsa::Durability::default()],
    );
}

fn main() {}
