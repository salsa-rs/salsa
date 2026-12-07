use crate::DatabaseKeyIndex;
use crate::zalsa_local::QueryEdgeKind;

#[derive(Default, Debug)]
pub(crate) struct Pending {
    pub(crate) has_provisional_fields: bool,
    // Only needed during this execution, to recognize projections of
    // the most recently created struct.
    pub(crate) local_fields: Option<(crate::Id, std::ops::Range<crate::IngredientIndex>)>,
}

impl Pending {
    pub(crate) fn local_field(&self, key: DatabaseKeyIndex) -> bool {
        self.local_fields.as_ref().is_some_and(|(id, fields)| {
            key.key_index() == *id && fields.contains(&key.ingredient_index())
        })
    }

    /// A projection of our own output has no independent inputs. Its
    /// value follows from the reads that produced the fields. Checking
    /// this here costs at most one comparison per field of the struct,
    /// since inputs are distinct and the first nonlocal input stops us.
    pub(crate) fn is_local_projection(
        &self,
        revisions: &crate::zalsa_local::QueryRevisions,
    ) -> bool {
        let crate::zalsa_local::QueryOriginRef::Derived(edges) = revisions.origin() else {
            return false;
        };
        self.local_fields.is_some()
            && !revisions.was_in_cycle()
            && revisions.tracked_struct_ids().is_empty()
            && edges
                .iter()
                .all(|edge| edge.kind() == QueryEdgeKind::Input && self.local_field(edge.key()))
    }
}
