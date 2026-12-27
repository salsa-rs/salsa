//! Abandoning a cycle preserves its outputs for a retry in the same revision.
use std::panic::AssertUnwindSafe;

use crate::sync::{Arc, Condvar, Mutex, thread};
use crate::{check_once, lock};
use salsa::plumbing::AsId;
use salsa::{Cancelled, Database, Id, Storage};

#[derive(Default)]
struct Observations {
    ids: Mutex<Vec<Id>>,
    #[cfg(feature = "persistence")]
    descendants: Mutex<Vec<Id>>,
    discarded: Mutex<Vec<Id>>,
    discard_panic: Mutex<Option<&'static str>>,
    cancellation: Mutex<Option<Cancelled>>,
    worker: Mutex<Stage>,
    retry: Retry,
    changed: Condvar,
}

#[derive(Clone, Copy, Default)]
enum Retry {
    #[default]
    AfterParticipant,
    BeforeParticipant,
}

#[derive(Clone, Copy, Default, Eq, Ord, PartialEq, PartialOrd)]
enum Stage {
    #[default]
    Starting,
    Entered,
    Waiting,
    Retrying,
    RetryBlocked,
}

impl Observations {
    fn wait_for(&self, target: Stage) {
        let mut stage = lock(&self.worker);
        while *stage < target {
            stage = self
                .changed
                .wait(stage)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    // Drop the guard before reentering Salsa or unwinding the current claim.
    fn take_cancellation(&self) -> Option<Cancelled> {
        lock(&self.cancellation).take()
    }
}

#[salsa::db]
trait TestDatabase: Database {
    fn observations(&self) -> &Observations;
    fn another_handle(&self) -> Db;
}

#[salsa::db]
#[derive(Clone)]
struct Db {
    storage: Storage<Self>,
    observations: Arc<Observations>,
}

impl Default for Db {
    fn default() -> Self {
        Self::with_retry(Retry::default())
    }
}

impl Db {
    fn with_retry(retry: Retry) -> Self {
        let observations = Arc::new(Observations {
            retry,
            cancellation: Mutex::new(Some(Cancelled::StackInversion)),
            ..Default::default()
        });
        let events = observations.clone();
        Self {
            storage: Storage::new(Some(Box::new(move |event| {
                if let salsa::EventKind::DidDiscard { key } = event.kind {
                    let failure = lock(&events.discard_panic).take();
                    if let Some(message) = failure {
                        std::panic::panic_any(message);
                    }
                    lock(&events.discarded).push(key.key_index());
                }
                if matches!(event.kind, salsa::EventKind::WillBlockOn { .. }) {
                    let mut stage = lock(&events.worker);
                    match *stage {
                        Stage::Entered => *stage = Stage::Waiting,
                        Stage::Retrying => *stage = Stage::RetryBlocked,
                        _ => {}
                    }
                    drop(stage);
                    events.changed.notify_all();
                }
            }))),
            observations,
        }
    }
}

#[salsa::db]
impl Database for Db {}

#[salsa::db]
impl TestDatabase for Db {
    fn observations(&self) -> &Observations {
        &self.observations
    }
    fn another_handle(&self) -> Db {
        self.clone()
    }
}

#[cfg_attr(feature = "persistence", salsa::tracked(persist))]
#[cfg_attr(not(feature = "persistence"), salsa::tracked)]
struct Item<'db> {
    name: u32,
}

fn initial(_db: &dyn TestDatabase, _id: Id, _prev: Option<&u32>) -> u32 {
    0
}

#[salsa::tracked(returns(copy))]
fn from_destructor(_db: &dyn TestDatabase) -> u32 {
    18
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn producer(db: &dyn TestDatabase) -> u32 {
    match producer(db) {
        0 => {
            let item = Item::new(db, 1);
            lock(&db.observations().ids).push(item.as_id());
            1
        }
        _ => {
            if let Some(cancelled) = db.observations().take_cancellation() {
                struct Reenter<'db>(&'db dyn TestDatabase);
                impl Drop for Reenter<'_> {
                    fn drop(&mut self) {
                        assert_eq!(from_destructor(self.0), 18);
                    }
                }
                let _guard = Reenter(db);
                let inner = db.another_handle();
                let mut err = None;
                salsa::with_suspended_database_for_prewarm(|| {
                    err = Cancelled::catch(AssertUnwindSafe(|| cancelled.resume(&inner))).err();
                });
                err.unwrap().resume(db);
            }
            1
        }
    }
}

#[test]
fn retry_at_last_epoch_reuses_tracked_id_after_destructor_query() {
    check_once(|| {
        let mut db = Db::default();
        assert!(matches!(
            Cancelled::catch(AssertUnwindSafe(|| producer(&db))),
            Err(Cancelled::StackInversion)
        ));
        for _ in 0..u8::MAX {
            db.trigger_cancellation();
        }
        assert_eq!(producer(&db), 1);
        let ids = lock(&db.observations.ids);
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1]);
    });
}

