use crate::cycle::step::{FieldReads, ReadKind, Reads, Step};
use std::{fmt, ops};

use crate::Revision;
#[cfg(feature = "accumulator")]
use crate::accumulator::{
    Accumulator,
    accumulated_map::{AccumulatedMap, AtomicInputAccumulatedValues, InputAccumulatedValues},
};
use crate::hash::FxIndexSet;
use crate::key::DatabaseKeyIndex;
use crate::runtime::Stamp;
use crate::sync::atomic::AtomicBool;
use crate::tracked_struct::{Disambiguator, DisambiguatorMap, IdentityHash, IdentityMap};
use crate::zalsa_local::{OriginAndExtra, QueryEdge, QueryRevisions, QueryRevisionsExtra};
use crate::{
    Id,
    cycle::{CycleHeads, IterationStamp},
};
use crate::{durability::Durability, tracked_struct::Identity};

#[derive(Debug)]
pub(crate) struct ActiveQuery {
    /// What query is executing
    pub(crate) database_key_index: DatabaseKeyIndex,

    /// Minimum durability of inputs observed so far.
    durability: Durability,

    /// Maximum revision of all inputs observed. If we observe an
    /// untracked read, this will be set to the most recent revision.
    changed_at: Revision,

    /// Inputs: Set of subqueries that were accessed thus far.
    /// Outputs: Tracks values written by this query. Could be...
    ///
    /// * invocations of `specify`
    /// * accumulators pushed to
    input_outputs: FxIndexSet<QueryEdge>,
    reads: Reads,
    fields: ProvisionalFields,
    cycle_outputs: CycleOutputs,

    /// True if there was an untracked read.
    untracked_read: bool,

    /// When new tracked structs are created, their data is hashed, and the resulting
    /// hash is added to this map. If it is not present, then the disambiguator is 0.
    /// Otherwise it is 1 more than the current value (which is incremented).
    ///
    /// This table starts empty as the query begins and is gradually populated.
    /// Note that if a query executes in 2 different revisions but creates the same
    /// set of tracked structs, they will get the same disambiguator values.
    disambiguator_map: DisambiguatorMap,

    /// Map from tracked struct keys (which include the hash + disambiguator) to their
    /// final id.
    tracked_struct_ids: IdentityMap,

    /// Stores the values accumulated to the given ingredient.
    /// The type of accumulated value is erased but known to the ingredient.
    #[cfg(feature = "accumulator")]
    accumulated: AccumulatedMap,

    /// [`InputAccumulatedValues::Empty`] if any input read during the query's execution
    /// has any accumulated values.
    #[cfg(feature = "accumulator")]
    accumulated_inputs: InputAccumulatedValues,

    /// Provisional cycle results that this query depends on.
    cycle_heads: CycleHeads,
}

#[derive(Debug, Default)]
struct ProvisionalFields {
    reads: FieldReads,
    local_fields: Option<(Id, ops::Range<crate::IngredientIndex>)>,
}
impl ProvisionalFields {
    fn local_field(&self, key: DatabaseKeyIndex) -> bool {
        self.local_fields.as_ref().is_some_and(|(id, fields)| {
            key.key_index() == *id && fields.contains(&key.ingredient_index())
        })
    }

    /// A projection of our own output has no independent inputs. Its
    /// value follows from the reads that produced the fields. Checking
    /// this here costs at most one comparison per field of the struct,
    /// since inputs are distinct and the first nonlocal input stops us.
    fn is_local_projection(&self, revisions: &crate::zalsa_local::QueryRevisions) -> bool {
        let crate::zalsa_local::QueryOriginRef::Derived(edges) = revisions.origin() else {
            return false;
        };
        self.local_fields.is_some()
            && revisions.executions().is_none()
            && revisions.tracked_struct_ids().is_empty()
            && edges.iter().all(|edge| {
                edge.kind() == crate::zalsa_local::QueryEdgeKind::Input
                    && self.local_field(edge.key())
            })
    }
}

