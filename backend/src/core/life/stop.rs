// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Stopping: Decky kills the plugin 5 s after it asked.
//!
//! Every module hears of the stop first, the fan before the others; then all unload at once, each after its own
//! running call only, so a Wi-Fi change that takes a minute holds back nothing but Wi-Fi. What is not done within
//! [`STOP_LIMIT`] is logged and left: a call ends at its next `op.check()`, its journal on the disk finishes or undoes
//! the change at the next start, and a switch of a module goes on from the saved choice.

use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use tokio::time::{Instant, timeout_at};

use super::switch::no_panic;
use super::{Choice, Core, Held, join};
use crate::core::work::{Kind, PAUSED, PAUSED_TEXT, spawn};
use crate::core::{Name, Stop};
use crate::diag::Key;
use dk::Error;

/// For everything; the rest of Decky's 5 s is for the uninstall step and the log.
pub const STOP_LIMIT: Duration = Duration::from_secs(4);
/// What the uninstall step gets even when the stop took all of that.
const UNINSTALL_LIMIT: Duration = Duration::from_millis(500);
/// How long running controller work is waited for before their firmware may be written.
const MAINTENANCE_LIMIT: Duration = Duration::from_secs(5);

impl Core {
    /// Tell every module to stop and begin to unload the started ones; [`super::Slot::unloaded`] says when each has.
    pub(super) fn stop_modules(self: &Rc<Self>) {
        let mut order = Name::ALL;
        order.sort_by_key(|name| *name != Name::Fan);
        for name in order {
            let slot = self.slot(name);
            slot.stop.borrow().request();
            slot.module.closing();
        }
        for name in order {
            let slot = self.slot(name);
            if !slot.applies() || !(slot.enabled() || slot.choice().pending) {
                continue;
            }
            slot.unloading.set(true);
            let me = self.clone();
            spawn(&self.env.diag, async move {
                let _held = me.hold(&[name]).await;
                me.finish_stage(name, "_unload", me.stop_module(name).await);
                me.slot(name).unloaded.request();
            });
        }
    }

    fn finish_stage(&self, name: Name, stage: &str, result: Result<(), Error>) {
        if let Err(error) = result {
            self.env
                .diag
                .event(name.as_str(), "module_stage_failed")
                .failure()
                .with(Key::Stage, stage)
                .error(&error)
                .log();
        }
    }

    /// Those of `waits` that did not end until `deadline`, with an event that names them.
    async fn wait_all(&self, waits: Vec<(Name, Stop)>, deadline: Instant, event: &str) {
        let mut late = vec![];
        for (name, done) in waits {
            if timeout_at(deadline, done.wait()).await.is_err() {
                late.push(name);
            }
        }
        if !late.is_empty() {
            self.plugin_event(event)
                .warning()
                .with(Key::Modules, join(&late))
                .log();
        }
    }

    /// `_unload`.
    pub async fn unload(self: &Rc<Self>) {
        self.plugin_event("shutdown_started").log();
        let deadline = Instant::now() + STOP_LIMIT;
        self.stop_by.set(Some(deadline));
        self.closing.request();
        if self.started.replace(false) {
            self.stop_modules();
        }
        let rest = run_aside({
            let me = self.clone();
            async move {
                me.desktop.close().await;
                me.updates.close().await;
                me.firmware.close().await;
                me.wait_for_jobs().await;
            }
        });
        let unloading = self.slots.iter().filter(|s| s.unloading.get());
        let unloading = unloading.map(|s| (s.name, s.unloaded.clone())).collect();
        self.wait_all(unloading, deadline, "module_stop_timeout")
            .await;
        let deadline = deadline.max(Instant::now() + Duration::from_millis(100));
        if timeout_at(deadline, rest.wait()).await.is_err() {
            self.plugin_event("shutdown_extras_timeout").warning().log();
        }
        dk::plugin::info!("[legiongo2companion] unloaded");
        self.plugin_event("shutdown_completed").log();
        self.close_log().await;
    }

    /// The file is written and closed, but a slow disk does not cost the uninstall step its time.
    async fn close_log(&self) {
        let diag = self.env.diag.clone();
        let close = dk::blocking(move || {
            diag.close();
            Ok(())
        });
        let _ = tokio::time::timeout(UNINSTALL_LIMIT, close).await;
    }

