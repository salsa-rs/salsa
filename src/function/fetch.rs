use crate::cycle::step::ReadKind;
use crate::cycle::{CycleRecoveryStrategy, IterationStamp};
use crate::function::eviction::EvictionPolicy;
use crate::function::memo::Memo;
use crate::function::sync::ClaimResult;
use crate::function::{Configuration, IngredientImpl, Reentrancy};
use crate::table::memo::MemoSlot;
use crate::zalsa::{MemoIngredientIndex, Zalsa};
use crate::zalsa_local::ZalsaLocal;
use crate::{Cancelled, DatabaseKeyIndex, Id};

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    #[inline]
    pub fn fetch<'db>(
        &'db self,
        db: &'db C::DbView,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        id: Id,
    ) -> &'db C::Output<'db> {
        zalsa.unwind_if_revision_cancelled(zalsa_local);

        let database_key_index = self.database_key_index(id);

        #[cfg(feature = "detailed-trace")]
        let _span = crate::tracing::debug_span!("fetch", query = ?database_key_index).entered();

        let (memo, kind) = self.refresh_memo(db, zalsa, zalsa_local, id);

        // SAFETY: We just refreshed the memo so it is guaranteed to contain a value now.
        let memo_value = unsafe { memo.value().unwrap_unchecked() };

        self.eviction.record_use(id);

        // A specified value can replace a derived memo even if none
        // of its original inputs change.
        zalsa_local.report_tracked_read(
            (!C::IS_SPECIFIABLE).then_some(zalsa),
            database_key_index,
            &memo.header.revisions,
            memo.header.cycle_heads(),
            kind,
        );

        memo_value
    }

    #[inline(always)]
    pub(super) fn refresh_memo<'db>(
        &'db self,
        db: &'db C::DbView,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        id: Id,
    ) -> (&'db Memo<C>, ReadKind) {
        // Resolve the table once, but reload the pointer after acquiring the claim.
        // Keep retries out of the first probe so a hit can return directly.
        let slot = self.memo_slot(zalsa, id, self.memo_ingredient_index(zalsa, id));

        if let Some(memo) = self.fetch_hot(zalsa, zalsa_local, id, &slot) {
            return (memo, ReadKind::Current);
        }
        self.refresh_memo_cold(db, zalsa, zalsa_local, id, &slot)
    }

    fn refresh_memo_cold<'db>(
        &'db self,
        db: &'db C::DbView,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> (&'db Memo<C>, ReadKind) {
        loop {
            if let Some(memo) = self.fetch_cold(zalsa, zalsa_local, db, id, slot) {
                return memo;
            }

            // A different thread may have finished the query while we waited.
            if let Some(memo) = self.fetch_hot(zalsa, zalsa_local, id, slot) {
                return (memo, ReadKind::Current);
            }
        }
    }

    #[inline(always)]
    fn fetch_hot<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> Option<&'db Memo<C>> {
        let memo = slot.get::<Memo<C>>()?;

        memo.value.as_ref()?;

        let database_key_index = self.database_key_index(id);

        let can_shallow_update = memo.header.shallow_verify_memo(
            zalsa,
            database_key_index,
            #[cfg(feature = "detailed-trace")]
            true,
        );

        if can_shallow_update.yes()
            && !memo.header.may_be_provisional()
            && !zalsa_local.rebuilding_fallback(&memo.header.revisions)
        {
            memo.header
                .update_shallow(zalsa, database_key_index, can_shallow_update);

            Some(memo)
        } else {
            None
        }
    }

    fn fetch_cold<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        db: &'db C::DbView,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> Option<(&'db Memo<C>, ReadKind)> {
        let database_key_index = self.database_key_index(id);
        // Try to claim this query: if someone else has claimed it already, go back and start again.
        let claim_guard = match self
            .sync_table
            .try_claim(zalsa, zalsa_local, id, Reentrancy::Allow)
        {
            ClaimResult::Claimed(guard) => guard,
            ClaimResult::Running(blocked_on) => {
                let _ = blocked_on.block_on(zalsa);
                return None;
            }
            ClaimResult::Cycle { .. } => {
                return Some((
                    self.fetch_cold_cycle(
                        zalsa,
                        zalsa_local,
                        db,
                        id,
                        database_key_index,
                        slot.index(),
                    ),
                    ReadKind::Feedback,
                ));
            }
        };

        // Now that we've claimed the item, check again to see if there's a "hot" value.
        let opt_old_memo = slot.get::<Memo<C>>();

        if let Some(old_memo) = opt_old_memo
            && old_memo.value.is_some()
            && !zalsa_local.rebuilding_fallback(&old_memo.header.revisions)
            && old_memo.header.verify_memo(
                db.into(),
                &claim_guard,
                C::CYCLE_STRATEGY,
                #[cfg(feature = "detailed-trace")]
                true,
            )
        {
            if slot
                .get::<Memo<C>>()
                .is_some_and(|m| std::ptr::eq(m, old_memo))
            {
                return Some((old_memo, ReadKind::Current));
            }
            // A speculative recursive read displaced the validated memo.
            // Execute from the current provisional while holding the claim.
            return self
                .execute(db, claim_guard, slot.get())
                .map(|memo| (memo, ReadKind::Current));
        }

        self.execute(db, claim_guard, opt_old_memo)
            .map(|memo| (memo, ReadKind::Current))
    }

    #[cold]
    #[inline(never)]
    fn fetch_cold_cycle<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        db: &'db C::DbView,
        id: Id,
        database_key_index: DatabaseKeyIndex,
        memo_ingredient_index: MemoIngredientIndex,
    ) -> &'db Memo<C> {
        // no provisional value; create/insert/return initial provisional value
        match C::CYCLE_STRATEGY {
            CycleRecoveryStrategy::Panic => {
                let stack = zalsa_local.query_stack_keys();
                panic!(
                    "dependency graph cycle when querying {database_key_index:#?}, \
                set cycle_fn/cycle_initial to fixpoint iterate.\n\
                Query stack:\n{stack:#?}",
                );
            }
            CycleRecoveryStrategy::Fixpoint | CycleRecoveryStrategy::FallbackImmediate => {
                let cancellation_count = zalsa.runtime().cancellation_count();
                // check if there's a provisional value for this query
                // Note we don't `validate_may_be_provisional` the memo here as we want to reuse an
                // existing provisional memo if it exists
                let last_provisional_memo = self
                    .get_memo_from_table_for(zalsa, id, memo_ingredient_index)
                    .filter(|memo| {
                        memo.header.verified_at.load() == zalsa.current_revision()
                            && memo.header.may_be_provisional()
                            && memo.header.revisions.iteration().cancellation_count()
                                == cancellation_count
                    });
                if let Some(memo) = last_provisional_memo {
                    let revisions = &memo.header.revisions;
                    // Don't replace a poisoned memo from this execution with a new initial value.
                    if memo.value.is_none() {
                        Cancelled::PropagatedPanic.throw();
                    }

                    // An existing cycle head can reuse its memo directly. Otherwise, call
                    // `cycle_initial` below so the callback can introduce a cycle marker or
                    // choose to preserve the previous participant value.
                    if revisions.cycle_heads().contains(&database_key_index) {
                        revisions
                            .cycle_heads()
                            .remove_all_except(database_key_index);

                        crate::tracing::debug!(
                            "hit cycle at {database_key_index:#?}, \
                                returning last provisional value: {:#?}",
                            revisions
                        );

                        return memo;
                    }
                }

                crate::tracing::debug!(
                    "hit cycle at {database_key_index:#?}, \
                    inserting and returning fixpoint initial value"
                );

                let iteration = last_provisional_memo
                    .map(|memo| memo.header.revisions.iteration())
                    .unwrap_or_else(|| IterationStamp::initial(cancellation_count));
                // Record reads on the initial memo so every query using the provisional value
                // can refer to that exact execution.
                let active_query = zalsa_local.push_query(database_key_index);
                if C::CYCLE_STRATEGY == CycleRecoveryStrategy::Fixpoint
                    && let Some(previous) = last_provisional_memo
                {
                    active_query.report_previous_result_read(&previous.header.revisions);
                }
                let initial_value = C::cycle_initial(
                    db,
                    id,
                    last_provisional_memo.and_then(Memo::value),
                    C::id_to_input(zalsa, id),
                );

                let revisions = active_query
                    .pop_cycle(iteration)
                    .revisions
                    .into_fixpoint_initial(database_key_index, iteration);
                // The initial memo is replaced without transferring ownership of tracked structs.
                assert!(
                    revisions.tracked_struct_ids().is_empty(),
                    "cycle initializers cannot directly create tracked structs; call another tracked query instead"
                );
                self.insert_memo(
                    zalsa,
                    id,
                    Memo::new(Some(initial_value), zalsa.current_revision(), revisions),
                    memo_ingredient_index,
                )
            }
        }
    }
}
