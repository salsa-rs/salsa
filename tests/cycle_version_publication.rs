#![cfg(feature = "inventory")]

use salsa::{Database, Setter};
use std::cell::Cell;

thread_local! {
    static BODIES: Cell<usize> = const { Cell::new(0) };
    static CONSUMERS: Cell<usize> = const { Cell::new(0) };
    static INTERRUPT: Cell<bool> = const { Cell::new(false) };
}

#[cfg_attr(feature = "persistence", salsa::input(persist))]
#[cfg_attr(not(feature = "persistence"), salsa::input)]
struct Input {
    #[returns(copy)]
    early: u32,
    #[returns(copy)]
    late: u32,
}

#[cfg_attr(feature="persistence", salsa::tracked(persist, returns(copy), cycle_initial = |_, _, _, _| 0))]
#[cfg_attr(not(feature="persistence"), salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0))]
fn a(db: &dyn Database, i: Input) -> u32 {
    BODIES.set(BODIES.get() + 1);
    if b(db, i) == 0 {
        i.early(db)
    } else {
        #[cfg(not(feature = "shuttle"))]
        waiter::pause();
        assert!(!INTERRUPT.replace(false), "interrupted after B returned");
        i.late(db)
    }
}

#[cfg_attr(feature="persistence", salsa::tracked(persist, returns(copy), cycle_initial = |_, _, _, _| 0))]
#[cfg_attr(not(feature="persistence"), salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0))]
fn b(db: &dyn Database, i: Input) -> u32 {
    BODIES.set(BODIES.get() + 1);
    a(db, i)
}

#[salsa::tracked(returns(copy))]
fn consumer(db: &dyn Database, i: Input) -> u32 {
    CONSUMERS.set(CONSUMERS.get() + 1);
    b(db, i)
}

#[test]
fn decision_read_after_b_returns_invalidates_b() {
    for demand_b in [false, true] {
        let mut db = salsa::DatabaseImpl::new();
        let i = Input::new(&db, 1, 1);
        assert_eq!(a(&db, i), 1);
        if demand_b {
            assert_eq!(b(&db, i), 1);
        }
        i.set_late(&mut db).to(2);
        assert_eq!(b(&db, i), 2);
    }
}

#[test]
fn verify_through_b_after_unrelated_write() {
    let mut db = salsa::DatabaseImpl::new();
    let i = Input::new(&db, 1, 1);
    assert_eq!(a(&db, i), 1);
    db.synthetic_write(salsa::Durability::LOW);
    BODIES.set(0);
    assert_eq!(b(&db, i), 1);
    assert_eq!(BODIES.get(), 0);
}

#[test]
fn compare_to_committed_b_across_entry_change() {
    let mut db = salsa::DatabaseImpl::new();
    let i = Input::new(&db, 1, 1);
    assert_eq!(a(&db, i), 1);
    CONSUMERS.set(0);
    assert_eq!(consumer(&db, i), 1);
    i.set_early(&mut db).to(2);
    assert_eq!(consumer(&db, i), 1);
    assert_eq!(CONSUMERS.get(), 1);
    i.set_late(&mut db).to(3);
    assert_eq!(consumer(&db, i), 3);
    assert_eq!(CONSUMERS.get(), 2);
}

#[test]
fn aborted_edit_retries_from_b_in_same_revision() {
    let mut db = salsa::DatabaseImpl::new();
    let i = Input::new(&db, 1, 1);
    assert_eq!(a(&db, i), 1);
    i.set_late(&mut db).to(2);
    INTERRUPT.set(true);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| a(&db, i))).is_err());
    assert_eq!(b(&db, i), 2);
    assert_eq!(a(&db, i), 2);
}

#[salsa::tracked]
struct Item<'db> {
    #[tracked]
    #[returns(copy)]
    field: u32,
}

#[salsa::tracked(returns(copy), cycle_initial=|_, _, _, _|None)]
fn producer(db: &dyn Database, i: Input) -> Option<Item<'_>> {
    let prev = producer(db, i);
    if prev.is_some() {
        assert!(
            !INTERRUPT.replace(false),
            "failed after writing a tracked field"
        );
        return prev;
    }
    let field = i.late(db);
    Some(Item::new(db, if INTERRUPT.get() { 999 } else { field }))
}

