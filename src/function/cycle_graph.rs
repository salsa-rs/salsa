//! Direct dependencies of the members of a fixpoint computation.
//!
//! Each member owns its own reads, including the ones seen on the way to
//! convergence. Reading another provisional member links to that member's
//! history. This lets a reader that returns before the head finishes see the
//! reads that established the fixed point, too.
//!
//! A query's current memo owns the member. Links are weak because the graph
//! is cyclic. If an execution has been replaced and its history dropped,
//! verification fails conservatively. Histories can be extended only in
//! their creation revision; deep verification reads them in a later revision.

#[cfg(feature = "persistence")]
pub(crate) mod persistence;

use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use thin_vec::ThinVec;

use crate::database::RawDatabase;
use crate::hash::FxIndexSet;
use crate::revision::AtomicRevision;
use crate::sync::Mutex;
use crate::zalsa::Zalsa;
use crate::zalsa_local::{QueryEdge, QueryEdgeKind};
use crate::{DatabaseKeyIndex, Revision};

#[derive(Default, Debug)]
pub(crate) struct Pending {
    member: Option<Member>,
    links: Vec<(usize, Read, u32)>,
    panic_member: bool,
    pub(crate) has_provisional_fields: bool,
    // Only needed during this execution, to recognize projections of
    // the most recently created struct.
    pub(crate) local_fields: Option<(crate::Id, std::ops::Range<crate::IngredientIndex>)>,
}

impl Pending {
    pub(crate) fn local_field(&self, key: DatabaseKeyIndex) -> bool {
        self.local_fields.as_ref().is_some_and(|(id, fields)| {
            key.key_index() == *id && fields.contains(&key.ingredient_index())
        })
    }

    /// A projection of our own output has no independent inputs. Its
    /// value follows from the reads that produced the fields. Checking
    /// this here costs at most one comparison per field of the struct,
    /// since inputs are distinct and the first nonlocal input stops us.
    pub(crate) fn is_local_projection(
        &self,
        revisions: &crate::zalsa_local::QueryRevisions,
    ) -> bool {
        let crate::zalsa_local::QueryOriginRef::Derived(edges) = revisions.origin() else {
            return false;
        };
        self.local_fields.is_some()
            && revisions.cycle_member().is_none()
            && revisions.tracked_struct_ids().is_empty()
            && edges
                .iter()
                .all(|edge| edge.kind() == QueryEdgeKind::Input && self.local_field(edge.key()))
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.has_provisional_fields && self.member.is_none() && self.links.is_empty()
    }

    pub(crate) fn link(&mut self, index: usize, member: Option<&Member>, current: bool) {
        self.has_provisional_fields |=
            member.is_some_and(|m| m.record.has_provisional_fields.load(Ordering::Relaxed));
        self.panic_member |= member.is_some_and(Member::has_panic_member);
        let seq = if current {
            member.map_or(0, |m| m.sequence)
        } else {
            0
        };
        let read = match member {
            Some(member) => {
                if let Some((_, Read::Member(last, n), seen)) = self.links.last()
                    && *seen == seq
                    && last.as_ptr() == Arc::as_ptr(&member.record)
                    && *n == member.read_count
                {
                    return;
                }
                Read::Member(Arc::downgrade(&member.record), member.read_count)
            }
            None => Read::Untracked,
        };
        self.links.push((index, read, seq));
    }

    pub(crate) fn reuse(&mut self, member: &Member) {
        self.has_provisional_fields |= member.record.has_provisional_fields.load(Ordering::Relaxed);
        if self
            .member
            .as_ref()
            .is_none_or(|prev| !Arc::ptr_eq(&prev.record, &member.record))
        {
            self.member = Some(member.clone());
        }
    }

