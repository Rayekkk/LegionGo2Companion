// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The conflict guard: nothing runs while a standalone predecessor is installed. One failed scan closes the calls while
//! it lasts; a conflict, or [`FAILURE_LIMIT`] failed scans in a row, stops the modules until the plugin starts again
//! (what they gave back could have been taken over meanwhile).

use std::rc::Rc;
use std::time::Duration;

use super::Core;
use crate::diag::{Key, shown};

const CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// About 15 s.
const FAILURE_LIMIT: u32 = 3;

impl Core {
    pub(super) async fn watch_conflicts(self: Rc<Self>) {
        while !self.wait_or_close(CHECK_INTERVAL).await {
            self.check_conflicts().await;
        }
    }

    /// Calls use the last scan; only the very first one scans itself.
    pub(super) async fn scanned(self: &Rc<Self>) {
        if self.scans.get() == 0 {
            self.check_conflicts().await;
        }
    }

    pub(super) async fn check_conflicts(self: &Rc<Self>) {
        self.scan_once().await;
        if !self.blocked.get() {
            return;
        }
        if self.started.replace(false) {
            self.stop_modules();
            dk::plugin::warn!("[legiongo2companion] all module workers stopped by conflict guard");
        }
        self.updates.close().await;
        self.firmware.close().await;
    }

    /// One scan; whoever comes while it runs shares it.
    async fn scan_once(&self) {
        let seen = self.scans.get();
        let _one = self.scan.lock().await;
        if self.scans.get() != seen {
            return;
        }
        let before = (
            self.blocked.get(),
            self.installed.borrow().clone(),
            self.scan_error.borrow().clone(),
        );
        // a short retry, so one passing error does not refuse calls
        for attempt in 1..=3 {
            let (conflicts, diag) = (self.conflicts.clone(), self.env.diag.clone());
            let found = dk::blocking(move || {
                conflicts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .scan(&diag)
            });
            match found.await {
                Ok(found) => {
                    *self.installed.borrow_mut() = found;
                    self.scan_error.borrow_mut().clear();
                    self.scan_failures.set(0);
                    break;
                }
                Err(error) if attempt == 3 => {
                    *self.scan_error.borrow_mut() = shown(&error);
                    self.scan_failures.set(self.scan_failures.get() + 1);
                    self.plugin_event("guard_inspection_failed")
                        .failure()
                        .error(&error)
                        .repeat()
                        .log();
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        self.scans.set(seen + 1);
        let conflicts = self.installed.borrow().len();
        if conflicts > 0 || self.scan_failures.get() >= FAILURE_LIMIT {
            self.blocked.set(true);
        }
        let failed = !self.scan_error.borrow().is_empty();
        let now = (
            self.blocked.get(),
            self.installed.borrow().clone(),
            self.scan_error.borrow().clone(),
        );
        if now == before {
            return;
        }
        let shut = self.shut();
        let state = if shut { "blocked" } else { "clear" };
        let reason = match failed {
            true => "inspection_unavailable",
            false => "conflict_scan",
        };
        let event = self
            .env
            .diag
            .transition("plugin", "guard", state)
            .with(Key::Count, conflicts)
            .with(Key::Reason, reason);
        if shut { event.warning() } else { event }.log();
        self.publish();
    }
}
