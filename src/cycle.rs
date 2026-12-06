//! Cycle handling
//!
//! Salsa's default cycle handling is quite simple: if we encounter a cycle (that is, if we attempt
//! to execute a query that is already on the active query stack), we panic.
//!
//! By setting `cycle_fn` and `cycle_initial` arguments to `salsa::tracked`, queries can opt-in to
//! fixed-point iteration instead.
//!
//! We call the query which triggers the cycle (that is, the query that is already on the stack
//! when it is called again) the "cycle head". The cycle head is responsible for managing iteration
//! of the cycle. When a cycle is encountered, if the cycle head has `cycle_fn` and `cycle_initial`
//! set, it will call the `cycle_initial` function to generate an "empty" or "initial" value for
//! fixed-point iteration, which will be returned to its caller. Then each query in the cycle will
//! compute a value normally, but every computed value will track the head(s) of the cycles it is
//! part of. Every query's "cycle heads" are the union of all the cycle heads of all the queries it
//! depends on. A memoized query result with cycle heads is called a "provisional value".
//!
//! For example, if `qa` calls `qb`, and `qb` calls `qc`, and `qc` calls `qa`, then `qa` will call
//! its `cycle_initial` function to get an initial value, and return that as its result to `qc`,
//! marked with `qa` as cycle head. `qc` will compute its own provisional result based on that, and
//! return to `qb` a result also marked with `qa` as cycle head. `qb` will similarly compute and
//! return a provisional value back to `qa`.
//!
//! When a query observes that it has just computed a result which contains itself as a cycle head,
//! it recognizes that it is responsible for resolving this cycle and calls its `cycle_fn` to
//! decide what value to use. The `cycle_fn` function is passed the provisional value just computed
//! for that query and the count of iterations so far, and returns the value to use for this
//! iteration. This can be the computed value itself, or a different value (e.g., a fallback value).
//!
//! Each execution gets its own private memo in the version store. A recursive read records
//! the ID of the execution it consumed. Once the outer head and its nested cycles converge in
//! value and revision metadata, the store publishes the selected members together. For each
//! member, subsequent validation checks both its selected execution and the head execution
//! that decided convergence. On unwind, the claim guard discards the private selections.
//!
//! In nested cycle cases, the inner cycles are iterated as part of the outer cycle iteration. This helps
//! to significantly reduce the number of iterations needed to reach a fixpoint. For nested cycles,
//! the inner cycles head will transfer their lock ownership to the outer cycle. This ensures
//! that, over time, the outer cycle will hold all necessary locks to complete the fixpoint iteration.
//! Without this, different threads would compete for the locks of inner cycle heads, leading to potential
//! hangs (but not deadlocks).

use thin_vec::{ThinVec, thin_vec};

use crate::Id;
use crate::hash::FxIndexMap;
use crate::key::DatabaseKeyIndex;

/// The maximum number of times we'll fixpoint-iterate before panicking.
///
/// Should only be relevant in case of a badly configured cycle recovery.
pub const MAX_ITERATIONS: u8 = 200;

/// Cycle recovery strategy: Is this query capable of recovering from
/// a cycle that results from executing the function? If so, how?
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CycleRecoveryStrategy {
    /// Cannot recover from cycles: panic.
    ///
    /// This is the default.
    Panic,

    /// Recovers from cycles by fixpoint iterating and/or falling
    /// back to a sentinel value.
    ///
    /// This choice is computed by the query's `cycle_recovery`
    /// function and initial value.
    Fixpoint,

    /// Recovers from cycles by inserting a fallback value for all
    /// queries that have a fallback, and ignoring any other query
    /// in the cycle (as if they were not computed).
    FallbackImmediate,
}

/// A "cycle head" is the query at which we encounter a cycle; that is, if A -> B -> C -> A, then A
/// would be the cycle head. It returns an "initial value" when the cycle is encountered (if
/// fixpoint iteration is enabled for that query), and then is responsible for re-iterating the
/// cycle until it converges.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "persistence", derive(serde::Serialize, serde::Deserialize))]
pub struct CycleHead {
    pub(crate) database_key_index: DatabaseKeyIndex,
    #[cfg_attr(feature = "persistence", serde(skip))]
    pub(crate) iteration: IterationStamp,
}

