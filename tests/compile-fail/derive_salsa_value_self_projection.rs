#![forbid(unsafe_code)]

use std::marker::PhantomData;

trait Project {
    type Item;
}

#[derive(salsa::SalsaValue)]
struct Wrapper<T> {
    value: <Self as Project>::Item,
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
