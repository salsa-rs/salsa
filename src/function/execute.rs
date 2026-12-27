use std::cell::RefCell;

use indexmap::map::Entry;

use crate::active_query::CompletedQuery;
use crate::cycle::{
    CycleHead, CycleHeads, CycleRecoveryStrategy, IterationStamp, ProvisionalStatus,
};
use crate::function::memo::{Memo, MemoHeader};
use crate::function::sync::ReleaseMode;
use crate::function::{ClaimGuard, Configuration, IngredientImpl, PeekResult};
use crate::hash::{FxHashSet, FxIndexMap, FxIndexSet};
use crate::plumbing::ZalsaLocal;
use crate::tracked_struct::Identity;
use crate::zalsa::{MemoIngredientIndex, Zalsa};
use crate::zalsa_local::{
    ActiveQueryGuard, MemoState, OriginAndExtra, OutputChanges, QueryEdge, QueryEdgeKind,
    QueryRevisions,
};
use crate::{Cancelled, Cycle, Id, tracing};
use crate::{DatabaseKeyIndex, Event, EventKind};

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    /// Executes the query function for the given `active_query`. Creates and stores
    /// a new memo with the result, backdated if possible. Once this completes,
    /// the query will have been popped off the active query stack.
    ///
    /// # Parameters
    ///
    /// * `db`, the database.
    /// * `active_query`, the active stack frame for the query to execute.
    /// * `opt_old_memo`, the older memo, if any existed. Used for backdating.
    ///
    /// # Returns
    /// The newly computed memo or `None` if this query is part of a larger cycle
    /// and `execute` blocked on a cycle head running on another thread. In this case,
    /// the memo is potentially outdated and needs to be refetched.
    #[inline(never)]
    pub(super) fn execute<'db>(
        &'db self,
        db: &'db C::DbView,
        mut claim_guard: ClaimGuard<'db>,
        opt_old_memo: Option<&'db Memo<C>>,
    ) -> Option<&'db Memo<C>> {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.execute_claimed(db, &mut claim_guard, opt_old_memo)
        }));
        let memo = match result {
            Ok(memo) => memo,
            Err(payload) => {
                let changes = claim_guard
                    .zalsa_local()
                    .take_output_changes(claim_guard.database_key_index());
                self.abort_attempt(
                    &claim_guard,
                    opt_old_memo,
                    changes,
                    payload.downcast_ref::<Cancelled>(),
                );
                claim_guard.zalsa_local().resume_panic(payload)
            }
        };
        claim_guard.complete(memo)
    }

    fn execute_claimed<'db>(
        &'db self,
        db: &'db C::DbView,
        claim_guard: &mut ClaimGuard<'db>,
        opt_old_memo: Option<&'db Memo<C>>,
    ) -> &'db Memo<C> {
        let database_key_index = claim_guard.database_key_index();
        let zalsa = claim_guard.zalsa();

        let id = database_key_index.key_index();
        let memo_ingredient_index = self.memo_ingredient_index(zalsa, id);

        crate::tracing::info!("{:?}: executing query", database_key_index);

        zalsa.event(&|| {
            Event::new(EventKind::WillExecute {
                database_key: database_key_index,
            })
        });

        let (new_value, mut completed_query) = match C::CYCLE_STRATEGY {
            CycleRecoveryStrategy::Panic => {
                let (new_value, active_query) = Self::execute_query(
                    db,
                    zalsa,
                    claim_guard.zalsa_local().push_query(database_key_index),
                    opt_old_memo.map(|memo| &memo.header),
                );

                // Ordinary queries don't need a cycle iteration stamp. Keeping the default avoids
                // allocating `QueryRevisionsExtra` after a revision-preserving cancellation.
                (new_value, active_query.pop(IterationStamp::default()))
            }
            CycleRecoveryStrategy::FallbackImmediate | CycleRecoveryStrategy::Fixpoint => {
                let _cancellation_guard =
                    DisableLocalCancellationGuard::new(claim_guard.zalsa_local());

                self.execute_maybe_iterate(db, opt_old_memo, claim_guard, memo_ingredient_index)
            }
        };

        let mut deferred = Vec::new();
        if let Some(old_memo) = opt_old_memo {
            let removed_stale = RefCell::new(Vec::new());
            let guard = CompletedOutputsGuard {
                zalsa_local: claim_guard.zalsa_local(),
                key: database_key_index,
                completed: &mut completed_query,
                deferred: &mut deferred,
                removed_stale: Some(&removed_stale),
            };
            // If the new value is equal to the old one, then it didn't
            // really change, even if some of its inputs have. So we can
            // "backdate" its `changed_at` revision to be the same as the
            // old value.
            self.backdate_if_appropriate(
                old_memo,
                database_key_index,
                &mut guard.completed.revisions,
                &new_value,
            );

            // Another entry into the same cycle can skip a branch of the abandoned run.
            // The skipped structs can still be borrowed until the next revision.
            if (old_memo.header.revisions.is_abandoned() || old_memo.value.is_none())
                && old_memo.header.verified_at.load() == zalsa.current_revision()
            {
                *guard.deferred = std::mem::take(&mut guard.completed.stale_tracked_structs);
            }

            // Diff the new outputs with the old, to discard any no-longer-emitted
            // outputs and update the tracked struct IDs for seeding the next revision.
            old_memo
                .header
                .diff_outputs(zalsa, database_key_index, guard.completed, |identity| {
                    removed_stale.borrow_mut().push(identity);
                });
            guard.disarm();
        }

        #[cfg(not(feature = "persistence"))]
        completed_query.revisions.discard_edges_if_never_change();

        let memo = self.insert_memo(
            zalsa,
            id,
            Memo::new(
                Some(new_value),
                zalsa.current_revision(),
                completed_query.revisions,
            ),
            memo_ingredient_index,
        );
        for (identity, id) in deferred {
            zalsa.defer_stale_output(
                database_key_index,
                DatabaseKeyIndex::new(identity.ingredient_index(), id),
            );
        }
        memo
    }

    /// A frame can already be popped when recovery, output reconciliation, or backdating
    /// unwinds. Keep the latest identity for each allocation the claim still owns.
    #[cold]
    fn abort_attempt(
        &self,
        claim: &ClaimGuard<'_>,
        old: Option<&Memo<C>>,
        changes: Option<OutputChanges>,
        reason: Option<&Cancelled>,
    ) {
        let non_panic_cancel = matches!(
            reason,
            Some(Cancelled::StackInversion | Cancelled::PendingWrite | Cancelled::Local)
        );
        let cyclic = C::CYCLE_STRATEGY != CycleRecoveryStrategy::Panic;
        if !cyclic && changes.is_none() {
            return;
        }
        let key = claim.database_key_index();
        let zalsa = claim.zalsa();
        #[cfg(feature = "persistence")]
        zalsa.note_interrupted_outputs();
        let slot = self.memo_slot(
            zalsa,
            key.key_index(),
            self.memo_ingredient_index(zalsa, key.key_index()),
        );
        let current = slot.get::<Memo<C>>();
        if non_panic_cancel
            && let Some(memo) = current
            && memo.header.verified_at.load() == zalsa.current_revision()
        {
            memo.header.abandon(key);
        }

        let mut ids = crate::hash::FxHashMap::default();
        let mut outputs = FxIndexSet::default();
        for memo in old.into_iter().chain(current) {
            ids.extend(memo.header.revisions.tracked_struct_ids().iter().copied());
            outputs.extend(memo.header.origin().edges().iter_outputs());
        }
        if let Some(changes) = changes {
            outputs.extend(changes.specified);
            for (identity, id) in changes.tracked {
                if let Some(id) = id {
                    ids.insert(identity, id);
                } else {
                    ids.remove(&identity);
                }
            }
        }
        let mut revisions = QueryRevisions::empty();
        revisions.origin_and_extra =
            OriginAndExtra::new(outputs.into_iter(), false, Default::default());
        revisions.retain_tracked_ids(ids.into_iter().collect());
        if cyclic && !non_panic_cancel {
            revisions = revisions.into_fixpoint_initial(
                key,
                IterationStamp::initial(zalsa.runtime().cancellation_count()),
            );
        } else {
            if revisions.tracked_struct_ids().is_empty()
                && revisions.origin().outputs().next().is_none()
                && (old.is_none()
                    || current.is_some_and(|memo| memo.header.revisions.is_abandoned()))
            {
                return;
            }
            revisions.state = MemoState::Abandoned.into();
        }
        self.insert_memo(
            zalsa,
            key.key_index(),
            Memo::new(None, zalsa.current_revision(), revisions),
            slot.index(),
        );
    }

    fn execute_maybe_iterate<'db>(
        &'db self,
        db: &'db C::DbView,
        opt_old_memo: Option<&'db Memo<C>>,
        claim_guard: &mut ClaimGuard<'db>,
        memo_ingredient_index: MemoIngredientIndex,
    ) -> (C::Output<'db>, CompletedQuery) {
        claim_guard.set_release_mode(ReleaseMode::Default);

        let database_key_index = claim_guard.database_key_index();
        let zalsa = claim_guard.zalsa();

        // Our provisional value from the previous iteration, when doing fixpoint iteration.
        // This is different from `opt_old_memo` which might be from a different revision.
        let mut last_provisional_memo_opt: Option<&Memo<C>> = None;

        let current_revision = zalsa.current_revision();
        let cancellation_count = zalsa.runtime().cancellation_count();
        let mut opt_old_memo = opt_old_memo;
        let mut iteration = IterationStamp::initial(cancellation_count);

        // An ordinary query doesn't memoize a cancelled execution. Match that behavior for
        // fixpoint queries: a memo from an abandoned cancellation epoch in this revision doesn't
        // seed the retry, while a memo from an older revision remains useful for backdating and
        // output bookkeeping. Cancellation counts are only comparable within a revision.
        if let Some(old_memo) = opt_old_memo
            && old_memo.header.verified_at.load() == current_revision
        {
            match old_memo.header.previous_iteration(
                database_key_index,
                cancellation_count,
                old_memo.value.is_some(),
            ) {
                Some(previous_iteration) => {
                    if previous_iteration.reuse_as_provisional {
                        last_provisional_memo_opt = Some(old_memo);
                    }

                    iteration = previous_iteration.iteration;
                }
                // Preserve output ownership when a fresh attempt replaces the abandoned value.
                None if old_memo.header.revisions.is_abandoned() || old_memo.value.is_none() => {}
                None => opt_old_memo = None,
            }
        }

        let active_query = claim_guard.zalsa_local().push_query(database_key_index);
        let (new_value, active_query) = Self::execute_query(
            db,
            zalsa,
            active_query,
            opt_old_memo.map(|memo| &memo.header),
        );

        // Most queries finish their first iteration without cycle heads. Pop directly
        // to avoid copying `CompletedQuery` into and out of `try_complete_query`'s result.
        // Later iterations must advance the stamp even if no cycle heads remain.
        let (new_value, completed_query) =
            if iteration.is_initial_iteration() && !active_query.has_cycle_heads() {
                (new_value, active_query.pop(IterationStamp::default()))
            } else {
                self.iterate(
                    db,
                    claim_guard,
                    memo_ingredient_index,
                    iteration,
                    last_provisional_memo_opt,
                    (new_value, active_query),
                )
            };

        tracing::debug!(
            "{database_key_index:?}: execute_maybe_iterate: result.revisions = {revisions:#?}",
            revisions = &completed_query.revisions
        );

        (new_value, completed_query)
    }

    // Keep the retry loop in a separate stack frame so nested queries don't all
    // reserve space for cycle recovery while executing their first iteration.
    #[cold]
    fn iterate<'db>(
        &'db self,
        db: &'db C::DbView,
        claim_guard: &mut ClaimGuard<'db>,
        memo_ingredient_index: MemoIngredientIndex,
        mut iteration: IterationStamp,
        mut last_provisional_memo_opt: Option<&'db Memo<C>>,
        mut execution: (C::Output<'db>, ActiveQueryGuard<'db>),
    ) -> (C::Output<'db>, CompletedQuery) {
        let database_key_index = claim_guard.database_key_index();
        let zalsa = claim_guard.zalsa();
        let id = database_key_index.key_index();
        let current_revision = zalsa.current_revision();

        loop {
            let (mut new_value, active_query) = execution;
            let (mut active_query, cycle_heads, outer_cycle, cycle_iteration) =
                match try_complete_query(zalsa, active_query, claim_guard, iteration) {
                    QueryExecutionOutcome::Completed(completed_query) => {
                        break (new_value, completed_query);
                    }
                    QueryExecutionOutcome::Participant {
                        active_query,
                        cycle_heads,
                        outer_cycle,
                    } => {
                        // For FallbackImmediate, use the fallback value instead of the computed value
                        // for all cycle participants. This ensures that the results don't depend on the query call order, see
                        // https://github.com/salsa-rs/salsa/pull/798#issuecomment-2812855285.
                        if C::CYCLE_STRATEGY == CycleRecoveryStrategy::FallbackImmediate {
                            new_value = C::cycle_initial(db, id, None, C::id_to_input(zalsa, id));
                        }

                        let completed_query = complete_cycle_participant(
                            active_query,
                            claim_guard,
                            cycle_heads,
                            outer_cycle,
                            iteration,
                        );

                        break (new_value, completed_query);
                    }
                    QueryExecutionOutcome::CycleHead {
                        active_query,
                        cycle_heads,
                        outer_cycle,
                        cycle_iteration,
                    } => (active_query, cycle_heads, outer_cycle, cycle_iteration),
                };

            // Get the last provisional value for this query so that we can compare it with the new value
            // to test if the cycle converged.
            let last_provisional_memo = last_provisional_memo_opt.unwrap_or_else(|| {
                // This is our first time around the loop; a provisional value must have been
                // inserted into the memo table when the cycle was hit, so let's pull our
                // initial provisional value from there.
                let memo = self
                    .get_memo_from_table_for(zalsa, id, memo_ingredient_index)
                    .unwrap_or_else(|| {
                        unreachable!(
                            "{database_key_index:#?} is a cycle head, \
                                        but no provisional memo found"
                        )
                    });

                debug_assert!(memo.header.may_be_provisional());
                memo
            });

            let last_provisional_value = last_provisional_memo.value();

            let last_provisional_value = last_provisional_value.expect(
                "`fetch_cold_cycle` should have inserted a provisional memo with Cycle::initial",
            );
            tracing::debug!(
                "{database_key_index:?}: execute: \
                I am a cycle head, comparing last provisional value with new value"
            );

            // For FallbackImmediate, the value always converges immediately (we use the
            // fallback directly). We still iterate if metadata hasn't converged.
            // For Fixpoint, ask the recovery function what value to use and check convergence.
            let value_converged = if C::CYCLE_STRATEGY == CycleRecoveryStrategy::FallbackImmediate {
                // Use the fallback value instead of the computed value.
                new_value = C::cycle_initial(db, id, None, C::id_to_input(zalsa, id));
                true
            } else {
                let cycle = Cycle {
                    head_ids: cycle_heads.ids(),
                    id,
                    iteration: cycle_iteration.iteration_as_u32(),
                };

                // Passing the previous result to recovery is an implicit read. Record it
                // here to preserve dependency order relative to body and recovery reads.
                active_query.report_previous_result_read(&last_provisional_memo.header.revisions);

                // We are in a cycle that hasn't converged; ask the user's
                // cycle-recovery function what to do (it may return the same value or a different one):
                new_value = C::recover_from_cycle(
                    db,
                    &cycle,
                    last_provisional_value,
                    new_value,
                    C::id_to_input(zalsa, id),
                );

                C::values_equal(&new_value, last_provisional_value)
            };

            let new_cycle_heads = active_query.take_cycle_heads();
            assert_no_new_cycle_heads(&cycle_heads, new_cycle_heads, database_key_index);

            let (completed_query, next_iteration) = try_complete_cycle_head(
                active_query,
                claim_guard,
                cycle_heads,
                &last_provisional_memo.header.revisions,
                outer_cycle,
                iteration,
                cycle_iteration,
                value_converged,
            );
            let Some(next_iteration) = next_iteration else {
                break (new_value, completed_query);
            };
            iteration = next_iteration;

            let new_memo = self.insert_memo(
                zalsa,
                id,
                Memo::new(Some(new_value), current_revision, completed_query.revisions),
                memo_ingredient_index,
            );

            last_provisional_memo_opt = Some(new_memo);

            let active_query = claim_guard.zalsa_local().push_query(database_key_index);
            // The next iteration may recreate tracked structs that were stale this time.
            // Seed their IDs so that we can reuse them or remove them on convergence.
            if !completed_query.stale_tracked_structs.is_empty() {
                active_query.seed_tracked_struct_ids(&completed_query.stale_tracked_structs);
                active_query.recheck_tracked_fields(None);
            }
            execution = Self::execute_query(db, zalsa, active_query, Some(&new_memo.header));
        }
    }

    #[inline]
    fn execute_query<'db>(
        db: &'db C::DbView,
        zalsa: &'db Zalsa,
        active_query: ActiveQueryGuard<'db>,
        opt_old_header: Option<&MemoHeader>,
    ) -> (C::Output<'db>, ActiveQueryGuard<'db>) {
        if let Some(old_header) = opt_old_header {
            old_header.seed_active_query(zalsa, &active_query);
        }

        let key = active_query.database_key_index;
        (
            C::execute(db, C::id_to_input(zalsa, key.key_index())),
            active_query,
        )
    }
}

