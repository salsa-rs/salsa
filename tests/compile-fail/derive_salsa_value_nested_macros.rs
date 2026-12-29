#![forbid(unsafe_code)]

// A stateful proc macro could give the generated check and the field different indices.
macro_rules! index {
    () => {
        0
    };
}

trait Project<const N: usize> {
    type Item;
}

#[derive(salsa::SalsaValue)]
struct Wrapper<T> {
    value: <Self as Project<{ index!() }>>::Item,
    marker: std::marker::PhantomData<T>,
}

impl<T> Project<0> for Wrapper<T> {
    type Item = ();
}

#[derive(salsa::SalsaValue)]
struct Inline<T: Project<{ index!() }>>(T);

#[derive(salsa::SalsaValue)]
struct Where<T>(T)
where
    T: Project<{ index!() }>;

#[derive(salsa::SalsaValue)]
struct NestedAttribute<T>(
    T,
    [u8; {
        #[allow(dead_code)]
        const N: usize = 0;
        N
    }],
);

macro_rules! field_type {
    () => {
        u32
    };
}

#[derive(salsa::SalsaValue)]
enum Enum<T> {
    Value(T, Option<field_type!()>),
}

fn main() {}
