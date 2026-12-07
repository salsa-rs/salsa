//! A cycle allocates full typed memos in this database-local store. The claim
//! protocol arbitrates access to the private selection for each key. Edges
//! address executions directly, independently of either selection.
use std::any::Any;
use std::sync::{Arc, Weak};

use super::memo::MemoHeader;
use super::{Configuration, IngredientImpl, Memo};
use crate::DatabaseKeyIndex;
use crate::cycle::{CycleHeads, IterationStamp};
use crate::hash::{FxHashMap, FxHashSet};
use crate::revision::AtomicRevision;
use crate::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use crate::zalsa::Zalsa;
use crate::zalsa_local::{
    OriginAndExtra, QueryEdge, QueryOriginRef, QueryRevisions, Reexecution, ZalsaLocal,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct VersionId(pub(crate) u32);

/// Scheduling data belongs to the current selection. A reader holds its
/// snapshot through a transfer, independently of the execution's lifetime.
#[derive(Clone, Default, Debug)]
pub(crate) struct Working {
    pub(crate) cycle_heads: CycleHeads,
    pub(crate) iteration: IterationStamp,
    pub(crate) cycle_converged: bool,
}

#[derive(Clone)]
pub(crate) struct ActiveVersion {
    pub(crate) id: VersionId,
    pub(crate) working: Working,
}

pub(super) enum Recursive<'db, C: Configuration> {
    Head(Fetched<'db, C>),
    Initialize {
        previous: Option<(VersionId, &'db Memo<C>)>,
        iteration: IterationStamp,
    },
}

pub(super) struct Fetched<'db, C: Configuration> {
    pub(super) memo: &'db Memo<C>,
    pub(super) active: Option<Arc<ActiveVersion>>,
}

impl<'db, C: Configuration> Fetched<'db, C> {
    pub(super) fn ordinary(memo: &'db Memo<C>) -> Self {
        Self { memo, active: None }
    }

    pub(super) fn prior_execution(&self) -> (&'db MemoHeader, Option<VersionId>) {
        (&self.memo.header, self.active.as_ref().map(|v| v.id))
    }

    pub(super) fn version(&self) -> (VersionId, &'db Memo<C>) {
        (self.active.as_ref().unwrap().id, self.memo)
    }
}

pub(crate) struct Publication {
    selected: VersionId,
    value: Option<Arc<dyn Execution>>,
    commit: Arc<Commit>,
}

/// Every derived selection is reached by exact reads from the decision.
/// All of the ordinary slots become visible with this one release store.
struct Commit {
    decision: VersionId,
    visible: AtomicBool,
}

impl Publication {
    pub(super) fn verify(
        &self,
        db: crate::database::RawDatabase<'_>,
        zalsa: &Zalsa,
        local: &ZalsaLocal,
    ) -> bool {
        // Only the original top-level entry has the deciding frame on
        // the stack. There it is safe to replay through recoverable
        // claims up to the next publication. With a different entry or
        // a nested solve, a dirty dependency can skip a recovery frame
        // or merge rounds. Let the actual caller restart the solve.
        let mode = if self.selected == self.commit.decision
            && local.reexecution() == Reexecution::Allow
            && local.active_query().is_none()
        {
            Reexecution::RecoverableOnly
        } else {
            Reexecution::Defer
        };
        local.with_reexecution(mode, || {
            zalsa
                .versions
                .verify_selection(db, zalsa, self.selected, self.commit.decision)
        }) && self.visible()
    }

    fn decision(&self) -> VersionId {
        self.commit.decision
    }

    pub(super) fn value<C: Configuration>(&self) -> Option<&C::Output<'_>> {
        self.value.as_ref()?.typed::<C>().own_value()
    }

    pub(crate) fn evict(&mut self) {
        self.value = None;
    }

    pub(super) fn invalidate(&self) {
        self.commit.visible.store(false, Ordering::Release);
    }

    pub(crate) fn visible(&self) -> bool {
        self.commit.visible.load(Ordering::Acquire)
    }
}

pub(super) trait Execution: Any + Send + Sync {
    fn header(&self) -> &MemoHeader;
    fn header_mut(&mut self) -> &mut MemoHeader;
    fn prepare(
        &self,
        zalsa: &Zalsa,
        key: DatabaseKeyIndex,
        decision: &QueryRevisions,
        publication: Publication,
    ) -> QueryRevisions;

