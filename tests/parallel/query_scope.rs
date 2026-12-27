//! Tests for executor-agnostic `salsa::with_query_scope`, `QueryScope`, and `ChildDependencies`.

use std::sync::atomic::{AtomicUsize, Ordering};

use salsa::{Accumulator, Cancelled, Database, Setter, Storage, SubtaskResult};

use crate::check_once;
use crate::sync::{Arc, thread};

#[salsa::db]
trait ScopeDb: Database {
    fn fork(&self) -> Box<dyn ScopeDb>;
}

#[salsa::db]
#[derive(Clone, Default)]
struct TestDb {
    storage: Storage<Self>,
}

#[salsa::db]
impl Database for TestDb {}

#[salsa::db]
impl ScopeDb for TestDb {
    fn fork(&self) -> Box<dyn ScopeDb> {
        Box::new(self.clone())
    }
}

#[salsa::input]
struct NumInput {
    #[returns(copy)]
    value: usize,
}

#[salsa::input]
struct PairInput {
    #[returns(copy)]
    a: NumInput,
    #[returns(copy)]
    b: NumInput,
    #[returns(copy)]
    unrelated: NumInput,
}

#[salsa::input]
struct CounterInput {
    #[returns(ref)]
    hits: Arc<AtomicUsize>,
}

#[salsa::accumulator]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Log(usize);

#[salsa::tracked]
struct ChildItem<'db> {
    #[returns(copy)]
    val: usize,
}

#[salsa::tracked(returns(copy))]
fn leaf_read(db: &dyn ScopeDb, input: NumInput) -> usize {
    input.value(db) * 10
}

#[salsa::tracked(returns(copy))]
fn leaf_with_log(db: &dyn ScopeDb, input: NumInput, tag: usize) -> usize {
    Log(tag).accumulate(db);
    input.value(db)
}

#[salsa::tracked(returns(copy))]
fn child_creating_tracked(db: &dyn ScopeDb, input: NumInput) -> usize {
    let item = ChildItem::new(db, input.value(db) + 1);
    item.val(db)
}

#[salsa::tracked(returns(copy))]
fn sum_via_scope(db: &dyn ScopeDb, pair: PairInput) -> usize {
    let a = pair.a(db);
    let b = pair.b(db);
    // Notice we do NOT re-read `a` or `b` on `db` after `with_query_scope`:
    // merging `ChildDependencies` must preserve full incremental invalidation.
    let [r0, r1] = salsa::with_query_scope(db, |scope| {
        assert!(scope.is_inside_query());
        let fork_a = db.fork();
        let fork_b = db.fork();
        let res_a = scope.run_subtask(&*fork_a, |w| leaf_read(w, a));
        let res_b = scope.run_subtask(&*fork_b, |w| leaf_read(w, b));
        [res_a, res_b]
    });

    let mut total = 0;
    for (input, res) in [(a, r0), (b, r1)] {
        match res {
            SubtaskResult::Done(val, deps) => {
                deps.merge_into(db);
                total += val;
            }
            SubtaskResult::Contended => {
                total += leaf_read(db, input);
            }
        }
    }
    total
}

#[salsa::tracked(returns(copy))]
fn counted_sum(db: &dyn ScopeDb, pair: PairInput, counter: CounterInput) -> usize {
    counter.hits(db).fetch_add(1, Ordering::Relaxed);
    let a = pair.a(db);
    let b = pair.b(db);
    let [ra, rb] = salsa::with_query_scope(db, |scope| {
        let fa = db.fork();
        let fb = db.fork();
        [
            scope.run_subtask(&*fa, |w| leaf_read(w, a)),
            scope.run_subtask(&*fb, |w| leaf_read(w, b)),
        ]
    });
    let mut sum = 0;
    for (inp, res) in [(a, ra), (b, rb)] {
        match res {
            SubtaskResult::Done(v, d) => {
                d.merge_into(db);
                sum += v;
            }
            SubtaskResult::Contended => sum += leaf_read(db, inp),
        }
    }
    sum
}