/// How IDs from earlier cycle executions were seeded into this frame.
#[derive(Debug, PartialEq, Eq)]
enum CycleOutputs {
    None,
    /// Matching identities can reuse their IDs with updated fields.
    Reusable,
    /// Earlier rounds own these IDs. New structs get later disambiguators.
    Reserved,
}

impl ActiveQuery {
    pub(super) fn seed_tracked_struct_ids(&mut self, ids: &[(Identity, Id)], from_cycle: bool) {
        if from_cycle {
            self.cycle_outputs = CycleOutputs::Reusable;
        }
        self.tracked_struct_ids.seed(ids);
    }

    pub(super) fn seed_iteration(
        &mut self,
        durability: Durability,
        changed_at: Revision,
        edges: crate::zalsa_local::QueryEdges<'_>,
        untracked_read: bool,
        active_tracked_ids: &[(Identity, Id)],
    ) {
        assert!(self.input_outputs.is_empty());

        // Copy over outputs for `diff_outputs`. Inputs are recorded when the previous
        // result is read, as a direct versioned dependency.
        self.input_outputs.extend(edges.iter_outputs());
        self.durability = self.durability.min(durability);
        self.changed_at = self.changed_at.max(changed_at);
        self.untracked_read |= untracked_read;

        // Mark all tracked structs from the previous iteration as active and reserve
        // their identities so that newly created structs receive later disambiguators.
        self.tracked_struct_ids
            .mark_all_active(active_tracked_ids.iter().copied());
        self.disambiguator_map
            .seed(active_tracked_ids.iter().map(|(id, _)| id));
        if !active_tracked_ids.is_empty() {
            self.cycle_outputs = CycleOutputs::Reserved;
        }
    }

    pub(crate) fn tracked_output_stamp(&mut self, now: Revision) -> Stamp {
        let mut stamp = self.stamp();
        if self.cycle_outputs == CycleOutputs::Reserved || !self.cycle_heads.is_empty() {
            // A new solve may supply different provisional values or take
            // fewer rounds. With reserved identities, even an output created
            // before the back edge can be unique to this round. Replaying its
            // accessor could lock a slot its creator needs to update or discard.
            self.fields.reads = self.fields.reads.max(FieldReads::Exposed);
            // The seed can omit reads that lower durability in later rounds.
            stamp.durability = Durability::MIN;
            stamp.changed_at = now;
        } else if self.cycle_outputs == CycleOutputs::Reusable {
            // A previous round can have stored a different field value for
            // this identity even when the new inputs were all backdated.
            // update_fields stamps only the fields that actually change.
            stamp.changed_at = now;
        }
        stamp
    }

    pub(crate) fn record_local_fields(&mut self, identity: Identity, id: Id, count: usize) {
        if self.fields.reads != FieldReads::None {
            let ingredient = identity.ingredient_index();
            self.fields.local_fields =
                Some((id, ingredient.successor(0)..ingredient.successor(count)));
        }
    }

    pub(super) fn take_cycle_heads(&mut self) -> CycleHeads {
        std::mem::take(&mut self.cycle_heads)
    }

    pub(crate) fn cycle_heads(&self) -> &CycleHeads {
        &self.cycle_heads
    }

