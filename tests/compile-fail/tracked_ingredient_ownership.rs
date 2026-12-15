#![forbid(unsafe_code)]

use salsa::Database;

#[salsa::tracked]
struct Node<'db> {
    value: u32,
}

// A caller with access to the ingredient still cannot select a foreign table.
fn allocate(a: &dyn Database, b: &dyn Database) {
    let node = Node::ingredient(a);
    node.new_struct(b.zalsa(), b.zalsa_local(), (42u32,));
}

fn main() {}