struct PreviousIteration {
    iteration: IterationStamp,
    reuse_as_provisional: bool,
}

enum QueryExecutionOutcome<'db> {
    Completed(CompletedQuery),
    Participant {
        active_query: ActiveQueryGuard<'db>,
        cycle_heads: CycleHeads,
        outer_cycle: DatabaseKeyIndex,
    },
    CycleHead {
        active_query: ActiveQueryGuard<'db>,
        cycle_heads: CycleHeads,
        outer_cycle: Option<DatabaseKeyIndex>,
        cycle_iteration: IterationStamp,
    },
}

impl MemoHeader {
    fn previous_iteration(
        &self,
        database_key_index: DatabaseKeyIndex,
        cancellation_count: u8,
        has_value: bool,
    ) -> Option<PreviousIteration> {
        if self.revisions.is_abandoned()
            || self.revisions.iteration().cancellation_count() != cancellation_count
        {
            return None;
        }

        // The `DependencyGraph` locking propagates panics when another thread is blocked on a panicking query.
        // However, the locking doesn't handle the case where a thread fetches the result of a panicking
        // cycle head query **after** all locks were released. That's what we do here.
        // We could consider re-executing the entire cycle but:
        // a) It's tricky to ensure that all queries participating in the cycle will re-execute
        //    (we can't rely on `iteration` being updated for nested cycles because the nested cycles may have completed successfully).
        // b) It's guaranteed that this query will panic again anyway.
        // That's why we simply propagate the panic here. It simplifies our lives and it also avoids duplicate panic messages.
        if !has_value {
            tracing::warn!(
                "Propagating panic for cycle head that panicked in an earlier execution in that revision"
            );
            Cancelled::PropagatedPanic.throw();
        }

        Some(PreviousIteration {
            iteration: self.revisions.iteration(),
            // Only use the last provisional memo if it was a cycle head in the last iteration. This is to
            // force at least two executions.
            reuse_as_provisional: self.cycle_heads().contains(&database_key_index),
        })
    }

