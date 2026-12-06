//! A cycle allocates full typed memos in this database-local store. The claim
//! protocol arbitrates access to the private selection for each key. Edges
//! address executions directly, independently of either selection.
use std::any::Any;
use std::sync::{Arc, Weak};

use super::memo::MemoHeader;
use super::{Configuration, IngredientImpl, Memo};
use crate::DatabaseKeyIndex;
use crate::hash::{FxHashMap, FxHashSet};
use crate::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use crate::zalsa::Zalsa;
use crate::zalsa_local::QueryEdge;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct VersionId(pub(crate) u32);

pub(crate) enum Selection {
    Private(VersionId),
    Published(Publication),
}

pub(crate) struct Publication {
    roots: Arc<Roots>,
    value: Option<Arc<dyn Execution>>,
    visible: Arc<AtomicBool>,
}

struct Roots {
    selected: VersionId,
    decision: VersionId,
}

impl Publication {
    pub(super) fn roots(&self) -> [VersionId; 2] {
        [self.roots.selected, self.roots.decision]
    }

    pub(super) fn value<C: Configuration>(&self) -> Option<&C::Output<'_>> {
        self.value.as_ref()?.typed::<C>().value()
    }

    pub(crate) fn evict(&mut self) {
        self.value = None;
    }

    pub(super) fn visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }
}

pub(super) trait Execution: Any + Send + Sync {
    fn header(&self) -> &MemoHeader;
    fn evict(&mut self);
    #[cfg(test)]
    fn has_payload(&self) -> bool;
    fn prepare(
        &self,
        zalsa: &Zalsa,
        key: DatabaseKeyIndex,
        publication: Publication,
    ) -> Box<dyn Install>;
}

pub(super) trait Install {
    fn install(self: Box<Self>, zalsa: &Zalsa, key: DatabaseKeyIndex);
}

impl dyn Execution {
    pub(super) fn typed<C: Configuration>(&self) -> &Memo<C> {
        (self as &dyn Any).downcast_ref().unwrap()
    }
}

impl<C: Configuration> Install for Memo<C> {
    fn install(self: Box<Self>, zalsa: &Zalsa, key: DatabaseKeyIndex) {
        let ingredient = zalsa
            .lookup_ingredient(key.ingredient_index())
            .assert_type::<IngredientImpl<C>>();
        let id = key.key_index();
        ingredient.insert_memo(
            zalsa,
            id,
            *self,
            ingredient.memo_ingredient_index(zalsa, id),
        );
    }
}

impl<C: Configuration> Execution for Memo<C> {
    fn header(&self) -> &MemoHeader {
        &self.header
    }

    fn evict(&mut self) {
        self.value = None;
    }
    #[cfg(test)]
    fn has_payload(&self) -> bool {
        self.value.is_some()
    }

    fn prepare(
        &self,
        zalsa: &Zalsa,
        key: DatabaseKeyIndex,
        publication: Publication,
    ) -> Box<dyn Install> {
        let ingredient = zalsa
            .lookup_ingredient(key.ingredient_index())
            .assert_type::<IngredientImpl<C>>();
        let id = key.key_index();
        let (_, decision) = zalsa.versions.get(publication.roots.decision).unwrap();
        let mut revisions = self
            .header
            .revisions
            .for_publication(&decision.header().revisions, publication);
        revisions.changed_at = zalsa.current_revision();
        if let Some(old) = ingredient.get_memo_from_table_for(
            zalsa,
            id,
            ingredient.memo_ingredient_index(zalsa, id),
        ) {
            ingredient.backdate_if_appropriate(old, key, &mut revisions, self.value().unwrap());
        }
        Box::new(Memo::<C>::new(None, zalsa.current_revision(), revisions))
    }
}

#[derive(Default)]
pub(crate) struct VersionStore {
    state: Mutex<State>,
    active: AtomicBool,
}

#[derive(Default)]
struct State {
    next: u32,
    entries: FxHashMap<VersionId, Entry>,
    private: FxHashMap<DatabaseKeyIndex, VersionId>,
    seeds: FxHashMap<DatabaseKeyIndex, VersionId>,
    owners: FxHashMap<DatabaseKeyIndex, DatabaseKeyIndex>,
    children: FxHashMap<DatabaseKeyIndex, FxHashSet<DatabaseKeyIndex>>,
}

struct Entry {
    key: DatabaseKeyIndex,
    memo: Arc<dyn Execution>,
    root: Weak<Roots>,
}

impl State {
    fn detach(&mut self, key: DatabaseKeyIndex) {
        if let Some(owner) = self.owners.remove(&key) {
            if let Some(children) = self.children.get_mut(&owner) {
                children.remove(&key);
            }
        }
    }