#[salsa::tracked(returns(copy))]
fn interrupted_producer(db: &dyn TestDatabase) -> Id {
    let id = Item::new(db, 23).as_id();
    lock(&db.observations().ids).push(id);
    if let Some(cancelled) = db.observations().take_cancellation() {
        cancelled.resume(db);
    }
    id
}

#[test]
fn retry_reuses_tracked_id_from_unfinished_frame() {
    check_once(|| {
        let db = Db::default();
        assert!(matches!(
            Cancelled::catch(AssertUnwindSafe(|| interrupted_producer(&db))),
            Err(Cancelled::StackInversion)
        ));
        let resumed = interrupted_producer(&db);
        assert_eq!(&*lock(&db.observations.ids), &[resumed, resumed]);
    });
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn head(db: &dyn TestDatabase) -> u32 {
    if *lock(&db.observations().worker) == Stage::Retrying {
        // Publish the replacement initial value before this attempt blocks on the old participant.
        let _ = head(db);
    }
    participant(db).min(2)
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn participant(db: &dyn TestDatabase) -> u32 {
    let events = db.observations();
    {
        let mut stage = lock(&events.worker);
        if *stage == Stage::Starting {
            *stage = Stage::Entered;
            events.changed.notify_all();
        }
    }
    events.wait_for(Stage::Waiting);
    let value = head(db) + outer(db);
    if let Retry::BeforeParticipant = events.retry {
        events.wait_for(Stage::RetryBlocked);
    }
    value
}

#[salsa::tracked(returns(copy))]
fn outer(db: &dyn TestDatabase) -> u32 {
    let nested = db.another_handle();
    let mut res = None;
    salsa::with_suspended_database_for_prewarm(|| {
        res = Some(Cancelled::catch(AssertUnwindSafe(|| head(&nested))));
    });
    assert!(matches!(res, Some(Err(Cancelled::StackInversion))));
    1
}

#[test]
fn participant_that_read_an_abandoned_head_can_retry() {
    crate::sync::check(|| retry_participant(Retry::AfterParticipant));
}

#[test]
fn replacing_head_before_participant_finishes_rejects_old_attempt() {
    crate::sync::check(|| retry_participant(Retry::BeforeParticipant));
}

fn retry_participant(retry: Retry) {
    let db = Db::with_retry(retry);
    let worker = db.clone();
    let events = &db.observations;
    let t = thread::spawn(move || Cancelled::catch(AssertUnwindSafe(|| participant(&worker))));
    events.wait_for(Stage::Entered);
    assert_eq!(outer(&db), 1);
    if let Retry::BeforeParticipant = retry {
        *lock(&events.worker) = Stage::Retrying;
        assert_eq!(head(&db), 2);
    }
    assert!(matches!(t.join().unwrap(), Err(Cancelled::StackInversion)));
    assert_eq!(head(&db), 2);
}

#[cfg_attr(feature = "persistence", salsa::tracked(persist))]
#[cfg_attr(not(feature = "persistence"), salsa::tracked)]
struct MutableItem<'db> {
    key: u32,
    #[tracked]
    #[returns(copy)]
    value: u32,
}

#[cfg(feature = "persistence")]
#[salsa::tracked(persist, returns(copy))]
fn nested_output<'db>(db: &'db dyn TestDatabase, parent: Item<'db>) -> Item<'db> {
    Item::new(db, parent.name(db) + 1)
}

fn member_initial(_db: &dyn TestDatabase, _id: Id, _prev: Option<&u32>) -> u32 {
    2
}

#[salsa::tracked(returns(copy), cycle_initial=initial)]
fn conditional_owner(db: &dyn TestDatabase) -> u32 {
    let value = conditional_member(db);
    let item = MutableItem::new(db, 123, value);
    assert_eq!(
        item.value(db),
        value,
        "retry must publish the fields for its own attempt"
    );
    if value == 0 {
        let parent = Item::new(db, 32);
        lock(&db.observations().ids).push(parent.as_id());
        #[cfg(feature = "persistence")]
        lock(&db.observations().descendants).push(nested_output(db, parent).as_id());
        return 1;
    }
    if let Some(cancelled) = db.observations().take_cancellation() {
        cancelled.resume(db);
    }
    value
}

#[salsa::tracked(returns(copy), cycle_initial=member_initial)]
fn conditional_member(db: &dyn TestDatabase) -> u32 {
    conditional_owner(db)
}

#[test]
fn retry_from_another_head_can_skip_a_current_revision_tracked_id() {
    check_once(|| {
        let mut db = Db::default();
        assert!(matches!(
            Cancelled::catch(AssertUnwindSafe(|| conditional_owner(&db))),
            Err(Cancelled::StackInversion)
        ));
        // Retrying through the other head selects a different initializer; this run never
        // visits the branch which created the tracked struct.
        assert_eq!(conditional_member(&db), 2);
        let retired = lock(&db.observations.ids)[0];
        assert!(!lock(&db.observations.discarded).contains(&retired));
        *lock(&db.observations.discard_panic) = Some("interrupted discard");
        let failure = std::panic::catch_unwind(AssertUnwindSafe(|| {
            db.synthetic_write(salsa::Durability::LOW)
        }))
        .unwrap_err();
        assert_eq!(failure.downcast_ref::<&str>(), Some(&"interrupted discard"));
        db.synthetic_write(salsa::Durability::LOW);
        assert!(lock(&db.observations.discarded).contains(&retired));
    });
}

#[cfg(feature = "persistence")]
#[test]
fn snapshots_exclude_interrupted_and_retired_output_trees() {
    check_once(|| {
        let mut db = Db::default();
        assert!(matches!(
            Cancelled::catch(AssertUnwindSafe(|| conditional_owner(&db))),
            Err(Cancelled::StackInversion)
        ));
        let parent = lock(&db.observations.ids)[0];
        let child = lock(&db.observations.descendants)[0];

        let interrupted = serde_json::to_value(<dyn Database>::as_serialize(&mut db)).unwrap();
        assert_eq!(interrupted["ingredients"], serde_json::json!({}));

        assert_eq!(conditional_member(&db), 2);
        let snapshot = serde_json::to_value(<dyn Database>::as_serialize(&mut db)).unwrap();
        let ingredients = snapshot["ingredients"].as_object().unwrap();
        for id in [parent, child] {
            let key = id.as_bits().to_string();
            assert!(
                ingredients
                    .values()
                    .all(|values| !values.as_object().unwrap().contains_key(&key)),
                "{id:?} was serialized: {snapshot}"
            );
        }
        assert!(
            ingredients.values().any(|values| values
                .as_object()
                .unwrap()
                .values()
                .any(|entry| entry["fields"] == serde_json::json!([123, 2]))),
            "{snapshot}"
        );
        db.synthetic_write(salsa::Durability::LOW);
        let discarded = lock(&db.observations.discarded);
        assert!(discarded.contains(&parent) && discarded.contains(&child));
    });
}

#[salsa::tracked(returns(copy), cycle_initial = initial, cycle_fn = interrupt_recovery)]
fn recovering_producer(db: &dyn TestDatabase) -> u32 {
    recovering_producer(db)
}

fn interrupt_recovery(db: &dyn TestDatabase, _: &salsa::Cycle, _: &u32, value: u32) -> u32 {
    let item = Item::new(db, 47);
    lock(&db.observations().ids).push(item.as_id());
    if let Some(cancelled) = db.observations().take_cancellation() {
        cancelled.resume(db);
    }
    value
}

#[test]
fn retry_reuses_struct_created_in_cycle_recovery() {
    check_once(|| {
        let db = Db::default();
        assert!(matches!(
            Cancelled::catch(AssertUnwindSafe(|| recovering_producer(&db))),
            Err(Cancelled::StackInversion)
        ));
        assert_eq!(recovering_producer(&db), 0);
        let ids = lock(&db.observations.ids);
        assert!(ids.len() >= 2);
        assert_eq!(ids[0], ids[1]);
    });
}

#[salsa::tracked(returns(copy))]
fn replacing_before_panic(db: &dyn TestDatabase) -> Id {
    let attempt = lock(&db.observations().ids).len();
    let item = MutableItem::new(db, 31, if attempt == 0 { 103 } else { 104 });
    lock(&db.observations().ids).push(item.as_id());
    match attempt {
        0 => Cancelled::StackInversion.resume(db),
        1 => panic!("interrupted after replacing the abandoned slot"),
        _ => item.as_id(),
    }
}

#[test]
fn ordinary_panic_preserves_replacement_for_retry() {
    check_once(|| {
        let mut db = Db::default();
        assert!(matches!(
            Cancelled::catch(AssertUnwindSafe(|| replacing_before_panic(&db))),
            Err(Cancelled::StackInversion)
        ));
        let panic =
            std::panic::catch_unwind(AssertUnwindSafe(|| replacing_before_panic(&db))).unwrap_err();
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"interrupted after replacing the abandoned slot")
        );
        db.synthetic_write(salsa::Durability::HIGH);
        let retry = replacing_before_panic(&db);
        let ids = lock(&db.observations.ids);
        assert_eq!(ids.len(), 3);
        assert_ne!(ids[0], ids[1]);
        assert_eq!(ids[1], retry);
    });
}

#[salsa::tracked(returns(copy), specify)]
fn assignment(_db: &dyn TestDatabase, _item: Item<'_>) -> u32 {
    101
}

#[salsa::tracked(returns(copy))]
fn read_assignment(db: &dyn TestDatabase, item: Item<'_>) -> u32 {
    assignment(db, item) + 1
}

#[salsa::tracked(returns(copy))]
fn interrupt_after_specify(db: &dyn TestDatabase) -> u32 {
    let item = Item::new(db, 58);
    if let Some(cancelled) = db.observations().take_cancellation() {
        assignment::specify(db, item, 4);
        assert_eq!(read_assignment(db, item), 5);
        cancelled.resume(db);
    }
    read_assignment(db, item)
}

#[test]
fn retry_skips_specification_and_its_cached_reader() {
    check_once(|| {
        let db = Db::default();
        assert!(matches!(
            Cancelled::catch(AssertUnwindSafe(|| interrupt_after_specify(&db))),
            Err(Cancelled::StackInversion)
        ));
        assert_eq!(interrupt_after_specify(&db), 102);
    });
}