    fn seed_active_query(&self, zalsa: &Zalsa, active_query: &ActiveQueryGuard<'_>) {
        // If we already executed this query once, then use the tracked-struct ids from the
        // previous execution as the starting point for the new one.
        let retrying = self.revisions.is_abandoned()
            || self.revisions.iteration().cancellation_count()
                != zalsa.runtime().cancellation_count();
        active_query.seed_tracked_struct_ids(self.revisions.tracked_struct_ids());
        if retrying && !self.revisions.tracked_struct_ids().is_empty() {
            active_query.recheck_tracked_fields(
                (self.verified_at.load() == zalsa.current_revision()).then_some(&self.revisions),
            );
        }

        // Carry over outputs and revision metadata from a previous iteration so that
        // tracked structs owned by the query remain alive even if this iteration no
        // longer creates them. Inputs are recorded when the previous result is read.
        if self.may_be_provisional()
            && !retrying
            && self.verified_at.load() == zalsa.current_revision()
        {
            active_query.seed_iteration(&self.revisions);
        }
    }
}

fn try_complete_query<'db>(
    zalsa: &Zalsa,
    mut active_query: ActiveQueryGuard<'db>,
    claim_guard: &mut ClaimGuard<'db>,
    iteration: IterationStamp,
) -> QueryExecutionOutcome<'db> {
    let database_key_index = active_query.database_key_index;

    // Take the cycle heads to not-fight-rust's-borrow-checker.
    let mut cycle_heads = active_query.take_cycle_heads();

    if cycle_heads.is_empty() {
        // `execute_maybe_iterate` handles the initial iteration without cycle heads.
        // If a later iteration loses its heads, we still need to advance its stamp.
        debug_assert!(!iteration.is_initial_iteration());
        let iteration = iteration.increment_iteration().unwrap_or_else(|| {
            tracing::warn!("{database_key_index:?}: execute: too many cycle iterations");
            panic!("{database_key_index:?}: execute: too many cycle iterations")
        });

        return QueryExecutionOutcome::Completed(active_query.pop(iteration));
    }

    let (max_iteration, depends_on_self) = collect_all_cycle_heads(
        zalsa,
        claim_guard.zalsa_local(),
        &mut cycle_heads,
        database_key_index,
        iteration,
    );

    let outer_cycle = outer_cycle(
        zalsa,
        claim_guard.zalsa_local(),
        &cycle_heads,
        database_key_index,
    );

    // Did the new result we got depend on our own provisional value, in a cycle?
    // If not, return because this query is not a cycle head.
    if !depends_on_self {
        let Some(outer_cycle) = outer_cycle else {
            // The wait edge that made this a cycle was withdrawn during execution.
            claim_guard.zalsa_local().unwind_stack_inversion();
        };

        return QueryExecutionOutcome::Participant {
            active_query,
            cycle_heads,
            outer_cycle,
        };
    }

    // If this is the outermost cycle, use the maximum iteration count of all cycles.
    // This is important for when later iterations introduce new cycle heads (that then
    // become the outermost cycle). We want to ensure that the iteration count keeps increasing
    // for all queries or they won't be re-executed because `validate_same_iteration` would
    // pass when we go from 1 -> 0 and then increment by 1 to 1).
    let cycle_iteration = if outer_cycle.is_none() {
        max_iteration
    } else {
        // Otherwise keep the iteration count because outer cycles
        // already have a cycle head with this exact iteration count (and we don't allow
        // heads from different iterations).
        iteration
    };

    QueryExecutionOutcome::CycleHead {
        active_query,
        cycle_heads,
        outer_cycle,
        cycle_iteration,
    }
}

