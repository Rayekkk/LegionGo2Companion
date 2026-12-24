// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Calls of the panel and the Desktop app: which run, wait or are refused, and what is logged about them.
//!
//! A call waits for startup, then is refused while the conflict guard or a stop keeps the plugin closed, while the
//! controllers it needs are in maintenance, and when its module does not apply, is off, starting or failed. A module's
//! calls run one after another; those of other modules beside them. Once let in, a call runs to its end also when
//! the caller went away.

use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use dk::rpc::{fail, ok};
use dk::{Error, Value, json};
use tokio::time::Instant;

use super::{Choice, Core};
use crate::core::active_app::app_id_or_none;
use crate::core::work::{Kind, PAUSED, PAUSED_TEXT, STOPPED};
use crate::core::{Name, not_implemented};
use crate::diag::{Diag, Event, Key};

use super::switch::REFUSALS;

/// The class of a call refused while everything is closed.
const CLOSED: &str = "AdmissionClosed";
/// The panel and the Desktop app say again that they are open before this runs out.
const PANEL_LEASE: Duration = Duration::from_secs(90);

/// These may download or take long: they run beside the module's other calls.
const BESIDE: [&str; 2] = ["retry_extras", "set_extras_unlocked"];
/// Hints the frontends repeat all the time.
const ADVISORY: [&str; 4] = [
    "set_panel_active",
    "set_active_app",
    "vibe_set_active_app",
    "remap_set_active_app",
];

/// Who calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The panel.
    Decky,
    /// The Desktop app.
    Desktop,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Source::Decky => "decky",
            Source::Desktop => "desktop",
        }
    }
}

/// The module a call belongs to; `None`: to the plugin itself. TDP's calls are older than the prefixes.
pub fn owner(rpc: &str) -> Option<Name> {
    const PREFIXES: [(&str, Name); 8] = [
        ("fan_", Name::Fan),
        ("vibe_", Name::Vibration),
        ("display_", Name::Display),
        ("wifi_", Name::Wifi),
        ("rgb_", Name::Rgb),
        ("remap_", Name::Remap),
        ("battery_", Name::Battery),
        ("controller_", Name::Controller),
    ];
    let own = ["modules_", "updates_", "firmware_", "desktop_"];
    if own.iter().any(|prefix| rpc.starts_with(prefix))
        || ["get_version", "save_device_report"].contains(&rpc)
    {
        return None;
    }
    let found = PREFIXES.iter().find(|(prefix, _)| rpc.starts_with(prefix));
    Some(found.map_or(Name::Tdp, |(_, name)| *name))
}

fn closed(text: String) -> Error {
    Error::new(CLOSED, text).into_refusal()
}

impl Core {
    /// Answer a call in D2. The arguments are complete; `rpcs.rs` fills in the defaults.
    pub async fn call(
        self: &Rc<Self>,
        source: Source,
        rpc: &'static str,
        args: Vec<Value>,
    ) -> Result<Value, Error> {
        if rpc == "get_version" {
            self.scanned().await;
            return Ok(ok(Some(self.status())));
        }
        let log = CallLog::new(self.env.diag.operation(source.name(), rpc), rpc);
        let me = self.clone();
        let diag = log.diag.clone();
        let result = detached(async move { me.admitted(source, rpc, args, diag).await }).await;
        log.finished(&result);
        match result {
            Ok(answer) if answer.get("ok").is_some_and(Value::is_boolean) => Ok(answer),
            Ok(state) => Ok(ok(Some(state))),
            // The panel asks for it at every wake, when SteamOS may be looking for updates: no warning in Decky's log. The
            // vibration's own watch does it after the pause.
            Err(e) if rpc == "vibe_reapply" && e.name() == PAUSED => Ok(fail(PAUSED_TEXT, None)),
            // without the fields only the core reads
            Err(e) if e.is_refusal() => {
                Err(Error::new(e.name().to_owned(), e.message()).into_refusal())
            }
            Err(e) => Err(e),
        }
    }

