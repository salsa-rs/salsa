#[cfg(feature = "accumulator")]
use crate::accumulator::accumulated_map::InputAccumulatedValues;
use crate::active_query::CompletedQuery;
use crate::function::memo::Memo;
use crate::function::sync::{ClaimResult, Reentrancy};
use crate::function::{Configuration, IngredientImpl};
use crate::table::memo::MemoSlot;
use crate::tracked_struct::TrackedStructInDb;
use crate::zalsa::{Zalsa, ZalsaDatabase};
use crate::zalsa_local::{OriginAndExtra, QueryOriginRef, QueryRevisions};
use crate::{DatabaseKeyIndex, Id};

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    /// Specify the value for `key` *and* record that we did so.
    /// Used for explicit calls to `specify`, but not needed for pre-declared tracked struct fields.
    pub fn specify_and_record<'db>(&'db self, db: &'db C::DbView, key: Id, value: C::Output<'db>)
    where
        C::Input<'db>: TrackedStructInDb,
    {
        let (zalsa, zalsa_local) = db.zalsas();

        // `specify` only works if the key is a tracked struct created in the current query.
        //
        // The reason is this. We want to ensure that the same result is reached regardless of
        // the "path" that the user takes through the execution graph.
        // If you permit values to be specified from other queries, you can have a situation like this:
        // * Q0 creates the tracked struct T0
        // * Q1 specifies the value for F(T0)
        // * Q2 invokes F(T0)
        // * Q3 invokes Q1 and then Q2
        // * Q4 invokes Q2 and then Q1
        //
        // Now, if We invoke Q3 first, We get one result for Q2, but if We invoke Q4 first, We get a different value. That's no good.
        let input_key = <C::Input<'db>>::database_key_index(zalsa, key);
        let (active_query_key, current_deps, cycle_heads) = zalsa_local.specify_context(input_key);

        // Subtle: we treat the "input" to a set query as if it were
        // volatile.
        //
        // The idea is this. You have the current query C that
        // created the entity E, and it is setting the value F(E) of the function F.
        // When some other query R reads the field F(E), in order to have obtained
        // the entity E, it has to have executed the query C.
        //
        // This will have forced C to either:
        //
        // - not create E this time, in which case R shouldn't have it (some kind of leak has occurred)
        // - assign a value to F(E), in which case `verified_at` will be the current revision and `changed_at` will be updated appropriately
        // - NOT assign a value to F(E), in which case we need to re-execute the function (which typically panics).
        //
        // So, ruling out the case of a leak having occurred, that means that the reader R will either see:
        //
        // - a result that is verified in the current revision, because it was set, which will use the set value
        // - a result that is NOT verified and has untracked inputs, which will re-execute (and likely panic)

        let revision = zalsa.current_revision();
        let database_key_index = self.database_key_index(key);
        let slot = self.memo_slot(zalsa, key, self.memo_ingredient_index(zalsa, key));

        zalsa.unwind_if_revision_cancelled(zalsa_local);
        let mut claim_guard =
            match self
                .sync_table
                .try_claim(zalsa, zalsa_local, key, Reentrancy::Allow)
            {
                ClaimResult::Claimed(guard) => guard,
                ClaimResult::Running(_) | ClaimResult::Cycle { .. } => {
                    // The one-shot query is already running and therefore wins this revision.
                    return;
                }
            };

        // Re-read the memo after claiming the query so that no concurrent execution or
        // specification can replace it while we decide whether to keep or overwrite it.
        let private = zalsa.versions.private::<C>(database_key_index);
        let old_memo = private.as_ref().map(|r| r.memo).or_else(|| slot.get());

        if let Some(old_memo) = old_memo
            && old_memo.header.verified_at.load() == revision
            && old_memo.value().is_some()
        {
            // A value produced by another query wins this revision.
            let QueryOriginRef::Assigned(owner) = old_memo.header.origin() else {
                return;
            };
            debug_assert_eq!(owner, active_query_key);

            let first_assignment_in_execution = zalsa_local.add_output(database_key_index);
            // Outputs from a prior provisional iteration are seeded into the active query,
            // so they don't count as duplicate calls in this execution.
            if cycle_heads.is_empty() && private.is_none() && !first_assignment_in_execution {
                panic!("cannot call `specify` twice for the same key in one query execution");
            }
        }

        let is_provisional = !cycle_heads.is_empty();
        let mut completed_query = CompletedQuery {
            working: super::versions::Working {
                cycle_heads,
                ..Default::default()
            },
            revisions: QueryRevisions {
                changed_at: current_deps.changed_at,
                durability: current_deps.durability,
                origin_and_extra: OriginAndExtra::assigned(active_query_key),
                #[cfg(feature = "accumulator")]
                accumulated_inputs: Default::default(),
                state: Default::default(),
            },
            stale_tracked_structs: Vec::new(),
        };
        if let Some(old_memo) = old_memo {
            completed_query
                .stale_tracked_structs
                .extend_from_slice(old_memo.header.revisions.tracked_struct_ids());
            if !is_provisional && private.is_none() {
                self.backdate_if_appropriate(
                    old_memo,
                    database_key_index,
                    &mut completed_query.revisions,
                    &value,
                );
            }
            old_memo.header.diff_outputs(
                zalsa,
                database_key_index,
                &completed_query,
                is_provisional,
            );
        }

        let memo = Memo::new(Some(value), revision, completed_query.revisions);

        crate::tracing::debug!(
            "specify: about to add memo {:#?} for key {:?}",
            memo.tracing_debug(),
            key
        );
        if is_provisional {
            // The ordinary slot may contain a default with no dependencies.
            // Withdraw it so a read claims the staged assignment even when
            // the default would pass the durability check.
            if private.is_none()
                && let Some(old) = old_memo
            {
                old.header.revisions.invalidate();
            }
            claim_guard.set_release_mode(super::sync::ReleaseMode::TransferTo(active_query_key));
            zalsa
                .versions
                .stage(database_key_index, memo, completed_query.working);
        } else {
            self.insert_memo(&slot, memo);
        }

        // Record that the current query *specified* a value for this cell.
        zalsa_local.add_output(database_key_index);
    }
}

/// Marks the value at `database_key_index` as valid after its assigning `executor` is found green.
/// Re-executing a green executor would specify the same value again.
pub(super) fn validate_specified_value(
    zalsa: &Zalsa,
    executor: DatabaseKeyIndex,
    database_key_index: DatabaseKeyIndex,
    memo_slot: MemoSlot<'_>,
) {
    let Some(memo) = memo_slot.get_erased() else {
        return;
    };
    let header = memo.header();

    // If we are marking this as validated, it must be a value that was
    // assigned by `executor`.
    match header.origin() {
        QueryOriginRef::Assigned(by_query) => assert_eq!(by_query, executor),
        _ => panic!(
            "expected a query assigned by `{:?}`, not `{:?}`",
            executor,
            header.origin(),
        ),
    }

    header.mark_as_verified(zalsa, database_key_index);
    #[cfg(feature = "accumulator")]
    header
        .revisions
        .accumulated_inputs
        .store(InputAccumulatedValues::Empty);
}
