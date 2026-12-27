#![cfg(all(feature = "inventory", feature = "accumulator"))]
#![forbid(unsafe_code)]

mod common;

#[test]
fn cached_ingredient_indices_are_local_to_the_layout() {
    #[salsa::tracked(returns(copy))]
    fn read(_db: &dyn salsa::Database, a: u32, b: u32) -> u32 {
        a + b
    }

    let (a, b) = common::databases_with_shifted_indices::<read>();

    // The index of the argument interner in `a` names the function in `b`.
    assert_eq!(read(&a, 20, 22), 42);
    assert_eq!(read(&b, 20, 22), 42);
    assert_eq!(read(&a, 20, 22), 42);
}
