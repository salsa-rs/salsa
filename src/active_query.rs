use std::{fmt, ops};

use hashbrown::{HashTable, hash_table::Entry};

use crate::Revision;
#[cfg(feature = "accumulator")]
use crate::accumulator::{
    Accumulator,
    accumulated_map::{AccumulatedMap, AtomicInputAccumulatedValues, InputAccumulatedValues},
};
use crate::hash::{FxIndexSet, hash};
use crate::key::DatabaseKeyIndex;
use crate::runtime::Stamp;
use crate::tracked_struct::IdentityMap;
use crate::zalsa_local::{
    MemoState, OriginAndExtra, QueryEdge, QueryRevisions, QueryRevisionsExtra,
};
use crate::{
    Id,
    cycle::{CycleHeads, IterationStamp},
};
use crate::{durability::Durability, tracked_struct::Identity};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum QueryMode {
    /// Normal executing tracked query; may create tracked structs and specify outputs.
    Query,
    /// Read-only scoped subtask frame; merges recorded reads and accumulators into its parent.
    ChildScope,
}

#[derive(Debug)]
pub(crate) struct ActiveQuery {
    /// What query is executing
    pub(crate) database_key_index: DatabaseKeyIndex,

    mode: QueryMode,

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
    input_outputs: QueryEdgeSet,