#[salsa::tracked(returns(copy))]
fn sum_with_direct_and_child_accumulators(db: &dyn ScopeDb, pair: PairInput) -> usize {
    let a = pair.a(db);
    let b = pair.b(db);
    let items = [(a, 10), (b, 20)];
    let [r0, r1] = salsa::with_query_scope(db, |scope| {
        let f0 = db.fork();
        let f1 = db.fork();
        let r0 = scope.run_subtask(&*f0, |w| {
            Log(1).accumulate(w);
            leaf_with_log(w, items[0].0, items[0].1)
        });
        let r1 = scope.run_subtask(&*f1, |w| {
            Log(2).accumulate(w);
            leaf_with_log(w, items[1].0, items[1].1)
        });
        [r0, r1]
    });

    let mut total = 0;
    for ((input, tag), res) in items.into_iter().zip([r0, r1]) {
        match res {
            SubtaskResult::Done(val, deps) => {
                deps.merge_into(db);
                total += val;
            }
            SubtaskResult::Contended => {
                total += leaf_with_log(db, input, tag);
            }
        }
    }
    total
}

#[salsa::tracked(returns(copy))]
fn parent_with_child_tracked_struct(db: &dyn ScopeDb, input: NumInput) -> usize {
    let res = salsa::with_query_scope(db, |scope| {
        let fork = db.fork();
        scope.run_subtask(&*fork, |w| child_creating_tracked(w, input))
    });
    match res {
        SubtaskResult::Done(val, deps) => {
            deps.merge_into(db);
            val
        }
        SubtaskResult::Contended => child_creating_tracked(db, input),
    }
}

#[salsa::tracked(returns(copy))]
fn nested_scope_query(db: &dyn ScopeDb, pair: PairInput) -> usize {
    let a = pair.a(db);
    let b = pair.b(db);
    let res = salsa::with_query_scope(db, |outer| {
        let fork_outer = db.fork();
        outer.run_subtask(&*fork_outer, |w_outer| {
            let [ra, rb] = salsa::with_query_scope(w_outer, |inner| {
                let fa = w_outer.fork();
                let fb = w_outer.fork();
                [
                    inner.run_subtask(&*fa, |w| leaf_read(w, a)),
                    inner.run_subtask(&*fb, |w| leaf_read(w, b)),
                ]
            });
            let mut sum = 0;
            for (inp, r) in [(a, ra), (b, rb)] {
                match r {
                    SubtaskResult::Done(v, d) => {
                        d.merge_into(w_outer);
                        sum += v;
                    }
                    SubtaskResult::Contended => sum += leaf_read(w_outer, inp),
                }
            }
            sum
        })
    });
    match res {
        SubtaskResult::Done(val, deps) => {
            deps.merge_into(db);
            val
        }
        SubtaskResult::Contended => leaf_read(db, a) + leaf_read(db, b),
    }
}

#[salsa::tracked(returns(copy), cycle_fn = cycle_recover, cycle_initial = cycle_initial)]
fn cycle_via_scope(db: &dyn ScopeDb, input: NumInput) -> usize {
    let [r0, r1, r2] = salsa::with_query_scope(db, |scope| {
        let f0 = db.fork();
        let f1 = db.fork();
        let f2 = db.fork();
        // Item 0 & 2 succeed cleanly; item 1 loops back into `cycle_via_scope` and must
        // return `Contended` rather than deadlocking against the suspended parent.
        let r0 = scope.run_subtask(&*f0, |w| input.value(w));
        let r1 = scope.run_subtask(&*f1, |w| cycle_helper(w, input));
        let r2 = scope.run_subtask(&*f2, |_| 1);
        [r0, r1, r2]
    });

    let mut acc = 0;
    for (idx, res) in [r0, r1, r2].into_iter().enumerate() {
        match res {
            SubtaskResult::Done(val, deps) => {
                deps.merge_into(db);
                acc += val;
            }
            SubtaskResult::Contended => {
                assert_eq!(idx, 1, "only the cyclic item should be contended");
                acc += cycle_helper(db, input);
            }
        }
    }
    acc.min(5)
}