#[must_use]
struct DisableLocalCancellationGuard<'a> {
    zalsa_local: &'a ZalsaLocal,
    was_disabled: bool,
}

impl<'a> DisableLocalCancellationGuard<'a> {
    #[inline]
    fn new(zalsa_local: &'a ZalsaLocal) -> Self {
        Self {
            zalsa_local,
            was_disabled: zalsa_local.set_cancellation_disabled(true),
        }
    }
}

impl Drop for DisableLocalCancellationGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.zalsa_local
            .set_cancellation_disabled(self.was_disabled);
    }
}

/// Returns the key of any potential outer cycle head or `None` if there is no outer cycle.
///
/// That is, any query that's currently blocked on the result computed by this query (claiming it results in a cycle).
fn outer_cycle(
    zalsa: &Zalsa,
    zalsa_local: &ZalsaLocal,
    cycle_heads: &CycleHeads,
    current_key: DatabaseKeyIndex,
) -> Option<DatabaseKeyIndex> {
    // First, look for the outer most cycle head on the same thread.
    // Using the outer most over the inner most should reduce the need
    // for transitive transfers.
    if let Some(same_thread) = zalsa_local.with_query_stack(|stack| {
        stack
            .iter()
            .find(|active_query| {
                active_query.database_key_index != current_key
                    && cycle_heads.contains(&active_query.database_key_index)
            })
            .map(|active_query| active_query.database_key_index)
    }) {
        return Some(same_thread);
    }

    // Check for any outer cycle head running on a different thread.
    cycle_heads
        .iter_not_eq(current_key)
        .find(|head| {
            let function = zalsa
                .lookup_ingredient(head.database_key_index.ingredient_index())
                .as_function()
                .expect("cycle heads must be function ingredients");

            matches!(
                function.sync_table().peek_claim(
                    zalsa,
                    zalsa_local,
                    head.database_key_index.key_index(),
                ),
                PeekResult::Cycle
            )
        })
        .map(|head| head.database_key_index)
}

