use crate::cycle::{CycleRecoveryStrategy, IterationStamp};
use crate::database::DatabaseExt;
use crate::function::eviction::EvictionPolicy;
use crate::function::execute::complete_cycle_query;
use crate::function::memo::Memo;
use crate::function::sync::ClaimResult;
use crate::function::{Configuration, IngredientImpl, Reentrancy};
use crate::table::memo::MemoSlot;
use crate::zalsa::{MemoIngredientIndex, Zalsa};
use crate::{Cancelled, DatabaseKeyIndex, Id};

impl<C: Configuration> crate::plumbing::IngredientCache<IngredientImpl<C>> {
    /// Resolve the ingredient and its memo from the same attached database.
    #[inline(always)]
    pub fn fetch_query<'db, J: crate::plumbing::Jar, R>(
        &self,
        db: &'db C::DbView,
        make_key: impl FnOnce() -> Id,
        finish: impl FnOnce(&'db C::Output<'db>) -> R,
    ) -> R {
        crate::attach::attach_query(db, C::as_database, || {
            let id = make_key();
            let zalsa = crate::database::as_storage(db).shared_engine();
            let ingredient = self.lookup::<J, 0>(zalsa);
            finish(ingredient.fetch_from(db, zalsa, id))
        })
    }
}

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    #[inline]
    pub fn fetch<'db>(&'db self, db: &'db C::DbView, id: Id) -> &'db C::Output<'db> {
        crate::attach::attach_query(db, C::as_database, || {
            let zalsa = db.storage().shared_engine();
            self.check_key(zalsa, id);
            self.fetch_from(db, zalsa, id)
        })
    }

    #[inline]
    pub(super) fn fetch_from<'db>(
        &'db self,
        db: &'db C::DbView,
        zalsa: &'db Zalsa,
        id: Id,
    ) -> &'db C::Output<'db> {
        zalsa.unwind_if_revision_cancelled(db.zalsa_local());

        let database_key_index = self.database_key_index(id);

        #[cfg(feature = "detailed-trace")]
        let _span = crate::tracing::debug_span!("fetch", query = ?database_key_index).entered();

        let memo = self.refresh_memo(db, zalsa, id);

        // SAFETY: We just refreshed the memo so it is guaranteed to contain a value now.
        let memo_value = unsafe { memo.value().unwrap_unchecked() };

        self.eviction.record_use(id);

        let revisions = &memo.header.revisions;
        db.zalsa_local().report_tracked_read(
            database_key_index,
            revisions.durability,
            revisions.changed_at,
            memo.header.cycle_heads(),
            #[cfg(feature = "accumulator")]
            revisions.accumulated().is_some(),
            #[cfg(feature = "accumulator")]
            &revisions.accumulated_inputs,
        );

        memo_value
    }

    #[inline(always)]
    pub(super) fn refresh_memo<'db>(
        &'db self,
        db: &'db C::DbView,
        zalsa: &'db Zalsa,
        id: Id,
    ) -> &'db Memo<C> {
        // Resolve the table once, but reload the pointer after acquiring the claim.
        // Keep retries out of the first probe so a hit can return directly.
        let slot = self.memo_slot(zalsa, id, self.memo_ingredient_index(zalsa, id));

        if let Some(memo) = self.fetch_hot(zalsa, id, &slot) {
            return memo;
        }
        self.refresh_memo_cold(db, id, &slot)
    }

    fn refresh_memo_cold<'db>(
        &'db self,
        db: &'db C::DbView,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> &'db Memo<C> {
        self.caster.get_or_init(|| C::caster(db));
        loop {
            if let Some(memo) = self.fetch_cold(db, id, slot) {
                return memo;
            }

            // A different thread may have finished the query while we waited.
            if let Some(memo) = self.fetch_hot(db.zalsa(), id, slot) {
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

        memo.value.as_ref()?;

        let database_key_index = self.database_key_index(id);

        let can_shallow_update = memo.header.shallow_verify_memo(
            zalsa,
            database_key_index,
            #[cfg(feature = "detailed-trace")]
            true,
        );

        if can_shallow_update.yes() && !memo.header.may_be_provisional() {
            memo.header
                .update_shallow(zalsa, database_key_index, can_shallow_update);

            Some(memo)
        } else {
            None
        }
    }

    fn fetch_cold<'db>(
        &'db self,
        db: &'db C::DbView,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> Option<&'db Memo<C>> {
        let database_key_index = self.database_key_index(id);
        // Try to claim this query: if someone else has claimed it already, go back and start again.
        let claim_guard = match self
            .sync_table
            .try_claim(db.storage(), id, Reentrancy::Allow)
        {
            ClaimResult::Claimed(guard) => guard,
            ClaimResult::Running(blocked_on) => {
                let _ = blocked_on.block_on(db.zalsa());
                return None;
            }
            ClaimResult::Cycle { .. } => {
                return Some(self.fetch_cold_cycle(db, id, database_key_index, slot.index()));
            }
        };

        // Now that we've claimed the item, check again to see if there's a "hot" value.
        let opt_old_memo = slot.get::<Memo<C>>();

        if let Some(old_memo) = opt_old_memo
            && old_memo.value.is_some()
            && old_memo.header.verify_memo(
                crate::database::RawDatabase::new(C::as_database(db)),
                &claim_guard,
                C::CYCLE_STRATEGY,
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
        db: &'db C::DbView,
        id: Id,
        database_key_index: DatabaseKeyIndex,
        memo_ingredient_index: MemoIngredientIndex,
    ) -> &'db Memo<C> {
        let (zalsa, zalsa_local) = db.zalsas();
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
                // inherits them when flattening its dependencies.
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