    pub(crate) fn finish(&mut self, edges: &mut FxIndexSet<QueryEdge>, untracked: bool) -> Member {
        let mut member = self.member.take().unwrap_or_default();
        self.local_fields = None;
        if std::mem::take(&mut self.has_provisional_fields) {
            member
                .record
                .has_provisional_fields
                .store(true, Ordering::Relaxed);
        }
        if std::mem::take(&mut self.panic_member) {
            member.mark_panic_member();
        }
        let mut state = member.record.pending.lock();
        state.seq = state
            .seq
            .checked_add(1)
            .expect("too many member executions");
        member.sequence = state.seq;
        state.children.clear();
        for (_, read, seq) in &self.links {
            if *seq != 0
                && let Read::Member(child, _) = read
                && child.as_ptr() != Arc::as_ptr(&member.record)
            {
                state.children.push(Publish::Member(child.clone(), *seq));
            }
        }
        let State {
            reads,
            index,
            children,
            ..
        } = &mut *state;
        debug_assert!(member.record.frozen.get().is_none());
        let previous_len = reads.len();
        let mut expected = 0;
        if previous_len == 0 {
            // Member links can be self-reads, which we discard below. Do not
            // allocate until we have at least one retained dependency.
            reads.reserve(edges.len());
        }
        let mut record = |read: Read| {
            if let Read::Member(target, _) = &read
                && target.as_ptr() == Arc::as_ptr(&member.record)
            {
                return;
            }

            if previous_len == 0 {
                reads.push(read);
            } else if reads.get(expected) == Some(&read) {
                expected += 1;
            } else if reads.len() < 16 {
                if let Some(i) = reads.iter().position(|v| *v == read) {
                    expected = i + 1;
                } else {
                    reads.push(read);
                }
            } else {
                let index = index.get_or_insert_with(|| {
                    let mut table = hashbrown::HashTable::with_capacity(reads.len());
                    for (i, current) in reads.iter().enumerate() {
                        table.insert_unique(crate::hash::hash(current), i, |&j| {
                            crate::hash::hash(&reads[j])
                        });
                    }
                    Box::new(table)
                });
                let hash = crate::hash::hash(&read);
                if let Some(&i) = index.find(hash, |&i| reads[i] == read) {
                    expected = i + 1;
                } else {
                    let i = reads.len();
                    reads.push(read);
                    index.insert_unique(hash, i, |&j| crate::hash::hash(&reads[j]));
                }
            }
        };
        if untracked {
            record(Read::Untracked);
        }
        let mut links = self.links.drain(..).peekable();
        let mut has_output = false;
        for (index, edge) in edges.iter().enumerate() {
            while let Some((_, link, _)) = links.next_if(|(at, _, _)| *at == index) {
                record(link);
            }
            record(Read::External(*edge));
            if edge.kind() == QueryEdgeKind::Output {
                children.push(Publish::Output(edge.key()));
                has_output = true;
            }
        }
        for (_, link, _) in links {
            record(link);
        }
        if !has_output {
            crate::active_query::clear_input_outputs(edges);
        }
        member.read_count = u32::try_from(reads.len()).expect("too many direct inputs");
        drop(state);
        member
    }
}

#[derive(Clone, Debug)]
enum Read {
    Member(Weak<Record>, u32),
    External(QueryEdge),
    Untracked,
}

impl PartialEq for Read {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Member(a, n), Self::Member(b, m)) => a.ptr_eq(b) && m == n,
            (Self::External(a), Self::External(b)) => a == b,
            (Self::Untracked, Self::Untracked) => true,
            _ => false,
        }
    }
}
impl Eq for Read {}
impl Hash for Read {
    fn hash<H: Hasher>(&self, h: &mut H) {
        match self {
            Self::Member(link, n) => (link.as_ptr(), n).hash(h),
            Self::External(key) => key.hash(h),
            Self::Untracked => 0u8.hash(h),
        }
    }
}

/// The final execution can publish child executions and specified values.
#[derive(Debug)]
enum Publish {
    Member(Weak<Record>, u32),
    Output(DatabaseKeyIndex),
}

#[derive(Debug, Default)]
struct State {
    root: Option<Weak<Record>>,
    verified_prefix: Option<(Revision, u32)>,
    seq: u32,
    children: ThinVec<Publish>,
    reads: Vec<Read>,
    // Build the index on the first out-of-order read of a large history.
    // Keep it until publication so adding one new input per round has
    // amortized constant cost.
    index: Option<Box<hashbrown::HashTable<usize>>>,
}

#[derive(Debug)]
struct Record {
    pending: Mutex<State>,
    published: AtomicU32,
    panic_member: AtomicBool,
    has_provisional_fields: AtomicBool,
    frozen: OnceLock<Box<[Read]>>,
    verified_at: AtomicRevision,
    failed_at: AtomicRevision,
}

impl Record {
    fn root_ptr(&self) -> *const Record {
        self.pending.lock().root.as_ref().map_or(self, Weak::as_ptr)
    }

    fn verified_prefix(&self, now: Revision) -> usize {
        match self.pending.lock().verified_prefix {
            Some((revision, len)) if revision == now => len as usize,
            _ => 0,
        }
    }

    fn mark_verified_prefix(&self, now: Revision, len: usize) {
        let mut state = self.pending.lock();
        let prefix = (now, u32::try_from(len).unwrap());
        state.verified_prefix = Some(state.verified_prefix.map_or(prefix, |old| old.max(prefix)));
    }

