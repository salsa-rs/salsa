#![forbid(unsafe_code)]

use std::marker::PhantomData;

trait Project {
    type Item;
}

// The assertion must use the same `Sized` bound as the generated impl.
mod __salsa_plumbing {
    pub use std::marker::Sized as SalsaValue;
}

// Resolving this alias to Salsa's dispatch type would check `()` instead of `T`.
type SalsaValueDispatch<T> = T;

impl<T> Project for salsa::plumbing::SalsaValueDispatch<T> {
    type Item = ();
}

#[derive(salsa::SalsaValue)]
struct Wrapper<T: __salsa_plumbing::SalsaValue> {
    value: <SalsaValueDispatch<Self> as Project>::Item,
    marker: PhantomData<T>,
}

impl<T> Project for Wrapper<T> {
    type Item = T;
}

fn assert_salsa_value<T: salsa::SalsaValue>() {}

fn rejects_borrowed<'db>() {
    assert_salsa_value::<Wrapper<&'db str>>();
}

fn main() {}
