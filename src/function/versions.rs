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
    Private(Working),
    Published(Publication),
}

#[derive(Default, Debug)]
pub(crate) struct Working {
    pub(crate) id: Option<VersionId>,
    pub(crate) cycle_heads: crate::cycle::CycleHeads,
    pub(crate) iteration: crate::cycle::AtomicIterationStamp,
    pub(crate) cycle_converged: bool,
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
        self.value.as_ref()?.typed::<C>().own_value()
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
    fn set_version(&mut self, id: VersionId);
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
    fn set_version(&mut self, id: VersionId) {
        self.header.revisions.set_version(id);
    }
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
    // Outputs transferred from a committed memo or created in a private
    // execution. On success ownership passes to the new committed memo.
    // On unwind they stay here until the read lock expires.
    outputs: FxHashMap<u32, (DatabaseKeyIndex, DatabaseKeyIndex)>,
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
        if let Some(owner) = self.owners.remove(&key)
            && let Some(children) = self.children.get_mut(&owner)
        {
            children.remove(&key);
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
    pub(crate) fn own_outputs(
        &self,
        zalsa: &Zalsa,
        key: DatabaseKeyIndex,
        active: &[(crate::tracked_struct::Identity, crate::Id)],
        stale: &[(crate::tracked_struct::Identity, crate::Id)],
    ) {
        if active.is_empty() && stale.is_empty() {
            return;
        }
        if let Some(old) = zalsa
            .lookup_ingredient(key.ingredient_index())
            .as_function()
            .unwrap()
            .memo(zalsa, key.key_index())
        {
            old.header().revisions.transfer_outputs();
        }
        let mut state = self.state.lock();
        for &(identity, id) in active.iter().chain(stale) {
            state.outputs.insert(
                id.index(),
                (DatabaseKeyIndex::new(identity.ingredient_index(), id), key),
            );
        }
    }

    pub(super) fn disown(&self, id: crate::Id) {
        self.state.lock().outputs.remove(&id.index());
    }

    pub(crate) fn expired_outputs(&mut self) -> Vec<(DatabaseKeyIndex, DatabaseKeyIndex)> {
        let state = self.state.get_mut();
        if state.outputs.is_empty() {
            return Vec::new();
        }
        let mut live = FxHashSet::default();
        for e in state.entries.values() {
            for (_, id) in e.memo.header().revisions.tracked_struct_ids() {
                live.insert(*id);
            }
        }
        state
            .outputs
            .extract_if(|_, (key, _)| !live.contains(&key.key_index()))
            .map(|(_, output)| output)
            .collect()
    }

    pub(super) fn stage<C: Configuration>(
        &self,
        key: DatabaseKeyIndex,
        memo: Memo<C>,
        owner: Option<DatabaseKeyIndex>,
    ) -> &Memo<C> {
        let id = self.insert(key, Arc::new(memo), owner);
        self.get(id).unwrap().1.typed::<C>()
    }

    fn insert(
        &self,
        key: DatabaseKeyIndex,
        mut memo: Arc<dyn Execution>,
        owner: Option<DatabaseKeyIndex>,
    ) -> VersionId {
        let mut state = self.state.lock();
        state.next = state
            .next
            .checked_add(1)
            .expect("exhausted cycle version IDs");
        let id = VersionId(state.next);
        Arc::get_mut(&mut memo).unwrap().set_version(id);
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
        id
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
        // Select exactly the members reached from the converged body
        // through the last execution of each key. Crossing a back edge to
        // an older execution is necessary for verification, but would also
        // publish members dropped by the final round.
        let mut selected = FxHashSet::default();
        let mut todo = vec![decision];
        while let Some(id) = todo.pop() {
            let (member, memo) = self.get(id).unwrap();
            if members.get(&member) != Some(&id) || !selected.insert(id) {
                continue;
            }
            for edge in memo.header().origin().edges() {
                if let Some(id) = edge.version() {
                    todo.push(id);
                } else if edge.kind() == crate::zalsa_local::QueryEdgeKind::Output
                    && let Some(&id) = members.get(&edge.key())
                {
                    todo.push(id);
                }
            }
        }
        let mut seeds = Vec::new();
        let mut prepared = Vec::with_capacity(selected.len());
        for (&member, &id) in &members {
            let (_, memo) = self.get(id).unwrap();
            if !selected.contains(&id) {
                if converged {
                    seeds.push((member, id));
                }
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
            prepared.push((member, memo, memo.prepare(zalsa, member, publication)));
        }
        for (member, memo, selection) in prepared {
            for (_, id) in memo.header().revisions.tracked_struct_ids() {
                self.disown(*id);
            }
            selection.install(zalsa, member);
        }
        self.state.lock().seeds.extend(seeds);
        visible.store(true, Ordering::Release);
    }

    /// At exclusive access no worker can resume a solve, even if the
    /// revision stays the same. Successful solve seeds live until collection.
    pub(crate) fn discard_private(&mut self) {
        if *self.active.get_mut() {
            let state = self.state.get_mut();
            state.private.clear();
            state.owners.clear();
            state.children.clear();
            *self.active.get_mut() = false;
        }
    }

    pub(crate) fn collect(&mut self) {
        self.discard_private();
        let state = self.state.get_mut();
        state.seeds.clear();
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

    /// Count each retained execution once, even if several publications
    /// use it in their proofs. The ordinary slot accounts for the logical
    /// result and its heap-size callback.
    #[cfg(feature = "salsa_unstable")]
    pub(crate) fn visit_metadata_sizes(&self, mut visit: impl FnMut(DatabaseKeyIndex, usize)) {
        for entry in self.state.lock().entries.values() {
            let bytes = size_of::<(VersionId, Entry)>()
                + size_of_val(entry.memo.as_ref())
                + entry.memo.header().revisions.allocation_size();
            visit(entry.key, bytes);
        }
    }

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

impl MemoHeader {
    /// Only snapshot export expands the DAG: version IDs are database-local.
    pub(super) fn snapshot_edges<'a>(
        &'a self,
        zalsa: &Zalsa,
        buffer: &'a mut Vec<QueryEdge>,
    ) -> crate::zalsa_local::QueryEdges<'a> {
        let Some(p) = self.revisions.publication() else {
            return self.origin().edges();
        };
        let [selected, decision] = p.roots();
        let mut visited = FxHashSet::default();
        let mut todo = vec![
            (QueryEdge::exact(decision), false),
            (QueryEdge::exact(selected), true),
        ];
        while let Some((edge, own)) = todo.pop() {
            if let Some(id) = edge.version() {
                if visited.insert(id) {
                    let (_, memo) = zalsa.versions.get(id).unwrap();
                    todo.extend(
                        memo.header()
                            .origin()
                            .edges()
                            .iter()
                            .rev()
                            .map(|e| (e, id == selected)),
                    );
                }
            } else if own || edge.kind() == crate::zalsa_local::QueryEdgeKind::Input {
                buffer.push(edge);
            }
        }
        crate::zalsa_local::QueryEdges::wide(buffer)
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
        static FAIL: Cell<bool> = const { Cell::new(false) };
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
            assert!(
                !FAIL.replace(false),
                "interrupt with both versions in the store"
            );
        }
        if previous == 0 {
            input.early(db)
        } else {
            input.late(db)
        }
    }

    #[test]
    fn aborted_versions_live_through_borrows_and_are_collected() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 1, 2);
        FAIL.set(true);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| a(&db, input))).is_err());
        let (key, first, second) = PAIR.get().unwrap();
        let zalsa = db.zalsa();
        assert!(zalsa.versions.private(key).is_none());
        assert!(
            zalsa
                .lookup_ingredient(key.ingredient_index())
                .as_function()
                .unwrap()
                .memo(zalsa, key.key_index())
                .is_none()
        );
        let borrowed = zalsa.versions.get(first).unwrap().1;
        assert_eq!(a(&db, input), 2);
        assert!(borrowed.has_payload());
        db.trigger_lru_eviction();
        assert!(db.zalsa().versions.get(first).is_none());
        assert!(db.zalsa().versions.get(second).is_none());
    }

    #[test]
    fn repeated_cancellation_keeps_the_committed_revision() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 1, 1);
        assert_eq!(head(&db, input), 1);
        let revision = db.zalsa().current_revision();
        let next = db.zalsa().versions.state.lock().next;
        for _ in 0..=u8::MAX {
            db.trigger_cancellation();
        }
        assert_eq!(db.zalsa().current_revision(), revision);
        assert_eq!(participant(&db, input), 1);
        assert_eq!(db.zalsa().versions.state.lock().next, next);
    }

    #[test]
    fn exact_lookup_across_commit_and_eviction() {
        PAIR.set(None);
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

    #[salsa::tracked(returns(copy), cycle_initial = |_,_,_,_| 0)]
    fn head(db: &dyn Database, input: Input) -> u32 {
        if participant(db, input) == 0 {
            input.early(db)
        } else {
            input.late(db)
        }
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_,_,_,_| 0)]
    fn participant(db: &dyn Database, input: Input) -> u32 {
        head(db, input)
    }

    #[test]
    fn b_consumed_a1_and_was_published_by_a2() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 1, 1);
        assert_eq!(head(&db, input), 1);
        let zalsa = db.zalsa();
        let store = &zalsa.versions;
        let runs = {
            let state = store.state.lock();
            let mut runs = state
                .entries
                .iter()
                .map(|(id, e)| (*id, e.key))
                .collect::<Vec<_>>();
            runs.sort_by_key(|(id, _)| id.0);
            runs
        };
        let [(a0, a), (b1, b), (a1, _), (b2, _), (a2, _)] = runs[..] else {
            panic!("{runs:?}")
        };
        let reads = |id| {
            store
                .get(id)
                .unwrap()
                .1
                .header()
                .origin()
                .edges()
                .iter()
                .collect::<Vec<_>>()
        };
        assert!(reads(a0).is_empty());
        assert_eq!(reads(b1), [QueryEdge::exact(a0)]);
        assert_eq!(reads(b2), [QueryEdge::exact(a1)]);
        for (id, member, field, previous) in [(a1, b1, "early", a0), (a2, b2, "late", a1)] {
            let deps = reads(id);
            assert_eq!(deps.len(), 3);
            assert_eq!(deps[0].version(), Some(member));
            assert!(
                zalsa
                    .lookup_ingredient(deps[1].key().ingredient_index())
                    .debug_name()
                    .ends_with(field)
            );
            assert_eq!(deps[2].version(), Some(previous));
        }
        for (key, selected) in [(a, a2), (b, b2)] {
            let ordinary = zalsa
                .lookup_ingredient(key.ingredient_index())
                .as_function()
                .unwrap()
                .memo(zalsa, key.key_index())
                .unwrap();
            assert_eq!(
                ordinary.header().revisions.publication().unwrap().roots(),
                [selected, a2]
            );
        }
        input.set_late(&mut db).to(2);
        let zalsa = db.zalsa();
        let raw = (&db as &dyn Database).into();
        assert!(zalsa.versions.verify(raw, zalsa, b2));
        assert!(!zalsa.versions.verify(raw, zalsa, a2));
        assert_eq!(participant(&db, input), 2);
    }
}
