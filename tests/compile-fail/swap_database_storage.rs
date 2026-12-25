fn swap(a: &mut dyn salsa::Database, b: &mut dyn salsa::Database) {
    std::mem::swap(&mut *a.zalsa_mut(), &mut *b.zalsa_mut());
}

fn main() {}