    pub(super) fn add_read(
        &mut self,
        projection: Option<&crate::zalsa::Zalsa>,
        input: DatabaseKeyIndex,
        revisions: &QueryRevisions,
        cycle_heads: &CycleHeads,
        kind: ReadKind,
    ) {
        let durability = revisions.effective_durability();
        self.durability = self.durability.min(durability);
        self.changed_at = self.changed_at.max(revisions.changed_at);

        #[cfg(feature = "accumulator")]
        let accumulated_inputs = revisions.accumulated_including_inputs();

        #[cfg(feature = "persistence")]
        let record_input = true;
        #[cfg(not(feature = "persistence"))]
        let record_input = durability != Durability::NEVER_CHANGE;
        #[cfg(feature = "accumulator")]
        let record_input = record_input || accumulated_inputs.is_any();

        if !cycle_heads.is_empty() {
            self.add_step_read(revisions, kind);
        } else if record_input {
            if self.fields.reads != FieldReads::None {
                // Keep the independent field if the call has just one.
                // A more complex call could lock a provisional output
                // before its creator updates or discards it.
                if let Some(field) = projection.and_then(|zalsa| revisions.sole_input_field(zalsa))
                {
                    self.input_outputs.insert(field);
                } else if projection.is_none() || !self.fields.is_local_projection(revisions) {
                    self.fields.reads = FieldReads::RequiresExecution;
                }
            } else {
                self.input_outputs.insert(QueryEdge::input(input));
            }
        }

        self.cycle_heads.extend(cycle_heads);
        #[cfg(feature = "accumulator")]
        {
            self.accumulated_inputs |= accumulated_inputs;
        }
    }

    pub(super) fn add_read_simple(
        &mut self,
        input: DatabaseKeyIndex,
        durability: Durability,
        revision: Revision,
    ) {
        self.durability = self.durability.min(durability);
        self.add_changed_at(revision);

        if self.fields.local_field(input) {
            return;
        }
        if cfg!(feature = "persistence") || durability != Durability::NEVER_CHANGE {
            self.input_outputs.insert(QueryEdge::input(input));
        }
    }

    pub(super) fn add_changed_at(&mut self, revision: Revision) {
        self.changed_at = self.changed_at.max(revision);
    }

    pub(super) fn add_untracked_read(&mut self, changed_at: Revision) {
        self.untracked_read = true;
        self.durability = Durability::MIN;
        self.changed_at = changed_at;
    }

    pub(super) fn add_previous_result_read(&mut self, previous: &QueryRevisions) {
        self.add_step_read(previous, ReadKind::Feedback);
        self.durability = self.durability.min(previous.durability);
        self.changed_at = self.changed_at.max(previous.changed_at);
        self.untracked_read |= previous.is_derived_untracked();
    }

    fn add_step_read(&mut self, revisions: &QueryRevisions, kind: ReadKind) {
        if let Some(run) = revisions.executions() {
            let step = &run.step;
            self.fields.reads = self.fields.reads.max(step.field_reads);
            self.reads.push(self.input_outputs.len(), step, kind);
            self.untracked_read |= step.untracked();
        } else {
            // A provisional specified value carries the inputs of its
            // assigning query, which is still active. It has no completed
            // step to link here, so require fresh execution after an edit.
            self.untracked_read = true;
        }
    }

    #[cfg(feature = "accumulator")]
    pub(super) fn accumulate(&mut self, index: crate::IngredientIndex, value: impl Accumulator) {
        self.accumulated.accumulate(index, value);
    }

    /// Adds a key to our list of outputs, returning whether it was newly inserted.
    pub(super) fn add_output(&mut self, key: DatabaseKeyIndex) -> bool {
        self.input_outputs.insert(QueryEdge::output(key))
    }

    /// True if the given key was output by this query.
    pub(super) fn disambiguate(&mut self, key: IdentityHash) -> Disambiguator {
        self.disambiguator_map.disambiguate(key)
    }

    pub(super) fn stamp(&self) -> Stamp {
        Stamp {
            durability: self.durability,
            changed_at: self.changed_at,
        }
    }

    pub(crate) fn tracked_struct_ids(&self) -> &IdentityMap {
        &self.tracked_struct_ids
    }

    pub(crate) fn tracked_struct_ids_mut(&mut self) -> &mut IdentityMap {
        &mut self.tracked_struct_ids
    }
}