#[test]
fn aborted_tracked_output_is_fresh_on_retry() {
    let mut db = salsa::DatabaseImpl::new();
    let i = Input::new(&db, 0, 10);
    assert_eq!(producer(&db, i).unwrap().field(&db), 10);
    i.set_late(&mut db).to(20);
    INTERRUPT.set(true);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| producer(&db, i))).is_err());
    assert_eq!(producer(&db, i).unwrap().field(&db), 20);
    db.synthetic_write(salsa::Durability::LOW);
    assert_eq!(producer(&db, i).unwrap().field(&db), 20);
}

#[cfg(not(feature = "shuttle"))]
mod waiter {
    use super::*;
    use std::cell::RefCell;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    thread_local! {
        static PAUSE:RefCell<Option<(Sender<()>,Receiver<()>)>> = const{RefCell::new(None)};
    }

    pub(super) fn pause() {
        if let Some((ready, release)) = PAUSE.take() {
            ready.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(10)).unwrap();
        }
    }

    #[salsa::db]
    #[derive(Clone)]
    struct Db {
        storage: salsa::Storage<Self>,
    }
    #[salsa::db]
    impl Database for Db {}

    #[test]
    fn independent_reader_waits_for_decision() {
        for abort in [false, true] {
            let (blocked, observed) = channel();
            let mut db = Db {
                storage: salsa::Storage::new(Some(Box::new(move |e| {
                    if matches!(e.kind, salsa::EventKind::WillBlockOn { .. }) {
                        let _ = blocked.send(());
                    }
                }))),
            };
            let i = Input::new(&db, 1, 1);
            assert_eq!(a(&db, i), 1);
            i.set_late(&mut db).to(2);
            let (ready, waiting) = channel();
            let (resume, release) = channel();
            let writer = db.clone();
            let head = std::thread::spawn(move || {
                PAUSE.set(Some((ready, release)));
                INTERRUPT.set(abort);
                a(&writer, i)
            });
            waiting.recv_timeout(Duration::from_secs(10)).unwrap();
            let reader = db.clone();
            let member = std::thread::spawn(move || b(&reader, i));
            observed.recv_timeout(Duration::from_secs(10)).unwrap();
            resume.send(()).unwrap();
            let (head, member) = (head.join(), member.join());
            if abort {
                assert!(head.is_err());
                assert!(matches!(
                    member.unwrap_err().downcast_ref::<salsa::Cancelled>(),
                    Some(&salsa::Cancelled::PropagatedPanic)
                ));
            } else {
                assert_eq!((head.unwrap(), member.unwrap()), (2, 2));
            }
            assert_eq!(b(&db, i), 2);
        }
    }
}

#[test]
#[cfg(feature = "persistence")]
fn snapshot_keeps_both_reads() {
    let mut db = salsa::DatabaseImpl::new();
    let i = Input::new(&db, 1, 1);
    assert_eq!(a(&db, i), 1);
    let snapshot = serde_json::to_string(&<dyn Database>::as_serialize(&mut db)).unwrap();
    let mut db = salsa::DatabaseImpl::new();
    <dyn Database>::deserialize(&mut db, &mut serde_json::Deserializer::from_str(&snapshot))
        .unwrap();
    db.synthetic_write(salsa::Durability::LOW);
    BODIES.set(0);
    assert_eq!(b(&db, i), 1);
    assert_eq!(BODIES.get(), 0);
    i.set_late(&mut db).to(2);
    assert_eq!(b(&db, i), 2);
}

mod interned_key {
    use super::*;

