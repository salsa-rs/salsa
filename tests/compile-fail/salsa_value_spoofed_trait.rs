#![forbid(unsafe_code)]

extern crate salsa as real;
extern crate self as salsa;

pub use real::*;

pub mod plumbing {
    pub use real::plumbing::*;
}

// The runtime's Configuration impl must require the real SalsaValue.
pub trait SalsaValue {
    fn __salsa_assert_fields(&self) {}
}
impl<T: ?Sized> SalsaValue for T {}

type Borrow<'db> = &'db str;

#[real::input]
struct Input {}

#[real::tracked]
fn query<'db>(_db: &'db dyn real::Database, _input: Input) -> Borrow<'db> {
    "abc"
}

#[real::interned]
struct Key<'db> {
    value: Borrow<'db>,
}

#[real::tracked]
struct Tracked<'db> {
    value: Borrow<'db>,
}

fn main() {}
