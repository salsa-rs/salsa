use std::sync::Arc;

trait Sink<'db>: salsa::SalsaValue + Send + Sync {
    fn save(&self, text: &'db str);
}

fn accept<'db>(_: Arc<dyn Sink<'db> + 'db>) {}

fn main() {}