    fn reads(&self) -> &[Read] {
        if let Some(reads) = self.frozen.get() {
            return reads;
        }
        // Acquire the member lock before entering the initializer.
        // Under Shuttle, taking this lock can yield to a reader that
        // would then wait on the same uninstrumented OnceLock.
        let mut pending = self.pending.lock();
        self.frozen.get_or_init(|| {
            pending.index = None;
            std::mem::take(&mut pending.reads).into_iter().collect()
        })
    }
}

/// The view of a member returned by one execution.
#[derive(Debug, Clone, Default)]
pub(crate) struct Member {
    record: Arc<Record>,
    /// Provisional readers can depend on the reads recorded up to this point.
    read_count: u32,
    /// Publication must distinguish executions even if their read counts match.
    sequence: u32,
}

impl Default for Record {
    fn default() -> Self {
        Self {
            pending: Mutex::default(),
            published: AtomicU32::new(0),
            panic_member: AtomicBool::new(false),
            has_provisional_fields: AtomicBool::new(false),
            frozen: OnceLock::default(),
            verified_at: AtomicRevision::from(Revision::start()),
            failed_at: AtomicRevision::from(Revision::start()),
        }
    }
}

/// Keep one owning pointer and cursor per record, in discovery order.
/// The index only stores positions into this vector.
#[derive(Default)]
struct Visited {
    records: Vec<(Arc<Record>, usize)>,
    positions: hashbrown::HashTable<usize>,
}

impl Visited {
    fn find(&self, record: &Arc<Record>) -> Option<usize> {
        self.positions
            .find(crate::hash::hash(&Arc::as_ptr(record)), |&i| {
                Arc::ptr_eq(&self.records[i].0, record)
            })
            .copied()
    }

    fn insert(&mut self, record: Arc<Record>, now: Revision) -> usize {
        if let Some(index) = self.find(&record) {
            return index;
        }
        let index = self.records.len();
        self.positions
            .insert_unique(crate::hash::hash(&Arc::as_ptr(&record)), index, |&i| {
                crate::hash::hash(&Arc::as_ptr(&self.records[i].0))
            });
        let cursor = record.verified_prefix(now);
        self.records.push((record, cursor));
        index
    }
}

impl Member {
    pub(crate) fn mark_panic_member(&self) {
        self.record.panic_member.store(true, Ordering::Relaxed);
    }

    pub(crate) fn has_panic_member(&self) -> bool {
        self.record.panic_member.load(Ordering::Relaxed)
    }

    pub(crate) fn run_token(&self) -> RunToken {
        RunToken(
            self.record
                .pending
                .lock()
                .root
                .clone()
                .unwrap_or_else(|| Arc::downgrade(&self.record)),
        )
    }

    pub(crate) fn run_id(&self) -> usize {
        self.record.root_ptr().addr()
    }

    pub(crate) fn published(&self) -> bool {
        self.record.published.load(Ordering::Acquire) == self.sequence
    }

    /// Select the participants read by the converged execution. A branch
    /// can leave an earlier value in a memo slot. Its iteration number can
    /// coincide with a completed head that never read it. Compare the exact
    /// generation observed by the producer before marking a member final.
    pub(crate) fn publish(&self, zalsa: &Zalsa) {
        let children = {
            let mut state = self.record.pending.lock();
            if state.seq != self.sequence || self.published() {
                return;
            }
            state.index = None;
            state.root = None;
            self.record
                .published
                .store(self.sequence, Ordering::Release);
            std::mem::take(&mut state.children)
        };
        if children.is_empty() {
            return;
        }
        let root = Arc::downgrade(&self.record);
        let mut queue = children;
        let mut assignments = Vec::new();
        while let Some(target) = queue.pop() {
            let (target, seq) = match target {
                Publish::Member(child, seq) => (child, seq),
                Publish::Output(key) => {
                    assignments.push(key);
                    continue;
                }
            };
            let Some(record) = target.upgrade() else {
                continue;
            };
            let mut state = record.pending.lock();
            if state.seq != seq || record.published.load(Ordering::Acquire) == seq {
                continue;
            }
            state.index = None;
            // The reader can finish before the head observes a new input.
            // Include that input when verifying from the reader's memo.
            state.root = Some(root.clone());
            queue.extend(std::mem::take(&mut state.children));
            if self.has_panic_member() {
                record.panic_member.store(true, Ordering::Relaxed);
            }
            record.published.store(seq, Ordering::Release);
        }
        // An assignment has no execution of its own. Check its stamps
        // once all heads are published, while they identify this run.
        for key in assignments {
            super::maybe_changed_after::promote_assignment(zalsa, key);
        }
    }