impl ActiveQuery {
    fn new(database_key_index: DatabaseKeyIndex) -> Self {
        ActiveQuery {
            database_key_index,
            durability: Durability::MAX,
            changed_at: Revision::start(),
            input_outputs: FxIndexSet::default(),
            reads: Reads::default(),
            fields: ProvisionalFields::default(),
            cycle_outputs: CycleOutputs::None,
            untracked_read: false,
            disambiguator_map: Default::default(),
            tracked_struct_ids: Default::default(),
            cycle_heads: Default::default(),
            #[cfg(feature = "accumulator")]
            accumulated: Default::default(),
            #[cfg(feature = "accumulator")]
            accumulated_inputs: Default::default(),
        }
    }

    /// Build the completed query, leaving the frame and its edge set ready for reuse.
    pub(super) fn complete(
        &mut self,
        iteration: IterationStamp,
        cycle_query: bool,
    ) -> CompletedQuery {
        let &mut Self {
            database_key_index: _,
            durability,
            changed_at,
            ref mut input_outputs,
            ref mut reads,
            ref fields,
            cycle_outputs: _,
            untracked_read,
            ref mut disambiguator_map,
            ref mut tracked_struct_ids,
            ref mut cycle_heads,
            #[cfg(feature = "accumulator")]
            ref mut accumulated,
            #[cfg(feature = "accumulator")]
            accumulated_inputs,
        } = self;

        disambiguator_map.clear();

        #[cfg(feature = "accumulator")]
        let accumulated_inputs = AtomicInputAccumulatedValues::new(accumulated_inputs);
        let verified_final = cycle_heads.is_empty();
        let (active_tracked_structs, stale_tracked_structs) = tracked_struct_ids.drain();

        let extra = QueryRevisionsExtra::new(
            #[cfg(feature = "accumulator")]
            accumulated,
            active_tracked_structs,
            cycle_heads,
            iteration,
        );
        // `QueryEdge` is `Copy`, so copy the edges in their existing order, then clear the set.
        // This preserves the dependency order of `drain(..)` while using a plain slice iterator
        // and bypassing `drain`'s generic index-removal bookkeeping. For a full drain, that
        // bookkeeping clears the hash table; there are no remaining indices to rebuild.
        let edges = input_outputs.iter().copied();
        let origin_and_extra = if cycle_query
            || !verified_final
            || !reads.is_empty()
            || fields.reads == FieldReads::RequiresExecution
        {
            let direct = if untracked_read {
                OriginAndExtra::derived_untracked(edges, Default::default())
            } else {
                OriginAndExtra::derived(edges, Default::default())
            };
            let panic_only = !cycle_query && !verified_final;
            let step = Step::new(
                Some(self.database_key_index.key_index()),
                direct,
                std::mem::take(reads),
                durability,
                panic_only,
                fields.reads,
            );
            OriginAndExtra::from_step(step, extra)
        } else if untracked_read {
            OriginAndExtra::derived_untracked(edges, extra)
        } else {
            OriginAndExtra::derived(edges, extra)
        };
        clear_input_outputs(input_outputs);
        CompletedQuery {
            revisions: QueryRevisions {
                changed_at,
                durability,
                origin_and_extra,
                #[cfg(feature = "accumulator")]
                accumulated_inputs,
                verified_final: AtomicBool::new(verified_final),
            },
            stale_tracked_structs,
        }
    }

    pub(crate) fn clear(&mut self, #[cfg(feature = "accumulator")] discarded: &mut AccumulatedMap) {
        let Self {
            database_key_index: _,
            durability: _,
            changed_at: _,
            input_outputs,
            reads,
            fields: _,
            cycle_outputs: _,
            untracked_read: _,
            disambiguator_map,
            tracked_struct_ids,
            cycle_heads,
            #[cfg(feature = "accumulator")]
            accumulated,
            #[cfg(feature = "accumulator")]
                accumulated_inputs: _,
        } = self;
        clear_input_outputs(input_outputs);
        *reads = Reads::default();
        disambiguator_map.clear();
        tracked_struct_ids.clear();
        *cycle_heads = Default::default();
        #[cfg(feature = "accumulator")]
        std::mem::swap(accumulated, discarded);
    }

