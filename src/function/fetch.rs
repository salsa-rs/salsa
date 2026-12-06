use super::maybe_changed_after::VerifyFor;
use super::versions::Fetched;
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

        #[cfg(feature = "detailed-trace")]
        let _span =
            crate::tracing::debug_span!("fetch", query = ?self.database_key_index(id)).entered();

        let memo = self.refresh_memo::<true>(db, zalsa, zalsa_local, id);
        memo.value().unwrap()
    }

    #[inline(always)]
    pub(super) fn refresh_memo<'db, const REPORT: bool>(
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
            self.report_read::<REPORT>(zalsa_local, id, memo, None);
            return memo;
        }
        self.refresh_memo_cold::<REPORT>(db, zalsa, zalsa_local, id, &slot)
    }

    #[inline(always)]
    fn report_read<const REPORT: bool>(
        &self,
        local: &ZalsaLocal,
        id: Id,
        memo: &Memo<C>,
        active: Option<&super::versions::ActiveVersion>,
    ) {
        if REPORT {
            self.eviction.record_use(id);
            local.report_tracked_read(self.database_key_index(id), &memo.header.revisions, active);
        }
    }

    fn refresh_memo_cold<'db, const REPORT: bool>(
        &'db self,
        db: &'db C::DbView,
        zalsa: &'db Zalsa,
        zalsa_local: &'db ZalsaLocal,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> &'db Memo<C> {
        let fetched = loop {
            if let Some(fetched) = self.fetch_cold(zalsa, zalsa_local, db, id, slot) {
                break fetched;
            }

            // A different thread may have finished the query while we waited.
            if let Some(memo) = self.fetch_hot(zalsa, id, slot) {
                break Fetched::ordinary(memo);
            }
        };
        self.report_read::<REPORT>(zalsa_local, id, fetched.memo, fetched.active.as_deref());
        fetched.memo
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
    ) -> Option<Fetched<'db, C>> {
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

        if claim_guard.reclaimed()
            && let Some((private, reuse)) = zalsa.versions.transferred(database_key_index)
        {
            return if reuse {
                Some(private)
            } else {
                self.execute(db, claim_guard, slot, Some(private))
            };
        }

        let opt_old_memo = slot.get::<Memo<C>>();
        if let Some(old_memo) = opt_old_memo
            && old_memo.value().is_some()
            && old_memo.header.verify_memo(
                db.into(),
                VerifyFor::Fetch,
                &claim_guard,
                #[cfg(feature = "detailed-trace")]
                true,
            )
        {
            return Some(Fetched::ordinary(old_memo));
        }

        self.execute(db, claim_guard, slot, opt_old_memo.map(Fetched::ordinary))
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
    ) -> Fetched<'db, C> {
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
                let (previous, iteration) = match zalsa.versions.recursive::<C>(database_key_index)
                {
                    super::versions::Recursive::Head(memo) => return memo,
                    super::versions::Recursive::Initialize {
                        previous,
                        iteration,
                    } => (previous, iteration),
                };
                // The initializer itself has ordered dependencies and an address.
                let active_query = zalsa_local.push_query(database_key_index);
                if C::CYCLE_STRATEGY == CycleRecoveryStrategy::Fixpoint
                    && let Some((version, previous)) = previous
                {
                    active_query.report_previous_result_read(version, &previous.header.revisions);
                }
                let initial_value = C::cycle_initial(
                    db,
                    id,
                    previous.and_then(|(_, m)| m.value()),
                    C::id_to_input(zalsa, id),
                );

                let mut completed = complete_cycle_query(zalsa, active_query);
                completed.working.iteration = iteration;
                completed
                    .working
                    .cycle_heads
                    .insert(database_key_index, iteration);
                assert!(
                    completed.revisions.tracked_struct_ids().is_empty(),
                    "cycle initializers cannot directly create tracked structs; call another tracked query instead"
                );
                zalsa.versions.stage(
                    database_key_index,
                    Memo::<C>::new(
                        Some(initial_value),
                        zalsa.current_revision(),
                        completed.revisions,
                    ),
                    completed.working,
                )
            }
        }
    }
}
