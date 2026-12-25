//! Tests for `LocalId`-keyed dependency tracking, cooperative yielding (`StorageBuilder::yield_callback`),
//! and stack-inversion detection (`Cancelled::StackInversion`).

use std::collections::{HashSet, VecDeque};
use std::panic::AssertUnwindSafe;

use salsa::{Cancelled, Database, Storage, YieldOutcome};

use crate::sync::atomic::{AtomicUsize, Ordering};
use crate::sync::{Arc, Condvar, Mutex, thread};
use crate::{check_once, lock};

/// Each milestone identifies a distinct event, including under Shuttle.
#[derive(Default)]
struct Signal {
    reached: Mutex<HashSet<usize>>,
    changed: Condvar,
}

impl Signal {
    fn signal(&self, stage: usize) {
        lock(&self.reached).insert(stage);
        self.changed.notify_all();
    }

    fn wait_for(&self, stage: usize) {
        let mut reached = lock(&self.reached);
        while !reached.contains(&stage) {
            reached = self
                .changed
                .wait(reached)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

#[salsa::db]
trait CoopDatabase: Database {
    fn signal(&self, stage: usize);
    fn wait_for(&self, stage: usize);
}

#[salsa::db]
#[derive(Clone)]
struct CoopDb {
    storage: Storage<Self>,
    signal: Arc<Signal>,
}

impl CoopDb {
    fn with_yield(yield_cb: impl Fn(&Signal) -> YieldOutcome + Send + Sync + 'static) -> Self {
        let signal = Arc::new(Signal::default());
        let worker = signal.clone();
        Self {
            storage: Storage::builder()
                .yield_callback(Box::new(move |_| yield_cb(&worker)))
                .build(),
            signal,
        }
    }

    /// The first waiter steals the job. Subsequent waits can release owners in order.
    fn with_stolen_task(
        [a, b]: [usize; 2],
        wait_signals: &'static [usize],
        task: impl Fn(&Self, Pair) + Send + Sync + 'static,
    ) -> (Self, Pair) {
        let job = Arc::new(Mutex::new(None::<(Self, Pair)>));
        let pending = job.clone();
        let signal = Arc::new(Signal::default());
        let mut storage = Storage::builder().yield_callback(Box::new(move |_| {
            let Some((db, pair)) = lock(&pending).take() else {
                return YieldOutcome::Idle;
            };
            task(&db, pair);
            YieldOutcome::Progress
        }));
        if !wait_signals.is_empty() {
            let signal = signal.clone();
            let waits = AtomicUsize::new(0);
            storage = storage.event_callback(Box::new(move |event| {
                if let salsa::EventKind::WillBlockOn { .. } = event.kind
                    && let Some(index) = waits.fetch_add(1, Ordering::Relaxed).checked_sub(1)
                    && let Some(&stage) = wait_signals.get(index)
                {
                    signal.signal(stage);
                }
            }));
        }
        let db = Self {
            storage: storage.build(),
            signal,
        };
        let pair = Pair::new(&db, Node::new(&db, 0, a), Node::new(&db, 1, b));
        *lock(&job) = Some((db.clone(), pair));
        (db, pair)
    }
}

#[salsa::db]
impl Database for CoopDb {}

#[salsa::db]
impl CoopDatabase for CoopDb {
    fn signal(&self, stage: usize) {
        self.signal.signal(stage);
    }

    fn wait_for(&self, stage: usize) {
        self.signal.wait_for(stage);
    }
}

#[salsa::input]
struct Node {
    #[returns(copy)]
    id: usize,
    #[returns(copy)]
    value: usize,
}

#[salsa::input]
struct Pair {
    #[returns(copy)]
    a: Node,
    #[returns(copy)]
    b: Node,
}

#[salsa::input]
struct Dag {
    #[returns(ref)]
    nodes: Vec<Node>,
    /// `deps[i]` lists indices of nodes that node `i` depends on.
    #[returns(ref)]
    deps: Vec<Vec<usize>>,
}

#[salsa::tracked(returns(copy))]
fn dag_eval(db: &dyn CoopDatabase, dag: Dag, node: Node) -> usize {
    let idx = node.id(db);
    let mut sum = node.value(db);
    for &dep in &dag.deps(db)[idx] {
        let dep_node = dag.nodes(db)[dep];
        sum += dag_eval(db, dag, dep_node);
    }
    sum
}

// While direct_a waits for direct_b, the stolen direct_c calls back into direct_a.
// A third worker must be able to retry direct_c when the stolen attempt unwinds.
#[salsa::tracked(returns(copy))]
fn direct_a(db: &dyn CoopDatabase, pair: Pair) -> usize {
    db.signal(1);
    direct_b(db, pair) + pair.a(db).value(db)
}

#[salsa::tracked(returns(copy))]
fn direct_b(db: &dyn CoopDatabase, pair: Pair) -> usize {
    db.signal(2);
    db.wait_for(3);
    pair.b(db).value(db)
}

#[test]
fn abandon_on_contention_restores_nested_scopes_and_releases_claims() {
    crate::sync::check(|| {
        let db = CoopDb::with_yield(|signal| {
            signal.signal(3);
            YieldOutcome::Idle
        });
        let pair = Pair::new(&db, Node::new(&db, 0, 1), Node::new(&db, 1, 2));
        let owner = db.clone();
        let owner = thread::spawn(move || direct_b(&owner, pair));
        db.wait_for(2);

        let attempt = || salsa::with_abandon_on_contention(&db, || direct_a(&db, pair));
        let result = Cancelled::catch(AssertUnwindSafe(|| {
            salsa::with_abandon_on_contention(&db, || {
                assert!(matches!(
                    Cancelled::catch(AssertUnwindSafe(attempt)),
                    Err(Cancelled::StackInversion)
                ));
                direct_a(&db, pair)
            })
        }));
        assert!(matches!(result, Err(Cancelled::StackInversion)));

        // A scope on another handle on this thread must not affect the retry.
        let value = salsa::with_abandon_on_contention(&db.clone(), || direct_a(&db, pair));
        assert_eq!(value, 3);
        assert_eq!(owner.join().unwrap(), 2);
    });
}

#[salsa::tracked(returns(copy))]
fn direct_c(db: &dyn CoopDatabase, pair: Pair) -> usize {
    // Signal that `direct_c` has claimed its lock so T3 can block on it before stack inversion.
    db.signal(4);
    db.wait_for(5);
    direct_a(db, pair) + 100
}

#[test]
fn direct_stack_inversion_unwinds_without_deadlock_or_propagated_panic() {
    crate::sync::check(|| {
        // The second wait registers the third worker on the stolen direct_c.
        let (db, pair) = CoopDb::with_stolen_task([10, 20], &[5], |db, pair| {
            let result = Cancelled::catch(AssertUnwindSafe(|| direct_c(db, pair)));
            db.signal(3);
            assert!(matches!(result, Err(Cancelled::StackInversion)));
        });

        let db_t1 = db.clone();
        let db_t2 = db.clone();
        let db_t3 = db.clone();

        let t2 = thread::spawn(move || direct_b(&db_t2, pair));

        db.wait_for(2);
        let t1 = thread::spawn(move || direct_a(&db_t1, pair));

        let t3 = thread::spawn(move || {
            db_t3.wait_for(4);
            direct_c(&db_t3, pair)
        });

        assert_eq!(t2.join().unwrap(), 20);
        assert_eq!(t1.join().unwrap(), 30);
        assert_eq!(t3.join().unwrap(), 130);
    });
}

// rev_c blocks on rev_x before rev_x asks for the suspended rev_a.
// Registering that last wait must wake rev_c.
#[salsa::tracked(returns(copy))]
fn rev_a(db: &dyn CoopDatabase, pair: Pair) -> usize {
    rev_b(db, pair) + pair.a(db).value(db)
}

#[salsa::tracked(returns(copy))]
fn rev_b(db: &dyn CoopDatabase, pair: Pair) -> usize {
    db.signal(1);
    db.wait_for(4);
    pair.b(db).value(db)
}

#[salsa::tracked(returns(copy))]
fn rev_x(db: &dyn CoopDatabase, pair: Pair) -> usize {
    db.signal(2);
    db.wait_for(3);
    rev_a(db, pair) + 1000
}

#[salsa::tracked(returns(copy))]
fn rev_c(db: &dyn CoopDatabase, pair: Pair) -> usize {
    rev_x(db, pair) + 1
}

#[test]
fn reverse_order_stack_inversion_unblocks_stolen_task() {
    crate::sync::check(|| {
        // Release rev_x once rev_c is waiting for it.
        let (db, pair) = CoopDb::with_stolen_task([5, 7], &[3], |db, pair| {
            let result = Cancelled::catch(AssertUnwindSafe(|| rev_c(db, pair)));
            db.signal(4);
            assert!(matches!(result, Err(Cancelled::StackInversion)));
        });

        let db_t1 = db.clone();
        let db_t2 = db.clone();
        let db_t3 = db.clone();

        let t2 = thread::spawn(move || rev_b(&db_t2, pair));
        let t3 = thread::spawn(move || rev_x(&db_t3, pair));

        // Wait for both `rev_b` and `rev_x` to hold their locks before starting `rev_a`.
        db.wait_for(1);
        db.wait_for(2);
        let t1 = thread::spawn(move || rev_a(&db_t1, pair));

        assert_eq!(t2.join().unwrap(), 7);
        assert_eq!(t1.join().unwrap(), 12);
        assert_eq!(t3.join().unwrap(), 1012);
        assert_eq!(rev_c(&db, pair), 1013);
    });
}

fn steal_during_direct_wait(
    query: fn(&dyn CoopDatabase, Pair) -> usize,
) -> (CoopDb, Pair, Result<usize, Cancelled>) {
    let result = Arc::new(Mutex::new(None));
    let stolen = result.clone();
    let (db, pair) = CoopDb::with_stolen_task([10, 20], &[], move |db, pair| {
        let outcome = Cancelled::catch(AssertUnwindSafe(|| query(db, pair)));
        *lock(&stolen) = Some(outcome);
        db.signal(3);
    });

    let owner = db.clone();
    let owner = thread::spawn(move || direct_b(&owner, pair));
    db.wait_for(2);
    let waiter = db.clone();
    let waiter = thread::spawn(move || direct_a(&waiter, pair));
    assert_eq!(owner.join().unwrap(), 20);
    assert_eq!(waiter.join().unwrap(), 30);
    let result = lock(&result)
        .take()
        .expect("direct_b was released by the stolen query");
    (db, pair, result)
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn fixpoint_stolen(db: &dyn CoopDatabase, pair: Pair) -> usize {
    direct_a(db, pair) + 50
}

fn initial(_db: &dyn CoopDatabase, _id: salsa::Id, _prev: Option<&usize>, _pair: Pair) -> usize {
    0
}

#[test]
fn fixpoint_query_stack_inversion_does_not_poison_memo() {
    crate::sync::check(|| {
        let (db, pair, result) = steal_during_direct_wait(fixpoint_stolen);
        assert!(matches!(result, Err(Cancelled::StackInversion)));
        assert_eq!(fixpoint_stolen(&db, pair), 80);
    });
}

#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn real_cycle_x(db: &dyn CoopDatabase, pair: Pair) -> usize {
    let v = real_cycle_y(db, pair);
    if v < 3 { v + 1 } else { v }
}

#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn real_cycle_y(db: &dyn CoopDatabase, pair: Pair) -> usize {
    real_cycle_x(db, pair)
}

fn recover(
    _db: &dyn CoopDatabase,
    _cycle: &salsa::Cycle,
    _last_provisional_value: &usize,
    value: usize,
    _pair: Pair,
) -> usize {
    value
}

#[test]
fn real_cycle_inside_stolen_task_still_uses_cycle_recovery() {
    crate::sync::check(|| {
        let (_, _, result) = steal_during_direct_wait(|db, pair| {
            salsa::with_abandon_on_contention(db, || real_cycle_x(db, pair))
        });
        assert_eq!(result.unwrap(), 3);
    });
}

#[test]
fn panic_in_yield_callback_cleans_up_dependency_graph() {
    crate::sync::check(|| {
        let (db, pair) = CoopDb::with_stolen_task([10, 20], &[], |db, _| {
            db.signal(3);
            panic!("intentional yield_callback panic");
        });

        let db_t1 = db.clone();
        let db_t2 = db.clone();

        let t2 = thread::spawn(move || direct_b(&db_t2, pair));
        db.wait_for(2);
        let t1 = thread::spawn(move || {
            std::panic::catch_unwind(AssertUnwindSafe(|| direct_a(&db_t1, pair)))
        });

        assert_eq!(t2.join().unwrap(), 20);
        let failure = t1.join().unwrap().unwrap_err();
        assert_eq!(
            failure.downcast_ref::<&str>(),
            Some(&"intentional yield_callback panic")
        );
        assert_eq!(direct_a(&db, pair), 30);
    });
}

// Submit roots first so workers can steal their dependencies.
#[test]
fn unordered_dag_on_unified_pool_is_deadlock_free_and_deterministic() {
    crate::sync::check(|| {
        const N: usize = 8;

        struct PoolState {
            queue: VecDeque<(usize, CoopDb, Dag)>,
            results: [Option<usize>; N],
        }

        let state = Arc::new(Mutex::new(PoolState {
            queue: VecDeque::new(),
            results: [None; N],
        }));

        let run_one = {
            let state = Arc::downgrade(&state);
            move || -> YieldOutcome {
                let Some(state) = state.upgrade() else {
                    return YieldOutcome::Idle;
                };
                let Some((idx, db, dag)) = lock(&state).queue.pop_front() else {
                    return YieldOutcome::Idle;
                };

                match Cancelled::catch(AssertUnwindSafe(|| {
                    let node = dag.nodes(&db)[idx];
                    dag_eval(&db, dag, node)
                })) {
                    Ok(value) => {
                        lock(&state).results[idx] = Some(value);
                    }
                    Err(Cancelled::StackInversion) => {
                        // A different worker or the resumed outer worker can retry this job.
                        lock(&state).queue.push_back((idx, db, dag));
                        return YieldOutcome::Idle;
                    }
                    Err(other) => panic!("unexpected cancellation: {other:?}"),
                }
                YieldOutcome::Progress
            }
        };

        let db = CoopDb::with_yield({
            let run_one = run_one.clone();
            move |_| run_one()
        });

        let nodes: Vec<Node> = (0..N).map(|i| Node::new(&db, i, i + 1)).collect();
        let deps = vec![
            vec![],
            vec![0],
            vec![0],
            vec![1, 2],
            vec![2],
            vec![3, 4],
            vec![1, 5],
            vec![5, 6],
        ];
        let dag = Dag::new(&db, nodes, deps);

        lock(&state).queue = (0..N).rev().map(|idx| (idx, db.clone(), dag)).collect();

        let workers = [run_one.clone(), run_one.clone()]
            .map(|run| thread::spawn(move || while run() == YieldOutcome::Progress {}));
        for worker in workers {
            worker.join().unwrap();
        }

        // Verify all tasks completed (even if a late re-queue raced with worker exit).
        while run_one() == YieldOutcome::Progress {}

        assert_eq!(lock(&state).results, [1, 3, 4, 11, 9, 26, 36, 70].map(Some));
    });
}

#[test]
fn with_suspended_database_for_prewarm_detaches_and_rejects_reattach() {
    check_once(|| {
        let db = CoopDb::with_yield(|_| YieldOutcome::Idle);
        let db_clone = db.clone();

        let mut ran = false;
        salsa::with_suspended_database_for_prewarm(|| ran = true);
        assert!(ran);

        let mut nested_ok = 0;
        salsa::attach(&db, || {
            salsa::with_suspended_database_for_prewarm(|| {
                nested_ok = salsa::attach(&db_clone, || 7);
            });
        });
        assert_eq!(nested_ok, 7);

        let reattach_res = std::panic::catch_unwind(AssertUnwindSafe(|| {
            salsa::attach(&db, || {
                salsa::with_suspended_database_for_prewarm(|| salsa::attach(&db, || ()));
            });
        }));
        reattach_res.expect_err("re-attaching a suspended database handle must panic");
    });
}

#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn prov_inv_head(db: &dyn CoopDatabase, pair: Pair) -> usize {
    let v = prov_inv_member(db, pair);
    // The second iteration reaches direct_a with a provisional memo already installed.
    if v == 2 { direct_a(db, pair) + v } else { v }
}

#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn prov_inv_member(db: &dyn CoopDatabase, pair: Pair) -> usize {
    let h = prov_inv_head(db, pair);
    if h < 2 { h + 1 } else { h }
}