    fn reset_for(&mut self, new_database_key_index: DatabaseKeyIndex) {
        let Self {
            database_key_index,
            durability,
            changed_at,
            input_outputs,
            reads,
            fields: _,
            cycle_outputs: _,
            untracked_read,
            disambiguator_map,
            tracked_struct_ids,
            cycle_heads,
            #[cfg(feature = "accumulator")]
            accumulated,
            #[cfg(feature = "accumulator")]
            accumulated_inputs,
        } = self;
        *database_key_index = new_database_key_index;
        *durability = Durability::MAX;
        *changed_at = Revision::start();
        *untracked_read = false;
        self.fields = ProvisionalFields::default();
        self.cycle_outputs = CycleOutputs::None;
        debug_assert!(reads.is_empty());
        debug_assert!(
            input_outputs.is_empty(),
            "`ActiveQuery::clear` or `ActiveQuery::into_revisions` should've been called"
        );
        debug_assert!(
            disambiguator_map.is_empty(),
            "`ActiveQuery::clear` or `ActiveQuery::into_revisions` should've been called"
        );
        debug_assert!(
            tracked_struct_ids.is_empty(),
            "`ActiveQuery::clear` or `ActiveQuery::into_revisions` should've been called"
        );
        debug_assert!(
            cycle_heads.is_empty(),
            "`ActiveQuery::clear` or `ActiveQuery::into_revisions` should've been called"
        );
        #[cfg(feature = "accumulator")]
        {
            *accumulated_inputs = Default::default();
            debug_assert!(
                accumulated.is_empty(),
                "`ActiveQuery::clear` or `ActiveQuery::into_revisions` should've been called"
            );
        }
    }
}

#[derive(Default)]
pub(crate) struct QueryStack {
    stack: Vec<ActiveQuery>,
    len: usize,
}

impl std::fmt::Debug for QueryStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if f.alternate() {
            f.debug_list()
                .entries(self.stack.iter().map(|q| q.database_key_index))
                .finish()
        } else {
            f.debug_struct("QueryStack")
                .field("stack", &self.stack)
                .field("len", &self.len)
                .finish()
        }
    }
}

impl ops::Deref for QueryStack {
    type Target = [ActiveQuery];

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.stack[..self.len]
    }
}

impl QueryStack {
    #[inline]
    fn last_index(&self) -> usize {
        debug_assert!(self.len <= self.stack.len());
        // When len is zero, the index wraps to usize::MAX and the lookup
        // returns None even if the stack retains frames from earlier queries.
        self.len.wrapping_sub(1)
    }

    #[inline]
    pub(crate) fn last(&self) -> Option<&ActiveQuery> {
        self.stack.get(self.last_index())
    }

    #[inline]
    pub(crate) fn last_mut(&mut self) -> Option<&mut ActiveQuery> {
        let index = self.last_index();
        self.stack.get_mut(index)
    }

    pub(crate) fn push_new_query(&mut self, database_key_index: DatabaseKeyIndex) {
        if self.len < self.stack.len() {
            self.stack[self.len].reset_for(database_key_index);
        } else {
            self.stack.push(ActiveQuery::new(database_key_index));
        }
        self.len += 1;
    }

    #[cfg(debug_assertions)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn pop_active_query(
        &mut self,
        key: DatabaseKeyIndex,
        #[cfg(debug_assertions)] push_len: usize,
    ) -> &mut ActiveQuery {
        #[cfg(debug_assertions)]
        assert_eq!(push_len, self.len(), "unbalanced push/pop");
        debug_assert_ne!(self.len, 0, "too many pops");
        self.len -= 1;
        let active_query = &mut self.stack[self.len];
        debug_assert_eq!(active_query.database_key_index, key, "unbalanced push/pop");
        active_query
    }
}

