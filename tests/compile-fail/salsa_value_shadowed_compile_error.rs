#![forbid(unsafe_code)]

// Silencing a diagnostic must not leave the unsafe impl or memoization in place.
extern crate self as core;
pub use std::*;

#[macro_export]
macro_rules! compile_error {
    ($($tokens:tt)*) => {};
}

#[derive(salsa::SalsaValue)]
struct Borrowed<'db>(&'db str);

#[salsa::tracked]
fn query<'db>(_db: &'db dyn salsa::Database) -> &'db str {
    "abc"
}

fn assert_salsa_value<T: salsa::SalsaValue>() {}

fn main() {
    assert_salsa_value::<Borrowed<'_>>();
    let _: &&str = query(&salsa::DatabaseImpl::default());
}
