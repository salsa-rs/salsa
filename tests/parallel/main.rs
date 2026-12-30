#![cfg(feature = "inventory")]

mod setup;
mod signal;

// The first outcome is required when signals enforce the test's ordering.
// Without signals the operation may also finish before its interruption.
macro_rules! assert_outcome {
    ($actual:expr, $expected:pat, without_signals: $other:pat $(,)?) => {
        match $actual {
            $expected => {}
            $other if !$crate::signal::ENABLED => {}
            actual => panic!("unexpected result for {}: {actual:?}", stringify!($actual)),
        }
    };
}

mod cancellation_in_fixpoint;
mod cancellation_token_cycle_nested;
mod cancellation_token_multi_blocked;
mod cancellation_token_recomputes;
mod claim_during_unwind;
mod cycle_a_t1_b_t2;
mod cycle_a_t1_b_t2_fallback;
mod cycle_ab_peeping_c;
mod cycle_iteration_mismatch;
mod cycle_merge_after_panic;
mod cycle_nested_deep;
mod cycle_nested_deep_conditional;
mod cycle_nested_deep_conditional_changed;
mod cycle_nested_deep_panic;
mod cycle_nested_three_threads;
mod cycle_nested_three_threads_changed;
mod cycle_nested_transfer;
mod cycle_panic;
mod cycle_provisional_depending_on_itself;
mod cycle_transfer;
mod cycle_transfer_owner_panic;
mod lru_eviction_cancels_cycle;
mod memo_table_first_insert;
mod memo_table_promotion;

#[cfg(not(feature = "shuttle"))]
pub(crate) mod sync {
    pub use std::sync::*;
    pub use std::thread;

    pub fn check(f: impl Fn() + Send + Sync + 'static) {
        f();
    }
}

#[cfg(feature = "shuttle")]
pub(crate) mod sync {
    pub use shuttle::sync::*;
    pub use shuttle::thread;

    pub fn check(f: impl Fn() + Send + Sync + Copy + 'static) {
        // Replay the first execution before any subsequent runs can hide leaked state.
        shuttle::check_uncontrolled_nondeterminism(f, 1);

        let mut config = shuttle::Config::default();
        config.stack_size = 1024 * 1024;
        let scheduler = shuttle::scheduler::PctScheduler::new(50, 2500);
        shuttle::Runner::new(scheduler, config).run(f);
    }
}

/// Shuttle already repeats the test under different schedules.
fn check_repeated(count: usize, test: fn()) {
    let count = if cfg!(any(miri, feature = "shuttle")) {
        1
    } else {
        count
    };
    for _ in 0..count {
        sync::check(test);
    }
}

pub(crate) use setup::*;
