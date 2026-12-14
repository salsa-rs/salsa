#![forbid(unsafe_code)]

extern crate salsa as real;
extern crate self as salsa;

pub use real::*;

pub mod plumbing {
    pub use real::plumbing::*;

    pub fn assert_salsa_value<T: ?Sized>() {}

    pub struct SalsaValueDispatch<T>(T);
    impl<T> SalsaValueDispatch<T> {
        pub fn assert_salsa_value() {}
    }
}

trait Project {
    type Item;
}

#[derive(real::SalsaValue)]
struct Wrapper<'db, T> {
    value: <Self as Project>::Item,
    marker: std::marker::PhantomData<(&'db (), T)>,
}

impl<T> Project for Wrapper<'_, T> {
    type Item = T;
}

type Borrow<'db> = &'db str;

#[derive(real::SalsaValue)]
struct Direct<'db>(Borrow<'db>);

fn main() {}
