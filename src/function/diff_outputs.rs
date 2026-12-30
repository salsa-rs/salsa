use crate::active_query::CompletedQuery;
use crate::function::memo::MemoHeader;
use crate::hash::FxIndexSet;
use crate::zalsa::Zalsa;
use crate::zalsa_local::{QueryOriginRef, output_edges};
use crate::{DatabaseKeyIndex, Event, EventKind};

impl MemoHeader {
    /// Delete stale tracked structs and report any stale outputs to the event callback.
    pub(super) fn diff_outputs(
        &self,
        zalsa: &Zalsa,
        key: DatabaseKeyIndex,
        completed_query: &CompletedQuery,
    ) {
        let (QueryOriginRef::Derived(edges) | QueryOriginRef::DerivedUntracked(edges)) =
            self.origin()
        else {
            return;
        };

        for (identity, id) in &completed_query.stale_tracked_structs {
            let output = DatabaseKeyIndex::new(identity.ingredient_index(), *id);
            report_stale_output(zalsa, key, output);
            output.remove_stale_output(zalsa, key);
        }

        // Direct output edges only record calls to `specify`. A stale assignment
        // remains unverified and will be recomputed on the next read. We only
        // need to find these assignments to emit `WillDiscardStaleOutput`.
        if !zalsa.has_event_callback() {
            return;
        }

        // Even collecting an empty `FxIndexSet` initializes the set on the stack.
        // Peek first to skip that work for queries with no previous direct outputs.
        let mut old_outputs = output_edges(edges).peekable();
        if old_outputs.peek().is_none() {
            return;
        }
        let mut stale_outputs = old_outputs.collect::<FxIndexSet<_>>();

        // Preserve any outputs that were recreated in the current revision.
        for new_output in completed_query.revisions.origin().outputs() {
            stale_outputs.swap_remove(&new_output);
        }

        // Any outputs that were created in a previous revision but not the current one are stale.
        for output in stale_outputs {
            report_stale_output(zalsa, key, output);
        }
    }
}

fn report_stale_output(zalsa: &Zalsa, key: DatabaseKeyIndex, output: DatabaseKeyIndex) {
    zalsa.event(&|| {
        Event::new(EventKind::WillDiscardStaleOutput {
            execute_key: key,
            output_key: output,
        })
    });
}