#[test]
fn fixpoint_query_with_provisional_memo_survives_stack_inversion() {
    crate::sync::check(|| {
        let (db, pair, result) = steal_during_direct_wait(prov_inv_head);
        assert!(matches!(result, Err(Cancelled::StackInversion)));
        assert_eq!(prov_inv_head(&db, pair), 32);
    });
}

// tl_qa transfers its lock to tl_outer when it closes the cross-thread cycle.
// Redirecting the stolen wait to its suspended parent must unwind the stolen task.
#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn tl_outer(db: &dyn CoopDatabase, pair: Pair) -> usize {
    let v = tl_blocker(db, pair);
    if v < 3 { v + 1 } else { v }
}

#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn tl_blocker(db: &dyn CoopDatabase, pair: Pair) -> usize {
    db.signal(1);
    db.wait_for(4);
    tl_qa(db, pair)
}

#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn tl_qa(db: &dyn CoopDatabase, pair: Pair) -> usize {
    db.signal(2);
    db.wait_for(3);
    tl_outer(db, pair)
}

#[salsa::tracked(returns(copy))]
fn tl_stolen(db: &dyn CoopDatabase, pair: Pair) -> usize {
    tl_qa(db, pair) + 100
}

#[test]
fn transfer_lock_with_stacked_waiter_resolves_stack_inversion_without_spinning() {
    crate::sync::check(|| {
        // Release tl_blocker when tl_stolen waits on tl_qa, then release tl_qa
        // once tl_blocker has registered its own wait on tl_qa.
        let (db, pair) = CoopDb::with_stolen_task([1, 2], &[4, 3], |db, pair| {
            let result = Cancelled::catch(AssertUnwindSafe(|| tl_stolen(db, pair)));
            assert!(matches!(result, Err(Cancelled::StackInversion)));
        });

        let db_t1 = db.clone();
        let db_t2 = db.clone();
        let db_t3 = db.clone();

        let t2 = thread::spawn(move || tl_blocker(&db_t2, pair));
        let t3 = thread::spawn(move || tl_qa(&db_t3, pair));

        db.wait_for(1);
        db.wait_for(2);
        let t1 = thread::spawn(move || tl_outer(&db_t1, pair));

        assert_eq!(t1.join().unwrap(), 3);
        assert_eq!(t2.join().unwrap(), 3);
        assert_eq!(t3.join().unwrap(), 3);
        assert_eq!(tl_stolen(&db, pair), 103);
    });
}