    pub(crate) fn verify(
        &self,
        db: RawDatabase<'_>,
        zalsa: &Zalsa,
        previous: Revision,
        executor: DatabaseKeyIndex,
    ) -> bool {
        self.visit(zalsa.current_revision(), |edge, visited| {
            let key = edge.key();
            if edge.kind() == QueryEdgeKind::Output {
                key.mark_validated_output(zalsa, executor);
                return true;
            }
            if key == executor {
                return true;
            }
            let ingredient = zalsa.lookup_ingredient(key.ingredient_index());
            // Input slots stay live for the entire database lifetime. A field
            // has no producer to validate before comparing its write revision.
            if let Some(changed_at) = ingredient.input_field_changed_at(zalsa, key.key_index()) {
                return changed_at <= previous;
            }
            if !ready(key, zalsa) {
                return false;
            }
            // A participant can be read provisionally and later by its
            // ordinary key. If this traversal already includes its exact
            // history in the same run, the root will reach its final prefix.
            // Claiming the key again here can create a validation cycle.
            if visited.records.len() > 1
                && let Some(memo) = ingredient
                    .as_function()
                    .and_then(|f| f.memo(zalsa, key.key_index()))
                && let Some(member) = memo.header().revisions.cycle_member()
                && member.published()
                && memo.header().revisions.changed_at <= previous
                && visited.find(&member.record).is_some()
                && self.record.root_ptr() == member.record.root_ptr()
            {
                return true;
            }
            key.maybe_changed_after(db, zalsa, previous).is_unchanged()
        })
    }

    // Serialization can run before the end of the revision. Leave a
    // pending history open for further reads after saving the snapshot.
    fn snapshot(&self) -> std::borrow::Cow<'_, [Read]> {
        match self.record.frozen.get() {
            Some(reads) => reads.as_ref().into(),
            None => self.record.pending.lock().reads.clone().into(),
        }
    }

    /// A persistable query can depend on a non-persistable cycle member.
    /// Its ordinary origin can retain external reads and outputs. A missing
    /// link requires executing the query after the next relevant write.
    pub(crate) fn visit_for_serialization(&self, mut visit: impl FnMut(QueryEdge)) -> bool {
        let mut complete = self.record.pending.lock().root.is_none();
        for read in self.snapshot().iter() {
            match read {
                Read::External(edge) => visit(*edge),
                Read::Member(..) | Read::Untracked => complete = false,
            }
        }
        complete
    }

    fn visit(&self, now: Revision, visit: impl FnMut(QueryEdge, &Visited) -> bool) -> bool {
        if self.record.verified_at.load() == now {
            return true;
        }
        if self.record.failed_at.load() == now {
            return false;
        }

        // Each worker keeps its tentative results private until the complete
        // graph succeeds. No locks are held while following an edge.
        let mut visited = Visited::default();
        visited.insert(self.record.clone(), now);
        let root = self.record.pending.lock().root.as_ref().map(Weak::upgrade);
        if let Some(root) = root {
            let Some(root) = root else {
                return false;
            };
            if root.verified_at.load() != now {
                visited.insert(root, now);
            }
        }
        let result = Self::visit_graph(&mut visited, now, visit);
        // A prefix can have been explored in full before a late input
        // changes. Other members could otherwise repeat the same prefix
        // under each of their claims. On failure, conservatively
        // invalidate the histories whose reads we already examined.
        let root = self.record.root_ptr();
        for (record, cursor) in visited.records {
            if result {
                if cursor == record.reads().len() && record.root_ptr() == root {
                    record.verified_at.store(now);
                } else {
                    // A historical read can be shared by many participants.
                    // Reuse its checked prefix without certifying later reads.
                    record.mark_verified_prefix(now, cursor);
                }
            } else if cursor > 0 {
                record.failed_at.store(now);
            }
        }
        result
    }

    fn visit_graph(
        visited: &mut Visited,
        now: Revision,
        mut visit: impl FnMut(QueryEdge, &Visited) -> bool,
    ) -> bool {
        let mut stack = Vec::new();
        // Replay only the direct reads that had happened at a member when
        // its provisional result was observed. Traversing its whole suffix
        // here might visit an interned key before its creator is validated.
        // Only the requested member and its publishing head need full
        // histories. A suffix appended after a provisional read may
        // depend on the very query we are currently validating.
        let entries = visited.records.len();
        let mut called_head = false;
        for next in 0..entries {
            // The publishing head can use a tracked struct passed to
            // its original caller. It is safe to replay those reads
            // when a verified call also supplies the head's argument.
            if next != 0 && !called_head {
                return false;
            }
            stack.push((next, visited.records[next].0.reads().len()));
            while let Some(&(index, limit)) = stack.last() {
                let (record, cursor) = &mut visited.records[index];
                if *cursor >= limit {
                    stack.pop();
                    continue;
                }
                let Some(read) = record.reads().get(*cursor) else {
                    return false;
                };
                *cursor += 1;
                match read {
                    Read::Member(link, limit) => {
                        let limit = *limit as usize;
                        let Some(child) = link.upgrade() else {
                            return false;
                        };
                        if child.verified_at.load() == now {
                            continue;
                        }
                        if child.failed_at.load() == now {
                            return false;
                        }
                        let index = visited.insert(child, now);
                        called_head |= index == 1;
                        if visited.records[index].1 < limit {
                            stack.push((index, limit));
                        }
                    }
                    Read::External(edge) => {
                        // Output validation is the responsibility of the owner.
                        if (index == 0 || edge.kind() == QueryEdgeKind::Input)
                            && !visit(*edge, visited)
                        {
                            return false;
                        }
                    }
                    Read::Untracked => return false,
                }
            }
        }
        true
    }

    #[cfg(feature = "salsa_unstable")]
    pub(crate) fn allocation_size(&self) -> usize {
        std::mem::size_of::<Record>()
            + self.record.frozen.get().map_or_else(
                || self.record.pending.lock().reads.capacity() * std::mem::size_of::<Read>(),
                |reads| std::mem::size_of_val(&**reads),
            )
    }
}

