//! Snapshot-local identities link histories across ingredients. A persisted
//! memo stores its own direct reads. Deserialization allocates each record
//! on first reference, then fills it when its owning memo is encountered.
//! Once the snapshot scope ends, only memo owners hold strong references.
//! A missing target fails verification exactly like an evicted member.

use std::cell::RefCell;

use crate::hash::FxHashMap;
use serde::{Deserialize, Serialize};

use super::{Arc, Member, Ordering, QueryEdge, Read, Record, Zalsa};

#[derive(Default)]
struct Registry {
    saved: FxHashMap<*const Record, u32>,
    loaded: FxHashMap<u32, Member>,
}

impl Registry {
    fn id(&mut self, record: *const Record) -> u32 {
        let next = u32::try_from(self.saved.len()).expect("too many cycle members");
        *self.saved.entry(record).or_insert(next)
    }
}

crate::sync::thread_local! {
    static REGISTRY: RefCell<Option<Registry>> = RefCell::default();
}

// Serde visits the ingredients synchronously. A user's serializer may
// also save another database, so install a fresh registry per operation
// and restore the previous one even on panic.
pub(crate) struct Scope(Option<Registry>);

impl Scope {
    pub(crate) fn enter() -> Self {
        Self(REGISTRY.with(|slot| slot.replace(Some(Registry::default()))))
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        REGISTRY.with(|registry| registry.replace(self.0.take()));
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct History {
    root: Option<u32>,
    id: u32,
    panic_member: bool,
    reads: Vec<SavedRead>,
}

#[derive(Debug, Serialize, Deserialize)]
enum SavedRead {
    Member(u32, u32),
    External(QueryEdge),
}

impl History {
    pub(crate) fn save(member: &Member, zalsa: &Zalsa) -> Option<Self> {
        REGISTRY.with(|registry| {
            let mut registry = registry.borrow_mut();
            let registry = registry.as_mut()?;
            let snapshot = member.snapshot();
            let mut reads = Vec::with_capacity(snapshot.len());
            for read in snapshot.iter() {
                reads.push(match read {
                    Read::Member(link, limit) => {
                        SavedRead::Member(registry.id(link.as_ptr()), *limit)
                    }
                    Read::External(edge) => {
                        let ingredient = zalsa.lookup_ingredient(edge.key().ingredient_index());
                        if !ingredient.is_persistable() {
                            return None;
                        }
                        SavedRead::External(*edge)
                    }
                    Read::Untracked => return None,
                });
            }
            Some(Self {
                root: Some(registry.id(member.record.root_ptr())),
                id: registry.id(Arc::as_ptr(&member.record)),
                panic_member: member.has_panic_member(),
                reads,
            })
        })
    }

    pub(crate) fn load<E: serde::de::Error>(self) -> Result<Member, E> {
        REGISTRY.with(|registry| {
            let mut registry = registry.borrow_mut();
            let mut local = Registry::default();
            let registry = registry.as_mut().unwrap_or(&mut local);
            let mut member = registry.loaded.entry(self.id).or_default().clone();
            member.read_count = u32::try_from(self.reads.len()).map_err(E::custom)?;
            if let Some(root) = self.root
                && root != self.id
            {
                let root = registry.loaded.entry(root).or_default();
                member.record.pending.lock().root = Some(Arc::downgrade(&root.record));
            }
            let reads = self
                .reads
                .into_iter()
                .map(|read| match read {
                    SavedRead::Member(id, limit) => {
                        let child = registry.loaded.entry(id).or_default();
                        Read::Member(Arc::downgrade(&child.record), limit)
                    }
                    SavedRead::External(edge) => Read::External(edge),
                })
                // Older snapshots cannot distinguish the publishing head
                // from a provisional read. Recompute after a relevant write.
                .chain(self.root.is_none().then_some(Read::Untracked))
                .collect();
            member
                .record
                .frozen
                .set(reads)
                .map_err(|_| E::custom("duplicate cycle history"))?;
            member.sequence = 1;
            member
                .record
                .published
                .store(member.sequence, Ordering::Release);
            if self.panic_member {
                member.mark_panic_member();
            }
            Ok(member)
        })
    }
}