#[test]
fn work_arriving_after_an_idle_check_wakes_the_waiter() {
    crate::sync::check(|| {
        enum Work {
            Empty,
            Waiting(salsa::YieldWaker),
            Ready,
        }

        let signal = Arc::new(Signal::default());
        let work = Arc::new(Mutex::new(Work::Empty));
        let storage = Storage::builder()
            .yield_callback(Box::new({
                let signal = signal.clone();
                let work = work.clone();
                move |waker| {
                    let mut work = lock(&work);
                    match *work {
                        Work::Ready => {
                            *work = Work::Empty;
                            signal.signal(3);
                            YieldOutcome::Progress
                        }
                        Work::Empty | Work::Waiting(_) => {
                            *work = Work::Waiting(waker.clone());
                            signal.signal(4);
                            YieldOutcome::Idle
                        }
                    }
                }
            }))
            .build();
        let db = CoopDb { storage, signal };
        let pair = Pair::new(&db, Node::new(&db, 0, 1), Node::new(&db, 1, 2));
        let owner = db.clone();
        let owner = thread::spawn(move || direct_b(&owner, pair));
        db.wait_for(2);
        let waiter = db.clone();
        let waiter = thread::spawn(move || direct_a(&waiter, pair));
        db.wait_for(4);
        let Work::Waiting(waker) = std::mem::replace(&mut *lock(&work), Work::Ready) else {
            panic!("idle worker did not register a waker");
        };
        waker.wake();
        assert_eq!(owner.join().unwrap(), 2);
        assert_eq!(waiter.join().unwrap(), 3);
        waker.wake(); // The scheduler can retain a waker past completion.
    });
}

