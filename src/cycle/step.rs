//! Dependencies of a single execution inside a fixpoint computation.
//!
use std::fmt;
use std::sync::Arc;

use crate::zalsa_local::{OriginAndExtra, QueryOriginRef};

pub(crate) struct Step {
    origin: OriginAndExtra,
}

impl fmt::Debug for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Step")
            .field("origin", &self.origin)
            .finish()
    }
}

impl Step {
    pub(crate) fn new(origin: OriginAndExtra) -> Arc<Self> {
        Arc::new(Self { origin })
    }

    pub(crate) fn origin(&self) -> QueryOriginRef<'_> {
        self.origin.origin()
    }

    pub(crate) fn untracked(&self) -> bool {
        matches!(self.origin(), QueryOriginRef::DerivedUntracked(_))
    }
}

#[cfg(feature = "salsa_unstable")]
pub(crate) mod memory {
    use std::cell::RefCell;
    use std::sync::Arc;

    use super::Step;
    use crate::hash::FxHashSet;

    type Seen = FxHashSet<*const Step>;
    thread_local! {
        // Metadata for one database report is collected through heterogeneous
        // ingredient and memo vtables. Account shared allocations just once
        // across their calls, on the first memo that reaches them.
        static SEEN: RefCell<Option<Seen>> = const { RefCell::new(None) };
    }

    pub(crate) struct Report(Option<Seen>);

    impl Report {
        pub(crate) fn start() -> Self {
            Self(SEEN.replace(Some(Default::default())))
        }
    }

    impl Drop for Report {
        fn drop(&mut self) {
            SEEN.replace(self.0.take());
        }
    }

    pub(crate) fn size(root: &Arc<Step>) -> usize {
        SEEN.with_borrow_mut(|seen| {
            let mut fallback = Seen::default();
            let seen = seen.as_mut().unwrap_or(&mut fallback);
            let mut pending = smallvec::SmallVec::<[&Arc<Step>; 4]>::new();
            pending.push(root);
            let mut size = 0;
            while let Some(step) = pending.pop() {
                if !seen.insert(Arc::as_ptr(step)) {
                    continue;
                }
                size += size_of::<Step>() + 2 * size_of::<usize>() + step.origin.allocation_size();
            }
            size
        })
    }
}
