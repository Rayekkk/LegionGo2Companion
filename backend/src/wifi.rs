// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Wi-Fi: which bands the console connects to, and a way back when a change of that goes wrong.
//!
//! - `parse` reads what the programs print and edits iwd's file, `hw` runs them and touches files;
//! - `link` is the connection now and bringing it back, `scan` what is in reach, `status` what the panel shows;
//! - `transaction` is the journal, the rollback and the guard's timer; `policy`, `manual` and `monitor` are the three
//!   operations that go through it, `guard` the process that undoes one when the plugin died during it.

mod guard;
mod hw;
mod link;
mod manual;
mod monitor;
mod parse;
mod policy;
mod scan;
mod status;
#[cfg(test)]
mod tests;
mod transaction;

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::rpc::{fail, ok};
use dk::{Error, Map, Value, json};

use crate::core::device::{Console, Device};
use crate::core::work::{Monitor, Op, STOPPED, Stop};
use crate::core::{Env, Fut, Module, require_ok};
use crate::diag::{Key, shown};
use hw::{Memory, Net, Runner, System};
use parse::{BAND_POLICY_OFF, is_band_policy};

pub use guard::guard;

/// How long a call waits for the guard or the monitor to finish its own change.
const LOCK_LIMIT: Duration = Duration::from_secs(120);

fn family_for_console(console: Option<Console>) -> (&'static str, &'static str) {
    match console {
        Some(Console::Go1) => ("legion_go", "Legion Go"),
        Some(Console::GoS) => ("legion_go_s", "Legion Go S"),
        Some(Console::Go2) => ("legion_go_2", "Legion Go 2"),
        None => ("unknown", "Unknown Device"),
    }
}

fn is_supported_family(family: &str) -> bool {
    matches!(family, "legion_go" | "legion_go_s" | "legion_go_2")
}

fn refusal(error: &str, message: &str, extra: Map<String, Value>) -> Value {
    let mut answer = json!({"success": false, "error": error, "message": message});
    if let Some(fields) = answer.as_object_mut() {
        fields.extend(extra);
    }
    answer
}

/// The answer as the panel reads it: a refusal carries its code and the state too.
fn answer(mut result: Value) -> Value {
    let success = result.as_object_mut().and_then(|r| r.remove("success"));
    if success == Some(json!(true)) {
        return ok(Some(result));
    }
    let texts = ["message", "detail"].map(|key| result[key].as_str().unwrap_or_default());
    let texts: Vec<&str> = texts.into_iter().filter(|text| !text.is_empty()).collect();
    let text = match texts.is_empty() {
        true => "The operation could not be verified.".to_owned(),
        false => texts.join(" — "),
    };
    fail(text, Some(result))
}

/// The Wi-Fi module.
pub struct Wifi {
    memory: Arc<Mutex<Memory>>,
    runner: Arc<dyn Runner>,
    /// Started and not unloaded: only then may the monitor run.
    ready: Cell<bool>,
    monitor: RefCell<Option<(Stop, Monitor)>>,
}

impl Wifi {
    /// Create the module.
    pub fn new(_env: &Env) -> Self {
        Self::with_runner(Arc::new(System))
    }

    fn with_runner(runner: Arc<dyn Runner>) -> Self {
        Self {
            memory: Arc::default(),
            runner,
            ready: Cell::new(false),
            monitor: RefCell::new(None),
        }
    }

    fn net(&self, op: &Op) -> Net {
        Net::of(op, &self.memory, &self.runner)
    }

    /// Run the monitor when the saved policy is "Prefer", also after a change of it was refused or failed, and while a
    /// change waits for its network.
    async fn start_monitor(&self, op: &Op) {
        let net = self.net(op);
        let wanted = op
            .blocking(move |_| {
                Ok(Net::prefers_high_bands(&net.load_settings()?) || net.unfinished())
            })
            .await;
        if !self.ready.get() || !wanted.unwrap_or(false) {
            return;
        }
        let cut = Stop::default();
        let monitor = op.monitor(|op| {
            let net = self.net(&op).cut_by(&cut);
            monitor::run(op, net)
        });
        *self.monitor.borrow_mut() = Some((cut, monitor));
    }

    /// Its thread finishes a reconnection it has begun; the lock makes the next change wait for that.
    async fn stop_monitor(&self) {
        let running = self.monitor.borrow_mut().take();
        if let Some((cut, monitor)) = running {
            cut.request();
            monitor.stop().await;
        }
    }

