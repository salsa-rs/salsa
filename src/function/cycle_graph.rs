//! Direct dependencies of the members of a fixpoint computation.
//!
//! Each member owns its own reads, including the ones seen on the way to
//! convergence. Reading another provisional member links to that member's
//! history up to the read that produced its provisional value.
//!
//! A query's current memo owns the member. Links are weak because the graph
//! is cyclic. If an execution has been replaced and its history dropped,
//! verification fails conservatively. Histories can be extended only in
//! their creation revision; deep verification reads them in a later revision.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use crate::database::RawDatabase;
use crate::hash::FxIndexSet;
use crate::sync::Mutex;
use crate::zalsa::Zalsa;
use crate::zalsa_local::{QueryEdge, QueryEdgeKind};
use crate::{DatabaseKeyIndex, Revision};

#[derive(Default, Debug)]
pub(crate) struct Pending {
    member: Option<Member>,
    links: Vec<(usize, Read)>,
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

    pub(crate) fn link(&mut self, index: usize, member: Option<&Member>) {
        self.has_provisional_fields |=
            member.is_some_and(|m| m.record.has_provisional_fields.load(Ordering::Relaxed));
        let read = match member {
            Some(member) => {
                if let Some((_, Read::Member(last, n))) = self.links.last()
                    && last.as_ptr() == Arc::as_ptr(&member.record)
                    && *n == member.read_count
                {
                    return;
                }
                Read::Member(Arc::downgrade(&member.record), member.read_count)
            }
            None => Read::Untracked,
        };
        self.links.push((index, read));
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
        let mut state = member.record.pending.lock();
        let reads = &mut state.reads;
        debug_assert!(member.record.frozen.get().is_none());
        let previous_len = reads.len();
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

            if previous_len == 0 || !reads.contains(&read) {
                reads.push(read);
            }
        };
        if untracked {
            record(Read::Untracked);
        }
        let mut links = self.links.drain(..).peekable();
        let mut has_output = false;
        for (index, edge) in edges.iter().enumerate() {
            while let Some((_, link)) = links.next_if(|(at, _)| *at == index) {
                record(link);
            }
            record(Read::External(*edge));
            if edge.kind() == QueryEdgeKind::Output {
                has_output = true;
            }
        }
        for (_, link) in links {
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
#[derive(Debug, Default)]
struct State {
    reads: Vec<Read>,
}

#[derive(Debug, Default)]
struct Record {
    has_provisional_fields: AtomicBool,
    pending: Mutex<State>,
    frozen: OnceLock<Box<[Read]>>,
}

impl Record {
    fn reads(&self) -> &[Read] {
        if let Some(reads) = self.frozen.get() {
            return reads;
        }
        // Acquire the member lock before entering the initializer.
        // Under Shuttle, taking this lock can yield to a reader that
        // would then wait on the same uninstrumented OnceLock.
        let mut pending = self.pending.lock();
        self.frozen
            .get_or_init(|| std::mem::take(&mut pending.reads).into_iter().collect())
    }
}

/// The view of a member returned by one execution.
#[derive(Debug, Clone, Default)]
pub(crate) struct Member {
    record: Arc<Record>,
    /// Provisional readers can depend on the reads recorded up to this point.
    read_count: u32,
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

    fn insert(&mut self, record: Arc<Record>) -> usize {
        if let Some(index) = self.find(&record) {
            return index;
        }
        let index = self.records.len();
        self.positions
            .insert_unique(crate::hash::hash(&Arc::as_ptr(&record)), index, |&i| {
                crate::hash::hash(&Arc::as_ptr(&self.records[i].0))
            });
        self.records.push((record, 0));
        index
    }
}

impl Member {
    pub(crate) fn verify(
        &self,
        db: RawDatabase<'_>,
        zalsa: &Zalsa,
        previous: Revision,
        executor: DatabaseKeyIndex,
    ) -> bool {
        self.visit(|edge| {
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
        let mut complete = true;
        for read in self.snapshot().iter() {
            match read {
                Read::External(edge) => visit(*edge),
                Read::Member(..) | Read::Untracked => complete = false,
            }
        }
        complete
    }

    fn visit(&self, visit: impl FnMut(QueryEdge) -> bool) -> bool {
        let mut visited = Visited::default();
        visited.insert(self.record.clone());
        Self::visit_graph(&mut visited, visit)
    }

    fn visit_graph(visited: &mut Visited, mut visit: impl FnMut(QueryEdge) -> bool) -> bool {
        let mut stack = Vec::new();
        // Replay only the direct reads that had happened at a member when
        // its provisional result was observed. Traversing its whole suffix
        // here might visit an interned key before its creator is validated.
        stack.push((0, visited.records[0].0.reads().len()));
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
                    let index = visited.insert(child);
                    if visited.records[index].1 < limit {
                        stack.push((index, limit));
                    }
                }
                Read::External(edge) => {
                    // Output validation is the responsibility of the owner.
                    if (index == 0 || edge.kind() == QueryEdgeKind::Input) && !visit(*edge) {
                        return false;
                    }
                }
                Read::Untracked => return false,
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
