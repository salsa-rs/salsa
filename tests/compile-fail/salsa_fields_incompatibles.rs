// Banned field name: `new`
#[salsa::input]
struct InputWithNew {
    new: u32,
}

// Raw identifiers refer to the same field name.
#[salsa::input]
struct InputWithRawNew {
    r#new: u32,
}

fn main() {}