#[salsa::tracked(returns(copy))]
fn cycle_helper(db: &dyn ScopeDb, input: NumInput) -> usize {
    cycle_via_scope(db, input)
}

fn cycle_initial(
    _db: &dyn ScopeDb,
    _id: salsa::Id,
    _last: Option<&usize>,
    _input: NumInput,
) -> usize {
    0
}

fn cycle_recover(
    _db: &dyn ScopeDb,
    _cycle: &salsa::Cycle,
    _last: &usize,
    value: usize,
    _input: NumInput,
) -> usize {
    value
}

#[salsa::tracked(returns(copy))]
fn direct_tracked_struct_in_subtask(db: &dyn ScopeDb, input: NumInput) -> usize {
    let res = salsa::with_query_scope(db, |scope| {
        let fork = db.fork();
        scope.run_subtask(&*fork, |w| {
            let item = ChildItem::new(w, input.value(w));
            item.val(w)
        })
    });
    match res {
        SubtaskResult::Done(v, d) => {
            d.merge_into(db);
            v
        }
        SubtaskResult::Contended => 0,
    }
}

#[test]
fn query_scope_preserves_incremental_dependencies() {
    check_once(|| {
        let mut db = TestDb::default();
        let a = NumInput::new(&db, 2);
        let b = NumInput::new(&db, 3);
        let unrelated = NumInput::new(&db, 100);
        let pair = PairInput::new(&db, a, b, unrelated);
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = CounterInput::new(&db, hits.clone());

        assert_eq!(counted_sum(&db, pair, counter), 50);
        assert_eq!(hits.load(Ordering::Relaxed), 1);

        // Unrelated input edit must NOT invalidate `counted_sum`.
        unrelated.set_value(&mut db).to(200);
        assert_eq!(counted_sum(&db, pair, counter), 50);
        assert_eq!(hits.load(Ordering::Relaxed), 1);

        // Editing `a` (read only inside subtask 0) MUST invalidate `counted_sum`.
        a.set_value(&mut db).to(4);
        assert_eq!(counted_sum(&db, pair, counter), 70);
        assert_eq!(hits.load(Ordering::Relaxed), 2);

        // Editing `b` (read only inside subtask 1) MUST invalidate `counted_sum`.
        b.set_value(&mut db).to(5);
        assert_eq!(counted_sum(&db, pair, counter), 90);
        assert_eq!(hits.load(Ordering::Relaxed), 3);

        assert_eq!(sum_via_scope(&db, pair), 90);
    });
}

#[test]
fn query_scope_merges_accumulators_in_deterministic_order() {
    check_once(|| {
        let mut db = TestDb::default();
        let a = NumInput::new(&db, 7);
        let b = NumInput::new(&db, 8);
        let unrelated = NumInput::new(&db, 0);
        let pair = PairInput::new(&db, a, b, unrelated);

        assert_eq!(sum_with_direct_and_child_accumulators(&db, pair), 15);
        let logs: Vec<_> = sum_with_direct_and_child_accumulators::accumulated::<Log>(&db, pair)
            .into_iter()
            .cloned()
            .collect();
        // Direct accumulators from subtasks merge in item order, followed by child query accumulators.
        assert_eq!(logs, vec![Log(1), Log(2), Log(10), Log(20)]);

        a.set_value(&mut db).to(10);
        assert_eq!(sum_with_direct_and_child_accumulators(&db, pair), 18);
    });
}

#[test]
fn query_scope_recovers_parent_child_cycle() {
    check_once(|| {
        let db = TestDb::default();
        let input = NumInput::new(&db, 1);

        // Each iteration adds input(1) + previous + 1, capped at 5.
        assert_eq!(cycle_via_scope(&db, input), 5);
    });
}