    fn install(&self, zalsa: &Zalsa, key: DatabaseKeyIndex, revisions: QueryRevisions);
}

impl dyn Execution {
    pub(super) fn typed<C: Configuration>(&self) -> &Memo<C> {
        (self as &dyn Any).downcast_ref().unwrap()
    }
}

impl<C: Configuration> Execution for Memo<C> {
    fn install(&self, zalsa: &Zalsa, key: DatabaseKeyIndex, revisions: QueryRevisions) {
        let ingredient = zalsa
            .lookup_ingredient(key.ingredient_index())
            .assert_type::<IngredientImpl<C>>();
        let id = key.key_index();
        ingredient.insert_memo(
            &ingredient.memo_slot(zalsa, id, ingredient.memo_ingredient_index(zalsa, id)),
            Memo::new(None, zalsa.current_revision(), revisions),
        );
    }

    fn header(&self) -> &MemoHeader {
        &self.header
    }

    fn header_mut(&mut self) -> &mut MemoHeader {
        &mut self.header
    }

    fn prepare(
        &self,
        zalsa: &Zalsa,
        key: DatabaseKeyIndex,
        decision: &QueryRevisions,
        publication: Publication,
    ) -> QueryRevisions {
        let ingredient = zalsa
            .lookup_ingredient(key.ingredient_index())
            .assert_type::<IngredientImpl<C>>();
        let id = key.key_index();
        let mut revisions = self.header.revisions.for_publication(decision, publication);
        revisions.changed_at = zalsa.current_revision();
        if let Some(old) = ingredient.get_memo_from_table_for(
            zalsa,
            id,
            ingredient.memo_ingredient_index(zalsa, id),
        ) {
            ingredient.backdate_if_appropriate(old, key, &mut revisions, self.value().unwrap());
        }
        revisions
    }
}

#[derive(Default)]
pub(crate) struct VersionStore {
    // Only collection mutates this table; subsequent proofs need no solve lock.
    retained: FxHashMap<VersionId, Retained>,
    state: Mutex<State>,
    active: AtomicBool,
}

#[derive(Default)]
struct State {
    base: u32,
    commits: Vec<Weak<Commit>>,
    // Outputs transferred from a committed memo or created in a private
    // execution. On success ownership passes to the new committed memo.
    // On unwind they stay here until the read lock expires.
    outputs: FxHashMap<u32, (DatabaseKeyIndex, DatabaseKeyIndex)>,
    entries: Vec<Entry>,
    private: FxHashMap<DatabaseKeyIndex, Arc<ActiveVersion>>,
    seeds: FxHashMap<DatabaseKeyIndex, VersionId>,
}

struct Entry {
    key: DatabaseKeyIndex,
    memo: Arc<dyn Execution>,
}

/// A retired execution only needs the revision of its last successful
/// verification and the origin, including ordered reads and output IDs.
struct Proof {
    verified_at: AtomicRevision,
    origin: OriginAndExtra,
}

enum Version<E, P> {
    Full(E),
    Proof(P),
}

type VersionRef<'a> = Version<&'a dyn Execution, &'a Proof>;

impl<'a> VersionRef<'a> {
    fn parts(&self) -> (&'a AtomicRevision, &'a OriginAndExtra) {
        match *self {
            Version::Full(memo) => {
                let header = memo.header();
                (&header.verified_at, &header.revisions.origin_and_extra)
            }
            Version::Proof(proof) => (&proof.verified_at, &proof.origin),
        }
    }

    fn origin(&self) -> QueryOriginRef<'a> {
        self.parts().1.origin()
    }
}

struct Retained {
    key: DatabaseKeyIndex,
    memo: Version<Arc<dyn Execution>, Proof>,
    live: bool,
}

impl Retained {
    fn version(&self) -> VersionRef<'_> {
        match &self.memo {
            Version::Full(memo) => Version::Full(memo.as_ref()),
            Version::Proof(proof) => Version::Proof(proof),
        }
    }

    fn retain_live(&mut self) -> bool {
        if let Version::Full(memo) = &mut self.memo {
            let Some(memo) = Arc::get_mut(memo) else {
                // Assigned leaves can be reached only via logical outputs.
                // Their ordinary slots own their payload and cannot evict it.
                debug_assert!(
                    self.live || matches!(memo.header().origin(), QueryOriginRef::Assigned(_))
                );
                return true;
            };
            if self.live {
                let header = memo.header_mut();
                self.memo = Version::Proof(Proof {
                    verified_at: AtomicRevision::from(header.verified_at.load()),
                    origin: std::mem::replace(
                        &mut header.revisions.origin_and_extra,
                        QueryRevisions::empty().origin_and_extra,
                    ),
                });
            }
        }
        self.live
    }
}

