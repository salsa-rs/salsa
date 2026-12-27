use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};

use salsa::{Cancelled, Database, EventKind, Setter, Storage, YieldOutcome};

use crate::sync::atomic::{AtomicUsize, Ordering};
use crate::sync::{Arc, Barrier, Mutex, thread};
use crate::{check_once, lock};

#[salsa::db]
trait ForkDatabase: Database {
    fn fork(&self) -> ForkDb;
    fn gates(&self) -> &Gates;
}

struct Gates {
    owner_ready: Barrier,
    waiter_ready: Barrier,
}

impl Default for Gates {
    fn default() -> Self {
        Self {
            owner_ready: Barrier::new(2),
            waiter_ready: Barrier::new(2),
        }
    }
}

#[salsa::db]
#[derive(Default, Clone)]
struct ForkDb {
    storage: Storage<Self>,
    gates: Arc<Gates>,
}

#[salsa::db]
impl Database for ForkDb {}

#[salsa::db]
impl ForkDatabase for ForkDb {
    fn fork(&self) -> ForkDb {
        self.clone()
    }

    fn gates(&self) -> &Gates {
        &self.gates
    }
}

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy))]
fn read_input(db: &dyn ForkDatabase, input: Input) -> u32 {
    input.value(db)
}

#[test]
fn prewarming_tracks_only_the_reads_on_the_resumed_handle() {
    check_once(|| {
        static EXECUTIONS: StdAtomicUsize = StdAtomicUsize::new(0);
        EXECUTIONS.store(0, StdOrdering::Relaxed);

        #[salsa::tracked(returns(copy))]
        fn prewarmed(db: &dyn ForkDatabase, used: Input, unused: Input) -> u32 {
            EXECUTIONS.fetch_add(1, StdOrdering::Relaxed);
            salsa::with_suspended_database_for_prewarm(|| {
                let fork = db.fork();
                read_input(&fork, used);
                read_input(&fork, unused);
            });
            read_input(db, used)
        }

        let mut db = ForkDb::default();
        let used = Input::new(&db, 1);
        let unused = Input::new(&db, 2);
        assert_eq!(prewarmed(&db, used, unused), 1);
        assert_eq!(EXECUTIONS.load(StdOrdering::Relaxed), 1);

        unused.set_value(&mut db).to(3);
        assert_eq!(prewarmed(&db, used, unused), 1);
        assert_eq!(EXECUTIONS.load(StdOrdering::Relaxed), 1);

        used.set_value(&mut db).to(4);
        assert_eq!(prewarmed(&db, used, unused), 4);
        assert_eq!(EXECUTIONS.load(StdOrdering::Relaxed), 2);
    });
}

#[test]
fn suspension_rejects_foreign_storage_and_restores_outer_attachment() {
    check_once(|| {
        let db = ForkDb::default();
        let foreign = ForkDb::default();
        assert_eq!(db.storage_id(), db.fork().storage_id());
        assert_ne!(db.storage_id(), foreign.storage_id());
        salsa::attach(&db, || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                salsa::with_suspended_database_for_prewarm(|| salsa::attach(&foreign, || ()))
            }));
            assert!(result.is_err());
            assert_eq!(
                salsa::with_attached_database(|d| d.storage_id()),
                Some(db.storage_id())
            );
        });
    });
}

#[salsa::tracked]
struct Row<'db> {
    name: u32,
}

#[cfg(feature = "accumulator")]
#[salsa::accumulator]
#[derive(Debug)]
struct Observation;

#[salsa::tracked(returns(copy))]
fn try_direct_access(db: &dyn ForkDatabase, input: Input) -> u32 {
    let child = db.fork();
    let mut foreign = ForkDb::default();
    let foreign_input = Input::new(&foreign, 2);
    let row = Row::new(db, 3);
    let mut value = 0;
    salsa::with_suspended_database_for_prewarm(|| {
        assert_eq!(db.storage_id(), child.storage_id());
        assert_ne!(db.storage_id(), foreign.storage_id());
        assert!(catch_unwind(AssertUnwindSafe(|| foreign_input.value(&foreign))).is_err());
        assert!(
            catch_unwind(AssertUnwindSafe(|| foreign_input
                .set_value(&mut foreign)
                .to(3)))
            .is_err()
        );
        assert!(catch_unwind(AssertUnwindSafe(|| input.value(db))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| row.name(db))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| Row::new(db, 4))).is_err());
        #[cfg(feature = "accumulator")]
        assert!(
            catch_unwind(AssertUnwindSafe(|| salsa::Accumulator::accumulate(
                Observation,
                db
            )))
            .is_err()
        );
        value = input.value(&child);
    });
    value
}