/// Ensure that we resolve the latest cycle heads from any provisional value this query depended on during execution.
///
/// ```txt
/// E -> C -> D -> B -> A -> B (cycle)
///                     -- A completes, heads = [B]
/// E -> C -> D -> B -> C (cycle)
///                  -> D (cycle)
///                -- B completes, heads = [B, C, D]
/// E -> C -> D -> E (cycle)
///           -- D completes, heads = [E, B, C, D]
/// E -> C
///      -- C completes, heads = [E, B, C, D]
/// E -> X -> A
///      -- X completes, heads = [B]
/// ```
///
/// Note how `X` only depends on `A`. It doesn't know that it's part of the outer cycle `X`.
/// An old implementation resolved the cycle heads 1-level deep but that's not enough, because
/// `X` then completes with `[B, C, D]` as it's heads. But `B`, `C`, and `D` are no longer on the stack
/// when `X` completes (which is the real outermost cycle). That's why we need to resolve all cycle heads
/// recursively, so that `X` completes with `[B, C, D, E]
fn collect_all_cycle_heads(
    zalsa: &Zalsa,
    local: &ZalsaLocal,
    cycle_heads: &mut CycleHeads,
    database_key_index: DatabaseKeyIndex,
    iteration: IterationStamp,
) -> (IterationStamp, bool) {
    fn collect_recursive(
        zalsa: &Zalsa,
        local: &ZalsaLocal,
        current_head: DatabaseKeyIndex,
        me: DatabaseKeyIndex,
        query_heads: &CycleHeads,
        missing_heads: &mut FxIndexMap<DatabaseKeyIndex, CycleHead>,
    ) -> (IterationStamp, bool) {
        if query_heads.has_abandoned_attempt() {
            local.unwind_stack_inversion();
        }
        if current_head == me {
            return (IterationStamp::default(), true);
        }

        let mut max_iteration = IterationStamp::default();
        let mut depends_on_self = false;

        let function = zalsa
            .lookup_ingredient(current_head.ingredient_index())
            .as_function()
            .expect("cycle heads must be function ingredients");

        let heads = match function
            .provisional_status(zalsa, current_head.key_index())
            .expect("cycle head memo must have been created during the execution")
        {
            ProvisionalStatus::Provisional { cycle_heads, .. } => cycle_heads,
            // The head's waiter could unwind and be retried while this participant ran.
            ProvisionalStatus::Abandoned | ProvisionalStatus::Final { .. } => {
                local.unwind_stack_inversion();
            }
            ProvisionalStatus::Poisoned {
                iteration,
                verified_at,
            } => {
                tracing::warn!(
                    "Propagating panic for poisoned cycle head {current_head:?} from {verified_at:?} at {iteration:?}"
                );
                Cancelled::PropagatedPanic.throw();
            }
        };

        for (head, known_head) in heads.left_join(query_heads) {
            if head.is_abandoned() {
                local.unwind_stack_inversion();
            }
            let iteration = head.iteration.load();
            max_iteration = max_iteration.max(iteration);

            if known_head.is_some() {
                continue;
            }

            let key = head.database_key_index;
            match missing_heads.entry(key) {
                Entry::Occupied(entry) => {
                    assert_eq!(
                        entry.get().iteration.load(),
                        iteration,
                        "different iterations for cycle head {key:?}"
                    );
                    continue;
                }
                Entry::Vacant(entry) => {
                    entry.insert(head.clone());
                }
            }

            let (nested_max_iteration, nested_depends_on_self) =
                collect_recursive(zalsa, local, key, me, query_heads, missing_heads);

            max_iteration = max_iteration.max(nested_max_iteration);
            depends_on_self |= nested_depends_on_self;
        }

        (max_iteration, depends_on_self)
    }

    let mut missing_heads = FxIndexMap::default();
    let mut max_iteration = iteration;
    let mut depends_on_self = false;
    for head in &*cycle_heads {
        let (recursive_max_iteration, recursive_depends_on_self) = collect_recursive(
            zalsa,
            local,
            head.database_key_index,
            database_key_index,
            cycle_heads,
            &mut missing_heads,
        );

        max_iteration = max_iteration.max(recursive_max_iteration);
        depends_on_self |= recursive_depends_on_self;
    }

    cycle_heads.extend_missing(missing_heads);

    (max_iteration, depends_on_self)
}