    fn take_solve(&mut self, key: DatabaseKeyIndex) -> FxHashMap<DatabaseKeyIndex, VersionId> {
        let mut todo = vec![key];
        let mut members = FxHashMap::default();
        while let Some(key) = todo.pop() {
            self.detach(key);
            if let Some(id) = self.private.remove(&key) {
                members.insert(key, id);
            }
            if let Some(children) = self.children.remove(&key) {
                todo.extend(children);
            }
        }
        members
    }
}

impl VersionStore {
    pub(super) fn stage<C: Configuration>(
        &self,
        key: DatabaseKeyIndex,
        mut memo: Memo<C>,
        owner: Option<DatabaseKeyIndex>,
    ) -> &Memo<C> {
        let mut state = self.state.lock();
        state.next = state
            .next
            .checked_add(1)
            .expect("exhausted cycle version IDs");
        let id = VersionId(state.next);
        memo.header.revisions.set_selection(Selection::Private(id));
        let memo = Arc::new(memo);
        let ptr = Arc::as_ptr(&memo);
        state.entries.insert(
            id,
            Entry {
                key,
                memo,
                root: Weak::new(),
            },
        );
        state.seeds.remove(&key);
        state.private.insert(key, id);
        if let Some(owner) = owner {
            state.detach(key);
            state.children.entry(owner).or_default().insert(key);
            state.owners.insert(key, owner);
        }
        self.active.store(true, Ordering::Release);
        // SAFETY: As in get, entries can only be freed with exclusive access.
        unsafe { &*ptr }
    }

    pub(super) fn get(&self, id: VersionId) -> Option<(DatabaseKeyIndex, &dyn Execution)> {
        let state = self.state.lock();
        let entry = state.entries.get(&id)?;
        // SAFETY: The store owns a strong reference to the allocation until
        // collect(&mut self) or drop. IDs are never reused.
        Some((entry.key, unsafe { &*Arc::as_ptr(&entry.memo) }))
    }

    pub(super) fn private(&self, key: DatabaseKeyIndex) -> Option<&dyn Execution> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        let id = *self.state.lock().private.get(&key)?;
        self.get(id).map(|(_, memo)| memo)
    }

    // An earlier participant omitted from the final round may later become
    // a head. Only cycle_initial may consume that value in this revision.
    pub(super) fn seed(&self, key: DatabaseKeyIndex) -> Option<&dyn Execution> {
        let id = *self.state.lock().seeds.get(&key)?;
        self.get(id).map(|(_, memo)| memo)
    }

    pub(super) fn abort(&self, key: DatabaseKeyIndex) {
        if self.active.load(Ordering::Acquire) {
            let mut state = self.state.lock();
            state.take_solve(key);
            self.active
                .store(!state.private.is_empty(), Ordering::Release);
        }
    }

    pub(super) fn commit(&self, zalsa: &Zalsa, key: DatabaseKeyIndex) {
        let visible = Arc::new(AtomicBool::new(false));
        let members = {
            let mut state = self.state.lock();
            let members = state.take_solve(key);
            self.active
                .store(!state.private.is_empty(), Ordering::Release);
            members
        };
        let decision = members[&key];
        let converged = self
            .get(decision)
            .unwrap()
            .1
            .header()
            .revisions
            .cycle_converged();
        let mut seeds = Vec::new();
        let mut prepared = Vec::with_capacity(members.len());
        for (&member, &id) in &members {
            let (_, memo) = self.get(id).unwrap();
            // A conditional participant can disappear before convergence.
            // Its last version may still be an input, but isn't a final result.
            if !converged && member != key {
                continue;
            }
            if member != key
                && !memo.header().cycle_heads().iter().all(|head| {
                    members.get(&head.database_key_index).is_some_and(|&h| {
                        self.get(h).unwrap().1.header().revisions.iteration()
                            == head.iteration.load()
                    })
                })
            {
                seeds.push((member, id));
                continue;
            }
            let roots = Arc::new(Roots {
                selected: id,
                decision,
            });
            let value = {
                let mut state = self.state.lock();
                let entry = state.entries.get_mut(&id).unwrap();
                entry.root = Arc::downgrade(&roots);
                Some(entry.memo.clone())
            };
            // Run user equality before installing any selections.
            let publication = Publication {
                roots,
                value,
                visible: visible.clone(),
            };
            prepared.push((member, memo.prepare(zalsa, member, publication)));
        }
        for (member, selection) in prepared {
            selection.install(zalsa, member);
        }
        self.state.lock().seeds.extend(seeds);
        visible.store(true, Ordering::Release);
    }

    pub(crate) fn collect(&mut self) {
        let state = self.state.get_mut();
        state.seeds.clear();
        state.private.clear();
        state.owners.clear();
        state.children.clear();
        self.active.store(false, Ordering::Release);
        let mut live = FxHashSet::default();
        let mut todo = Vec::new();
        for entry in state.entries.values() {
            if let Some(root) = entry.root.upgrade() {
                todo.extend([root.selected, root.decision]);
            }
        }
        while let Some(id) = todo.pop() {
            if live.insert(id) {
                let header = state.entries[&id].memo.header();
                todo.extend(
                    header
                        .origin()
                        .edges()
                        .iter()
                        .filter_map(QueryEdge::version),
                );
            }
        }
        state.entries.retain(|id, entry| {
            if let Some(memo) = Arc::get_mut(&mut entry.memo) {
                memo.evict();
            }
            live.contains(id)
        });
    }
}
impl VersionStore {
    /// Exact edges form a DAG in execution order. Finish children before
    /// updating their parent, so any participant can reuse a successful walk.
    pub(super) fn verify(
        &self,
        db: crate::database::RawDatabase<'_>,
        zalsa: &Zalsa,
        root: VersionId,
    ) -> bool {
        use crate::zalsa_local::{QueryEdgeKind, QueryOriginRef};
        let now = zalsa.current_revision();
        let mut stack = Vec::new();
        let mut next = Some(root);
        loop {
            if let Some(id) = next.take() {
                let Some((key, memo)) = self.get(id) else {
                    return false;
                };
                let header = memo.header();
                let since = header.verified_at.load();
                if since != now {
                    match header.origin() {
                        QueryOriginRef::Derived(edges) => {
                            stack.push((key, header, since, edges.iter()))
                        }
                        _ => return false,
                    }
                }
            }
            let Some((key, header, since, edges)) = stack.last_mut() else {
                return true;
            };
            if let Some(edge) = edges.next() {
                if let Some(id) = edge.version() {
                    next = Some(id);
                } else if edge.kind() == QueryEdgeKind::Output {
                    edge.key().mark_validated_output(zalsa, *key);
                } else if !edge
                    .key()
                    .maybe_changed_after(db, zalsa, *since)
                    .is_unchanged()
                {
                    return false;
                }
            } else {
                header.verified_at.store(now);
                stack.pop();
            }
        }
    }
}