    /// True if there was an untracked read.
    untracked_read: bool,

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
        self.tracked_struct_ids.mark_all_active(active_tracked_ids);
    }

    pub(super) fn take_cycle_heads(&mut self) -> CycleHeads {
        std::mem::take(&mut self.cycle_heads)
    }

    pub(crate) fn cycle_heads(&self) -> &CycleHeads {
        &self.cycle_heads
    }

    pub(crate) fn detach_input_outputs(&mut self) -> DetachedInputOutputs {
        DetachedInputOutputs(std::mem::take(&mut self.input_outputs))
    }

    #[cold]
    pub(super) fn add_provisional_read(
        &mut self,
        input: DatabaseKeyIndex,
        revisions: &QueryRevisions,
    ) {
        self.add_read(input, revisions, revisions.cycle_heads());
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

    #[inline]
    pub(super) fn add_read_simple(
        &mut self,
        input: DatabaseKeyIndex,
        durability: Durability,
        revision: Revision,
    ) {
        self.add_changed_at(revision);

        if cfg!(feature = "persistence") || durability != Durability::NEVER_CHANGE {
            self.durability = self.durability.min(durability);
            self.input_outputs.insert(QueryEdge::input(input));
        }
    }

    #[inline]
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

    pub(super) fn stamp(&self) -> Stamp {
        Stamp {
            durability: self.durability,
            changed_at: self.changed_at,
        }
    }

    pub(crate) fn input_outputs(&self) -> &[QueryEdge] {
        &self.input_outputs.edges
    }

    pub(crate) fn is_child_scope(&self) -> bool {
        self.mode == QueryMode::ChildScope
    }

    pub(crate) fn merge_child(&mut self, child: ChildFrame) {
        let ChildFrame {
            durability,
            changed_at,
            input_outputs,
            untracked_read,
            #[cfg(feature = "accumulator")]
            accumulated,
            #[cfg(feature = "accumulator")]
            accumulated_inputs,
            cycle_heads,
        } = child;
        self.durability = self.durability.min(durability);
        self.changed_at = self.changed_at.max(changed_at);
        self.untracked_read |= untracked_read;
        self.input_outputs.extend(input_outputs);
        self.cycle_heads.extend(&cycle_heads);
        #[cfg(feature = "accumulator")]
        {
            if !accumulated.is_empty() {
                self.accumulated.extend_from(accumulated);
            }
            self.accumulated_inputs |= accumulated_inputs;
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
            mode: QueryMode::Query,
            durability: Durability::MAX,
            changed_at: Revision::start(),
            input_outputs: QueryEdgeSet::default(),
            untracked_read: false,
            tracked_struct_ids: Default::default(),
            cycle_heads: Default::default(),
            #[cfg(feature = "accumulator")]
            accumulated: Default::default(),
            #[cfg(feature = "accumulator")]
            accumulated_inputs: Default::default(),
        }
    }

    #[inline(always)]
    fn prepare_completion(
        &mut self,
        iteration: IterationStamp,
        force_extra: bool,
    ) -> QueryCompletion {
        let &mut Self {
            database_key_index: _,
            mode: _,
            durability,
            changed_at,
            input_outputs: _,
            untracked_read,
            ref mut tracked_struct_ids,
            ref mut cycle_heads,
            #[cfg(feature = "accumulator")]
            ref mut accumulated,
            #[cfg(feature = "accumulator")]
            accumulated_inputs,
        } = self;

        #[cfg(feature = "accumulator")]
        let accumulated_inputs = AtomicInputAccumulatedValues::new(accumulated_inputs);
        let state = if cycle_heads.is_empty() {
            MemoState::Final
        } else {
            MemoState::Provisional
        };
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
            state,
            stale_tracked_structs,
        }
    }

    pub(crate) fn clear(&mut self, #[cfg(feature = "accumulator")] discarded: &mut AccumulatedMap) {
        let Self {
            database_key_index: _,
            mode,
            durability: _,
            changed_at: _,
            input_outputs,
            untracked_read: _,
            tracked_struct_ids,
            cycle_heads,
            #[cfg(feature = "accumulator")]
            accumulated,
            #[cfg(feature = "accumulator")]
                accumulated_inputs: _,
        } = self;
        *mode = QueryMode::Query;
        input_outputs.clear();
        tracked_struct_ids.clear();
        *cycle_heads = Default::default();
        #[cfg(feature = "accumulator")]
        std::mem::swap(accumulated, discarded);
    }

    fn reset_for(&mut self, new_database_key_index: DatabaseKeyIndex) {
        let Self {
            database_key_index,
            mode,
            durability,
            changed_at,
            input_outputs,
            untracked_read,
            tracked_struct_ids,
            cycle_heads,
            #[cfg(feature = "accumulator")]
            accumulated,
            #[cfg(feature = "accumulator")]
            accumulated_inputs,
        } = self;
        *database_key_index = new_database_key_index;
        *mode = QueryMode::Query;
        *durability = Durability::MAX;
        *changed_at = Revision::start();
        *untracked_read = false;
        debug_assert!(
            input_outputs.is_empty(),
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

/// Ordered, deduplicated edges for one reusable query frame.
///
/// Many queries record only a few distinct edges. Scan those directly to
/// avoid hashing on every read. For larger queries, index the same vector
/// without caching a hash alongside each edge. This keeps the edges compact
/// when copying them into the memo in first-occurrence order.
#[derive(Debug, Default)]
struct QueryEdgeSet {
    edges: Vec<QueryEdge>,
    /// Empty up to `LINEAR_LIMIT`. Above it, contains every position in `edges`.
    index: HashTable<usize>,
}

impl QueryEdgeSet {
    const LINEAR_LIMIT: usize = 8;

    fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    fn insert(&mut self, edge: QueryEdge) -> bool {
        if self.edges.len() <= Self::LINEAR_LIMIT {
            if self.edges.contains(&edge) {
                return false;
            }
            self.edges.push(edge);
            if self.edges.len() > Self::LINEAR_LIMIT {
                self.build_index();
            }
            return true;
        }

        let Self { edges, index } = self;
        match index.entry(hash(&edge), |&i| edges[i] == edge, |&i| hash(&edges[i])) {
            Entry::Occupied(_) => false,
            Entry::Vacant(entry) => {
                let i = edges.len();
                edges.push(edge);
                entry.insert(i);
                true
            }
        }
    }

    fn build_index(&mut self) {
        debug_assert!(self.index.is_empty());
        let hash_at = |&i: &usize| hash(&self.edges[i]);
        self.index.reserve(self.edges.len(), hash_at);
        for (i, edge) in self.edges.iter().enumerate() {
            self.index.insert_unique(hash(edge), i, hash_at);
        }
    }

    fn drain(&mut self) -> std::vec::Drain<'_, QueryEdge> {
        // Only the hash table costs O(capacity) to clear. Keep the vector for reuse.
        if should_discard_table(self.edges.len(), self.index.capacity()) {
            self.index = HashTable::new();
        } else {
            self.index.clear();
        }
        self.edges.drain(..)
    }

    fn clear(&mut self) {
        drop(self.drain());
    }
}

impl Extend<QueryEdge> for QueryEdgeSet {
    fn extend<T: IntoIterator<Item = QueryEdge>>(&mut self, edges: T) {
        let edges = edges.into_iter();
        let (lower, _) = edges.size_hint();
        if lower != 0 {
            // Like IndexSet, allow for overlap with edges already in the set.
            let additional = if self.is_empty() {
                lower
            } else {
                lower.div_ceil(2)
            };
            self.edges.reserve(additional);
            // The hint counts duplicates too, so only reserve an existing index.
            if !self.index.is_empty() {
                self.index.reserve(additional, |&i| hash(&self.edges[i]));
            }
        }

        for edge in edges {
            self.insert(edge);
        }
    }
}

pub(crate) struct DetachedInputOutputs(QueryEdgeSet);

impl DetachedInputOutputs {
    pub(crate) fn input_outputs(&self) -> &[QueryEdge] {
        &self.0.edges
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
            self.grow(database_key_index);
        }
        self.len += 1;
    }

    // Only a new maximum query depth needs a fresh frame. Keep its initialization
    // out of the code generated for each tracked function.
    #[cold]
    fn grow(&mut self, database_key_index: DatabaseKeyIndex) {
        self.stack.push(ActiveQuery::new(database_key_index));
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
        completion.finish_edges(active_query.input_outputs.drain())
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
        let DetachedInputOutputs(mut reusable_frame_input_outputs) = detached_input_outputs;
        reusable_frame_input_outputs.clear();
        active_query.input_outputs = reusable_frame_input_outputs;
        completion
    }

    pub(crate) fn push_child_scope(&mut self, parent_key: DatabaseKeyIndex, parent_stamp: Stamp) {
        self.push_new_query(parent_key);
        let frame = self.last_mut().expect("just pushed");
        frame.mode = QueryMode::ChildScope;
        frame.durability = parent_stamp.durability;
        frame.changed_at = parent_stamp.changed_at;
    }

    pub(crate) fn pop_child_scope(
        &mut self,
        parent_key: DatabaseKeyIndex,
        #[cfg(debug_assertions)] push_len: usize,
    ) -> ChildFrame {
        let active_query = self.pop_active_query(
            parent_key,
            #[cfg(debug_assertions)]
            push_len,
        );
        debug_assert!(active_query.is_child_scope());
        debug_assert!(active_query.tracked_struct_ids.is_empty());
        active_query.mode = QueryMode::Query;
        ChildFrame {
            durability: active_query.durability,
            changed_at: active_query.changed_at,
            input_outputs: active_query.input_outputs.drain().collect(),
            untracked_read: active_query.untracked_read,
            #[cfg(feature = "accumulator")]
            accumulated: std::mem::take(&mut active_query.accumulated),
            #[cfg(feature = "accumulator")]
            accumulated_inputs: std::mem::take(&mut active_query.accumulated_inputs),
            cycle_heads: std::mem::take(&mut active_query.cycle_heads),
        }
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
    state: MemoState,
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
        let completed = self.finish_edges(input_outputs.iter().copied());
        clear_input_outputs(input_outputs);
        completed
    }

    fn finish_edges(self, edges: impl ExactSizeIterator<Item = QueryEdge>) -> CompletedQuery {
        let origin_and_extra = OriginAndExtra::new(edges, self.untracked_read, self.extra);
        CompletedQuery {
            revisions: QueryRevisions {
                changed_at: self.changed_at,
                durability: self.durability,
                origin_and_extra,
                #[cfg(feature = "accumulator")]
                accumulated_inputs: self.accumulated_inputs,
                state: self.state.into(),
            },
            stale_tracked_structs: self.stale_tracked_structs,
        }
    }
}