// Called when completing the query of a cycle head participating
// in an outer cycle head (which doesn't depend on itself).
fn complete_cycle_participant(
    active_query: ActiveQueryGuard,
    claim_guard: &mut ClaimGuard,
    cycle_heads: CycleHeads,
    outer_cycle: DatabaseKeyIndex,
    iteration: IterationStamp,
) -> CompletedQuery {
    // For as long as this query participates in any cycle, don't release its lock, instead
    // transfer it to an outer cycle head. This prevents any other thread
    // from claiming this query (all cycle heads are potential entry points to the same cycle),
    // which would result in them competing for the same locks (we want the locks to converge to a single cycle head).
    claim_guard.set_release_mode(ReleaseMode::TransferTo(outer_cycle));
    let zalsa = claim_guard.zalsa();

    let database_key_index = active_query.database_key_index;
    let iteration = iteration.increment_iteration().unwrap_or_else(|| {
        tracing::warn!("{database_key_index:?}: execute: too many cycle iterations");
        panic!("{database_key_index:?}: execute: too many cycle iterations")
    });

    let mut completed_query = complete_cycle_query(zalsa, active_query, iteration);

    completed_query
        .revisions
        .set_cycle_heads(cycle_heads, iteration);

    completed_query
}

/// Tries to complete the cycle head if it has converged.
///
/// Returns a new iteration stamp when the head needs to run again.
#[allow(clippy::too_many_arguments)]
fn try_complete_cycle_head(
    active_query: ActiveQueryGuard,
    claim_guard: &mut ClaimGuard,
    mut cycle_heads: CycleHeads,
    last_provisional_revisions: &QueryRevisions,
    outer_cycle: Option<DatabaseKeyIndex>,
    iteration: IterationStamp,
    max_iteration: IterationStamp,
    value_converged: bool,
) -> (CompletedQuery, Option<IterationStamp>) {
    let me = active_query.database_key_index;
    let zalsa = claim_guard.zalsa();

    let mut completed_query = complete_cycle_query(zalsa, active_query, iteration);
    let mut empty_deferred = Vec::new();
    let guard = CompletedOutputsGuard {
        zalsa_local: claim_guard.zalsa_local(),
        key: me,
        completed: &mut completed_query,
        deferred: &mut empty_deferred,
        removed_stale: None,
    };

    // It's important to force a re-execution of the cycle if `changed_at` or `durability` has changed
    // to ensure the reduced durability and changed propagates to all queries depending on this head.
    let metadata_converged = last_provisional_revisions.durability
        == guard.completed.revisions.durability
        && last_provisional_revisions.changed_at == guard.completed.revisions.changed_at
        && last_provisional_revisions.is_derived_untracked()
            == guard.completed.revisions.is_derived_untracked();

    if cycle_heads.has_abandoned_attempt() {
        claim_guard.zalsa_local().unwind_stack_inversion();
    }
    let this_converged = value_converged && metadata_converged;

    if let Some(outer_cycle) = outer_cycle {
        tracing::info!(
            "Detected nested cycle {me:?}, iterate it as part of the outer cycle {outer_cycle:?}"
        );

        guard
            .completed
            .revisions
            .set_cycle_heads(cycle_heads, max_iteration);
        // Store whether this cycle has converged, so that the outer cycle can check it.
        guard
            .completed
            .revisions
            .set_cycle_converged(this_converged);

        // Transfer ownership of this query to the outer cycle, so that it can claim it
        // and other threads don't compete for the same lock.
        claim_guard.set_release_mode(ReleaseMode::TransferTo(outer_cycle));

        guard.disarm();
        return (completed_query, None);
    }

    // This is the outermost cycle, drive the cycle forward:
    // ..test if all inner cycles have converged as well.
    let converged = this_converged
        && cycle_heads.iter_not_eq(me).all(|head| {
            let database_key_index = head.database_key_index;
            let function = zalsa
                .lookup_ingredient(database_key_index.ingredient_index())
                .as_function()
                .expect("cycle heads must be function ingredients");

            let converged = function
                .memo(zalsa, database_key_index.key_index())
                .is_none_or(|memo| memo.header().cycle_converged());

            if !converged {
                tracing::debug!("inner cycle {database_key_index:?} has not converged",);
            }

            converged
        });

    if converged {
        tracing::debug!(
            "{me:?}: execute: fixpoint iteration has a final value after {max_iteration:?} iterations",
            max_iteration = max_iteration.iteration()
        );

        // Set the nested cycles as verified. This is necessary because
        // `validate_provisional` doesn't follow cycle heads recursively (and the memos now depend on all cycle heads).
        for head in cycle_heads.iter_not_eq(me) {
            let function = zalsa
                .lookup_ingredient(head.database_key_index.ingredient_index())
                .as_function()
                .expect("cycle heads must be function ingredients");
            if let Some(memo) = function.memo(zalsa, head.database_key_index.key_index()) {
                if head.is_abandoned() || memo.header().revisions.is_abandoned() {
                    claim_guard.zalsa_local().unwind_stack_inversion();
                }
                memo.header().finalize_cycle_head();
            }
        }

        guard.completed.revisions.state = MemoState::Final.into();

        zalsa.event(&|| {
            Event::new(EventKind::DidFinalizeCycle {
                database_key: me,
                iteration: max_iteration.iteration(),
            })
        });

        guard.disarm();
        return (completed_query, None);
    }

    // The fixpoint iteration hasn't converged. Iterate again...
    let iteration = max_iteration.increment_iteration().unwrap_or_else(|| {
        tracing::warn!("{me:?}: execute: too many cycle iterations");
        panic!("{me:?}: execute: too many cycle iterations")
    });

    zalsa.event(&|| {
        Event::new(EventKind::WillIterateCycle {
            database_key: me,
            iteration: iteration.iteration(),
        })
    });

    tracing::info!(
        "{me:?}: execute: iterate again ({iteration:?})...",
        iteration = iteration.iteration()
    );

    // Update the iteration count of nested cycles.
    for head in cycle_heads.iter_not_eq(me) {
        let function = zalsa
            .lookup_ingredient(head.database_key_index.ingredient_index())
            .as_function()
            .expect("cycle heads must be function ingredients");
        if let Some(memo) = function.memo(zalsa, head.database_key_index.key_index()) {
            if head.is_abandoned() || memo.header().revisions.is_abandoned() {
                claim_guard.zalsa_local().unwind_stack_inversion();
            }
            memo.header()
                .set_cycle_iteration_count(head.database_key_index, iteration);
        }
    }

    debug_assert!(guard.completed.revisions.cycle_heads().is_empty());

    cycle_heads.update_iteration_count_mut(me, iteration);
    guard
        .completed
        .revisions
        .set_cycle_heads(cycle_heads, iteration);

    guard.disarm();
    (completed_query, Some(iteration))
}