#[test]
fn owner_can_finish_before_will_block_on_returns() {
    crate::sync::check(|| {
        let signal = Arc::new(Signal::default());
        let db = CoopDb {
            storage: Storage::new(Some(Box::new({
                let signal = signal.clone();
                move |event| {
                    if matches!(event.kind, salsa::EventKind::WillBlockOn { .. }) {
                        signal.signal(3);
                        signal.wait_for(4);
                    }
                }
            }))),
            signal,
        };
        let pair = Pair::new(&db, Node::new(&db, 0, 1), Node::new(&db, 1, 2));
        let owner = db.clone();
        let owner = thread::spawn(move || {
            let value = direct_b(&owner, pair);
            owner.signal(4);
            value
        });
        db.wait_for(2);
        assert_eq!(direct_a(&db, pair), 3);
        assert_eq!(owner.join().unwrap(), 2);
    });
}

#[salsa::tracked]
struct PriorOutput<'db> {
    value: usize,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn transfer_parent(db: &dyn CoopDatabase, node: Node) -> usize {
    transfer_participant(db, node)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn transfer_participant(db: &dyn CoopDatabase, node: Node) -> usize {
    if node.value(db) == 0 {
        PriorOutput::new(db, 1);
        return 0;
    }
    db.signal(1);
    db.wait_for(2);
    transfer_parent(db, node)
}

#[test]
fn abandon_on_contention_transfers_the_lock_without_waiting() {
    crate::sync::check(|| {
        // The parent is waiting for the participant. Let it close the cycle.
        let db = CoopDb::with_yield(|signal| {
            signal.signal(2);
            YieldOutcome::Idle
        });
        let node = Node::new(&db, 0, 1);
        let worker = db.clone();
        let participant = thread::spawn(move || {
            Cancelled::catch(AssertUnwindSafe(|| {
                salsa::with_abandon_on_contention(&worker, || transfer_participant(&worker, node))
            }))
        });
        db.wait_for(1);
        assert_eq!(transfer_parent(&db, node), 0);
        assert!(matches!(
            participant.join().unwrap(),
            Err(Cancelled::StackInversion)
        ));
        assert_eq!(transfer_participant(&db, node), 0);
    });
}

#[test]
fn transfer_to_withdrawn_parent_releases_the_participant() {
    use salsa::Setter;

    crate::sync::check(|| {
        let signal = Arc::new(Signal::default());
        let mut db = CoopDb {
            storage: Storage::builder()
                .event_callback(Box::new({
                    let signal = signal.clone();
                    move |event| {
                        // The participant has selected the parent for transfer and is
                        // diffing the outputs from its previous revision.
                        if matches!(event.kind, salsa::EventKind::WillDiscardStaleOutput { .. }) {
                            signal.signal(3);
                            signal.wait_for(4);
                        }
                    }
                }))
                .yield_callback(Box::new({
                    let signal = signal.clone();
                    move |_| {
                        signal.signal(2);
                        signal.wait_for(3);
                        panic!("withdraw the transfer target");
                    }
                }))
                .build(),
            signal,
        };
        let node = Node::new(&db, 0, 0);
        assert_eq!(transfer_participant(&db, node), 0);
        node.set_value(&mut db).to(1);
        let worker = db.clone();
        let participant = thread::spawn(move || {
            Cancelled::catch(AssertUnwindSafe(|| transfer_participant(&worker, node)))
        });
        db.wait_for(1);
        let failure =
            std::panic::catch_unwind(AssertUnwindSafe(|| transfer_parent(&db, node))).unwrap_err();
        db.signal(4);
        assert_eq!(
            failure.downcast_ref::<&str>(),
            Some(&"withdraw the transfer target")
        );
        assert!(matches!(
            participant.join().unwrap(),
            Err(Cancelled::StackInversion)
        ));
        node.set_value(&mut db).to(0);
        assert_eq!(transfer_participant(&db, node), 0);
    });
}

#[salsa::tracked(returns(copy), cycle_initial = withdrawing_head_initial)]
fn withdrawing_head(db: &dyn CoopDatabase) -> usize {
    initializer_participant(db)
}

fn withdrawing_head_initial(db: &dyn CoopDatabase, _: salsa::Id, _: Option<&usize>) -> usize {
    db.signal(3);
    db.wait_for(4);
    0
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn initializer_participant(db: &dyn CoopDatabase) -> usize {
    db.signal(1);
    db.wait_for(2);
    withdrawing_head(db).max(1)
}

#[test]
fn cycle_initializer_cannot_overwrite_a_withdrawn_owners_poison() {
    crate::sync::check(|| {
        let db = CoopDb::with_yield(|signal| {
            signal.signal(2);
            signal.wait_for(3);
            panic!("owner callback withdrew during cycle initialization");
        });
        let other = db.clone();
        let participant = thread::spawn(move || {
            Cancelled::catch(AssertUnwindSafe(|| initializer_participant(&other)))
        });
        db.wait_for(1);
        let owner_db = db.clone();
        let owner = thread::spawn(move || {
            std::panic::catch_unwind(AssertUnwindSafe(|| withdrawing_head(&owner_db)))
        });
        let failure = owner
            .join()
            .unwrap()
            .expect_err("owner should have unwound");
        assert_eq!(
            failure.downcast_ref::<&str>(),
            Some(&"owner callback withdrew during cycle initialization")
        );
        db.signal(4);
        assert!(matches!(
            participant.join().unwrap(),
            Err(Cancelled::StackInversion)
        ));
        assert!(matches!(
            Cancelled::catch(AssertUnwindSafe(|| withdrawing_head(&db))),
            Err(Cancelled::PropagatedPanic)
        ));
    });
}

#[salsa::tracked]
struct SpecTracked<'db> {
    id: usize,
    #[tracked]
    #[returns(copy)]
    val: usize,
}

#[salsa::tracked(returns(copy), specify)]
fn spec_extra(_db: &dyn CoopDatabase, item: SpecTracked<'_>) -> usize {
    item.val(_db) + 1
}

#[salsa::tracked(returns(copy))]
fn prewarm_tracked_child(db: &dyn CoopDatabase, node: Node) -> usize {
    let v = node.value(db);
    let item = SpecTracked::new(db, node.id(db), v);
    spec_extra::specify(db, item, v * 10);
    spec_extra(db, item)
}

#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn prewarm_cycle_a(db: &dyn CoopDatabase, pair: Pair) -> usize {
    let base = prewarm_tracked_child(db, pair.a(db));
    let other = prewarm_cycle_b(db, pair);
    if other < base + 2 { other + 1 } else { other }
}

