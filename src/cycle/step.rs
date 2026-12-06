//! Dependencies of a single execution inside a fixpoint computation.
//!
//! A read of a provisional value names the execution that produced the value. At
//! that point the execution has already completed (this includes cycle_initial).
//! Consequently, these links form a DAG even in a recursive query. They own only
//! dependency metadata, so replacing a memo can release its value as usual.

#[cfg(feature = "persistence")]
pub(crate) mod persistence;

use smallvec::SmallVec;
use std::fmt;
use std::sync::{Arc, OnceLock, Weak};

use crate::database::RawDatabase;
use crate::revision::AtomicRevision;
use crate::zalsa::Zalsa;
use crate::zalsa_local::{
    OriginAndExtra, QueryEdge, QueryEdgeIter, QueryEdgeKind, QueryOriginRef, ZalsaLocal,
};
use crate::{Durability, Revision};

/// Both kinds participate in verification. Only fresh executions
/// can be published as members of the final round.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReadKind {
    Current,
    Feedback,
}

#[derive(Default, Debug)]
pub(crate) struct Reads(SmallVec<[Read; 1]>);

impl Reads {
    pub(crate) fn push(&mut self, before: usize, step: &Arc<Step>, kind: ReadKind) {
        if self.0.last().is_some_and(|last| {
            Arc::ptr_eq(&last.step, step)
                && (last.kind == ReadKind::Current || kind == ReadKind::Feedback)
        }) {
            return;
        }
        self.0.push(Read {
            before: u32::try_from(before).unwrap(),
            kind,
            step: Arc::clone(step),
        });
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    // A common self-cycle reads the same external inputs in every round:
    // prefix, previous value, suffix. If the previous execution did the
    // same, both prefixes and both suffixes are consecutive duplicates
    // when walking the history. Skip that execution, retaining its own
    // feedback edge in the same position. Membership uses Current edges
    // only, so the skipped identity is irrelevant to publication.
    fn skip_duplicate_feedback(&mut self, origin: QueryOriginRef<'_>) {
        let [read] = self.0.as_mut_slice() else {
            return;
        };
        if read.kind != ReadKind::Feedback
            || !origin.edges().iter().eq(read.step.origin().edges().iter())
        {
            return;
        }
        match read.step.reads.0.as_slice() {
            [] => self.0.clear(),
            [previous] if previous.before == read.before && previous.kind == ReadKind::Feedback => {
                read.step = Arc::clone(&previous.step);
            }
            _ => {}
        }
    }
}

#[derive(Debug)]
struct Read {
    /// Number of direct edges preceding this read.
    before: u32,
    kind: ReadKind,
    step: Arc<Step>,
}

/// The execution that produced a memo and the converged execution that can
/// validate it. The memo keeps the root alive after promotion, so that the
/// steps themselves need only weak back pointers.
pub(crate) struct Executions {
    pub(crate) step: Arc<Step>,
    committed: OnceLock<Arc<Step>>,
}

impl Executions {
    pub(crate) fn new(step: Arc<Step>) -> Self {
        Self {
            step,
            committed: OnceLock::new(),
        }
    }

    pub(crate) fn promote_if_published(&self) -> bool {
        let Some(root) = self.step.published_root() else {
            return false;
        };
        self.committed.get_or_init(|| root);
        true
    }

    pub(crate) fn run_token(&self) -> RunToken {
        RunToken(
            self.step
                .committed
                .get()
                .cloned()
                .unwrap_or_else(|| Arc::downgrade(self.root())),
        )
    }

    pub(crate) fn run_id(&self) -> usize {
        // A participant can still be waiting for lazy promotion. After
        // deserialization only the memo's committed root is populated.
        self.step.committed.get().map_or_else(
            || Arc::as_ptr(self.root()).addr(),
            |root| root.as_ptr().addr(),
        )
    }

    pub(crate) fn root(&self) -> &Arc<Step> {
        self.committed.get().unwrap_or(&self.step)
    }