#[test]
fn suspension_checks_direct_getters_constructors_and_accumulators() {
    check_once(|| {
        let db = ForkDb::default();
        let input = Input::new(&db, 7);
        assert_eq!(try_direct_access(&db, input), 7);
    });
}

#[test]
fn writes_through_a_stolen_clone_fail_before_cancelling_other_handles() {
    check_once(|| {
        let mut db = ForkDb::default();
        let mut writer = db.clone();
        let input = Input::new(&db, 1);
        let result = catch_unwind(AssertUnwindSafe(|| {
            salsa::attach(&db, || {
                salsa::with_suspended_database_for_prewarm(|| {
                    input.set_value(&mut writer).to(2);
                })
            })
        }));
        assert!(result.is_err());
        assert_eq!(input.value(&db), 1);
        drop(writer);
        input.set_value(&mut db).to(3);
        assert_eq!(input.value(&db), 3);
    });
}

#[salsa::tracked(returns(copy))]
fn switching_query(db: &dyn ForkDatabase, input: Input) -> u32 {
    let clone = db.fork();
    let error = Cancelled::catch(AssertUnwindSafe(|| {
        salsa::attach_allow_change(&clone, || switching_query(&clone, input))
    }));
    assert!(matches!(error, Err(Cancelled::StackInversion)));
    input.value(db)
}

#[test]
fn attach_allow_change_detects_a_wait_on_its_displaced_handle() {
    check_once(|| {
        let db = ForkDb::default();
        let input = Input::new(&db, 2);
        assert_eq!(switching_query(&db, input), 2);
    });
}

#[salsa::tracked(returns(copy))]
fn outer(db: &dyn ForkDatabase, input: Input) -> u32 {
    salsa::with_suspended_database_for_prewarm(|| {
        let _ = middle(&db.fork(), input);
    });
    input.value(db)
}

#[salsa::tracked(returns(copy))]
fn middle(db: &dyn ForkDatabase, input: Input) -> u32 {
    let child = db.fork();
    let result = Cancelled::catch(AssertUnwindSafe(|| {
        salsa::with_suspended_database_for_prewarm(|| {
            let _ = remote(&child, input);
        });
    }));
    assert!(matches!(result, Err(Cancelled::StackInversion)));
    input.value(db)
}

#[salsa::tracked(returns(copy))]
fn remote(db: &dyn ForkDatabase, input: Input) -> u32 {
    db.gates().owner_ready.wait();
    db.gates().waiter_ready.wait();
    outer(db, input)
}

#[test]
fn nested_suspension_publishes_the_middle_handle_before_it_blocks() {
    crate::sync::check(|| {
        let gates = Arc::new(Gates::default());
        let observer = gates.clone();
        let count = AtomicUsize::new(0);
        let db = ForkDb {
            storage: Storage::builder()
                .event_callback(Box::new(move |event| {
                    if matches!(event.kind, EventKind::WillBlockOn { .. })
                        && count.fetch_add(1, Ordering::Relaxed) == 0
                    {
                        observer.waiter_ready.wait();
                    }
                }))
                .build(),
            gates,
        };
        let input = Input::new(&db, 7);
        let remote_db = db.clone();
        let worker = thread::spawn(move || remote(&remote_db, input));
        db.gates.owner_ready.wait();
        assert_eq!(outer(&db, input), 7);
        assert_eq!(worker.join().unwrap(), 7);
    });
}

#[salsa::tracked(returns(copy))]
fn slow(db: &dyn ForkDatabase, input: Input) -> u32 {
    db.gates().owner_ready.wait();
    let value = input.value(db);
    db.gates().waiter_ready.wait();
    value
}