impl State {
    fn head(&self, key: DatabaseKeyIndex) -> &ActiveVersion {
        // Another owner can unwind after a read.
        self.private
            .get(&key)
            .unwrap_or_else(|| crate::Cancelled::PropagatedPanic.throw())
    }

    fn heads_current(&self, heads: &CycleHeads) -> bool {
        heads.iter().all(|head| {
            self.private
                .get(&head.database_key_index)
                .is_some_and(|current| current.working.iteration == head.iteration)
        })
    }

    fn next(&self) -> u32 {
        u32::try_from(self.entries.len())
            .ok()
            .and_then(|n| self.base.checked_add(n))
            .expect("exhausted cycle version IDs")
    }

    fn entry(&self, id: VersionId) -> &Entry {
        &self.entries[(id.0 - self.base) as usize]
    }

    fn take_solve(
        &mut self,
        claims: &[DatabaseKeyIndex],
    ) -> FxHashMap<DatabaseKeyIndex, VersionId> {
        claims
            .iter()
            .filter_map(|key| self.private.remove(key).map(|active| (*key, active.id)))
            .collect()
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
        debug_assert!(state.entries.is_empty());
        for e in self.retained.values() {
            for (_, id) in e.version().parts().1.tracked_struct_ids() {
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
        working: Working,
    ) -> Fetched<'_, C> {
        let mut state = self.state.lock();
        let id = VersionId(state.next());
        assert!(id.0 < u32::MAX, "exhausted cycle version IDs");
        let active = Arc::new(ActiveVersion { id, working });
        state.entries.push(Entry {
            key,
            memo: Arc::new(memo),
        });
        state.seeds.remove(&key);
        state.private.insert(key, active.clone());
        self.active.store(true, Ordering::Release);
        Self::fetched(&state, active)
    }

    fn get(&self, id: VersionId) -> Option<(DatabaseKeyIndex, VersionRef<'_>)> {
        if let Some(entry) = self.retained.get(&id) {
            return Some((entry.key, entry.version()));
        }
        Self::get_locked(&self.state.lock(), id).map(|(key, memo)| (key, Version::Full(memo)))
    }

    fn get_locked<'db>(
        state: &MutexGuard<'db, State>,
        id: VersionId,
    ) -> Option<(DatabaseKeyIndex, &'db dyn Execution)> {
        let entry = state.entries.get(id.0.checked_sub(state.base)? as usize)?;
        // SAFETY: The store owns a strong reference to the allocation until
        // collect(&mut self) or drop. IDs are never reused.
        Some((entry.key, unsafe { &*Arc::as_ptr(&entry.memo) }))
    }

    #[inline]
    pub(super) fn has_private(&self, key: DatabaseKeyIndex) -> bool {
        self.active.load(Ordering::Acquire) && self.contains_private(key)
    }

    #[cold]
    fn contains_private(&self, key: DatabaseKeyIndex) -> bool {
        self.state.lock().private.contains_key(&key)
    }

    /// A member can acquire another outer head after this query read it.
    /// Follow those changes through the private selections in one snapshot.
    pub(super) fn collect_heads(
        &self,
        heads: &mut CycleHeads,
        me: DatabaseKeyIndex,
        mut iteration: IterationStamp,
    ) -> (IterationStamp, bool) {
        if heads.iter_not_eq(me).next().is_some() {
            let state = self.state.lock();
            let mut todo: smallvec::SmallVec<[_; 4]> = heads
                .iter_not_eq(me)
                .map(|h| state.head(h.database_key_index))
                .collect();
            while let Some(active) = todo.pop() {
                for head in &active.working.cycle_heads {
                    iteration = iteration.max(head.iteration);
                    let key = head.database_key_index;
                    if heads.contains(&key) {
                        continue;
                    }
                    // These indirect heads decide who iterates the solve.
                    // Two paths can reach the same head via different old
                    // rounds. Schedule its current round, preserving the
                    // direct reads that nested_converged checks.
                    let current = state.head(key);
                    heads.insert(key, current.working.iteration);
                    iteration = iteration.max(current.working.iteration);
                    if key != me {
                        todo.push(current);
                    }
                }
            }
        }
        (iteration, heads.contains(&me))
    }

