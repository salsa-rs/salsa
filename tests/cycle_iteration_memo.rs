#![cfg(feature = "inventory")]

use salsa::{Database, Setter};
use std::cell::{Cell, RefCell};
use std::sync::{Arc, Weak};

#[salsa::input]
struct Input {
    #[returns(copy)]
    n: u32,
}

thread_local! {
    static COUNTS: Cell<[usize; 2]> = const { Cell::new([0; 2]) };
    static READS: RefCell<Vec<Weak<Vec<u8>>>> = const { RefCell::new(Vec::new()) };
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn a(db: &dyn salsa::Database, i: Input) -> bool {
    b(db, i)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| true)]
fn b(db: &dyn salsa::Database, i: Input) -> bool {
    a(db, i) || i.n(db) > 0
}

#[salsa::tracked]
fn outside(db: &dyn salsa::Database, i: Input, second: bool) -> bool {
    COUNTS.with(|counts| {
        let mut c = counts.get();
        c[usize::from(second)] += 1;
        counts.set(c);
    });
    if second { b(db, i) } else { a(db, i) }
}

#[test_log::test]
fn equal_answers_preserve_upstream_cutoff() {
    for first in [false, true] {
        for next in [false, true] {
            COUNTS.set([0, 0]);
            let mut db = salsa::DatabaseImpl::default();
            let i = Input::new(&db, 1);
            assert!(if first { b(&db, i) } else { a(&db, i) });
            assert!(outside(&db, i, first));
            assert!(outside(&db, i, !first));
            i.set_n(&mut db).to(2);
            assert!(if next { b(&db, i) } else { a(&db, i) });
            assert!(outside(&db, i, next));
            assert!(outside(&db, i, !next));
            assert_eq!(COUNTS.get(), if !first && !next { [1, 2] } else { [1, 1] });
        }
    }
}

#[salsa::tracked(returns(ref), cycle_initial = |_, _, _, _| Arc::new(Vec::new()))]
fn growing(db: &dyn salsa::Database, i: Input) -> Arc<Vec<u8>> {
    let size = (previous_len(db, i) + 1).min(i.n(db) as usize);
    Arc::new(vec![0; size])
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn previous_len(db: &dyn salsa::Database, i: Input) -> usize {
    let previous = growing(db, i);
    READS.with_borrow_mut(|reads| reads.push(Arc::downgrade(previous)));
    previous.len()
}

#[test_log::test]
fn historical_reads_release_displaced_values_on_write() {
    READS.with_borrow_mut(Vec::clear);
    let mut db = salsa::DatabaseImpl::default();
    let i = Input::new(&db, 24);
    assert_eq!(growing(&db, i).len(), 24);
    db.synthetic_write(salsa::Durability::LOW);
    READS.with_borrow(|reads| {
        assert!(!reads.is_empty());
        assert!(reads.iter().all(|read| read.upgrade().is_none()));
    });
    assert_eq!(previous_len(&db, i), 24);
    i.set_n(&mut db).to(23);
    assert_eq!(growing(&db, i).len(), 23);
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, i: Input| i.n(db))]
fn seeded(db: &dyn salsa::Database, i: Input) -> u32 {
    forward(db, i)
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, i: Input| i.n(db))]
fn forward(db: &dyn salsa::Database, i: Input) -> u32 {
    seeded(db, i)
}

#[salsa::tracked(returns(copy))]
fn observe_seed(db: &dyn salsa::Database, input: Input, non_head: bool) -> u32 {
    if non_head {
        forward(db, input)
    } else {
        seeded(db, input)
    }
}

#[test_log::test]
fn different_entry_observes_initializer_read_by_earlier_execution() {
    let mut db = salsa::DatabaseImpl::default();
    let input = Input::new(&db, 4);
    assert_eq!(seeded(&db, input), 4);
    assert_eq!(observe_seed(&db, input, false), 4);
    assert_eq!(observe_seed(&db, input, true), 4);
    db.synthetic_write(salsa::Durability::LOW);
    assert_eq!(forward(&db, input), 4);
    input.set_n(&mut db).to(9);
    assert_eq!(forward(&db, input), 9);
    assert_eq!(seeded(&db, input), 9);
    assert_eq!(observe_seed(&db, input, false), 9);
    assert_eq!(observe_seed(&db, input, true), 9);
}

#[salsa::input]
struct Node {
    #[returns(copy)]
    next: Option<Node>,
    #[returns(copy)]
    floor: u32,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn ring(db: &dyn salsa::Database, node: Node) -> u32 {
    ring_body(db, node)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn ring_body(db: &dyn salsa::Database, node: Node) -> u32 {
    ring(db, node.next(db).unwrap()).max(node.floor(db))
}

#[test_log::test]
fn late_edit_in_a_wide_ring() {
    let mut db = salsa::DatabaseImpl::default();
    let nodes: Vec<_> = (0..32).map(|_| Node::new(&db, None, 0)).collect();
    for (i, node) in nodes.iter().enumerate() {
        node.set_next(&mut db)
            .to(Some(nodes[(i + 1) % nodes.len()]));
    }
    nodes[27].set_floor(&mut db).to(4);
    assert_eq!(ring(&db, nodes[0]), 4);
    db.synthetic_write(salsa::Durability::LOW);
    assert_eq!(ring(&db, nodes[11]), 4);
    nodes[27].set_floor(&mut db).to(9);
    assert_eq!(ring(&db, nodes[11]), 9);
    assert_eq!(ring(&db, nodes[0]), 9);
}

#[salsa::input]
struct Pair {
    #[returns(copy)]
    members: [Input; 2],
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn maximum(db: &dyn Database, pair: Pair) -> u32 {
    let [left, right] = pair.members(db);
    member(db, pair, left).max(member(db, pair, right))
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _, _| 0)]
fn member(db: &dyn Database, pair: Pair, input: Input) -> u32 {
    maximum(db, pair).max(input.n(db))
}

#[test]
fn independent_readers_verify_shared_history_again_after_a_later_write() {
    for order in [[0, 1], [1, 0]] {
        let mut db = salsa::DatabaseImpl::default();
        let members = [Input::new(&db, 1), Input::new(&db, 2)];
        let pair = Pair::new(&db, members);
        assert_eq!(maximum(&db, pair), 2);
        for input in members {
            assert_eq!(member(&db, pair, input), 2);
        }

        // Give the two readers different verification intervals.
        db.synthetic_write(salsa::Durability::LOW);
        assert_eq!(member(&db, pair, members[order[0]]), 2);
        db.synthetic_write(salsa::Durability::LOW);
        for i in order {
            assert_eq!(member(&db, pair, members[i]), 2);
        }

        // Enter via the other member whose own input stayed the same.
        members[order[1]].set_n(&mut db).to(4);
        assert_eq!(member(&db, pair, members[order[0]]), 4);
        assert_eq!(maximum(&db, pair), 4);
        assert_eq!(member(&db, pair, members[order[1]]), 4);
    }
}
