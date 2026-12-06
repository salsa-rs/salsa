//! Snapshot-local IDs for execution steps. A step's ID is assigned after
//! its predecessors, so it can be reconstructed with its immutable links
//! intact. Each snapshot emits a definition at its first use. The loader
//! also accepts the definitions in a different map order.

use std::cell::RefCell;

use super::Executions;
use super::{Arc, Durability, OnceLock, OriginAndExtra, QueryEdge, ReadKind, Reads, Step};
use crate::hash::FxHashMap;
use crate::zalsa::Zalsa;
use serde::{Deserialize, Serialize};

type Id = usize;

#[derive(Default)]
struct Registry {
    saved: FxHashMap<*const Step, Option<Id>>,
    next: Id,
    pending: Vec<SavedStep>,
    loaded: Vec<Arc<Step>>,
    later: FxHashMap<Id, SavedStep>,
    waiting: Vec<(Id, Id, Arc<OnceLock<Executions>>)>,
}

crate::sync::thread_local! {
    static REGISTRY: RefCell<Option<Registry>> = RefCell::default();
}

// A user's serializer may save another database from inside this one.
// Restore the enclosing scope on normal exit and on unwinding.
pub(crate) struct Scope(Option<Registry>);

impl Scope {
    pub(crate) fn enter() -> Self {
        Self(REGISTRY.with(|slot| slot.replace(Some(Registry::default()))))
    }

    pub(crate) fn finish<E: serde::de::Error>(&self) -> Result<(), E> {
        REGISTRY.with(|slot| {
            let mut slot = slot.borrow_mut();
            let registry = slot.as_mut().unwrap();
            for (own, root, target) in &registry.waiting {
                let executions = registry
                    .executions(*own, *root)
                    .ok_or_else(|| E::custom("missing execution in cycle history"))?;
                let _ = target.set(executions);
            }
            Ok(())
        })
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        REGISTRY.with(|slot| slot.replace(self.0.take()));
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct History {
    own: Id,
    root: Id,
    first_id: Id,
    definitions: Vec<SavedStep>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedStep {
    #[serde(default)]
    argument: Option<crate::Id>,
    inputs: Vec<QueryEdge>,
    links: Vec<(u32, Id)>,
    durability: Durability,
    panic_only_member: bool,
    #[serde(default)]
    field_reads: super::FieldReads,
}

impl Registry {
    fn save(&mut self, zalsa: &Zalsa, start: &Arc<Step>) -> Option<Id> {
        let mut stack = vec![(start, false)];
        while let Some((step, processed)) = stack.pop() {
            let key = Arc::as_ptr(step);
            if self.saved.contains_key(&key) {
                continue;
            }
            if step.specifies || step.untracked() {
                self.saved.insert(key, None);
                continue;
            }
            if !processed && !step.reads.is_empty() {
                stack.push((step, true));
                stack.extend(step.reads.0.iter().map(|read| (&read.step, false)));
                continue;
            }
            let inputs: Vec<_> = step.origin().edges().iter().collect();
            let links = step
                .reads
                .0
                .iter()
                .map(|read| Some((read.before, self.saved[&Arc::as_ptr(&read.step)]?)))
                .collect::<Option<Vec<_>>>();
            let Some(links) = links.filter(|_| {
                inputs.iter().all(|edge| {
                    zalsa
                        .lookup_ingredient(edge.key().ingredient_index())
                        .is_persistable()
                })
            }) else {
                self.saved.insert(key, None);
                continue;
            };
            self.saved.insert(key, Some(self.next));
            self.next += 1;
            self.pending.push(SavedStep {
                argument: step.argument,
                inputs,
                links,
                durability: step.durability,
                panic_only_member: step.panic_only_member,
                field_reads: step.field_reads,
            });
        }
        self.saved[&Arc::as_ptr(start)]
    }

    fn executions(&self, own: Id, root: Id) -> Option<Executions> {
        let step = self.loaded.get(own)?.clone();
        let committed = OnceLock::from(self.loaded.get(root)?.clone());
        Some(Executions { step, committed })
    }

    fn load<E: serde::de::Error>(&mut self, id: Id, saved: SavedStep) -> Result<(), E> {
        if id < self.loaded.len() || self.later.insert(id, saved).is_some() {
            return Err(E::custom("duplicate execution in cycle history"));
        }
        while let Some(saved) = self.later.remove(&self.loaded.len()) {
            let mut reads = Reads::default();
            let mut last = 0;
            for (before, id) in saved.links {
                let step = self
                    .loaded
                    .get(id)
                    .ok_or_else(|| E::custom("invalid execution in cycle history"))?;
                if before < last || before as usize > saved.inputs.len() {
                    return Err(E::custom("invalid read order in cycle history"));
                }
                // Snapshot memos have already been published. These links
                // are historical, so only the read position matters.
                reads.push(before as usize, step, ReadKind::Feedback);
                last = before;
            }
            let origin = OriginAndExtra::derived(saved.inputs.into_iter(), Default::default());
            self.loaded.push(Step::new(
                saved.argument,
                origin,
                reads,
                saved.durability,
                saved.panic_only_member,
                saved.field_reads,
            ));
        }
        Ok(())
    }
}

impl History {
    pub(crate) fn save(zalsa: &Zalsa, run: &Executions) -> Option<Self> {
        REGISTRY.with(|slot| {
            let mut slot = slot.borrow_mut();
            let registry = slot.as_mut()?;
            let root = registry.save(zalsa, run.root())?;
            let own = registry.save(zalsa, &run.step)?;
            let first_id = registry.next - registry.pending.len();
            Some(History {
                own,
                root,
                first_id,
                definitions: std::mem::take(&mut registry.pending),
            })
        })
    }

    pub(crate) fn load<E: serde::de::Error>(self) -> Result<crate::zalsa_local::VersionedProof, E> {
        use crate::zalsa_local::VersionedProof;
        REGISTRY.with(|slot| {
            let mut slot = slot.borrow_mut();
            let registry = slot
                .as_mut()
                .ok_or_else(|| E::custom("missing cycle snapshot"))?;
            for (offset, step) in self.definitions.into_iter().enumerate() {
                let id = self
                    .first_id
                    .checked_add(offset)
                    .ok_or_else(|| E::custom("invalid step ID"))?;
                registry.load::<E>(id, step)?;
            }
            if let Some(executions) = registry.executions(self.own, self.root) {
                return Ok(VersionedProof::Ready(executions));
            }
            let pending = Arc::new(OnceLock::new());
            registry
                .waiting
                .push((self.own, self.root, Arc::clone(&pending)));
            Ok(VersionedProof::Deferred(pending))
        })
    }
}
