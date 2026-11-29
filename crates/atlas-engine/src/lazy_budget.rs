use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Window-level budget for cancellable on-demand (lazy) extraction.
///
/// Mechanism type: CS “lazy” = work stops when the enclosing Focus window budget
/// is exhausted or an external foreground preemption signal fires. Focus passes
/// one instance through every structural extraction in a `FocusWindow`, so
/// individual files cannot reset the enclosing query window.
#[derive(Debug)]
pub struct LazyBudget {
    budget_ms: u64,
    start: std::time::Instant,
    /// Set when budget is exhausted — consumed by CancelCheck impl.
    cancelled: AtomicBool,
    /// Optional external preemption signal (e.g. `ProjectWriteCoordinator`
    /// background cancellation when an interactive foreground query arrives).
    external_cancel: Option<Arc<AtomicBool>>,
    /// Optional shutdown flag set when the enclosing runtime drops.
    shutdown_cancel: Option<Arc<AtomicBool>>,
}

impl LazyBudget {
    /// Create a structural budget using the caller's enclosing time window.
    #[cfg(test)]
    pub(crate) fn for_duration_ms(budget_ms: u64) -> Self {
        Self::for_duration_with_cancel(budget_ms, None, None)
    }

    /// Create a structural budget bound to a wall-clock duration and optional
    /// cooperative preemption / shutdown flags.
    pub(crate) fn for_duration_with_cancel(
        budget_ms: u64,
        external_cancel: Option<Arc<AtomicBool>>,
        shutdown_cancel: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            budget_ms,
            start: std::time::Instant::now(),
            cancelled: AtomicBool::new(false),
            external_cancel,
            shutdown_cancel,
        }
    }

    /// Milliseconds elapsed since creation.
    pub fn elapsed_ms(&self) -> u128 {
        self.start.elapsed().as_millis()
    }

    /// Whether the time budget has been exceeded.
    pub fn time_exceeded(&self) -> bool {
        self.elapsed_ms() >= self.budget_ms as u128
    }
}

impl extraction::CancelCheck for LazyBudget {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
            || self
                .external_cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
            || self
                .shutdown_cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
            || self.time_exceeded()
    }
}

#[cfg(test)]
mod tests {
    use super::LazyBudget;
    use extraction::CancelCheck;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn duration_budget_is_cancelled_when_zero() {
        let budget = LazyBudget::for_duration_ms(0);

        assert!(
            budget.is_cancelled(),
            "a zero-duration caller window must cancel extraction immediately"
        );
    }

    #[test]
    fn positive_duration_budget_starts_active() {
        let budget = LazyBudget::for_duration_ms(18_000);

        assert!(
            !budget.is_cancelled(),
            "a positive-duration caller window should not start cancelled"
        );
    }

    #[test]
    fn external_cancel_flag_preempts_active_budget() {
        let flag = Arc::new(AtomicBool::new(false));
        let budget = LazyBudget::for_duration_with_cancel(18_000, Some(Arc::clone(&flag)), None);
        assert!(!budget.is_cancelled());
        flag.store(true, Ordering::Release);
        assert!(budget.is_cancelled());
    }
}