    pub(super) fn nested_converged(&self, heads: &CycleHeads, me: DatabaseKeyIndex) -> bool {
        let mut nested = heads.iter_not_eq(me).peekable();
        if nested.peek().is_none() {
            return true;
        }
        let state = self.state.lock();
        nested.all(|h| {
            let working = &state.head(h.database_key_index).working;
            working.cycle_converged && state.heads_current(&working.cycle_heads)
        })
    }

    /// Only a transferred claim can already have a private member. Initializers
    /// and iterating outer heads still hold their original claim.
    pub(super) fn transferred<C: Configuration>(
        &self,
        key: DatabaseKeyIndex,
    ) -> Option<(Fetched<'_, C>, bool)> {
        let state = self.state.lock();
        let active = state.private.get(&key)?;
        let heads = &active.working.cycle_heads;
        debug_assert!(heads.iter_not_eq(key).next().is_some());
        // A caller may already have read this head through another
        // participant. A stale read requires re-execution, but advancing
        // the head here would mix two rounds in that caller. Advance
        // nested heads together at the outer iteration boundary.
        let reuse = state.heads_current(heads);
        Some((Self::fetched(&state, active.clone()), reuse))
    }

    /// A recursive read starts a fresh head set. Earlier readers keep their
    /// snapshot if they are still reporting a dependency.
    pub(super) fn recursive<C: Configuration>(&self, key: DatabaseKeyIndex) -> Recursive<'_, C> {
        let mut state = self.state.lock();
        let (id, iteration) = if let Some(active) = state.private.get_mut(&key) {
            let heads = &active.working.cycle_heads;
            if heads.contains(&key) {
                if heads.iter_not_eq(key).next().is_some() {
                    Arc::make_mut(active).working.cycle_heads.retain_head(key);
                }
                let active = active.clone();
                return Recursive::Head(Self::fetched(&state, active));
            }
            (Some(active.id), active.working.iteration)
        } else {
            // Only the initializer may consume a seed omitted by a successful solve.
            (state.seeds.get(&key).copied(), Default::default())
        };
        Recursive::Initialize {
            previous: id.map(|id| (id, Self::get_locked(&state, id).unwrap().1.typed())),
            iteration,
        }
    }

    pub(super) fn private<C: Configuration>(
        &self,
        key: DatabaseKeyIndex,
    ) -> Option<Fetched<'_, C>> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        let state = self.state.lock();
        Some(Self::fetched(&state, state.private.get(&key)?.clone()))
    }

    fn fetched<'db, C: Configuration>(
        state: &MutexGuard<'db, State>,
        active: Arc<ActiveVersion>,
    ) -> Fetched<'db, C> {
        let memo = Self::get_locked(state, active.id).unwrap().1;
        Fetched {
            memo: memo.typed(),
            active: Some(active),
        }
    }

    pub(super) fn advance_nested(
        &self,
        heads: &CycleHeads,
        me: DatabaseKeyIndex,
        iteration: IterationStamp,
    ) {
        let mut nested = heads.iter_not_eq(me).peekable();
        if nested.peek().is_none() {
            return;
        }
        let mut state = self.state.lock();
        for head in nested {
            let key = head.database_key_index;
            if let Some(active) = state.private.get_mut(&key) {
                let working = &mut Arc::make_mut(active).working;
                debug_assert!(working.iteration <= iteration);
                working.iteration = iteration;
                working
                    .cycle_heads
                    .update_iteration_count_mut(key, iteration);
            }
        }
    }

    pub(super) fn abort(&self, zalsa: &Zalsa, key: DatabaseKeyIndex) {
        if self.active.load(Ordering::Acquire) {
            let claims = zalsa.runtime().solve_members(key);
            let mut state = self.state.lock();
            for member in claims {
                state.private.remove(&member);
            }
            self.active
                .store(!state.private.is_empty(), Ordering::Release);
        }
    }

    pub(super) fn commit(&self, zalsa: &Zalsa, key: DatabaseKeyIndex) {
        let claims = zalsa.runtime().solve_members(key);
        let (commit, decision, selected, seeds) = {
            let mut state = self.state.lock();
            let converged = state.private[&key].working.cycle_converged;
            let mut members = state.take_solve(&claims);
            self.active
                .store(!state.private.is_empty(), Ordering::Release);

            let decision = members[&key];
            let commit = Arc::new(Commit {
                decision,
                visible: AtomicBool::new(false),
            });
            state.commits.push(Arc::downgrade(&commit));
            let mut selected = Vec::with_capacity(members.len());
            let mut todo = vec![decision];
            // Follow exact reads to the latest execution of each member.
            // Crossing to an older round would publish dropped participants.
            while let Some(id) = todo.pop() {
                let entry = state.entry(id);
                if members.get(&entry.key) != Some(&id) {
                    continue;
                }
                members.remove(&entry.key);
                for edge in entry.memo.header().origin().edges() {
                    if let Some(child) = edge.version() {
                        // May point to a seed from an earlier solve in this revision.
                        todo.push(child);
                    } else if edge.kind() == crate::zalsa_local::QueryEdgeKind::Output
                        && let Some(&child) = members.get(&edge.key())
                        && matches!(
                            state.entry(child).memo.header().origin(),
                            QueryOriginRef::Assigned(_)
                        )
                    {
                        // A specified value is a leaf with no reads of its own.
                        todo.push(child);
                    }
                }
                let publication = Publication {
                    selected: id,
                    value: Some(entry.memo.clone()),
                    commit: commit.clone(),
                };
                selected.push((
                    entry.key,
                    Self::get_locked(&state, id).unwrap().1,
                    publication,
                ));
            }
            if !converged {
                members.clear();
            }
            (
                commit,
                Self::get_locked(&state, decision).unwrap().1,
                selected,
                members,
            )
        };
        // Run all user equality callbacks outside the lock and before installing any slot.
        let prepared: Vec<_> = selected
            .into_iter()
            .map(|(member, memo, publication)| {
                let revisions =
                    memo.prepare(zalsa, member, &decision.header().revisions, publication);
                (member, memo, revisions)
            })
            .collect();
        for (member, memo, revisions) in prepared {
            for (_, id) in memo.header().revisions.tracked_struct_ids() {
                self.disown(*id);
            }
            memo.install(zalsa, member, revisions);
        }
        if !seeds.is_empty() {
            self.state.lock().seeds.extend(seeds);
        }
        commit.visible.store(true, Ordering::Release);
    }

    /// At exclusive access no worker can resume a solve, even if the
    /// revision stays the same. Successful solve seeds live until collection.
    pub(crate) fn discard_private(&mut self) {
        if *self.active.get_mut() {
            let state = self.state.get_mut();
            state.private.clear();
            *self.active.get_mut() = false;
        }
    }

    pub(crate) fn is_empty(&mut self) -> bool {
        let state = self.state.get_mut();
        self.retained.is_empty() && state.entries.is_empty() && state.outputs.is_empty()
    }

    pub(crate) fn collect(&mut self) {
        self.discard_private();
        let state = self.state.get_mut();
        state.seeds.clear();
        let base = state.base;
        state.base = state.next();
        self.retained.reserve(state.entries.len());
        for (i, entry) in std::mem::take(&mut state.entries).into_iter().enumerate() {
            self.retained.insert(
                VersionId(base + i as u32),
                Retained {
                    key: entry.key,
                    memo: Version::Full(entry.memo),
                    live: false,
                },
            );
        }
        for entry in self.retained.values_mut() {
            entry.live = false;
        }
        let mut todo = Vec::new();
        state.commits.retain(|weak| {
            if let Some(commit) = weak.upgrade() {
                todo.push(commit.decision);
                true
            } else {
                false
            }
        });
        while let Some(id) = todo.pop() {
            let entry = self.retained.get_mut(&id).unwrap();
            if !std::mem::replace(&mut entry.live, true) {
                todo.extend(
                    entry
                        .version()
                        .origin()
                        .edges()
                        .iter()
                        .filter_map(QueryEdge::version),
                );
            }
        }
        self.retained.retain(|_, entry| entry.retain_live());
    }

    /// Count each retained execution once, even if several publications
    /// use it in their proofs. The ordinary slot accounts for the logical
    /// result and its heap-size callback.
    #[cfg(feature = "salsa_unstable")]
    pub(crate) fn visit_metadata_sizes(&self, mut visit: impl FnMut(DatabaseKeyIndex, usize)) {
        for entry in self.retained.values() {
            let payload = match &entry.memo {
                Version::Full(memo) => size_of_val(memo.as_ref()),
                Version::Proof(_) => 0,
            };
            visit(
                entry.key,
                size_of::<(VersionId, Retained)>()
                    + payload
                    + entry.version().parts().1.allocation_size(),
            );
        }
        for entry in &self.state.lock().entries {
            let bytes = size_of::<Entry>()
                + size_of_val(entry.memo.as_ref())
                + entry.memo.header().revisions.allocation_size();
            visit(entry.key, bytes);
        }
    }

    #[cfg(all(
        test,
        feature = "inventory",
        feature = "macros",
        not(feature = "shuttle")
    ))]
    fn verify(&self, db: crate::database::RawDatabase<'_>, zalsa: &Zalsa, id: VersionId) -> bool {
        self.verify_selection(db, zalsa, id, id)
    }

    /// Exact edges form a DAG in execution order. Finish children before
    /// updating their parent, so any participant can reuse a successful walk.
    fn verify_selection(
        &self,
        db: crate::database::RawDatabase<'_>,
        zalsa: &Zalsa,
        selected: VersionId,
        decision: VersionId,
    ) -> bool {
        let Some((target, memo)) = self.get(decision) else {
            return false;
        };
        if memo.parts().0.load() == zalsa.current_revision() {
            return true;
        }
        let Some((entry, _)) = self.get(selected) else {
            return false;
        };
        if target.key_index() != entry.key_index() {
            let argument = target.key_index();
            match self.verify_reads(db, zalsa, selected, Some(argument), |_| {}) {
                Walk::FoundArgument => {}
                Walk::Verified if self.reach_key(db, zalsa, decision, argument) => {}
                _ => return false,
            }
        }
        matches!(
            self.verify_reads(db, zalsa, decision, None, |_| {}),
            Walk::Verified
        )
    }

    /// A member can reach only an initializer of a nested head. A later
    /// execution of that head may be the one that obtained the outer key.
    /// Discover these bridges in the decision's graph. We can enter a proof
    /// when its argument has already been supplied to a verified execution.
    #[cold]
    fn reach_key(
        &self,
        db: crate::database::RawDatabase<'_>,
        zalsa: &Zalsa,
        decision: VersionId,
        target: crate::Id,
    ) -> bool {
        let now = zalsa.current_revision();
        let mut todo = vec![decision];
        let mut seen = FxHashSet::default();
        let mut ready = Vec::new();
        let mut pending = FxHashMap::<_, smallvec::SmallVec<[VersionId; 1]>>::default();
        while let Some(id) = todo.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some((key, memo)) = self.get(id) else {
                return false;
            };
            if memo.parts().0.load() == now {
                ready.push(key.key_index());
            } else {
                pending.entry(key.key_index()).or_default().push(id);
            }
            todo.extend(
                memo.origin()
                    .edges()
                    .iter()
                    .filter_map(|edge| edge.version()),
            );
        }
        while let Some(argument) = ready.pop() {
            if argument == target {
                return true;
            }
            if let Some(versions) = pending.remove(&argument) {
                for version in versions {
                    match self.verify_reads(db, zalsa, version, Some(target), |key| {
                        ready.push(key.key_index())
                    }) {
                        Walk::Verified => {}
                        Walk::FoundArgument => return true,
                        Walk::Changed => return false,
                    }
                }
            }
        }
        false
    }

    fn verify_reads(
        &self,
        db: crate::database::RawDatabase<'_>,
        zalsa: &Zalsa,
        root: VersionId,
        argument: Option<crate::Id>,
        mut visit: impl FnMut(DatabaseKeyIndex),
    ) -> Walk {
        use crate::zalsa_local::QueryEdgeKind;
        let now = zalsa.current_revision();
        let mut stack = smallvec::SmallVec::<[_; 4]>::new();
        let mut next = Some(root);
        let mut saw_outputs = false;
        loop {
            if let Some(id) = next.take() {
                let Some((key, memo)) = self.get(id) else {
                    return Walk::Changed;
                };
                if Some(key.key_index()) == argument {
                    return Walk::FoundArgument;
                }
                visit(key);
                let (verified_at, origin) = memo.parts();
                saw_outputs |= argument.is_some() && !origin.tracked_struct_ids().is_empty();
                let since = verified_at.load();
                if since != now {
                    let QueryOriginRef::Derived(edges) = origin.origin() else {
                        return Walk::Changed;
                    };
                    stack.push((key, verified_at, since, edges.iter()));
                }
            }
            let Some((key, verified_at, since, edges)) = stack.last_mut() else {
                return Walk::Verified;
            };
            let Some(edge) = edges.next() else {
                verified_at.store(now);
                stack.pop();
                continue;
            };
            if let Some(id) = edge.version() {
                next = Some(id);
            } else if edge.kind() == QueryEdgeKind::Output {
                if argument.is_some() {
                    return Walk::Changed;
                }
                edge.key().mark_validated_output(zalsa, *key);
            } else {
                let input = edge.key();
                // A function lookup can lock a tracked argument's fields.
                // During argument discovery the decision hasn't checked
                // whether the producer still emits those fields. We can
                // check leaf stamps and traverse exact reads up to the
                // decision's argument before touching such a reader.
                if saw_outputs
                    && zalsa
                        .lookup_ingredient(input.ingredient_index())
                        .as_function()
                        .is_some()
                {
                    return Walk::Changed;
                }
                if !input.maybe_changed_after(db, zalsa, *since).is_unchanged() {
                    return Walk::Changed;
                }
            }
        }
    }
}