#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn prewarm_cycle_b(db: &dyn CoopDatabase, pair: Pair) -> usize {
    let base = prewarm_tracked_child(db, pair.b(db));
    prewarm_cycle_a(db, pair).max(base)
}

#[salsa::tracked(returns(copy))]
fn prewarm_outer_query(db: &dyn CoopDatabase, pair: Pair) -> usize {
    let helper_db = (db as &dyn std::any::Any)
        .downcast_ref::<CoopDb>()
        .unwrap()
        .clone();
    let caller_db = helper_db.clone();
    salsa::with_suspended_database_for_prewarm(|| {
        let helper = thread::spawn(move || {
            let _ = Cancelled::catch(AssertUnwindSafe(|| {
                salsa::attach(&helper_db, || {
                    salsa::with_abandon_on_contention(&helper_db, || {
                        let _ = prewarm_tracked_child(&helper_db, pair.a(&helper_db));
                        let _ = prewarm_cycle_a(&helper_db, pair);
                    })
                })
            }));
        });
        let _ = Cancelled::catch(AssertUnwindSafe(|| {
            salsa::attach(&caller_db, || {
                salsa::with_abandon_on_contention(&caller_db, || {
                    let _ = prewarm_tracked_child(&caller_db, pair.b(&caller_db));
                    let _ = prewarm_cycle_b(&caller_db, pair);
                })
            })
        }));
        helper.join().unwrap();
    });
    prewarm_cycle_a(db, pair) + prewarm_cycle_b(db, pair)
}