fn should_discard_table(len: usize, capacity: usize) -> bool {
    // Clearing a nonempty hash table resets its control bytes in O(capacity). One large
    // query can leave thousands of small queries paying for the same oversized table.
    // The 16K floor avoids reallocating ordinary sets as query sizes fluctuate.
    const MIN_DISCARD_CAPACITY: usize = 16_384;

    // Consecutive cycle participants often have similarly large dependency sets.
    // Keep the allocation until a query uses less than half of it, allowing for
    // the spare capacity left when the table doubles in size.
    capacity >= MIN_DISCARD_CAPACITY && len < capacity.div_ceil(2)
}

/// Clears the thread-local set of flattened cycle dependencies.
fn clear_input_outputs(edges: &mut FxIndexSet<QueryEdge>) {
    if should_discard_table(edges.len(), edges.capacity()) {
        *edges = FxIndexSet::default();
    } else {
        edges.clear();
    }
}

/// Dependencies and accumulated outputs captured by a scoped child subtask.
pub(crate) struct ChildFrame {
    durability: Durability,
    changed_at: Revision,
    input_outputs: Box<[QueryEdge]>,
    untracked_read: bool,
    #[cfg(feature = "accumulator")]
    accumulated: AccumulatedMap,
    #[cfg(feature = "accumulator")]
    accumulated_inputs: InputAccumulatedValues,
    cycle_heads: CycleHeads,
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

#[cfg(test)]
mod tests {
    use super::{QueryEdgeSet, should_discard_table};
    use crate::zalsa_local::QueryEdge;
    use crate::{DatabaseKeyIndex, Id, IngredientIndex};

