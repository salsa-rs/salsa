use salsa::Database as Db;

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct StaticField;

#[derive(Clone, Debug, PartialEq, Eq)]
struct StaticQueryResult;

#[derive(salsa::SalsaValue)]
struct ContainsStaticField {
    field: StaticField,
}

#[derive(salsa::SalsaValue)]
struct Generic<T>
where
    Self: Sized,
{
    field: StaticField,
    value: T,
}

#[salsa::input]
struct MyInput {
    field: StaticField,
}

#[salsa::interned]
struct MyInterned<'db> {
    field: StaticField,
}

#[salsa::tracked]
struct MyTracked<'db> {
    field: StaticField,
}

#[salsa::tracked]
fn tracked_fn(db: &dyn Db, input: MyInput, _field: StaticField) -> StaticQueryResult {
    _ = input.field(db);
    StaticQueryResult
}

// Each macro is expanded once, outside the generated impls.
macro_rules! size {
    () => {
        4
    };
}

const N: usize = size!();
type Bytes = [u8; size!()];

#[salsa::interned]
struct Packet<'db> {
    bytes: Bytes,
}

#[salsa::tracked]
fn read_packet<'db>(db: &'db dyn Db, packet: Packet<'db>, _key: Bytes) -> Bytes {
    *packet.bytes(db)
}

fn main() {
    // The derive's ?Sized bound must resolve to the standard library trait.
    struct Sized;

    #[derive(salsa::SalsaValue)]
    struct WithDefaults<T = Bytes, const K: usize = { size!() }>(T, [u8; K], [u8; N]);

    let _ = Sized;
    let _: WithDefaults = WithDefaults([0; N], [0; N], [0; N]);
    let _ = ContainsStaticField { field: StaticField }.field;
    let Generic { field, value } = Generic {
        field: StaticField,
        value: String::new(),
    };
    let _ = (field, value);
}