    /// One change of the network, under the lock shared with the guard.
    async fn locked(
        &self,
        op: &Op,
        mut no_lock: Value,
        change: impl FnOnce(&Net) -> Result<Value, Error> + Send + 'static,
    ) -> Result<Value, Error> {
        let net = self.net(op);
        op.blocking(move |_| {
            let reason = match net.lock(LOCK_LIMIT) {
                Ok(Some(_lock)) => {
                    return match change(&net) {
                        Err(error) if error.name() != STOPPED => {
                            let event = net.event("wifi_change_failed").failure();
                            event.error(&error).log();
                            Ok(status::unexpected(&error))
                        }
                        result => result,
                    };
                }
                Ok(None) => "Another WiFi change is still running.".to_owned(),
                Err(error) if error.name() == STOPPED => return Err(error),
                Err(error) => shown(&error),
            };
            let event = net.event("band_policy_failed").failure();
            event.with(Key::Stage, "lock").detail(&reason).log();
            no_lock["detail"] = json!(reason);
            Ok(no_lock)
        })
        .await
    }

    async fn set_policy(&self, op: &Op, args: Vec<Value>) -> Result<Value, Error> {
        let mut args = args.into_iter();
        let mode = args.next().unwrap_or_default();
        let unverified = args.next().unwrap_or(Value::Bool(false));
        self.stop_monitor().await;
        let no_lock = json!({
            "success": false,
            "error": "band_policy_lock_failed",
            "message": "The cross-process rollback lock is unavailable.",
            "rolled_back": false,
        });
        let change = move |net: &Net| net.set_band_policy(&mode, &unverified);
        let result = self.locked(op, no_lock, change).await;
        self.start_monitor(op).await;
        result.map(answer)
    }
}

impl Module for Wifi {
    fn applicable<'a>(&'a self, _env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        let mut memory = self.memory.lock().unwrap_or_else(|e| e.into_inner());
        memory.console = device.console;
        Box::pin(async { Ok(true) })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            let net = self.net(&op);
            op.blocking(move |_| {
                let lock = net.lock(LOCK_LIMIT)?;
                if lock.is_none() || (net.recover().is_err() && !net.only_connection_left()) {
                    return Err(Error::refusal(
                        "Unresolved WiFi recovery state remains on disk.",
                    ));
                }
                net.save_device()?;
                net.check()
            })
            .await?;
            self.ready.set(true);
            self.start_monitor(&op).await;
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        Box::pin(async move {
            match rpc {
                "wifi_get_status" => {
                    let net = self.net(&op);
                    op.blocking(move |_| net.status()).await.map(answer)
                }
                "wifi_set_band_policy" => self.set_policy(&op, args).await,
                "wifi_rescan_and_reconnect" => {
                    let target = args.into_iter().next().unwrap_or(json!("high"));
                    let no_lock = json!({
                        "success": false,
                        "error": "band_policy_lock_failed",
                        "message": "The network-operation lock is unavailable.",
                    });
                    let change = move |net: &Net| net.rescan_and_reconnect(&target);
                    let result = self.locked(&op, no_lock, change).await;
                    // one that runs for "Prefer" goes on with what it knows
                    if self
                        .monitor
                        .borrow()
                        .as_ref()
                        .is_none_or(|(_, m)| m.ended())
                    {
                        self.start_monitor(&op).await;
                    }
                    result.map(answer)
                }
                _ => Err(Error::refusal(format!("Unknown wifi call: {rpc}"))),
            }
        })
    }

    fn unload(&self, _op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            self.ready.set(false);
            self.stop_monitor().await;
            Ok(())
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            self.withdraw(op.clone()).await?;
            let net = self.net(&op);
            // the guard's copy is needed only by a journal
            op.blocking(move |_| match net.load_journal() {
                None => net.remove_guard(),
                Some(_) => Ok(()),
            })
            .await
        })
    }

    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            let args = vec![json!(BAND_POLICY_OFF), json!(false)];
            require_ok(&self.set_policy(&op, args).await?)
        })
    }

    fn resume(&self, op: Op) -> Fut<'_, Map<String, Value>> {
        Box::pin(async move {
            let net = self.net(&op);
            op.blocking(move |_| {
                let mut settings = net.load_settings()?;
                settings.retain(|key, _| key == "band_policy");
                Ok(settings)
            })
            .await
        })
    }

    /// A refusal keeps its code: by it the core knows that nothing was changed and it can try again.
    fn restore(&self, op: Op, resume: Map<String, Value>) -> Fut<'_, ()> {
        Box::pin(async move {
            let policy = resume.get("band_policy").and_then(Value::as_str);
            match policy.filter(|policy| is_band_policy(policy) && *policy != BAND_POLICY_OFF) {
                None => Ok(()),
                Some(policy) => {
                    let args = vec![json!(policy), json!(false)];
                    require_ok(&self.set_policy(&op, args).await?)
                }
            }
        })
    }
}
