#[derive(salsa::SalsaValue)]
struct ContainsRef<'db> {
    value: &'db str,
    raw: &'r#db str,
}

fn main() {}
