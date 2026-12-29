extern crate salsa as salsa_dep;
// Make `::salsa` resolve to this crate so the macro must use the local import.
extern crate self as salsa;

mod consumer {
    use salsa_dep as salsa;

    #[salsa::db]
    trait Db: salsa::Database {}

    #[salsa::db]
    impl Db for salsa::DatabaseImpl {}
}

fn main() {}
