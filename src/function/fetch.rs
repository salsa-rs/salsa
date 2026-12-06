use crate::cycle::CycleRecoveryStrategy;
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

        let database_key_index = self.database_key_index(id);

        #[cfg(feature = "detailed-trace")]
        let _span = crate::tracing::debug_span!("fetch", query = ?database_key_index).entered();

        let memo = self.refresh_memo(db, zalsa, zalsa_local, id);

        let memo_value = memo.value().unwrap();

        self.eviction.record_use(id);

        zalsa_local.report_tracked_read(
            database_key_index,
            &memo.header.revisions,
            memo.header.cycle_heads(),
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
    ) -> &'db Memo<C> {
        // Resolve the table once, but reload the pointer after acquiring the claim.
        // Keep retries out of the first probe so a hit can return directly.
        let slot = self.memo_slot(zalsa, id, self.memo_ingredient_index(zalsa, id));

        if let Some(memo) = self.fetch_hot(zalsa, id, &slot) {
            return memo;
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
    ) -> &'db Memo<C> {
        loop {
            if let Some(memo) = self.fetch_cold(zalsa, zalsa_local, db, id, slot) {
                return memo;
            }

            // A different thread may have finished the query while we waited.
            if let Some(memo) = self.fetch_hot(zalsa, id, slot) {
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
    ) -> Option<&'db Memo<C>> {
        let memo = slot.get::<Memo<C>>()?;

        memo.value()?;

        let database_key_index = self.database_key_index(id);

        let can_shallow_update = memo.header.shallow_verify_memo(
            zalsa,
            database_key_index,
            #[cfg(feature = "detailed-trace")]
            true,
        );

        if can_shallow_update.yes() {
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
    ) -> Option<&'db Memo<C>> {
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
                return Some(self.fetch_cold_cycle(zalsa, zalsa_local, db, id, database_key_index));
            }
        };

        if let Some(private) = zalsa.versions.private(database_key_index) {
            let memo = private.typed::<C>();
            // A self-only head is the previous approximation for a recursive
            // read (ClaimResult::Cycle). With a claim we must execute its body.
            let heads = memo.header.cycle_heads();
            if heads.iter_not_eq(database_key_index).next().is_some()
                && heads.iter().all(|head| {
                    zalsa
                        .versions
                        .private(head.database_key_index)
                        .is_some_and(|current| {
                            current.header().revisions.iteration() == head.iteration.load()
                        })
                })
            {
                return Some(memo);
            }
            return self.execute(db, claim_guard, Some(memo));
        }

        let opt_old_memo = slot.get::<Memo<C>>();
        if let Some(old_memo) = opt_old_memo
            && old_memo.value().is_some()
            && old_memo.header.verify_memo(
                db.into(),
                &claim_guard,
                #[cfg(feature = "detailed-trace")]
                true,
            )
        {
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
                let last_provisional_memo = zalsa
                    .versions
                    .private(database_key_index)
                    .map(|m| m.typed::<C>());
                if let Some(memo) = last_provisional_memo {
                    let revisions = &memo.header.revisions;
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
                    .unwrap_or_default();
                let last_provisional_memo = last_provisional_memo.or_else(|| {
                    zalsa
                        .versions
                        .seed(database_key_index)
                        .map(|m| m.typed::<C>())
                });
                // The initializer itself has ordered dependencies and an address.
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

                let revisions = complete_cycle_query(zalsa, active_query, iteration)
                    .revisions
                    .into_fixpoint_initial(database_key_index, iteration);
                // The initial memo is replaced without transferring ownership of tracked structs.
                assert!(
                    revisions.tracked_struct_ids().is_empty(),
                    "cycle initializers cannot directly create tracked structs; call another tracked query instead"
                );
                zalsa.versions.stage(
                    database_key_index,
                    Memo::<C>::new(Some(initial_value), zalsa.current_revision(), revisions),
                    None,
                )
            }
        }
    }
}