    async fn admitted(
        self: Rc<Self>,
        source: Source,
        rpc: &'static str,
        args: Vec<Value>,
        diag: Diag,
    ) -> Result<Value, Error> {
        self.scanned().await;
        if rpc == "firmware_get_status" {
            // how an update went is always told, also by a closed plugin; it opens no controller
            return self.firmware.call(&self, rpc, args).await;
        }
        self.startup.wait().await;
        self.admit(rpc, &args)?;
        match owner(rpc) {
            None => self.own_call(rpc, args).await,
            Some(module) if BESIDE.contains(&rpc) => {
                let _job = Job::new(&self);
                let op = self.op(module, Kind::Work).with_diag(diag);
                self.slot(module).module.call(op, rpc, args).await
            }
            Some(_) => {
                let runs_in = resource(rpc).unwrap_or(Name::Tdp);
                let _held = self.hold(&[runs_in]).await;
                self.admit(rpc, &args)?; // it may have waited long
                self.module_call(source, runs_in, rpc, args, diag).await
            }
        }
    }

    async fn module_call(
        &self,
        source: Source,
        runs_in: Name,
        rpc: &'static str,
        mut args: Vec<Value>,
        diag: Diag,
    ) -> Result<Value, Error> {
        let slot = self.slot(runs_in);
        match rpc {
            "set_panel_active" => args = vec![json!(self.panel_open(source, &args)?)],
            "battery_get_controller_levels" if !slot.applies() => {
                return Ok(
                    json!({"available": false, "left": null, "right": null, "connection_left": null,
                    "connection_right": null, "reason": "This console has no supported controllers."}),
                );
            }
            _ => {}
        }
        let game = match rpc {
            "set_active_app" => args.first().and_then(app_id_or_none),
            _ => None,
        };
        let op = self.op(runs_in, Kind::Work).with_diag(diag);
        let answer = slot.module.call(op, rpc, args).await?;
        if let Some(game) = game {
            *self.game.borrow_mut() = (game, Some(self.env.clock.now()));
        }
        if rpc == "wifi_set_band_policy"
            && answer.get("ok") == Some(&json!(true))
            && !slot.choice().resume.is_empty()
        {
            // the user's new choice replaces the one that still waits to be brought back
            self.choose(Name::Wifi, |now| now.wanted().then(Choice::on))
                .await?;
        }
        Ok(answer)
    }

    async fn own_call(
        self: &Rc<Self>,
        rpc: &'static str,
        args: Vec<Value>,
    ) -> Result<Value, Error> {
        if rpc == "modules_set_enabled" {
            return self.switch(&args).await;
        }
        let _job = Job::new(self);
        match rpc {
            "updates_check" | "updates_download" => self.updates.call(rpc, &args).await,
            "save_device_report" => self.report.save(self).await,
            _ if rpc.starts_with("firmware_") => self.firmware.call(self, rpc, args).await,
            _ => Err(not_implemented(rpc)),
        }
    }

    /// Refused while the conflict guard or a stop keeps the plugin closed.
    pub(super) fn admit_open(&self) -> Result<(), Error> {
        match self.shut() || self.closing.requested() {
            true => Err(closed(self.message())),
            false => Ok(()),
        }
    }

    pub(super) fn admit(&self, rpc: &str, args: &[Value]) -> Result<(), Error> {
        self.admit_open()?;
        let module = owner(rpc);
        if self.env.shared.paused() {
            let needs_controllers = match resource(rpc) {
                Some(name) => name.is_controller(),
                // the handoff itself, the read-only report, and switching the other modules go on
                None if rpc.starts_with("firmware_") || rpc == "save_device_report" => false,
                None if rpc == "modules_set_enabled" => {
                    let name = args.first().and_then(Value::as_str).and_then(Name::parse);
                    name.is_none_or(Name::is_controller)
                }
                None => true,
            };
            if needs_controllers {
                return Err(Error::new(PAUSED, PAUSED_TEXT).into_refusal());
            }
        }
        let Some(module) = module else {
            return Ok(());
        };
        let slot = self.slot(module);
        let refusal = if !slot.applies() {
            "This module does not apply to this console."
        } else if !slot.enabled() {
            "This module is disabled. Enable it in Manage modules."
        } else if self.starting(slot) {
            "This module is still starting. Try again in a moment."
        } else if !slot.running.get() {
            "This module could not start. Retry it in Manage modules."
        } else {
            return Ok(());
        };
        Err(Error::refusal(refusal))
    }