#[test]
fn query_scope_allows_tracked_structs_in_child_queries_and_nested_scopes() {
    check_once(|| {
        let mut db = TestDb::default();
        let a = NumInput::new(&db, 3);
        let b = NumInput::new(&db, 4);
        let unrelated = NumInput::new(&db, 0);
        let pair = PairInput::new(&db, a, b, unrelated);

        assert_eq!(parent_with_child_tracked_struct(&db, a), 4);
        a.set_value(&mut db).to(9);
        assert_eq!(parent_with_child_tracked_struct(&db, a), 10);

        assert_eq!(nested_scope_query(&db, pair), 130);
        b.set_value(&mut db).to(6);
        assert_eq!(nested_scope_query(&db, pair), 150);
    });
}

#[test]
#[should_panic(expected = "cannot create tracked structs directly inside a `QueryScope` subtask")]
fn query_scope_rejects_direct_tracked_struct_creation() {
    check_once(|| {
        let db = TestDb::default();
        let input = NumInput::new(&db, 1);
        _ = direct_tracked_struct_in_subtask(&db, input);
    });
}

#[test]
fn top_level_query_scope_runs_without_active_query() {
    check_once(|| {
        let db = TestDb::default();
        let a = NumInput::new(&db, 6);
        let b = NumInput::new(&db, 7);

        let sum = salsa::with_query_scope(&db, |scope| {
            assert!(!scope.is_inside_query());
            let fa = db.fork();
            let fb = db.fork();
            let SubtaskResult::Done(va, da) = scope.run_subtask(&*fa, |w| leaf_read(w, a)) else {
                panic!("top-level scope should not abandon on contention");
            };
            let SubtaskResult::Done(vb, db_deps) = scope.run_subtask(&*fb, |w| leaf_read(w, b))
            else {
                panic!("top-level scope should not abandon on contention");
            };
            da.merge_into(&db);
            db_deps.merge_into(&db);
            va + vb
        });
        assert_eq!(sum, 130);
    });
}

#[cfg(not(feature = "shuttle"))]
#[test]
fn query_scope_runs_across_std_thread_scope() {
    let mut db = TestDb::default();
    let inputs: Vec<_> = (1..=8).map(|i| NumInput::new(&db, i)).collect();

    #[salsa::input]
    struct Batch {
        #[returns(ref)]
        items: Vec<NumInput>,
    }

    #[salsa::tracked(returns(copy))]
    fn parallel_sum(db: &dyn ScopeDb, batch: Batch) -> usize {
        let items = batch.items(db).clone();
        let results = salsa::with_query_scope(db, |scope| {
            std::thread::scope(|s| {
                let handles: Vec<_> = items
                    .iter()
                    .map(|&inp| {
                        let fork = db.fork();
                        s.spawn(move || scope.run_subtask(&*fork, |w| leaf_read(w, inp)))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap())
                    .collect::<Vec<_>>()
            })
        });
        let mut total = 0;
        for (inp, res) in items.into_iter().zip(results) {
            match res {
                SubtaskResult::Done(v, deps) => {
                    deps.merge_into(db);
                    total += v;
                }
                SubtaskResult::Contended => total += leaf_read(db, inp),
            }
        }
        total
    }

    let batch = Batch::new(&db, inputs.clone());
    assert_eq!(parallel_sum(&db, batch), 360);
    inputs[4].set_value(&mut db).to(50);
    assert_eq!(parallel_sum(&db, batch), 810);
}

#[test]
fn query_scope_propagates_pending_write_under_concurrency() {
    crate::sync::check(|| {
        let mut db = TestDb::default();
        let a = NumInput::new(&db, 1);
        let b = NumInput::new(&db, 2);
        let unrelated = NumInput::new(&db, 0);
        let pair = PairInput::new(&db, a, b, unrelated);

        let reader = db.clone();
        let handle = thread::spawn(move || Cancelled::catch(|| sum_via_scope(&reader, pair)));
        a.set_value(&mut db).to(10);

        match handle.join().unwrap() {
            Ok(val) => assert!(val == 30 || val == 120, "unexpected value {val}"),
            Err(Cancelled::PendingWrite) => {}
            Err(other) => panic!("unexpected cancellation: {other:?}"),
        }
        assert_eq!(sum_via_scope(&db, pair), 120);
    });
}
