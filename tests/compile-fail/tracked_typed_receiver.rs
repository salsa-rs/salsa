#[salsa::input]
struct File {
    length: u32,
}

impl File {
    #[salsa::tracked(returns(copy))]
    fn missing_type(self: Self, _db: &dyn salsa::Database) -> u32 {
        0
    }

    #[salsa::tracked(returns(copy))]
    fn borrowed(self: &File, _db: &dyn salsa::Database) -> u32 {
        0
    }
}

fn main() {}
