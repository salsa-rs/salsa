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

    /// Fetches whose logical dependency can denote a different execution by completion.
    iteration_reads: thin_vec::ThinVec<IterationRead>,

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

impl ActiveQuery {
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
        // result is read, either through dependency flattening or cycle recovery.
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
    }

    pub(super) fn take_cycle_heads(&mut self) -> CycleHeads {
        std::mem::take(&mut self.cycle_heads)
    }

    pub(crate) fn cycle_heads(&self) -> &CycleHeads {
        &self.cycle_heads
    }

    pub(crate) fn detach_input_outputs(&mut self) -> DetachedInputOutputs {
        DetachedInputOutputs {
            edges: std::mem::take(&mut self.input_outputs),
            reads: std::mem::take(&mut self.iteration_reads),
            untracked: self.untracked_read,
        }
    }

    pub(super) fn record_iteration(
        &mut self,
        key: DatabaseKeyIndex,
        source: Option<&crate::function::IterationMemo>,
    ) {
        if source.is_none() && !self.iteration_reads.iter().any(|read| read.key == key) {
            return;
        }
        let position = self.input_outputs.len();
        let new_edge = !self.input_outputs.contains(&QueryEdge::input(key));
        // A second read of the same immutable execution adds no dependency.
        if let Some(last) = self.iteration_reads.last()
            && last.key == key
            && let (Some(previous), Some(source)) = (&last.source, source)
            && std::sync::Arc::ptr_eq(previous, source)
        {
            return;
        }
        self.iteration_reads.push(IterationRead {
            key,
            position,
            new_edge,
            source: source.cloned(),
        });
    }

    pub(super) fn add_read(
        &mut self,
        input: DatabaseKeyIndex,
        revisions: &QueryRevisions,
        cycle_heads: &CycleHeads,
    ) {
        self.durability = self.durability.min(revisions.durability);
        self.changed_at = self.changed_at.max(revisions.changed_at);

        #[cfg(feature = "accumulator")]
        let accumulated_inputs = revisions.accumulated_including_inputs();

        #[cfg(feature = "persistence")]
        let record_input = true;
        #[cfg(not(feature = "persistence"))]
        let record_input =
            revisions.durability != Durability::NEVER_CHANGE || !cycle_heads.is_empty();
        #[cfg(feature = "accumulator")]
        let record_input = record_input || accumulated_inputs.is_any();

        if record_input {
            self.input_outputs.insert(QueryEdge::input(input));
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
        // The memo table still holds the previous result. Cycle completion flattens
        // this self-dependency before the new memo replaces it.
        self.input_outputs
            .insert(QueryEdge::input(self.database_key_index));
        self.durability = self.durability.min(previous.durability);
        self.changed_at = self.changed_at.max(previous.changed_at);
        self.untracked_read |= previous.is_derived_untracked();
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
            iteration_reads: Default::default(),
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

    #[inline]
    fn prepare_completion(
        &mut self,
        iteration: IterationStamp,
        force_extra: bool,
    ) -> QueryCompletion {
        let &mut Self {
            database_key_index: _,
            durability,
            changed_at,
            input_outputs: _,
            ref mut iteration_reads,
            untracked_read,
            ref mut disambiguator_map,
            ref mut tracked_struct_ids,
            ref mut cycle_heads,
            #[cfg(feature = "accumulator")]
            ref mut accumulated,
            #[cfg(feature = "accumulator")]
            accumulated_inputs,
        } = self;

        // Cycle completion detaches these reads before preparing the frame.
        // Keep releasing any leftover headers off the ordinary completion path.
        if !iteration_reads.is_empty() {
            clear_iteration_reads(iteration_reads);
        }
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
            force_extra,
        );
        QueryCompletion {
            changed_at,
            durability,
            untracked_read,
            extra,
            #[cfg(feature = "accumulator")]
            accumulated_inputs,
            verified_final,
            stale_tracked_structs,
        }
    }

    pub(crate) fn clear(&mut self, #[cfg(feature = "accumulator")] discarded: &mut AccumulatedMap) {
        let Self {
            database_key_index: _,
            durability: _,
            changed_at: _,
            input_outputs,
            iteration_reads,
            untracked_read: _,
            disambiguator_map,
            tracked_struct_ids,
            cycle_heads,
            #[cfg(feature = "accumulator")]
            accumulated,
            #[cfg(feature = "accumulator")]
                accumulated_inputs: _,
        } = self;
        iteration_reads.clear();
        clear_input_outputs(input_outputs);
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
            iteration_reads: _,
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

#[derive(Debug)]
pub(crate) struct IterationRead {
    // A repeated read of a logical key may return a different iteration. Position
    // the observation between the surrounding ordinary edges even in that case.
    pub(crate) key: DatabaseKeyIndex,
    pub(crate) position: usize,
    pub(crate) new_edge: bool,
    pub(crate) source: Option<crate::function::IterationMemo>,
}

pub(crate) struct DetachedInputOutputs {
    edges: FxIndexSet<QueryEdge>,
    pub(crate) reads: thin_vec::ThinVec<IterationRead>,
    untracked: bool,
}

impl DetachedInputOutputs {
    pub(crate) fn input_outputs(&self) -> &FxIndexSet<QueryEdge> {
        &self.edges
    }

    pub(crate) fn is_tracked(&self) -> bool {
        !self.untracked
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

    pub(crate) fn pop_into_revisions(
        &mut self,
        key: DatabaseKeyIndex,
        iteration: IterationStamp,
        #[cfg(debug_assertions)] push_len: usize,
    ) -> CompletedQuery {
        let active_query = self.pop_active_query(
            key,
            #[cfg(debug_assertions)]
            push_len,
        );
        let completion = active_query.prepare_completion(iteration, false);
        completion.finish(&mut active_query.input_outputs)
    }

    pub(crate) fn pop_detached_completion(
        &mut self,
        key: DatabaseKeyIndex,
        iteration: IterationStamp,
        detached_input_outputs: DetachedInputOutputs,
        force_extra: bool,
        #[cfg(debug_assertions)] push_len: usize,
    ) -> QueryCompletion {
        let active_query = self.pop_active_query(
            key,
            #[cfg(debug_assertions)]
            push_len,
        );
        let completion = active_query.prepare_completion(iteration, force_extra);
        let DetachedInputOutputs {
            edges: mut reusable_frame_input_outputs,
            mut reads,
            ..
        } = detached_input_outputs;
        reads.clear();
        active_query.iteration_reads = reads;
        clear_input_outputs(&mut reusable_frame_input_outputs);
        active_query.input_outputs = reusable_frame_input_outputs;
        completion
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

pub(crate) struct QueryCompletion {
    changed_at: Revision,
    durability: Durability,
    untracked_read: bool,
    extra: QueryRevisionsExtra,
    #[cfg(feature = "accumulator")]
    accumulated_inputs: AtomicInputAccumulatedValues,
    verified_final: bool,
    stale_tracked_structs: Vec<(Identity, Id)>,
}

impl QueryCompletion {
    /// Builds the [`CompletedQuery`] from the given edges, leaving `input_outputs` empty
    /// for reuse.
    pub(crate) fn finish(self, input_outputs: &mut FxIndexSet<QueryEdge>) -> CompletedQuery {
        // `QueryEdge` is `Copy`, so copy the edges in their existing order, then clear the set.
        // This preserves the dependency order of `drain(..)` while using a plain slice iterator
        // and bypassing `drain`'s generic index-removal bookkeeping. For a full drain, that
        // bookkeeping clears the hash table; there are no remaining indices to rebuild.
        let edges = input_outputs.iter().copied();
        let origin_and_extra = if self.untracked_read {
            OriginAndExtra::derived_untracked(edges, self.extra)
        } else {
            OriginAndExtra::derived(edges, self.extra)
        };
        clear_input_outputs(input_outputs);
        CompletedQuery {
            revisions: QueryRevisions {
                changed_at: self.changed_at,
                durability: self.durability,
                origin_and_extra,
                #[cfg(feature = "accumulator")]
                accumulated_inputs: self.accumulated_inputs,
                verified_final: AtomicBool::new(self.verified_final),
            },
            stale_tracked_structs: self.stale_tracked_structs,
        }
    }
}

#[cold]
fn clear_iteration_reads(reads: &mut thin_vec::ThinVec<IterationRead>) {
    reads.clear();
}

/// Clears a frame's edges or the thread-local set of flattened cycle dependencies.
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