/// Models rust-analyzer's production prewarm pattern under concurrent readers and a
/// `PendingWrite` revision advance: `with_suspended_database_for_prewarm` +
/// `with_abandon_on_contention` + tracked structs + `specify` + fixpoint cycles + write.
#[test]
fn prewarm_with_abandon_tracked_outputs_and_concurrent_write() {
    use salsa::Setter;

    crate::sync::check(|| {
        let mut db = CoopDb::with_yield(|_| YieldOutcome::Idle);
        let a = Node::new(&db, 0, 1);
        let b = Node::new(&db, 1, 2);
        let pair = Pair::new(&db, a, b);

        let r1_db = db.clone();
        let r2_db = db.clone();
        let r1 = thread::spawn(move || {
            let res = Cancelled::catch(AssertUnwindSafe(|| prewarm_outer_query(&r1_db, pair)));
            drop(r1_db);
            res
        });
        let r2 = thread::spawn(move || {
            let res = Cancelled::catch(AssertUnwindSafe(|| prewarm_cycle_b(&r2_db, pair)));
            drop(r2_db);
            res
        });

        // Concurrently advance the revision while prewarm workers create tracked structs,
        // call `specify`, and iterate cycles under `with_abandon_on_contention`.
        a.set_value(&mut db).to(3);
        b.set_value(&mut db).to(4);

        let r1_res = r1.join().unwrap();
        let r2_res = r2.join().unwrap();
        assert!(
            matches!(r1_res, Ok(40) | Err(Cancelled::PendingWrite)),
            "unexpected r1 result: {r1_res:?}"
        );
        assert!(
            matches!(r2_res, Ok(20) | Err(Cancelled::PendingWrite)),
            "unexpected r2 result: {r2_res:?}"
        );

        // Post-write evaluation in revision 2 must converge cleanly with zero poisoned memos.
        // a.val = 3 -> base_a = 30; b.val = 4 -> base_b = 40;
        // cycle converges at cycle_b = 40, cycle_a = 40, sum = 80.
        assert_eq!(prewarm_outer_query(&db, pair), 80);
    });
}

