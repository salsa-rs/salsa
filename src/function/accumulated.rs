use crate::accumulator;
use crate::function::{Configuration, IngredientImpl};
use crate::hash::FxHashSet;
use crate::zalsa::ZalsaDatabase;
use crate::zalsa_local::QueryEdgeKind;
use crate::{DatabaseKeyIndex, Id};

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    /// Helper used by `accumulate` functions. Computes the results accumulated by `database_key_index`
    /// and its inputs.
    pub fn accumulated_by<'db, A>(&self, db: &'db C::DbView, key: Id) -> Vec<&'db A>
    where
        A: accumulator::Accumulator,
    {
        let (zalsa, zalsa_local) = db.zalsas();

        // NOTE: We don't have a precise way to track accumulated values at present,
        // so we report any read of them as an untracked read.
        //
        // Like tracked struct fields, accumulated values are essentially a "side channel output"
        // from a tracked function, hence we can't report this as a read of the tracked function(s)
        // whose accumulated values we are probing, since the accumulated values may have changed
        // even when the main return value of the function has not changed.
        //
        // Unlike tracked struct fields, we don't have a distinct id or ingredient to represent
        // "the values of type A accumulated by tracked function X". Typically accumulated values
        // are read from outside of salsa anyway so this is not a big deal.
        zalsa_local.report_untracked_read(zalsa.current_revision());

        let Some(accumulator) = <accumulator::IngredientImpl<A>>::from_zalsa(zalsa) else {
            return vec![];
        };
        let mut output = vec![];

        // First ensure the result is up to date
        self.fetch(db, zalsa, zalsa_local, key);

        let db_key = self.database_key_index(key);
        let mut visited: FxHashSet<DatabaseKeyIndex> = FxHashSet::default();
        let root = zalsa
            .lookup_ingredient(db_key.ingredient_index())
            .as_function()
            .unwrap();
        let mut stack = vec![(db_key, root)];

        while let Some((k, function)) = stack.pop() {
            // Already visited `k`?
            if !visited.insert(k) {
                continue;
            }

            // Extend `output` with any values accumulated by `k`.
            // SAFETY: All functions in the stack were resolved against this database.
            let revisions = unsafe {
                function
                    .ingredient
                    .refresh_for_accumulation(db.into(), k.key_index())
            };
            if let Some(accumulated_map) = revisions.accumulated() {
                accumulated_map.extend_with_accumulated(accumulator.index(), &mut output);
            }
            // Skip over the inputs because we know that the entire sub-graph has no accumulated values
            if revisions.accumulated_inputs.load().is_empty() {
                continue;
            }

            // Find the inputs of `k` and push them onto the stack.
            //
            // Careful: to ensure the user gets a consistent ordering in their
            // output vector, we want to push in execution order, so reverse order to
            // ensure the first child that was executed will be the first child popped
            // from the stack.
            let edges = revisions.origin().edges();
            stack.reserve(edges.len());
            for edge in edges.iter().rev() {
                if edge.kind() == QueryEdgeKind::Input
                    && let Some(function) = zalsa
                        .lookup_ingredient(edge.ingredient_index())
                        .as_function()
                {
                    stack.push((edge.key(), function));
                }
            }

            visited.reserve(stack.len());
        }

        output
    }
}