#[cfg(all(
    test,
    feature = "inventory",
    feature = "macros",
    not(feature = "shuttle")
))]
mod tests {
    use super::*;
    use crate::zalsa::ZalsaDatabase;
    use crate::{Database, DatabaseImpl, Setter};
    use std::cell::Cell;

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        early: u32,
        #[returns(copy)]
        late: u32,
    }

    thread_local! {
        static PAIR: Cell<Option<(DatabaseKeyIndex,VersionId,VersionId)>> = const { Cell::new(None) };
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_,_,_,_| 0)]
    fn a(db: &dyn Database, input: Input) -> u32 {
        let previous = a(db, input);
        if previous == 2 && PAIR.get().is_none() {
            let zalsa = db.zalsa();
            let store = &zalsa.versions;
            let (key, second) = {
                let state = store.state.lock();
                let (&key, &second) = state.private.iter().next().unwrap();
                (key, second)
            };
            let reads = |id| store.get(id).unwrap().1.header().origin().edges().iter();
            let first = reads(second).find_map(QueryEdge::version).unwrap();
            let field = |id| reads(id).find(|e| e.version().is_none()).unwrap();
            assert_ne!(field(first), field(second));
            assert!(
                zalsa
                    .lookup_ingredient(key.ingredient_index())
                    .as_function()
                    .unwrap()
                    .memo(zalsa, key.key_index())
                    .is_none()
            );
            PAIR.set(Some((key, first, second)));
        }
        if previous == 0 {
            input.early(db)
        } else {
            input.late(db)
        }
    }

    #[test]
    fn exact_lookup_across_commit_and_eviction() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 1, 2);
        assert_eq!(a(&db, input), 2);
        let (key, first, second) = PAIR.get().unwrap();
        let zalsa = db.zalsa();
        let published = zalsa
            .lookup_ingredient(key.ingredient_index())
            .as_function()
            .unwrap()
            .memo(zalsa, key.key_index())
            .unwrap();
        let [selected, decision] = published.header().revisions.publication().unwrap().roots();
        assert_eq!(selected, decision);
        assert_ne!(selected, second);
        assert!(zalsa.versions.get(first).unwrap().1.has_payload());
        input.set_late(&mut db).to(3);
        let zalsa = db.zalsa();
        assert!(!zalsa.versions.get(first).unwrap().1.has_payload());
        let raw = (&db as &dyn Database).into();
        assert!(zalsa.versions.verify(raw, zalsa, first));
        assert!(!zalsa.versions.verify(raw, zalsa, second));
        assert_eq!(a(&db, input), 3);
        db.synthetic_write(crate::Durability::LOW);
        assert!(db.zalsa().versions.get(first).is_none());
    }
}
