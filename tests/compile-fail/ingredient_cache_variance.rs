use salsa::plumbing::{Ingredient, IngredientCache};

struct TestIngredient<F>(F);

type AnyRef<T> = TestIngredient<fn(&T)>;
type StaticRef<T> = TestIngredient<fn(&'static T)>;

// Both ingredient types are 'static, but their TypeIds differ.
fn coerce<T: 'static>(cache: &IngredientCache<AnyRef<T>, ()>) -> &IngredientCache<StaticRef<T>, ()>
where
    AnyRef<T>: Ingredient,
    StaticRef<T>: Ingredient,
{
    cache
}

fn main() {}