/// Captures a popped [`CompletedQuery`]'s outputs if post-pop reconciliation,
/// backdating, or cycle finalization unwinds before [`IngredientImpl::insert_memo`].
struct CompletedOutputsGuard<'a> {
    zalsa_local: &'a ZalsaLocal,
    key: DatabaseKeyIndex,
    completed: &'a mut CompletedQuery,
    deferred: &'a mut Vec<(Identity, Id)>,
    removed_stale: Option<&'a RefCell<Vec<Identity>>>,
}

impl CompletedOutputsGuard<'_> {
    #[inline]
    fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for CompletedOutputsGuard<'_> {
    fn drop(&mut self) {
        let removed = self.removed_stale.map(RefCell::borrow);
        self.zalsa_local.record_unwound_completed_query(
            self.key,
            self.completed,
            self.deferred,
            removed.as_deref().map_or(&[], Vec::as_slice),
        );
    }
}

fn assert_no_new_cycle_heads(
    cycle_heads: &CycleHeads,
    new_cycle_heads: CycleHeads,
    me: DatabaseKeyIndex,
) {
    if let Some(head) = new_cycle_heads.difference(cycle_heads).next() {
        panic!(
            "Cycle recovery function for {me:?} introduced a cycle, depending on {:?}. This is not allowed.",
            head.database_key_index
        );
    }
}