/// Multiple blocked waiters register `YieldWaker`s under the queue mutex while both
/// (a) a producer enqueues ready work and wakes all registered wakers, and
/// (b) the awaited query completes concurrently.
#[test]
fn multi_waiter_yield_wakers_race_enqueue_and_query_completion() {
    use crate::sync::thread::ThreadId;
    use std::collections::HashMap;

    crate::sync::check(|| {
        struct Queue {
            tasks: VecDeque<usize>,
            waiters: HashMap<ThreadId, salsa::YieldWaker>,
            completed: Vec<usize>,
            pair: Option<Pair>,
            db: Option<CoopDb>,
        }

        let queue = Arc::new(Mutex::new(Queue {
            tasks: VecDeque::new(),
            waiters: HashMap::new(),
            completed: Vec::new(),
            pair: None,
            db: None,
        }));

        let signal = Arc::new(Signal::default());
        let db = CoopDb {
            storage: Storage::builder()
                .yield_callback(Box::new({
                    let queue = queue.clone();
                    move |waker| {
                        let work = {
                            let mut guard = lock(&queue);
                            if let Some(idx) = guard.tasks.pop_front() {
                                let pair = guard.pair.unwrap();
                                let db = guard.db.as_ref().unwrap().clone();
                                Some((idx, pair, db))
                            } else {
                                guard.waiters.insert(thread::current().id(), waker.clone());
                                None
                            }
                        };
                        match work {
                            Some((idx, pair, db)) => {
                                let v = pair.a(&db).value(&db) + idx;
                                lock(&queue).completed.push(v);
                                YieldOutcome::Progress
                            }
                            None => YieldOutcome::Idle,
                        }
                    }
                }))
                .build(),
            signal,
        };

        let a = Node::new(&db, 0, 10);
        let b = Node::new(&db, 1, 20);
        let pair = Pair::new(&db, a, b);
        {
            let mut guard = lock(&queue);
            guard.pair = Some(pair);
            guard.db = Some(db.clone());
        }

        let owner_db = db.clone();
        let owner = thread::spawn(move || direct_b(&owner_db, pair));
        db.wait_for(2);

        let w1_db = db.clone();
        let w2_db = db.clone();
        let w1 = thread::spawn(move || direct_b(&w1_db, pair));
        let w2 = thread::spawn(move || direct_b(&w2_db, pair));

        // Producer concurrently enqueues tasks, wakes registered wakers, and releases `direct_b`.
        let prod_q = queue.clone();
        let prod_db = db.clone();
        let producer = thread::spawn(move || {
            let wakers = {
                let mut guard = lock(&prod_q);
                guard.tasks.push_back(1);
                guard.tasks.push_back(2);
                std::mem::take(&mut guard.waiters)
            };
            for waker in wakers.into_values() {
                waker.wake();
            }
            prod_db.signal(3);
        });

        assert_eq!(owner.join().unwrap(), 20);
        assert_eq!(w1.join().unwrap(), 20);
        assert_eq!(w2.join().unwrap(), 20);
        producer.join().unwrap();

        // Drain any task that arrived after both waiters already saw `direct_b` complete.
        loop {
            let next = lock(&queue).tasks.pop_front();
            match next {
                Some(idx) => lock(&queue).completed.push(pair.a(&db).value(&db) + idx),
                None => break,
            }
        }
        // Break strong DB reference cycle in `queue` before dropping.
        lock(&queue).db = None;

        let mut done = lock(&queue).completed.clone();
        done.sort_unstable();
        assert_eq!(done, vec![11, 12]);
    });
}

