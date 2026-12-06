//! Cooperative cancellation and memory budget hooks for `cetra-format`.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::FormatError;

/// Cooperative cancellation hook polled by long-running scans and searches.
pub trait CancelFlag: Send + Sync {
    /// Returns `true` once cancellation has been requested.
    fn is_cancelled(&self) -> bool;
}

/// Lock-free atomic [`CancelFlag`].
#[derive(Debug, Default)]
pub struct AtomicCancelFlag(AtomicBool);

impl AtomicCancelFlag {
    /// Creates an active (non-cancelled) flag.
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Marks the flag cancelled.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
}

impl CancelFlag for AtomicCancelFlag {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Synchronous memory budget hook for `DecodedFlatColumn::take`, `DecodedColumn::take`,
/// and `CetraReader` scans.
pub trait MemoryBudget {
    /// Attempts to grow the reserved byte count by `delta`.
    fn try_grow(&mut self, delta: usize) -> Result<(), FormatError>;

    /// Releases up to `delta` reserved bytes.
    fn shrink(&mut self, delta: usize);

    /// Current reserved byte count.
    fn size(&self) -> usize;
}

/// Standalone fixed-cap [`MemoryBudget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedMemoryBudget {
    limit: usize,
    used: usize,
}

impl FixedMemoryBudget {
    /// Creates a budget capped at `limit` bytes with `used = 0`.
    pub const fn new(limit: usize) -> Self {
        Self { limit, used: 0 }
    }

    /// Maximum allowed bytes.
    pub const fn limit(&self) -> usize {
        self.limit
    }
}

impl MemoryBudget for FixedMemoryBudget {
    fn try_grow(&mut self, delta: usize) -> Result<(), FormatError> {
        let next = self
            .used
            .checked_add(delta)
            .ok_or(FormatError::MemoryExceeded)?;
        if next > self.limit {
            return Err(FormatError::MemoryExceeded);
        }
        self.used = next;
        Ok(())
    }

    fn shrink(&mut self, delta: usize) {
        self.used = self.used.saturating_sub(delta);
    }

    fn size(&self) -> usize {
        self.used
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_cancel_flag_and_fixed_budget_behave_as_expected() {
        let flag = AtomicCancelFlag::new();
        assert!(!flag.is_cancelled());
        flag.cancel();
        assert!(flag.is_cancelled());

        let mut budget = FixedMemoryBudget::new(100);
        assert_eq!(budget.limit(), 100);
        assert_eq!(budget.size(), 0);
        budget.try_grow(60).unwrap();
        assert_eq!(budget.size(), 60);
        assert!(matches!(
            budget.try_grow(41),
            Err(FormatError::MemoryExceeded)
        ));
        assert_eq!(budget.size(), 60);
        budget.shrink(25);
        assert_eq!(budget.size(), 35);
        budget.shrink(100);
        assert_eq!(budget.size(), 0);
    }
}
