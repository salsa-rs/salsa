use salsa::StorageHandle;

struct Db<F>(F);

fn coerce(handle: StorageHandle<Db<fn(&u8)>>) -> StorageHandle<Db<fn(&'static u8)>> {
    handle
}

fn main() {}