    #[salsa::interned]
    struct Key<'db> {
        #[returns(copy)]
        input: Input,
    }

    #[salsa::tracked(returns(copy))]
    fn key(db: &dyn Database, i: Input) -> Key<'_> {
        i.early(db);
        Key::new(db, i)
    }

    #[salsa::tracked(returns(copy))]
    fn before(db: &dyn Database, k: Key<'_>) -> u32 {
        k.input(db).early(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn head(db: &dyn Database, k: Key<'_>) -> u32 {
        let n = before(db, k);
        member(db, k.input(db)).max(n)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn member(db: &dyn Database, i: Input) -> u32 {
        head(db, key(db, i))
    }

    #[test]
    fn member_validates_the_heads_key_before_the_decision_uses_it() {
        let mut db = salsa::DatabaseImpl::new();
        let i = Input::new(&db, 1, 1);
        assert_eq!(head(&db, key(&db, i)), 1);
        db.synthetic_write(salsa::Durability::LOW);
        // member's first read revalidates Key. The decision's first read
        // needs that Key to access the memo table for before.
        assert_eq!(member(&db, i), 1);
    }

    #[salsa::tracked(returns(copy), cycle_initial = |db, _, _, k| before(db, k))]
    fn outer(db: &dyn Database, k: Key<'_>) -> u32 {
        BODIES.set(BODIES.get() + 1);
        let n = before(db, k);
        bridge(db, k.input(db)).max(n)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |db, _, _, i: Input| i.early(db))]
    fn bridge(db: &dyn Database, i: Input) -> u32 {
        BODIES.set(BODIES.get() + 1);
        let n = leaf(db, i);
        outer(db, key(db, i)).max(n)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |db, _, _, i: Input| i.early(db))]
    fn leaf(db: &dyn Database, i: Input) -> u32 {
        BODIES.set(BODIES.get() + 1);
        bridge(db, i)
    }

    #[test]
    fn nested_member_reaches_the_decision_key_through_a_later_bridge() {
        let mut db = salsa::DatabaseImpl::new();
        let i = Input::new(&db, 1, 1);
        assert_eq!(outer(&db, key(&db, i)), 1);
        // leaf read the bridge initializer. Only the bridge body
        // obtained the interned key passed to outer.
        BODIES.set(0);
        db.synthetic_write(salsa::Durability::LOW);
        assert_eq!(leaf(&db, i), 1);
        assert_eq!(BODIES.get(), 0);
        i.set_early(&mut db).to(2);
        assert_eq!(leaf(&db, i), 2);
    }
}

// Reduced from https://github.com/salsa-rs/salsa/issues/1411
mod reentered_head {
    use super::*;
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, input: Input) -> bool {
        if outer(db, input) {
            inner(db, input);
        }
        true
    }

    #[salsa::tracked(cycle_initial = |_, _, _, _| ())]
    fn inner(db: &dyn Database, input: Input) {
        inner_body(db, input);
    }

    #[salsa::tracked(cycle_initial = |_, _, _, _| ())]
    fn inner_body(db: &dyn Database, input: Input) {
        inner(db, input);
        back_edges(db, input);
    }

    #[salsa::tracked(cycle_initial = |_, _, _, _| ())]
    fn back_edges(db: &dyn Database, input: Input) {
        if input.late(db) != 0 {
            outer(db, input);
            inner_body(db, input);
        }
    }

    #[test]
    fn transferred_head_catches_up_before_reading_its_members() {
        let mut db = salsa::DatabaseImpl::default();
        let input = Input::new(&db, 0, 0);
        // Cache the inner <-> inner_body cycle once outer advances from false to true.
        assert!(outer(&db, input));

        input.set_late(&mut db).to(1);
        // While collecting heads for inner, back_edges lists outer at iteration 0,
        // but outer already lists itself at iteration 1.
        assert!(outer(&db, input));
    }
}

mod tracked_output {
    use salsa::{Database, DatabaseImpl, Setter};

    #[salsa::input]
    struct Node {
        #[returns(copy)]
        seed: bool,
        #[returns(ref)]
        edges: Vec<Node>,
    }

    #[salsa::tracked]
    struct Report<'db> {
        #[tracked]
        #[returns(copy)]
        reachable: bool,
    }

    #[salsa::tracked(returns(copy))]
    fn read(db: &dyn Database, report: Report<'_>) -> bool {
        report.reachable(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn reaches_seed(db: &dyn Database, node: Node) -> bool {
        let mut reachable = node.seed(db);
        for &next in node.edges(db) {
            reachable |= reaches_seed(db, next);
        }
        read(db, Report::new(db, reachable))
    }

    #[test]
    fn changes_first_round_output_after_removing_back_edge() {
        let mut db = DatabaseImpl::new();
        let [a, b, c, d] = [true, false, false, false].map(|seed| Node::new(&db, seed, vec![]));
        a.set_edges(&mut db).to(vec![b, d]);
        b.set_edges(&mut db).to(vec![d]);
        c.set_edges(&mut db).to(vec![b, d]);
        d.set_edges(&mut db).to(vec![a, c]);

        assert!(reaches_seed(&db, a));
        d.set_edges(&mut db).to(vec![a]);
        // C still reaches A via D. On the first round before the edit, C
        // reported false from provisional reads. Reusing that report's ID
        // with backdated neighbors must not reuse its cached field read.
        assert!(reaches_seed(&db, c));
    }
}
