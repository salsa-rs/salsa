#![forbid(unsafe_code)]

use std::marker::PhantomData;

trait Project {
    type Item;
}

// The assertion must use the same `Sized` bound as the generated impl.
mod __salsa_plumbing {
    pub use std::marker::Sized as SalsaValue;
}

// The raw identifier below must still resolve to this alias in the check.
type SalsaValueDispatch_<T> = T;

#[derive(salsa::SalsaValue)]
struct Wrapper<T: __salsa_plumbing::SalsaValue> {
    value: <r#SalsaValueDispatch_<Self> as Project>::Item,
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
