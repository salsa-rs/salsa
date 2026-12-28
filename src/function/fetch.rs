use crate::attach::AttachedDb;
use crate::cycle::{CycleRecoveryStrategy, IterationStamp};
use crate::function::eviction::EvictionPolicy;
use crate::function::execute::complete_cycle_query;
use crate::function::memo::Memo;
use crate::function::sync::ClaimResult;
use crate::function::{Configuration, IngredientImpl, Reentrancy};
use crate::table::memo::MemoSlot;
use crate::zalsa::Zalsa;
use crate::{Cancelled, DatabaseKeyIndex, Id};

/// Fetch the memo for `id` in the database that supplied the query view.
#[inline]
pub fn fetch<'db, C: Configuration>(
    attached: &AttachedDb<'db, C::DbView>,
    id: Id,
) -> &'db C::Output<'db> {
    ingredient::<C>(attached).fetch(attached, id)
}

#[inline]
pub(super) fn ingredient<'db, C: Configuration>(
    attached: &AttachedDb<'db, C::DbView>,
) -> &'db IngredientImpl<C> {
    C::ingredient_for(attached.zalsa()).get_or_init(attached.db())
}

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    #[inline]
    pub(super) fn fetch<'db>(
        &'db self,
        attached: &AttachedDb<'db, C::DbView>,
        id: Id,
    ) -> &'db C::Output<'db> {
        let zalsas = attached.zalsas();
        zalsas.unwind_if_revision_cancelled();

        #[cfg(feature = "detailed-trace")]
        let _span =
            crate::tracing::debug_span!("fetch", query = ?self.database_key_index(id)).entered();

        let (memo, memo_value) = self.refresh_memo(attached, id);

        self.eviction.record_use(id);

        zalsas
            .local()
            .report_tracked_read(self.database_key_index(id), &memo.header.revisions);

        memo_value
    }

    #[inline(always)]
    pub(super) fn refresh_memo<'db>(
        &'db self,
        attached: &AttachedDb<'db, C::DbView>,
        id: Id,
    ) -> (&'db Memo<C>, &'db C::Output<'db>) {
        let zalsa = attached.zalsa();
        // Resolve the table once, but reload the pointer after acquiring the claim.
        // Keep retries out of the first probe so a hit can return directly.
        let slot = self.memo_slot(zalsa, id, self.memo_ingredient_index(zalsa, id));

        if let Some(result) = self.fetch_hot(zalsa, id, &slot) {
            return result;
        }
        // Pass a copy so the compiler can defer spilling the attachment
        // to the stack until we know the cache missed.
        let memo = self.refresh_memo_cold(attached.copy(), id, &slot);
        (
            memo,
            memo.value().expect("a refreshed memo must have a value"),
        )
    }

    #[cold]
    fn refresh_memo_cold<'db>(
        &'db self,
        attached: AttachedDb<'db, C::DbView>,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> &'db Memo<C> {
        loop {
            if let Some(memo) = self.fetch_cold(&attached, id, slot) {
                return memo;
            }

            // A different thread may have finished the query while we waited.
            if let Some((memo, _)) = self.fetch_hot(attached.zalsa(), id, slot) {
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
        attached: &AttachedDb<'db, C::DbView>,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> Option<&'db Memo<C>> {
        let zalsas = attached.zalsas();
        let database_key_index = self.database_key_index(id);
        // Try to claim this query: if someone else has claimed it already, go back and start again.
        let claim_guard = match self.sync_table.try_claim(zalsas, id, Reentrancy::Allow) {
            ClaimResult::Claimed(guard) => guard,
            ClaimResult::Running(blocked_on) => {
                let _ = blocked_on.block_on(zalsas.zalsa());
                return None;
            }
            ClaimResult::Cycle { .. } => {
                return Some(self.fetch_cold_cycle(attached, id, database_key_index, slot));
            }
        };

        // Now that we've claimed the item, check again to see if there's a "hot" value.
        let opt_old_memo = slot.get::<Memo<C>>();

        if let Some(old_memo) = opt_old_memo
            && old_memo.value.is_some()
            && old_memo.header.verify_memo(
                &attached.as_dyn_database(),
                &claim_guard,
                C::CYCLE_STRATEGY,
                #[cfg(feature = "detailed-trace")]
                true,
            )
        {
            return Some(old_memo);
        }

        self.execute(attached, claim_guard, opt_old_memo)
    }

    #[cold]
    #[inline(never)]
    fn fetch_cold_cycle<'db>(
        &'db self,
        attached: &AttachedDb<'db, C::DbView>,
        id: Id,
        database_key_index: DatabaseKeyIndex,
        slot: &MemoSlot<'db>,
    ) -> &'db Memo<C> {
        let (zalsa, zalsa_local) = attached.zalsas().into_tuple();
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
                let last_provisional_memo = slot.get::<Memo<C>>().filter(|memo| {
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
                // inherits them when flattening its dependencies.
                let active_query = zalsa_local.push_query(database_key_index);
                if C::CYCLE_STRATEGY == CycleRecoveryStrategy::Fixpoint
                    && let Some(previous) = last_provisional_memo
                {
                    active_query.report_previous_result_read(&previous.header.revisions);
                }
                let initial_value = C::cycle_initial(
                    attached.db(),
                    id,
                    last_provisional_memo.and_then(Memo::value),
                    C::id_to_input(zalsa, id),
                );

                let revisions = complete_cycle_query(zalsa, active_query, iteration)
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
                    slot.index(),
                )
            }
        }
    }
}