/// 3-way transfer race: a cycle head that may withdraw via `StackInversion` while
/// a normal participant and an `with_abandon_on_contention` participant concurrently
/// enter the same cycle and attempt lock transfers.
#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn race_head(db: &dyn CoopDatabase, pair: Pair) -> usize {
    let v = race_normal(db, pair);
    let u = race_abandon(db, pair);
    v.max(u).min(3)
}

#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn race_normal(db: &dyn CoopDatabase, pair: Pair) -> usize {
    let h = race_head(db, pair);
    if h < 3 { h + 1 } else { h }
}

#[salsa::tracked(returns(copy), cycle_fn = recover, cycle_initial = initial)]
fn race_abandon(db: &dyn CoopDatabase, pair: Pair) -> usize {
    let h = race_head(db, pair);
    if h < 2 { h + 1 } else { h }
}

#[test]
fn three_way_transfer_race_with_withdrawal_normal_and_abandon_participants() {
    crate::sync::check(|| {
        let db = CoopDb::with_yield(|_| YieldOutcome::Idle);
        let a = Node::new(&db, 0, 1);
        let b = Node::new(&db, 1, 2);
        let pair = Pair::new(&db, a, b);

        let db1 = db.clone();
        let db2 = db.clone();
        let db3 = db.clone();

        // Thread 1 runs `race_head` under `with_abandon_on_contention` so it can withdraw
        // mid-cycle if it contends with `race_normal` or `race_abandon`.
        let t1 = thread::spawn(move || {
            Cancelled::catch(AssertUnwindSafe(|| {
                salsa::attach(&db1, || {
                    salsa::with_abandon_on_contention(&db1, || race_head(&db1, pair))
                })
            }))
        });
        // Thread 2 runs `race_normal` with standard waiting + lock transfer.
        let t2 =
            thread::spawn(move || Cancelled::catch(AssertUnwindSafe(|| race_normal(&db2, pair))));
        // Thread 3 runs `race_abandon` under `with_abandon_on_contention`.
        let t3 = thread::spawn(move || {
            Cancelled::catch(AssertUnwindSafe(|| {
                salsa::attach(&db3, || {
                    salsa::with_abandon_on_contention(&db3, || race_abandon(&db3, pair))
                })
            }))
        });

        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        let r3 = t3.join().unwrap();

        assert!(
            matches!(r1, Ok(3) | Err(Cancelled::StackInversion)),
            "unexpected t1 result: {r1:?}"
        );
        assert!(
            matches!(r2, Ok(3) | Err(Cancelled::StackInversion)),
            "unexpected t2 result: {r2:?}"
        );
        assert!(
            matches!(r3, Ok(3) | Err(Cancelled::StackInversion)),
            "unexpected t3 result: {r3:?}"
        );

        // Final deterministic check on the shared DB must converge cleanly without PropagatedPanic.
        assert_eq!(race_head(&db, pair), 3);
        assert_eq!(race_normal(&db, pair), 3);
        assert_eq!(race_abandon(&db, pair), 3);
    });
}