    /// `_uninstall`, also before every update: the hardware goes back to the system, the choices stay. A plugin the
    /// conflict guard kept closed owned nothing: it does not touch what the other plugin set.
    pub async fn uninstall(self: &Rc<Self>) {
        if !self.closing.requested() {
            self.unload().await;
        }
        self.env.diag.reopen();
        self.plugin_event("uninstall_started").log();
        let desktop = run_aside({
            let me = self.clone();
            async move { me.desktop.uninstall().await }
        });
        let now = Instant::now();
        let deadline = self.stop_by.get().unwrap_or(now).max(now + UNINSTALL_LIMIT);
        if self.ever_started.get() && !self.shut() {
            let slots = self.slots.iter().filter(|s| s.applies());
            let waits = slots.map(|slot| {
                let (me, name) = (self.clone(), slot.name);
                let done = run_aside(async move { me.uninstall_module(name).await });
                (name, done)
            });
            self.wait_all(waits.collect(), deadline, "module_uninstall_timeout")
                .await;
        }
        let _ = timeout_at(deadline, desktop.wait()).await;
        self.plugin_event("uninstall_completed").log();
        dk::plugin::info!("[legiongo2companion] uninstalled");
        self.env.diag.close();
    }

    async fn uninstall_module(self: Rc<Self>, name: Name) {
        let slot = self.slot(name);
        if slot.unloading.get() {
            slot.unloaded.wait().await; // never beside a start or an unload that takes long
        }
        let _held = self.hold(&[name]).await;
        if slot.choice().pending {
            return self.withdraw(name, "module_recovery_failed").await;
        }
        if !slot.enabled() {
            return;
        }
        if name == Name::Wifi {
            self.keep_band().await;
        }
        let gone = no_panic(slot.module.uninstall(self.op(name, Kind::Cleanup))).await;
        self.env.shared.drain(name).await;
        self.finish_stage(name, "_uninstall", gone);
    }

    /// Decky also uninstalls before every update, and Wi-Fi's uninstall puts the system's network files back: the next
    /// start restores the band policy saved here.
    async fn keep_band(&self) {
        let slot = self.slot(Name::Wifi);
        if slot.choice().update {
            return; // still the one of an earlier update
        }
        let kept = async {
            // a policy that still waits is the user's choice; the live state is only what came before it
            let resume = match slot.choice().resume {
                waits if !waits.is_empty() => waits,
                _ => {
                    let op = self.op(Name::Wifi, Kind::Cleanup);
                    no_panic(slot.module.resume(op)).await?
                }
            };
            let kept = Choice {
                update: true,
                resume,
                ..Choice::on()
            };
            self.choose(Name::Wifi, |_| Some(kept)).await
        };
        if let Err(error) = kept.await {
            self.env
                .diag
                .event("wifi", "band_policy_not_kept")
                .warning()
                .error(&error)
                .log();
        }
    }

    /// Close the controllers to the plugin while fwupd writes them, after what runs there has ended. Dropping the
    /// result opens them again.
    pub async fn maintenance(self: &Rc<Self>) -> Result<Maintenance, Error> {
        if !self.env.shared.pause() {
            let text = "Controller maintenance is already in progress.";
            return Err(Error::new(PAUSED, text).into_refusal());
        }
        let maintenance = Maintenance(self.clone());
        let idle = async {
            let held: Held = self
                .hold(&[Name::Controller, Name::Rgb, Name::Vibration])
                .await;
            drop(held);
            for name in Name::ALL.into_iter().filter(|n| n.is_controller()) {
                self.env.shared.drain(name).await;
            }
        };
        match tokio::time::timeout(MAINTENANCE_LIMIT, idle).await {
            Ok(()) => Ok(maintenance),
            Err(_) => Err(Error::refusal(
                "Controller settings are still being applied. Try again.",
            )),
        }
    }

    /// Call it before reading or writing the controllers outside a module.
    pub fn controllers_open(&self) -> Result<(), Error> {
        match self.env.shared.paused() {
            true => Err(Error::new(PAUSED, PAUSED_TEXT).into_refusal()),
            false => Ok(()),
        }
    }
}

/// Run a task beside this one; the signal says it ended. It goes on when nobody waits for it any more.
fn run_aside(task: impl Future<Output = ()> + 'static) -> Stop {
    let done = Stop::default();
    let ended = End(done.clone());
    tokio::task::spawn_local(async move {
        let _ended = ended;
        task.await;
    });
    done
}

struct End(Stop);

impl Drop for End {
    fn drop(&mut self) {
        self.0.request();
    }
}

/// The controllers are closed to the plugin; see [`Core::maintenance`].
#[must_use]
pub struct Maintenance(Rc<Core>);

impl Maintenance {
    /// One that is on already: dropping it ends it.
    pub(super) fn end(core: &Rc<Core>) -> Self {
        Self(core.clone())
    }
}

impl Drop for Maintenance {
    fn drop(&mut self) {
        self.0.env.shared.resume();
        for slot in self.0.slots.iter().filter(|s| s.name.is_controller()) {
            slot.module.resumed();
            self.0.settle(slot.name); // what the pause cut short or left out
        }
    }
}