#[test]
fn a_wait_observer_cannot_run_a_cold_query_on_the_registered_waiter() {
    crate::sync::check(|| {
        let gates = Arc::new(Gates::default());
        let observer = gates.clone();
        let slot = Arc::new(Mutex::new(None::<Input>));
        let event_input = slot.clone();
        let db = ForkDb {
            storage: Storage::builder()
                .event_callback(Box::new(move |event| {
                    if let EventKind::WillBlockOn { database_key, .. } = event.kind {
                        assert!(format!("{database_key:?}").starts_with("slow("));
                        let input = lock(&event_input).unwrap();
                        salsa::with_attached_database(|db| {
                            let db = (db as &dyn std::any::Any).downcast_ref::<ForkDb>().unwrap();
                            let result = catch_unwind(AssertUnwindSafe(|| read_input(db, input)));
                            assert!(result.is_err());
                            #[cfg(feature = "accumulator")]
                            {
                                // This key already has a waiter on this handle. The nested lookup
                                // must leave the original registration and wakeup intact.
                                let nested = catch_unwind(AssertUnwindSafe(|| {
                                    slow::accumulated::<Observation>(db, input)
                                }));
                                assert!(nested.is_err());
                            }
                            assert_eq!(read_input(&db.fork(), input), 7);
                        })
                        .unwrap();
                        observer.waiter_ready.wait();
                    }
                }))
                .build(),
            gates,
        };
        let input = Input::new(&db, 7);
        *lock(&slot) = Some(input);
        let owner = db.clone();
        let worker = thread::spawn(move || slow(&owner, input));
        db.gates.owner_ready.wait();
        assert_eq!(slow(&db, input), 7);
        assert_eq!(worker.join().unwrap(), 7);
    });
}

#[test]
fn a_legacy_cross_storage_switch_rejects_a_contended_query() {
    crate::sync::check(|| {
        let db = ForkDb::default();
        let foreign = ForkDb::default();
        let input = Input::new(&foreign, 1);
        let worker_db = foreign.clone();
        let worker = thread::spawn(move || slow(&worker_db, input));
        foreign.gates.owner_ready.wait();
        let result = Cancelled::catch(AssertUnwindSafe(|| {
            salsa::attach(&db, || {
                salsa::attach_allow_change(&foreign, || slow(&foreign, input))
            })
        }));
        assert!(matches!(result, Err(Cancelled::StackInversion)));
        foreign.gates.waiter_ready.wait();
        assert_eq!(worker.join().unwrap(), 1);
    });
}

#[test]
fn stolen_wait_parks_without_recursing_into_the_scheduler() {
    crate::sync::check(|| {
        let gates = Arc::new(Gates::default());
        let observer = gates.clone();
        let waits = AtomicUsize::new(0);
        let slot = Arc::new(Mutex::new(None::<(ForkDb, Input)>));
        let job = slot.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let callback_calls = calls.clone();
        let db = ForkDb {
            storage: Storage::builder()
                .event_callback(Box::new(move |event| {
                    if matches!(event.kind, EventKind::WillBlockOn { .. })
                        && waits.fetch_add(1, Ordering::Relaxed) == 1
                    {
                        observer.waiter_ready.wait();
                    }
                }))
                .yield_callback(Box::new(move |_| {
                    assert_eq!(callback_calls.fetch_add(1, Ordering::Relaxed), 0);
                    let (db, input) = lock(&job).take().unwrap();
                    assert_eq!(slow(&db, input), 9);
                    YieldOutcome::Progress
                }))
                .build(),
            gates,
        };
        let input = Input::new(&db, 9);
        *lock(&slot) = Some((db.clone(), input));
        let owner = db.clone();
        let worker = thread::spawn(move || slow(&owner, input));
        db.gates.owner_ready.wait();
        assert_eq!(slow(&db, input), 9);
        assert_eq!(worker.join().unwrap(), 9);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    });
}

#[cfg(not(feature = "shuttle"))]
#[test]
fn attachment_lookup_is_available_during_thread_local_teardown() {
    struct Last;
    impl Drop for Last {
        fn drop(&mut self) {
            assert!(salsa::with_attached_database(|_| ()).is_none());
        }
    }
    thread_local! { static LAST: Last = const { Last }; }
    std::thread::spawn(|| {
        LAST.with(|_| ());
        let db = ForkDb::default();
        salsa::attach(&db, || salsa::with_suspended_database_for_prewarm(|| ()));
    })
    .join()
    .unwrap();
}