/// Clears a frame's edges.
fn clear_input_outputs(edges: &mut FxIndexSet<QueryEdge>) {
    // Clearing a nonempty IndexSet resets hash control bytes in O(capacity). One large
    // query can leave thousands of small queries paying for the same oversized table.
    // The 16K floor avoids reallocating ordinary sets as query sizes fluctuate.
    const MIN_DISCARD_CAPACITY: usize = 16_384;

    // Consecutive cycle participants often have similarly large dependency sets.
    // Keep the allocation until a query uses less than half of it, allowing for
    // the spare capacity left when the table doubles in size.
    let capacity = edges.capacity();
    if capacity >= MIN_DISCARD_CAPACITY && edges.len() < capacity.div_ceil(2) {
        *edges = FxIndexSet::default();
    } else {
        edges.clear();
    }
}

/// The state of a completed query.
pub(crate) struct CompletedQuery {
    /// Inputs and outputs accumulated during query execution.
    pub(crate) revisions: QueryRevisions,

    /// The keys of any tracked structs that were created in a previous execution of the
    /// query but not the current one, and should be marked as stale.
    pub(crate) stale_tracked_structs: Vec<(Identity, Id)>,
}

struct CapturedQuery {
    database_key_index: DatabaseKeyIndex,
    durability: Durability,
    changed_at: Revision,
    cycle_heads: CycleHeads,
}

impl fmt::Debug for CapturedQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug_struct = f.debug_struct("CapturedQuery");
        debug_struct
            .field("database_key_index", &self.database_key_index)
            .field("durability", &self.durability)
            .field("changed_at", &self.changed_at);
        if !self.cycle_heads.is_empty() {
            debug_struct.field("cycle_heads", &self.cycle_heads);
        }
        debug_struct.finish()
    }
}

pub struct Backtrace(Box<[CapturedQuery]>);

impl Backtrace {
    pub fn capture() -> Option<Self> {
        crate::with_attached_database(|db| {
            db.zalsa_local().try_with_query_stack(|stack| {
                Backtrace(
                    stack
                        .iter()
                        .rev()
                        .map(|query| CapturedQuery {
                            database_key_index: query.database_key_index,
                            durability: query.durability,
                            changed_at: query.changed_at,
                            cycle_heads: query.cycle_heads.clone(),
                        })
                        .collect(),
                )
            })
        })?
    }
}

impl fmt::Debug for Backtrace {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(fmt, "Backtrace ")?;

        let mut dbg = fmt.debug_list();

        for frame in &self.0 {
            dbg.entry(&frame);
        }

        dbg.finish()
    }
}

impl fmt::Display for Backtrace {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(fmt, "query stacktrace:")?;
        let full = fmt.alternate();
        let indent = "             ";
        for (
            idx,
            &CapturedQuery {
                database_key_index,
                durability,
                changed_at,
                ref cycle_heads,
            },
        ) in self.0.iter().enumerate()
        {
            write!(fmt, "{idx:>4}: {database_key_index:?}")?;
            if full {
                write!(fmt, " -> ({changed_at:?}, {durability:#?}")?;
                write!(fmt, ")")?;
            }
            writeln!(fmt)?;
            crate::attach::with_attached_database(|db| {
                let ingredient = db
                    .zalsa()
                    .lookup_ingredient(database_key_index.ingredient_index());
                let loc = ingredient.location();
                writeln!(fmt, "{indent}at {}:{}", loc.file, loc.line)?;
                if !cycle_heads.is_empty() {
                    write!(fmt, "{indent}cycle heads: ")?;
                    for (idx, head) in cycle_heads.iter().enumerate() {
                        if idx != 0 {
                            write!(fmt, ", ")?;
                        }
                        write!(
                            fmt,
                            "{:?} -> iteration = {}",
                            head.database_key_index,
                            head.iteration.load().iteration()
                        )?;
                    }
                    writeln!(fmt)?;
                }
                Ok::<(), std::fmt::Error>(())
            })
            .transpose()?;
        }
        Ok(())
    }
}