impl CycleHead {
    pub const fn new(database_key_index: DatabaseKeyIndex, iteration: IterationStamp) -> Self {
        Self {
            database_key_index,
            iteration,
        }
    }
}

/// Fixpoint iteration within an active solve.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct IterationStamp(u8);

impl IterationStamp {
    pub(crate) const fn increment_iteration(self) -> Option<Self> {
        let next = Self(self.0 + 1);
        if next.iteration() <= MAX_ITERATIONS {
            Some(next)
        } else {
            None
        }
    }

    pub(crate) const fn iteration_as_u32(self) -> u32 {
        self.iteration() as u32
    }

    pub(crate) const fn iteration(self) -> u8 {
        self.0
    }
}

/// The cycle heads that a provisional value depends on and their current iteration stamps.
/// Nested cycles can contribute more than one head.
///
/// Cycle heads are sorted by [`DatabaseKeyIndex`].
#[derive(Clone, Debug, Default)]
#[cfg_attr(
    feature = "persistence",
    derive(serde::Serialize, serde::Deserialize),
    serde(transparent)
)]
pub struct CycleHeads(ThinVec<CycleHead>);

impl CycleHeads {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn iter(&self) -> CycleHeadsIterator<'_> {
        self.0.iter()
    }

    pub(crate) fn ids(&self) -> CycleHeadIdsIterator<'_> {
        CycleHeadIdsIterator { inner: self.iter() }
    }

    /// Iterates over all cycle heads that aren't equal to `own`.
    pub(crate) fn iter_not_eq(&self, own: DatabaseKeyIndex) -> impl Iterator<Item = &CycleHead> {
        self.iter()
            .filter(move |head| head.database_key_index != own)
    }

    pub(crate) fn contains(&self, key: &DatabaseKeyIndex) -> bool {
        self.slot(*key).is_ok()
    }

    /// Pairs each live head in `self` with the live head of the same key in `other`, if any.
    pub(crate) fn left_join<'a>(
        &'a self,
        other: &'a Self,
    ) -> impl Iterator<Item = (&'a CycleHead, Option<&'a CycleHead>)> {
        let mut right = other.0.as_slice();
        self.iter().map(move |left| {
            let key = Self::sort_key(left.database_key_index);
            while let Some((head, rest)) = right.split_first() {
                match Self::sort_key(head.database_key_index).cmp(&key) {
                    std::cmp::Ordering::Less => right = rest,
                    std::cmp::Ordering::Equal => {
                        right = rest;
                        return (left, Some(head));
                    }
                    std::cmp::Ordering::Greater => break,
                }
            }
            (left, None)
        })
    }

    /// Yields the live heads in `self` that are absent from `other`.
    pub(crate) fn difference<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a CycleHead> {
        self.left_join(other)
            .filter_map(|(head, matched)| matched.is_none().then_some(head))
    }

    pub(crate) fn retain_head(&mut self, key: DatabaseKeyIndex) {
        self.0.retain(|head| head.database_key_index == key);
    }

    pub(crate) fn update_iteration_count_mut(
        &mut self,
        key: DatabaseKeyIndex,
        iteration: IterationStamp,
    ) {
        if let Ok(i) = self.slot(key) {
            self.0[i].iteration = iteration;
        }
    }

    #[inline]
    pub(crate) fn extend(&mut self, other: &Self) {
        if other.is_empty() {
            return;
        }

        if self.is_empty() {
            self.0.reserve(other.0.len());
        }

        self.extend_sorted(other.iter().map(|h| (h.database_key_index, h.iteration)));
    }

    pub(crate) fn extend_missing(&mut self, missing: FxIndexMap<DatabaseKeyIndex, IterationStamp>) {
        if missing.is_empty() {
            return;
        }
        self.extend_sorted(
            missing.sorted_unstable_by(|a, _, b, _| Self::sort_key(*a).cmp(&Self::sort_key(*b))),
        );
    }

    /// Extends the set with heads in strictly increasing key order.
    #[cold]
    fn extend_sorted(&mut self, heads: impl Iterator<Item = (DatabaseKeyIndex, IterationStamp)>) {
        if self.is_empty() {
            self.0
                .extend(heads.map(|(key, stamp)| CycleHead::new(key, stamp)));
            return;
        }

        let mut i = 0;
        for (key, stamp) in heads {
            let wanted = Self::sort_key(key);
            while i < self.0.len() && Self::sort_key(self.0[i].database_key_index) < wanted {
                i += 1;
            }
            if i < self.0.len() && Self::sort_key(self.0[i].database_key_index) == wanted {
                Self::merge_stamp(&mut self.0[i], stamp);
            } else {
                // If repeated shifts become costly, append new heads and sort the affected suffix once.
                self.0.insert(i, CycleHead::new(key, stamp));
            }
            i += 1;
        }
    }

    pub(crate) fn insert(
        &mut self,
        database_key_index: DatabaseKeyIndex,
        iteration: IterationStamp,
    ) -> bool {
        match self.slot(database_key_index) {
            Ok(i) => Self::merge_stamp(&mut self.0[i], iteration),
            Err(i) => {
                self.0
                    .insert(i, CycleHead::new(database_key_index, iteration));
                true
            }
        }
    }

    #[inline]
    fn sort_key(key: DatabaseKeyIndex) -> (u64, u32) {
        (key.key_index().as_bits(), key.ingredient_index().as_u32())
    }

    fn slot(&self, key: DatabaseKeyIndex) -> Result<usize, usize> {
        self.0.binary_search_by_key(&Self::sort_key(key), |h| {
            Self::sort_key(h.database_key_index)
        })
    }

    fn merge_stamp(existing: &mut CycleHead, iteration: IterationStamp) -> bool {
        assert_eq!(
            existing.iteration, iteration,
            "Can't merge cycle heads {:?} with different iterations",
            existing.database_key_index
        );
        false
    }
}