enum Walk {
    Verified,
    FoundArgument,
    Changed,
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
        let selected = p.selected;
        let decision = p.decision();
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
                        memo.origin()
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
        static FIRST_ROUND: Cell<Option<Weak<ActiveVersion>>> = const { Cell::new(None) };
        static FAIL: Cell<bool> = const { Cell::new(false) };
        static PAIR: Cell<Option<(DatabaseKeyIndex,VersionId,VersionId)>> = const { Cell::new(None) };
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_,_,_,_| 0)]
    fn a(db: &dyn Database, input: Input) -> u32 {
        let previous = a(db, input);
        if previous == 1 && PAIR.get().is_none() {
            let state = db.zalsa().versions.state.lock();
            FIRST_ROUND.set(Some(Arc::downgrade(state.private.values().next().unwrap())));
        }
        if previous == 2 && PAIR.get().is_none() {
            // A₁ is still in the store, but its scheduling data is already gone.
            assert!(FIRST_ROUND.take().unwrap().upgrade().is_none());
            let zalsa = db.zalsa();
            let store = &zalsa.versions;
            let (key, second) = {
                let state = store.state.lock();
                let (&key, second) = state.private.iter().next().unwrap();
                (key, second.id)
            };
            let reads = |id| store.get(id).unwrap().1.origin().edges().iter();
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
        assert!(!zalsa.versions.has_private(key));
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
        assert!(matches!(borrowed, Version::Full(_)));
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
        let next = db.zalsa().versions.state.lock().next();
        for _ in 0..=u8::MAX {
            db.trigger_cancellation();
        }
        assert_eq!(db.zalsa().current_revision(), revision);
        assert_eq!(participant(&db, input), 1);
        assert_eq!(db.zalsa().versions.state.lock().next(), next);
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
        let publication = published.header().revisions.publication().unwrap();
        let selected = publication.selected;
        let decision = publication.decision();
        assert_eq!(selected, decision);
        assert_ne!(selected, second);
        assert!(matches!(
            zalsa.versions.get(first).unwrap().1,
            Version::Full(_)
        ));
        input.set_late(&mut db).to(3);
        let zalsa = db.zalsa();
        assert!(matches!(
            zalsa.versions.get(first).unwrap().1,
            Version::Proof(_)
        ));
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
                .enumerate()
                .map(|(i, e)| (VersionId(state.base + i as u32), e.key))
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
            let publication = ordinary.header().revisions.publication().unwrap();
            assert_eq!(publication.selected, selected);
            assert_eq!(publication.decision(), a2);
        }
        input.set_late(&mut db).to(2);
        let zalsa = db.zalsa();
        let raw = (&db as &dyn Database).into();
        assert!(zalsa.versions.verify(raw, zalsa, b2));
        assert!(!zalsa.versions.verify(raw, zalsa, a2));
        assert_eq!(participant(&db, input), 2);
    }
}
