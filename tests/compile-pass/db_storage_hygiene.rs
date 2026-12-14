// A generated binding named `storage_` would match this unit struct instead.
#[allow(non_camel_case_types)]
struct storage_;

// The field name can come from a different macro context than the receiver.
macro_rules! define_db {
    ($field:ident) => {
        #[salsa::db]
        struct Db {
            $field: salsa::Storage<Self>,
        }
    };
}

define_db!(storage);

#[salsa::db]
impl salsa::Database for Db {}

fn main() {}
