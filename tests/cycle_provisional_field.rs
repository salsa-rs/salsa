#![cfg(feature = "inventory")]

mod common;
use common::{LogDatabase, LoggerDatabase};
use salsa::{Database, DatabaseImpl, Setter};

#[salsa::input]
struct Node {
    #[returns(copy)]
    seed: bool,
    #[returns(ref)]
    edges: Vec<Node>,
    #[returns(copy)]
    gate: Option<Node>,
}

#[salsa::tracked]
struct Report<'db> {
    #[tracked]
    #[returns(copy)]
    bits: u8,
}

#[salsa::tracked(returns(copy))]
fn read_report<'db>(db: &'db dyn Database, report: Report<'db>) -> u8 {
    report.bits(db)
}

// Bit k records a walk of length k to the seed, up to length four.
#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn walks(db: &dyn Database, node: Node) -> u8 {
    let edges = node.edges(db);
    let gate = node.gate(db).filter(|&gate| walks(db, gate) & 1 != 0);
    let mut bits = u8::from(node.seed(db));
    for &next in edges.iter().chain(gate.iter()) {
        bits |= (walks(db, next) << 1) & 31;
    }
    read_report(db, Report::new(db, bits))
}

#[test]
fn accessor_after_cutting_back_edge() {
    let mut db = DatabaseImpl::new();
    let a = Node::new(&db, true, vec![], None);
    let d = Node::new(&db, false, vec![a], None);
    let b = Node::new(&db, false, vec![d], None);
    let c = Node::new(&db, false, vec![d], Some(b));
    a.set_edges(&mut db).to(vec![b, d]);
    d.set_edges(&mut db).to(vec![a, c]);
    assert_eq!(walks(&db, a), 29);

    // C's first report held zero when it read D's provisional result.
    // After the cut, C reaches A via D in two steps, or D, A, D in four.
    d.set_edges(&mut db).to(vec![a]);
    assert_eq!(walks(&db, c), (1 << 2) | (1 << 4));
}

#[test]
fn recreated_field_changes_even_when_its_input_backdates() {
    #[salsa::tracked(returns(copy))]
    fn observe(db: &dyn LogDatabase, node: Node) -> u8 {
        db.push_log("observe".to_owned());
        walks(db, node)
    }

    let mut db = LoggerDatabase::default();
    let a = Node::new(&db, true, vec![], None);
    let b = Node::new(&db, false, vec![a], None);
    a.set_edges(&mut db).to(vec![a, b]);
    assert_eq!(observe(&db, a), 31);
    db.clear_logs();

    // A's self-loop preserves its result. B's first report now observes
    // the final result of A where it previously observed the initializer.
    a.set_edges(&mut db).to(vec![a]);
    assert_eq!(walks(&db, b), 30);
    assert_eq!(observe(&db, a), 31);
    db.assert_logs_len(0);
}
