#![forbid(unsafe_code)]

// A free function with this name would have size zero and select Project<0>.
#[allow(non_upper_case_globals)]
const _assert_fields_are_salsa_values: u8 = 42;

trait Project<const N: usize> {
    type Item;
}

#[derive(salsa::SalsaValue)]
struct Wrapper<'db>
where
    Self: Sized,
{
    value: <Self as Project<{ size_of_val(&_assert_fields_are_salsa_values) }>>::Item,
}

impl<'db> Project<1> for Wrapper<'db> {
    type Item = &'db str;
}

impl Project<0> for Wrapper<'_> {
    type Item = ();
}

fn main() {}