    /// TDP looks at the hardware more often while the panel or the Desktop app is open; each says so for itself.
    fn panel_open(&self, source: Source, args: &[Value]) -> Result<bool, Error> {
        let Some(active) = args.first().and_then(Value::as_bool) else {
            return Err(Error::refusal("active must be a boolean"));
        };
        let now = Instant::now();
        let mut open = self.open_until.get();
        open[source as usize] = active.then(|| now + PANEL_LEASE);
        self.open_until.set(open);
        Ok(open.into_iter().flatten().any(|until| now < until))
    }

    pub(super) async fn wait_for_jobs(&self) {
        loop {
            let mut ended = std::pin::pin!(self.job_ended.notified());
            ended.as_mut().enable();
            if self.jobs.get() == 0 {
                return;
            }
            ended.await;
        }
    }
}

/// The module whose queue and hardware a call uses.
fn resource(rpc: &str) -> Option<Name> {
    match rpc {
        "battery_get_controller_levels" => Some(Name::Controller),
        _ => owner(rpc),
    }
}

/// A call outside the modules' queues, counted so that a stop can wait for it.
struct Job(Rc<Core>);

impl Job {
    fn new(core: &Rc<Core>) -> Self {
        core.jobs.set(core.jobs.get() + 1);
        Self(core.clone())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.0.jobs.set(self.0.jobs.get() - 1);
        self.0.job_ended.notify_waiters();
    }
}

/// Run it to its end, also when the caller goes away.
async fn detached<T: 'static>(
    work: impl Future<Output = Result<T, Error>> + 'static,
) -> Result<T, Error> {
    let done = tokio::task::spawn_local(work).await;
    done.unwrap_or_else(|_| Err(dk::panicked()))
}

/// What is logged about one call: a change when it starts and ends, a read only when it begins to fail or works again.
struct CallLog {
    diag: Diag,
    component: &'static str,
    quiet: bool,
    began: Instant,
}

impl CallLog {
    fn new(diag: Diag, rpc: &str) -> Self {
        let read = ["get_", "is_"].iter().any(|prefix| rpc.starts_with(prefix))
            || rpc.contains("_get_")
            || rpc.ends_with("_is_ready");
        let component = match owner(rpc) {
            Some(module) => module.as_str(),
            None if rpc.starts_with("firmware_") => "firmware",
            None => "plugin",
        };
        let log = Self {
            diag,
            component,
            quiet: read || ADVISORY.contains(&rpc),
            began: Instant::now(),
        };
        if !log.quiet {
            log.diag.event(component, "rpc_started").log();
        }
        log
    }

    fn event(&self, action: &str, outcome: &str) -> Event {
        let ms = (self.began.elapsed().as_secs_f64() * 10_000.0).round() / 10.0;
        self.diag
            .event(self.component, action)
            .with(Key::Outcome, outcome)
            .with(Key::DurationMs, ms)
    }

    fn finished(&self, result: &Result<Value, Error>) {
        let state = |state: &str| self.diag.transition(self.component, "rpc_health", state);
        let refused = |reason: &str| {
            // expected, and the answer says why
            if !self.quiet {
                self.event("rpc_completed", "refused")
                    .with(Key::Reason, reason)
                    .log();
            }
        };
        match result {
            Err(error) if [CLOSED, PAUSED, STOPPED].contains(&error.name()) => {
                refused("admission_closed")
            }
            Err(error) if self.quiet => state("failed").warning().error(error).log(),
            Err(error) => self
                .event("rpc_failed", "not_confirmed")
                .warning()
                .error(error)
                .log(),
            Ok(answer) => {
                let verdict = answer.get("ok").and_then(Value::as_bool);
                let code = answer.pointer("/state/error").and_then(Value::as_str);
                let reason = "backend_reported_failure";
                match (verdict, code) {
                    (Some(false), Some(code)) if REFUSALS.contains(&code) => refused(code),
                    (Some(false), _) if self.quiet => {
                        state("failed").warning().with(Key::Reason, reason).log()
                    }
                    (Some(false), _) => self
                        .event("rpc_failed", "not_confirmed")
                        .warning()
                        .with(Key::Reason, reason)
                        .log(),
                    _ if self.quiet => state("ok").baseline().log(),
                    (Some(true), _) => self.event("rpc_completed", "succeeded").log(),
                    (None, _) => self.event("rpc_completed", "returned").log(),
                }
            }
        }
    }
}
