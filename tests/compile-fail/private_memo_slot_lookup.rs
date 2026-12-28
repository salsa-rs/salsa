// A custom lookup could redirect a query to another database's memo table.
// Keep the trait private even though plumbing exposes the concrete lookups.
use salsa::memo_ingredient_indices::MemoSlotLookup as _;
use salsa::plumbing::MemoSlotLookup as _;

fn main() {}