    #[test]
    fn edge_order_and_uniqueness_survive_indexing_and_reuse() {
        let key = |id| DatabaseKeyIndex::new(IngredientIndex::new(0), id);
        let first = Id::from_bits(1);
        let mut edges: Vec<_> = (1..=64)
            .map(|i| QueryEdge::input(key(Id::from_bits(i))))
            .collect();
        edges.insert(QueryEdgeSet::LINEAR_LIMIT, QueryEdge::output(key(first)));
        // Generations compare differently but have the same hash.
        edges.push(QueryEdge::input(key(first.with_generation(1))));

        let mut set = QueryEdgeSet::default();
        for (i, &edge) in edges.iter().enumerate() {
            assert!(set.insert(edge));
            assert!(!set.insert(edge));
            assert!(!set.insert(edges[0]));
            assert_eq!(set.index.is_empty(), i < QueryEdgeSet::LINEAR_LIMIT);
        }
        assert_eq!(set.edges, edges);

        let mut drain = set.drain();
        assert_eq!(drain.next(), Some(edges[0]));
        assert_eq!(drain.len(), edges.len() - 1);
        drop(drain);
        assert!(set.is_empty());

        edges.reverse();
        set.extend(edges.iter().copied());
        set.extend(edges.iter().copied());
        assert!(set.drain().eq(edges));
    }

    #[test]
    fn a_small_query_after_a_large_one_discards_only_the_index() {
        const LARGE_QUERY_LEN: usize = 16_384;

        // Start with the buffers a large query leaves after draining. Inserting
        // all 16K edges just to grow the index takes several minutes under Miri.
        let mut set = QueryEdgeSet {
            edges: Vec::with_capacity(LARGE_QUERY_LEN),
            index: hashbrown::HashTable::with_capacity(LARGE_QUERY_LEN),
        };
        assert!(!should_discard_table(LARGE_QUERY_LEN, set.index.capacity()));
        let capacity = set.edges.capacity();

        let key = DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_index(0));
        set.insert(QueryEdge::input(key));
        set.clear();
        assert_eq!(set.index.capacity(), 0);
        assert_eq!(set.edges.capacity(), capacity);
    }
}