impl IntoIterator for CycleHeads {
    type Item = CycleHead;
    type IntoIter = <ThinVec<Self::Item> as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

pub type CycleHeadsIterator<'a> = std::slice::Iter<'a, CycleHead>;

impl<'a> std::iter::IntoIterator for &'a CycleHeads {
    type Item = &'a CycleHead;
    type IntoIter = CycleHeadsIterator<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl From<CycleHead> for CycleHeads {
    fn from(value: CycleHead) -> Self {
        Self(thin_vec![value])
    }
}

#[derive(Clone)]
pub struct CycleHeadIdsIterator<'a> {
    inner: CycleHeadsIterator<'a>,
}

impl Iterator for CycleHeadIdsIterator<'_> {
    type Item = crate::Id;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner
            .next()
            .map(|head| head.database_key_index.key_index())
    }
}

/// The context that the cycle recovery function receives when a query cycle occurs.
pub struct Cycle<'a> {
    pub(crate) head_ids: CycleHeadIdsIterator<'a>,
    pub(crate) id: Id,
    pub(crate) iteration: u32,
}

impl Cycle<'_> {
    /// An iterator that outputs the [`Id`]s of the current cycle heads.
    /// This always contains the [`Id`] of the current query but it can contain additional cycle head [`Id`]s
    /// if this query is nested in an outer cycle or if it has nested cycles.
    /// The order of these IDs is unspecified.
    pub fn head_ids(&self) -> CycleHeadIdsIterator<'_> {
        self.head_ids.clone()
    }

    /// The [`Id`] of the query that the current cycle recovery function is processing.
    pub fn id(&self) -> Id {
        self.id
    }

    /// The counter of the current fixed point iteration.
    pub fn iteration(&self) -> u32 {
        self.iteration
    }
}
