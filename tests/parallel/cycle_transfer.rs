use salsa::{Database, DatabaseImpl, Setter};

use crate::sync::{Arc, Barrier, thread};

#[salsa::input]
struct Node {
    #[returns(ref)]
    successors: Vec<Node>,
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn reachable(db: &dyn Database, node: Node) -> u32 {
    node.successors(db)
        .iter()
        .fold(node.value(db), |bits, &next| bits | reachable(db, next))
}

// Initially A -> B -> D -> A, and C reads A. Adding B -> C or D -> C brings
// C into the cycle. Each query starts on its own thread, T_A through T_D.
//
// After adding B -> C, the following interleaving could deadlock.
//
// 1. A has transferred its lock to B. B visits D before C and T_B waits on T_D.
// 2. D reads A. Waiting on T_B would deadlock, so T_D claims A reentrantly.
//    C reads A while T_D validates A's memo, so T_C waits on T_D.
// 3. T_D reuses A's memo. Dropping the claim should redirect T_C to T_B.
//    If T_C still waits on T_D when D transfers to B, we get T_C -> T_D -> T_B.
// 4. B transfers its locks to C. Waking only T_D leaves T_C waiting for A.
//    Redirecting that wait to the new owner creates T_C -> T_C.
#[test_log::test]
fn readers_converge_after_cycle_ownership_changes() {
    for edit_b in [false, true] {
        crate::sync::check(move || {
            let mut db = DatabaseImpl::default();
            let nodes = [1, 2, 4, 8].map(|bit| Node::new(&db, vec![], bit));
            let [a, b, c, d] = nodes;
            a.set_successors(&mut db).to(vec![b]);
            b.set_successors(&mut db).to(vec![d]);
            c.set_successors(&mut db).to(vec![a]);
            d.set_successors(&mut db).to(vec![a]);

            assert_eq!(read_concurrently(&db, nodes), [11, 11, 15, 11]);
            let (source, next) = if edit_b { (b, d) } else { (d, a) };
            source.set_successors(&mut db).to(vec![next, c]);
            assert_eq!(read_concurrently(&db, nodes), [15; 4]);
        });
    }
}

fn read_concurrently(db: &DatabaseImpl, nodes: [Node; 4]) -> [u32; 4] {
    let barrier = Arc::new(Barrier::new(nodes.len()));
    let readers = nodes.map(|node| {
        let db = db.clone();
        let barrier = barrier.clone();
        thread::spawn(move || {
            barrier.wait();
            reachable(&db, node)
        })
    });
    readers.map(|reader| reader.join().unwrap())
}
