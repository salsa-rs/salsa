#[salsa::input]
struct MyInput {
    #[returns(clone)]
    text: String,
}

#[salsa::tracked(returns(not_a_return_mode))]
fn tracked_fn_invalid_return_mode(db: &salsa::Storage, input: MyInput) -> String {
    input.text(db)
}

#[salsa::input]
struct MyInvalidInput {
    #[returns(not_a_return_mode)]
    text: String,
}

fn main() { }