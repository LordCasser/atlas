//! ProjectWriteCoordinator — serializes write access to the project DB and
//! coordinates cooperative preemption between foreground queries and background
//! Focus / Bootstrap workers.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::scheduler::FocusPriority;

/// Serializes write access to the project DB and tracks foreground preemption.
pub struct ProjectWriteCoordinator {
    lock: Mutex<()>,
    background_cancelled: Arc<AtomicBool>,
    foreground_depth: AtomicUsize,
    foreground_active: Arc<AtomicBool>,
}

impl Default for ProjectWriteCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectWriteCoordinator {
    pub fn new() -> Self {
        ProjectWriteCoordinator {
            lock: Mutex::new(()),
            background_cancelled: Arc::new(AtomicBool::new(false)),
            foreground_depth: AtomicUsize::new(0),
            foreground_active: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Shared handle to the background-cancellation flag for wiring into
    /// background `LazyBudget` checkpoints.
    pub fn cancellation_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.background_cancelled)
    }

    /// Shared handle to the foreground-active flag for wiring into
    /// `BootstrapManager` cooperative yield checkpoints.
    pub fn foreground_active_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.foreground_active)
    }

    /// Mark an interactive foreground Focus operation as active.
    ///
    /// Immediately pauses low-priority Bootstrap writes and signals background
    /// warming closures to yield at their next checkpoint. Cleared automatically
    /// when the last nested `ForegroundGuard` drops.
    pub fn enter_foreground(&self) -> ForegroundGuard<'_> {
        self.foreground_depth.fetch_add(1, Ordering::AcqRel);
        self.foreground_active.store(true, Ordering::Release);
        self.background_cancelled.store(true, Ordering::Release);
        ForegroundGuard { coordinator: self }
    }

    /// Mark an interactive foreground Focus operation as active, holding an
    /// owned `Arc` handle so callers do not keep a borrow on `self`.
    pub fn enter_foreground_owned(self: &Arc<Self>) -> OwnedForegroundGuard {
        self.foreground_depth.fetch_add(1, Ordering::AcqRel);
        self.foreground_active.store(true, Ordering::Release);
        self.background_cancelled.store(true, Ordering::Release);
        OwnedForegroundGuard {
            coordinator: Arc::clone(self),
        }
    }

    /// Acquire write access. Sync / UserFocus priority preempts background jobs.
    pub fn acquire(&self, priority: FocusPriority) -> WriteGuard<'_> {
        match priority {
            FocusPriority::Sync | FocusPriority::UserFocus => {
                self.background_cancelled.store(true, Ordering::Release);
                WriteGuard {
                    _guard: self.lock.lock().expect("write coordinator lock poisoned"),
                    priority,
                }
            }
            _ => WriteGuard {
                _guard: self.lock.lock().expect("write coordinator lock poisoned"),
                priority,
            },
        }
    }

    /// Check if background jobs should cancel.
    pub fn is_background_cancelled(&self) -> bool {
        self.background_cancelled.load(Ordering::Acquire)
    }

    /// Check if an interactive foreground operation is currently active.
    pub fn is_foreground_active(&self) -> bool {
        self.foreground_active.load(Ordering::Acquire)
    }

    /// Reset cancellation flag (called after sync job completes).
    pub fn reset_cancellation(&self) {
        if self.foreground_depth.load(Ordering::Acquire) == 0 {
            self.background_cancelled.store(false, Ordering::Release);
        }
    }

    /// Enter exclusive mode (e.g., for `atlas index --full`).
    pub fn enter_exclusive(&self) -> ExclusiveGuard<'_> {
        self.background_cancelled.store(true, Ordering::Release);
        ExclusiveGuard {
            _guard: self.lock.lock().expect("write coordinator lock poisoned"),
        }
    }
}

/// RAII guard marking an interactive foreground Focus query active.
pub struct ForegroundGuard<'a> {
    coordinator: &'a ProjectWriteCoordinator,
}

impl Drop for ForegroundGuard<'_> {
    fn drop(&mut self) {
        if self
            .coordinator
            .foreground_depth
            .fetch_sub(1, Ordering::AcqRel)
            == 1
        {
            self.coordinator
                .foreground_active
                .store(false, Ordering::Release);
            self.coordinator
                .background_cancelled
                .store(false, Ordering::Release);
        }
    }
}

/// Owned RAII guard marking an interactive foreground Focus query active.
pub struct OwnedForegroundGuard {
    coordinator: Arc<ProjectWriteCoordinator>,
}

impl Drop for OwnedForegroundGuard {
    fn drop(&mut self) {
        if self
            .coordinator
            .foreground_depth
            .fetch_sub(1, Ordering::AcqRel)
            == 1
        {
            self.coordinator
                .foreground_active
                .store(false, Ordering::Release);
            self.coordinator
                .background_cancelled
                .store(false, Ordering::Release);
        }
    }
}

/// RAII guard for non-exclusive write access.
pub struct WriteGuard<'a> {
    _guard: MutexGuard<'a, ()>,
    pub priority: FocusPriority,
}

/// RAII guard for exclusive write access.
pub struct ExclusiveGuard<'a> {
    _guard: MutexGuard<'a, ()>,
}
