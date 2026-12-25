use crate::cycle::{CycleRecoveryStrategy, IterationStamp};
use crate::function::eviction::EvictionPolicy;
use crate::function::execute::complete_cycle_query;
use crate::function::memo::Memo;
use crate::function::sync::ClaimResult;
use crate::function::{Configuration, IngredientImpl, Reentrancy};
use crate::table::memo::MemoSlot;
use crate::zalsa::Zalsa;
use crate::zalsa_local::ZalsaLocal;
use crate::{DatabaseKeyIndex, Id};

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

        #[cfg(feature = "detailed-trace")]
        let _span =
            crate::tracing::debug_span!("fetch", query = ?self.database_key_index(id)).entered();

        let (memo, memo_value) = self.refresh_memo(db, zalsa, zalsa_local, id);

        self.eviction.record_use(id);

        zalsa_local.report_tracked_read(self.database_key_index(id), &memo.header.revisions);

        memo_value
    }

    #[inline(always)]
    pub(super) fn refresh_memo<'db>(
        &'db self,
        db: &'db C::DbView,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        id: Id,
    ) -> (&'db Memo<C>, &'db C::Output<'db>) {
        // Resolve the table once, but reload the pointer after acquiring the claim.
        // Keep retries out of the first probe so a hit can return directly.
        let slot = self.memo_slot(zalsa, id, self.memo_ingredient_index(zalsa, id));

        if let Some(result) = self.fetch_hot(zalsa, id, &slot) {
            return result;
        }
        let memo = self.refresh_memo_cold(db, zalsa, zalsa_local, id, &slot);
        (
            memo,
            memo.value().expect("a refreshed memo must have a value"),
        )
    }

    #[cold]
    fn refresh_memo_cold<'db>(
        &'db self,
        db: &'db C::DbView,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> &'db Memo<C> {
        loop {
            if let Some(memo) = self.fetch_cold(zalsa, zalsa_local, db, id, slot) {
                return memo;
            }

            // A different thread may have finished the query while we waited.
            if let Some((memo, _)) = self.fetch_hot(zalsa, id, slot) {
                return memo;
            }
        }
    }

    #[inline(always)]
    fn fetch_hot<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> Option<(&'db Memo<C>, &'db C::Output<'db>)> {
        let memo = slot.get::<Memo<C>>()?;
        let value = memo.value()?;

        self.shallow_verify_final_memo(
            zalsa,
            id,
            &memo.header,
            #[cfg(feature = "detailed-trace")]
            true,
        )
        .then_some((memo, value))
    }

    fn fetch_cold<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        db: &'db C::DbView,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> Option<&'db Memo<C>> {
        let database_key_index = self.database_key_index(id);
        // Try to claim this query: if someone else has claimed it already, go back and start again.
        let claim_guard = match self
            .sync_table
            .try_claim(zalsa, zalsa_local, id, Reentrancy::Allow)
        {
            ClaimResult::Claimed(guard) => guard,
            ClaimResult::Retry => return None,
            ClaimResult::Cycle => {
                return Some(self.fetch_cold_cycle(
                    zalsa,
                    zalsa_local,
                    db,
                    id,
                    database_key_index,
                    slot,
                ));
            }
        };

        // Now that we've claimed the item, check again to see if there's a "hot" value.
        let opt_old_memo = slot.get::<Memo<C>>();

        if let Some(old_memo) = opt_old_memo
            && old_memo.value.is_some()
            && if zalsa.has_event_callback() {
                zalsa_local.classify_unwind(|| {
                    old_memo.header.verify_memo(
                        db.into(),
                        &claim_guard,
                        C::CYCLE_STRATEGY,
                        #[cfg(feature = "detailed-trace")]
                        true,
                    )
                })
            } else {
                old_memo.header.verify_memo(
                    db.into(),
                    &claim_guard,
                    C::CYCLE_STRATEGY,
                    #[cfg(feature = "detailed-trace")]
                    true,
                )
            }
        {
            claim_guard.release_verified();
            return Some(old_memo);
        }

        self.execute(db, claim_guard, opt_old_memo)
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
        slot: &MemoSlot<'db>,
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
                let snapshot = slot.get::<Memo<C>>();
                let snapshot_address = snapshot.map(std::ptr::from_ref);
                let snapshot_abandoned =
                    snapshot.is_some_and(|memo| memo.header.revisions.is_abandoned());
                let same_attempt = || {
                    slot.get::<Memo<C>>().map(std::ptr::from_ref) == snapshot_address
                        && snapshot.is_some_and(|memo| memo.header.revisions.is_abandoned())
                            == snapshot_abandoned
                };
                let last_provisional_memo = snapshot.filter(|memo| {
                    memo.header.verified_at.load() == zalsa.current_revision()
                        && !memo.header.revisions.is_abandoned()
                        && memo.header.may_be_provisional()
                        && memo.header.revisions.iteration().cancellation_count()
                            == cancellation_count
                });
                if let Some(memo) = last_provisional_memo {
                    let revisions = &memo.header.revisions;
                    // Don't replace a poisoned memo from this execution with a new initial value.
                    if memo.value.is_none() {
                        zalsa_local.unwind_propagated_panic();
                    }

                    // An existing cycle head can reuse its memo directly. Otherwise, call
                    // `cycle_initial` below so the callback can introduce a cycle marker or
                    // choose to preserve the previous participant value.
                    if revisions.cycle_heads().contains(&database_key_index) {
                        let reused =
                            self.sync_table
                                .with_cycle_claim(zalsa, zalsa_local, id, || {
                                    if same_attempt() {
                                        revisions
                                            .cycle_heads()
                                            .remove_all_except(database_key_index);
                                        Some(())
                                    } else {
                                        None
                                    }
                                });
                        if reused.is_none() {
                            zalsa_local.unwind_stack_inversion();
                        }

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
                // inherits them when flattening its dependencies.
                let active_query = zalsa_local.push_query(database_key_index);
                active_query.mark_cycle_initializer();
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

                let revisions = complete_cycle_query(zalsa, active_query, iteration)
                    .revisions
                    .into_fixpoint_initial(database_key_index, iteration);
                let mut candidate = Some(Memo::new(
                    Some(initial_value),
                    zalsa.current_revision(),
                    revisions,
                ));
                let published = self
                    .sync_table
                    .with_cycle_claim(zalsa, zalsa_local, id, || {
                        if !same_attempt() {
                            return None;
                        }
                        Some(self.insert_memo(zalsa, id, candidate.take().unwrap(), slot.index()))
                    });
                match published {
                    Some(memo) => memo,
                    _ => zalsa_local.unwind_stack_inversion(),
                }
            }
        }
    }
}
