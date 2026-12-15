//! Bridges gateway in-flight inference state into the native Windows taskbar progress indicator.
//!
//! The desktop shell polls this helper from its periodic UI refresh loop. The platform call only
//! fires when the desired state actually changes, and a failed application (for example because
//! the main window has not been created yet) is retried on the next tick instead of blocking.

use basalt_platform::taskbar::set_taskbar_progress;

/// Change-gated mirror of "inference is active" state for the taskbar progress indicator.
#[derive(Default)]
pub(super) struct TaskbarProgressSync {
    /// Taskbar state last confirmed applied by the platform layer (`None` = nothing applied yet).
    last_applied: Option<bool>,
}

impl TaskbarProgressSync {
    /// Requests `desired` taskbar state, calling the platform layer only when it differs from
    /// the last successfully applied state.
    pub(super) fn sync(&mut self, desired: bool) {
        self.sync_with(desired, set_taskbar_progress);
    }

    /// Shared state machine behind `sync`; `apply` is injected so tests can observe the gating
    /// without touching Win32.
    fn sync_with(&mut self, desired: bool, apply: impl FnOnce(bool) -> bool) {
        if self.last_applied == Some(desired) {
            return;
        }
        if apply(desired) {
            self.last_applied = Some(desired);
        } else {
            log::debug!("taskbar progress state {desired} not applied; retrying next tick");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use super::TaskbarProgressSync;

    #[test]
    fn platform_call_fires_only_on_state_change() {
        let calls: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
        let mut sync = TaskbarProgressSync::default();
        let mut record = |desired: bool| {
            sync.sync_with(desired, |value| {
                calls.borrow_mut().push(value);
                true
            });
        };
        record(false);
        record(false);
        record(true);
        record(true);
        record(false);
        assert_eq!(*calls.borrow(), vec![false, true, false]);
    }

    #[test]
    fn failed_application_is_retried_until_it_succeeds() {
        let calls: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
        let attempts = Cell::new(0usize);
        let mut sync = TaskbarProgressSync::default();
        for _ in 0..3 {
            sync.sync_with(true, |value| {
                calls.borrow_mut().push(value);
                attempts.set(attempts.get() + 1);
                attempts.get() >= 3
            });
        }
        assert_eq!(attempts.get(), 3);
        assert_eq!(*calls.borrow(), vec![true; 3]);
        // State is now confirmed, so further syncs for the same value are no-ops.
        sync.sync_with(true, |value| {
            calls.borrow_mut().push(value);
            true
        });
        assert_eq!(calls.borrow().len(), 3);
    }

    #[test]
    fn idle_state_is_only_applied_once_after_activity() {
        let calls: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
        let mut sync = TaskbarProgressSync::default();
        sync.sync_with(true, |value| {
            calls.borrow_mut().push(value);
            true
        });
        sync.sync_with(false, |value| {
            calls.borrow_mut().push(value);
            true
        });
        sync.sync_with(false, |value| {
            calls.borrow_mut().push(value);
            true
        });
        assert_eq!(*calls.borrow(), vec![true, false]);
    }
}