thread_local! {
    /// Pool the `seen` and `flattened` sets for reuse on the same thread.
    ///
    /// Benchmarks showed that repeatedly allocating and regrowing those sets is expensive.
    static FLATTEN_MAPS: std::cell::Cell<Option<(FxIndexSet<QueryEdge>, FxHashSet<DatabaseKeyIndex>)>> = const { std::cell::Cell::new(None) };
}

pub(super) fn complete_cycle_query(
    zalsa: &Zalsa,
    active_query: ActiveQueryGuard<'_>,
    iteration: IterationStamp,
) -> CompletedQuery {
    let (mut flattened, mut seen) = FLATTEN_MAPS.take().unwrap_or_default();

    debug_assert!(flattened.is_empty());
    debug_assert!(seen.is_empty());

    #[cfg(feature = "accumulator")]
    let (zalsa_local, key) = (active_query.zalsa_local(), active_query.database_key_index);
    let detached_query = active_query.detach();
    flattened.reserve(detached_query.input_outputs().len());
    flatten_cycle_dependencies(
        zalsa,
        detached_query.input_outputs(),
        &mut flattened,
        &mut seen,
    );

    seen.clear();
    let completion = detached_query.pop_completion(iteration, true);
    let completed_query = completion.finish(&mut flattened);
    #[cfg(feature = "accumulator")]
    if !completed_query
        .revisions
        .accumulated_inputs
        .load()
        .is_empty()
    {
        zalsa_local.record_unwound_completed_query(key, &completed_query, &[], &[]);
        panic!(
            "Fixpoint iteration doesn't support accumulated values because it doesn't preserve the original query dependency tree."
        );
    }
    FLATTEN_MAPS.set(Some((flattened, seen)));
    completed_query
}

/// Flattens the dependencies of `head` so that `head`'s origin only depends on finalized queries,
/// or salsa structs (input, tracked, interned).
fn flatten_cycle_dependencies(
    zalsa: &Zalsa,
    direct_input_outputs: &[QueryEdge],
    flattened: &mut FxIndexSet<QueryEdge>,
    seen: &mut FxHashSet<DatabaseKeyIndex>,
) {
    // Don't insert the key of `head` here. This is important to ensure that we copy over the
    // dependencies from this memo in the previous iteration.
    // e.g. if we have `a2 -> b2 -> a1`, we need to copy over `a`'s dependencies from iteration 1.
    for edge in direct_input_outputs.iter().copied() {
        match edge.kind() {
            QueryEdgeKind::Input => {
                let input = edge.key();
                let ingredient = zalsa.lookup_ingredient(input.ingredient_index());
                ingredient.flatten_cycle_head_dependencies(
                    zalsa,
                    input.key_index(),
                    flattened,
                    seen,
                );
            }

            QueryEdgeKind::Output => {
                // Unlike `ingredient.collect_flattened_cycle_inputs`, carry over outputs
                // created by the query head because those are owned by this query.
                flattened.insert(edge);
            }
        }
    }
}
