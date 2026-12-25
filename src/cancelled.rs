use std::fmt;
use std::panic::{self, UnwindSafe};

/// A panic payload indicating that execution of a salsa query was cancelled.
#[derive(Debug)]
#[non_exhaustive]
pub enum Cancelled {
    /// The query was operating but the local database execution has been cancelled.
    Local,

    /// The query was operating on revision R, but there is a pending write to move to revision R+1.
    PendingWrite,

    /// The query was blocked on another thread, and that thread panicked.
    PropagatedPanic,

    /// A query abandoned a wait and can be retried.
    ///
    /// Waiting could deadlock a suspended query on the same thread, or the caller
    /// requested [`crate::with_abandon_on_contention`]. A scheduler can skip speculative
    /// work or requeue it after the owner makes progress.
    StackInversion,
}

impl Cancelled {
    #[cold]
    pub(crate) fn throw(self) -> ! {
        // We use resume and not panic here to avoid running the panic
        // hook (that is, to avoid collecting and printing backtrace).
        panic::resume_unwind(Box::new(self));
    }

    /// Resumes a caught cancellation on the handle executing the destination query.
    ///
    /// Use this when forwarding a cancellation through a scheduler or across a catch
    /// boundary. A stack inversion causes claims on the destination handle to be
    /// released for retry as that handle unwinds.
    pub fn resume(self, db: &dyn crate::Database) -> ! {
        match self {
            Self::StackInversion => db.zalsa_local().unwind_stack_inversion(),
            Self::PendingWrite => db.zalsa_local().unwind_pending_write(),
            Self::Local => db.zalsa_local().unwind_cancelled(),
            Self::PropagatedPanic => {
                db.zalsa_local().clear_unwinding_cancellation();
                self.throw()
            }
        }
    }

    /// Runs `f`, and catches any salsa cancellation.
    pub fn catch<F, T>(f: F) -> Result<T, Cancelled>
    where
        F: FnOnce() -> T + UnwindSafe,
    {
        match panic::catch_unwind(f) {
            Ok(t) => Ok(t),
            Err(payload) => match payload.downcast() {
                Ok(cancelled) => {
                    crate::attach::clear_attached_unwind_state();
                    Err(*cancelled)
                }
                Err(payload) => panic::resume_unwind(payload),
            },
        }
    }
}

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let why = match self {
            Cancelled::Local => "local cancellation request",
            Cancelled::PendingWrite => "pending write",
            Cancelled::PropagatedPanic => "propagated panic",
            Cancelled::StackInversion => "stack inversion or query contention",
        };
        f.write_str("cancelled because of ")?;
        f.write_str(why)
    }
}

impl std::error::Error for Cancelled {}