    pub(crate) fn verify(
        &self,
        db: RawDatabase<'_>,
        zalsa: &Zalsa,
        local: &ZalsaLocal,
        verified_at: Revision,
    ) -> bool {
        let root = self.root();
        if root.untracked() || root.field_reads == FieldReads::RequiresExecution {
            return false;
        }
        let mut seen = crate::hash::FxHashSet::default();
        let check = |edge: QueryEdge| {
            debug_assert!(matches!(edge.kind(), QueryEdgeKind::Input));
            let key = edge.key();
            let ingredient = zalsa.lookup_ingredient(key.ingredient_index());
            if let Some(changed_at) = ingredient.input_field_changed_at(zalsa, key.key_index()) {
                return changed_at <= verified_at;
            }
            // Other ingredients can execute queries or emit validation events.
            if !seen.insert(edge) {
                return true;
            }
            // Entering through another participant can reach a historical
            // query before the caller that interned its argument. Its memo
            // table is in a reusable slot. Re-execute from this entry to
            // establish the key's lifetime before accessing that table.
            let slot = zalsa.ingredient_index(key.key_index());
            if slot != key.ingredient_index()
                && !zalsa
                    .lookup_ingredient(slot)
                    .ready_for_validation(zalsa, key.key_index())
            {
                return false;
            }
            key.maybe_changed_after(db, zalsa, verified_at)
                .is_unchanged()
        };
        // Entering through a different member or under an active
        // caller can change which head owns the next round. A dirty
        // input executed here could leave participants stamped with
        // the validating head's seed before its body starts. Let the
        // current entry establish its heads when it executes.
        let defer = root.panic_only_member
            || !Arc::ptr_eq(root, &self.step)
            || local.with_query_stack(|stack| !stack.is_empty());
        let _history = local.verify_history(defer);
        root.verify(&self.step, zalsa.current_revision(), check)
    }
}

/// Whether this execution (or a provisional read it inherits) exposed
/// tracked fields derived from a seed. A pure projection adds no independent
/// inputs. Another query can both inspect the output and read other inputs,
/// so run its producer again before looking up the query.
#[derive(Debug, Default, Clone, Copy, PartialOrd, Ord, PartialEq, Eq)]
#[cfg_attr(feature = "persistence", derive(serde::Serialize, serde::Deserialize))]
pub(crate) enum FieldReads {
    #[default]
    None,
    Exposed,
    RequiresExecution,
}

pub(crate) struct Step {
    argument: Option<crate::Id>,
    committed: OnceLock<Weak<Step>>,
    origin: OriginAndExtra,
    reads: Reads,
    pub(crate) durability: Durability,
    verified_at: AtomicRevision,
    dirty_at: AtomicRevision,
    specifies: bool,
    panic_only_member: bool,
    pub(crate) field_reads: FieldReads,
}

impl fmt::Debug for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Step")
            .field("origin", &self.origin)
            .field("reads", &self.reads.0.len())
            .finish()
    }
}

impl Step {
    pub(crate) fn new(
        argument: Option<crate::Id>,
        origin: OriginAndExtra,
        mut reads: Reads,
        durability: Durability,
        panic_only_member: bool,
        field_reads: FieldReads,
    ) -> Arc<Self> {
        let panic_only_member =
            panic_only_member || reads.0.iter().any(|r| r.step.panic_only_member);
        let specifies = origin.origin().edges().iter_outputs().next().is_some()
            || reads.0.iter().any(|r| r.step.specifies);
        if !specifies {
            reads.skip_duplicate_feedback(origin.origin());
        }
        Arc::new(Self {
            argument,
            specifies,
            panic_only_member,
            field_reads,
            committed: OnceLock::new(),
            origin,
            reads,
            durability,
            verified_at: AtomicRevision::start(),
            dirty_at: AtomicRevision::start(),
        })
    }

    /// Publish exactly the executions that contributed to the converged
    /// round. Feedback edges point at earlier rounds and are relevant to
    /// verification, but cannot make the earlier value final.
    pub(crate) fn publish(self: &Arc<Self>, on_output: impl Fn(crate::DatabaseKeyIndex)) {
        let mut outputs = Vec::new();
        let root = Arc::downgrade(self);
        let mut queue = SmallVec::<[&Step; 8]>::new();
        queue.push(self);
        while let Some(step) = queue.pop() {
            if step.committed.get().is_some() || step.committed.set(root.clone()).is_err() {
                continue;
            }
            if step.specifies {
                outputs.extend(step.origin().outputs());
            }
            for read in &step.reads.0 {
                if read.kind == ReadKind::Current {
                    queue.push(&read.step);
                }
            }
        }
        // Assigned memos have no step of their own. Check their stamps
        // once all the participating heads have been published, before
        // another revision can advance their verification times.
        for output in outputs {
            on_output(output);
        }
    }

    pub(crate) fn published_root(&self) -> Option<Arc<Step>> {
        self.committed.get()?.upgrade()
    }