fn ready(key: DatabaseKeyIndex, zalsa: &Zalsa) -> bool {
    let slot = zalsa.ingredient_index(key.key_index());
    slot == key.ingredient_index()
        || zalsa
            .lookup_ingredient(slot)
            .ready_for_validation(zalsa, key.key_index())
}

#[cfg(all(test, not(feature = "shuttle")))]
mod tests {
    use super::*;
    use crate::{Id, IngredientIndex};

    /// A shared seed can read many inputs before a later flag disables
    /// recursion for all its participants. In the new revision each
    /// participant's proof encounters the flag after the shared prefix.
    #[test]
    fn failed_proofs_examine_a_shared_prefix_once() {
        let now = Revision::start().next();
        let field = |i| {
            QueryEdge::input(DatabaseKeyIndex::new(
                IngredientIndex::new(0),
                Id::from_bits(i),
            ))
        };
        let seed = Member::default();
        seed.record
            .frozen
            .set(Box::new([Read::External(field(1))]))
            .unwrap();
        let mut checked = 0;
        for _ in 0..2 {
            let participant = Member::default();
            participant
                .record
                .frozen
                .set(Box::new([
                    Read::Member(Arc::downgrade(&seed.record), 1),
                    Read::External(field(2)),
                ]))
                .unwrap();
            assert!(!participant.visit(now, |read, _| {
                if read == field(1) {
                    checked += 1;
                    true
                } else {
                    false
                }
            }));
        }
        assert_eq!(checked, 1);
    }

    #[test]
    fn shared_prefixes_are_checked_once_as_the_requested_length_grows() {
        let now = Revision::start().next();
        let seed = Member::default();
        let edge = QueryEdge::input(DatabaseKeyIndex::new(
            IngredientIndex::new(0),
            Id::from_bits(1),
        ));
        let reads = std::iter::repeat_n(Read::External(edge), 128)
            .chain([Read::Untracked])
            .collect();
        seed.record.frozen.set(reads).unwrap();
        let mut checked = 0;
        for len in 1..=128 {
            let participant = Member::default();
            participant
                .record
                .frozen
                .set(Box::new([Read::Member(Arc::downgrade(&seed.record), len)]))
                .unwrap();
            assert!(participant.visit(now, |_, _| {
                checked += 1;
                true
            }));
            assert_eq!(checked, len);
        }
        // The untracked suffix is still dirty even after all those reads.
        assert!(!seed.visit(now, |_, _| true));
    }
}

/// Retains the identity of the allocation, not its dependency graph.
#[derive(Debug, Clone)]
pub(crate) struct RunToken(Weak<Record>);

impl RunToken {
    pub(crate) fn id(&self) -> usize {
        self.0.as_ptr().addr()
    }
}