    pub(crate) fn origin(&self) -> QueryOriginRef<'_> {
        self.origin.origin()
    }

    pub(crate) fn untracked(&self) -> bool {
        matches!(self.origin(), QueryOriginRef::DerivedUntracked(_))
    }

    /// Visit the reads in their original execution order. An explicit stack
    /// bounds the native stack even for histories spanning many iterations.
    /// Cache success on immutable steps so that shared subgraphs are checked
    /// once across requests for different participants.
    fn verify(&self, own: &Self, now: Revision, mut check: impl FnMut(QueryEdge) -> bool) -> bool {
        if self.verified_at.load() == now {
            return true;
        }
        // Replaying a historical `specify` would make the current
        // assignment visible before we have checked the execution of
        // its owner. Leave it to a fresh execution to assign the value.
        if self.specifies || self.dirty_at.load() == now {
            return false;
        }
        // This member may have created an interned key before calling
        // the original head. Check its reads first, then the full run
        // (which can depend on inputs read after this member returned).
        let mut stack = Vec::new();
        stack.push(Frame::new(self));
        if !std::ptr::eq(own, self) && own.verified_at.load() != now {
            stack.push(Frame::new(own));
        }
        // A call made by this member can supply the publishing head's
        // argument. Without one its creator could still be stale.
        let supplies_argument = |step: &Step| {
            std::ptr::eq(step, self) || self.argument.is_some_and(|id| step.argument == Some(id))
        };
        let mut supplied = supplies_argument(own);
        while let Some(frame) = stack.last_mut() {
            if !supplied && std::ptr::eq(frame.step, self) {
                return false;
            }
            if let Some(read) = frame.next_read() {
                supplied |= supplies_argument(read);
                if read.verified_at.load() != now {
                    stack.push(Frame::new(read));
                }
            } else if let Some(edge) = frame.edges.next() {
                frame.index += 1;
                if !check(edge) {
                    self.dirty_at.store(now);
                    return false;
                }
            } else {
                frame.step.verified_at.store(now);
                stack.pop();
            }
        }
        true
    }
}

struct Frame<'a> {
    step: &'a Step,
    edges: QueryEdgeIter<'a>,
    index: usize,
    reads: &'a [Read],
}

impl<'a> Frame<'a> {
    fn new(step: &'a Step) -> Self {
        Self {
            step,
            edges: step.origin().edges().iter(),
            index: 0,
            reads: &step.reads.0,
        }
    }

    fn next_read(&mut self) -> Option<&'a Step> {
        let (read, tail) = self.reads.split_first()?;
        if read.before as usize == self.index {
            self.reads = tail;
            Some(&read.step)
        } else {
            None
        }
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        // The last public memo retaining a long history may release all its
        // ancestors. Avoid recursive drops along such a chain.
        let mut pending = std::mem::take(&mut self.reads.0);
        while let Some(read) = pending.pop() {
            if let Some(mut step) = Arc::into_inner(read.step) {
                pending.append(&mut step.reads.0);
            }
        }
    }
}

#[cfg(feature = "salsa_unstable")]
pub(crate) mod memory {
    use std::cell::RefCell;
    use std::sync::Arc;

    use super::{Read, Step};
    use crate::hash::FxHashSet;

    type Seen = FxHashSet<*const Step>;
    thread_local! {
        // Metadata for one database report is collected through heterogeneous
        // ingredient and memo vtables. Account shared allocations just once
        // across their calls, on the first memo that reaches them.
        static SEEN: RefCell<Option<Seen>> = const { RefCell::new(None) };
    }

    pub(crate) struct Report(Option<Seen>);

    impl Report {
        pub(crate) fn start() -> Self {
            Self(SEEN.replace(Some(Default::default())))
        }
    }

    impl Drop for Report {
        fn drop(&mut self) {
            SEEN.replace(self.0.take());
        }
    }

    pub(crate) fn size(root: &Arc<Step>) -> usize {
        SEEN.with_borrow_mut(|seen| {
            let mut fallback = Seen::default();
            let seen = seen.as_mut().unwrap_or(&mut fallback);
            let mut pending = smallvec::SmallVec::<[&Arc<Step>; 4]>::new();
            pending.push(root);
            let mut size = 0;
            while let Some(step) = pending.pop() {
                if !seen.insert(Arc::as_ptr(step)) {
                    continue;
                }
                size += size_of::<Step>() + 2 * size_of::<usize>() + step.origin.allocation_size();
                if step.reads.0.spilled() {
                    size += step.reads.0.capacity() * size_of::<Read>();
                }
                pending.extend(step.reads.0.iter().map(|r| &r.step));
            }
            size
        })
    }
}

/// Retains the identity of the allocation, not its dependency graph.
#[derive(Debug, Clone)]
pub(crate) struct RunToken(Weak<Step>);

impl RunToken {
    pub(crate) fn id(&self) -> usize {
        self.0.as_ptr().addr()
    }
}
