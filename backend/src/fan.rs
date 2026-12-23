// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Fan curves through the embedded controller.
//!
//! The plugin itself never sets a speed. `fan-guardian` drives the fan and gives it back to the firmware when the plugin
//! goes away; `fan-backup` watches the guardian (guardian.rs, backup.rs). This file keeps the user's choice and one
//! session at a time that carries it out. How a session ended decides what comes next: after a "pause" (sleep, a
//! stopping plugin) it starts again by itself, after a "retry" a few times, after a "fault" the fan stays off.

#[cfg(target_os = "linux")]
mod backup;
#[cfg(target_os = "linux")]
mod client;
mod ec;
#[cfg(target_os = "linux")]
mod guardian;
#[cfg(target_os = "linux")]
mod hw;
mod policy;
#[cfg(target_os = "linux")]
mod sleep;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use dk::{Error, Map, Value, json};
use tokio::sync::Mutex;
use tokio::time::Instant;

use self::ec::{MODELS, TIMED_OUT, fault, for_user, outcome_of};
use self::policy::{Curve, PRESETS, Settings, validate_curve};
use crate::core::{Device, Env, Fut, Module, Monitor, Op, Root, Store};
use crate::diag::{Diag, Key, shown};

/// Failures of one session after another that still start it again, within this time.
const RETRY_LIMIT: usize = 3;
const RETRY_WINDOW: Duration = Duration::from_secs(600);
const BACKOFF_S: [u64; 5] = [1, 2, 5, 10, 30];
const POLL: Duration = Duration::from_millis(500);
const LEFTOVER_FAILED: &str = "Leftover fan override release failed: ";
const RELEASED: &str = "Firmware automatic restored by a release-only session.";
const READING_MAX_AGE_S: f64 = 2.5;

/// The process that drives the fan (`fan-guardian <fd>`): its own session, so it survives the plugin and gives the fan
/// back to the firmware when the plugin is gone.
pub fn guardian(args: &[String]) -> i32 {
    #[cfg(target_os = "linux")]
    return guardian::run(&hw::Console, args);
    #[cfg(not(target_os = "linux"))]
    no_console(args)
}

/// The process that watches the guardian (`fan-backup <fd...>`).
pub fn backup(args: &[String]) -> i32 {
    #[cfg(target_os = "linux")]
    return backup::run(&hw::Console, args);
    #[cfg(not(target_os = "linux"))]
    no_console(args)
}

#[cfg(not(target_os = "linux"))]
fn no_console(_args: &[String]) -> i32 {
    eprintln!("Fan Control runs on Linux only");
    1
}

/// The call with which the core gives the fan back before it saves that the module is off; no RPC.
pub(crate) const GIVE_BACK: &str = "fan_give_back";

/// The fan as the plugin sees it; a test brings its own. Everything blocks.
trait Hardware: Send + Sync {
    /// CLOCK_MONOTONIC, which the guardian's times are in.
    fn now(&self) -> f64;
    /// Whether the fan may be driven here at all, and then whether that is a beta.
    fn platform(&self) -> Result<bool, Error>;
    /// What the latest session of this boot left behind.
    fn last_session(&self) -> Map<String, Value>;
    /// Whether a session of this boot set a speed and nobody has proven its release.
    fn unproven(&self) -> bool;
    /// One look at the fan without a session: readings and who owns it.
    fn read_automatic(&self, diag: &Diag) -> Value;
    /// A guardian that is not started yet.
    fn watchdog(&self) -> Arc<dyn Watchdog>;
}

/// One session of the guardian.
trait Watchdog: Send + Sync {
    /// Returns when it is ready; a guardian that did not get ready never set a speed.
    fn start(&self) -> Result<(), Error>;
    /// Take what it reported.
    fn pump(&self) -> Result<(), Error>;
    /// Turn the curve on or off; returns when the EC confirmed it.
    fn configure(&self, enabled: bool, curve: &Curve) -> Result<(), Error>;
    /// Its latest report.
    fn snapshot(&self) -> Map<String, Value>;
    fn connected(&self) -> bool;
    /// The timeout of our own that ended the connection.
    fn timeout(&self) -> Option<Error>;
    /// Release the fan now; returns at once, also beside a running call.
    fn withdraw(&self);
    /// End it; `Ok` only when the fan is proven to be back with the firmware.
    fn close(&self) -> Result<(), Error>;
    /// Whether its process has surely ended.
    fn gone(&self) -> bool;
    fn returncode(&self) -> Option<i32>;
}

#[cfg(target_os = "linux")]
use self::client::console;

#[cfg(not(target_os = "linux"))]
fn console() -> Arc<dyn Hardware> {
    struct Nothing;
    impl Hardware for Nothing {
        fn now(&self) -> f64 {
            0.0
        }
        fn platform(&self) -> Result<bool, Error> {
            ec::platform_check(&Root::system()).map(|(model, _)| model.beta)
        }
        fn last_session(&self) -> Map<String, Value> {
            Map::new()
        }
        fn unproven(&self) -> bool {
            false
        }
        fn read_automatic(&self, _diag: &Diag) -> Value {
            json!({"valid": false, "error": "Fresh fan reading unavailable."})
        }
        fn watchdog(&self) -> Arc<dyn Watchdog> {
            unreachable!("platform() refuses first")
        }
    }
    Arc::new(Nothing)
}

/// The readings for the panel: only what the tach and the sensors said, and only fresh.
fn measured_readings(sample: &Map<String, Value>, source: &str, now: f64) -> Value {
    let read = || {
        let age = now - sample.get("sampled_at")?.as_f64()?;
        let rpm = sample.get("rpm")?.as_i64()?;
        let temperatures = sample.get("temperatures")?.as_object()?;
        let values =
            ["k10temp", "amdgpu"].map(|name| temperatures.get(name).and_then(Value::as_f64));
        let [Some(cpu), Some(gpu)] = values else {
            return None;
        };
        let sane = (0.0..=READING_MAX_AGE_S).contains(&age)
            && (0..=10000).contains(&rpm)
            && temperatures.len() == 2
            && [cpu, gpu].iter().all(|t| (10.0..=105.0).contains(t));
        sane.then(|| {
            json!({"valid": true, "rpm": rpm, "apu_temperature": cpu.max(gpu), "temperatures": temperatures,
                "age_seconds": age, "source": source,
                "automatic": sample.get("override") == Some(&json!(0)), "error": ""})
        })
    };
    read().unwrap_or_else(|| json!({"valid": false, "error": "Fan reading is stale or invalid."}))
}

fn invalid(text: &str) -> Error {
    Error::new(dk::INVALID, text)
}

/// Fan control, as a module.
pub struct Fan(Rc<Control>);

impl Fan {
    /// The module.
    pub fn new(_env: &Env) -> Self {
        Self::with(console())
    }

    fn with(hardware: Arc<dyn Hardware>) -> Self {
        Self(Rc::new(Control {
            hardware,
            changing: Mutex::new(()),
            closing: Cell::new(false),
            client: RefCell::default(),
            monitor: RefCell::default(),
            monitoring: Cell::new(false),
            owed: Cell::default(),
            unseen: Cell::default(),
            store: RefCell::default(),
            now: RefCell::default(),
        }))
    }
}

struct Control {
    hardware: Arc<dyn Hardware>,
    /// Held while the settings or the session change.
    changing: Mutex<()>,
    closing: Cell<bool>,
    client: RefCell<Option<Arc<dyn Watchdog>>>,
    monitor: RefCell<Option<Monitor>>,
    /// False once the monitor gave up (or never ran).
    monitoring: Cell<bool>,
    /// Since when what a session of ours left is still to be released; a new session removes the record of it.
    owed: Cell<Option<f64>>,
    /// The user was told that nobody could look at the fan, and no look has worked since.
    unseen: Cell<bool>,
    store: RefCell<Option<Store>>,
    now: RefCell<Now>,
}

#[derive(Default)]
struct Now {
    settings: Settings,
    loaded: bool,
    /// The saved settings cannot be read: the fan stays off until the user saves a curve.
    unreadable: bool,
    supported: bool,
    beta: bool,
    error: String,
    /// What the session was told last.
    applied: Option<(bool, Curve)>,
    /// The power preset whose own curve is in use.
    preset: Option<String>,
}

impl Control {
    fn client(&self) -> Option<Arc<dyn Watchdog>> {
        self.client.borrow().clone()
    }

    fn snapshot(&self) -> Option<Map<String, Value>> {
        self.client().map(|client| client.snapshot())
    }

    fn enabled(&self) -> bool {
        self.now.borrow().settings.enabled
    }

    fn set_error(&self, error: impl Into<String>) {
        self.now.borrow_mut().error = error.into();
    }

    fn forget_applied(&self) {
        self.now.borrow_mut().applied = None;
    }

    /// The settings with the next revision.
    fn revised(&self, change: impl FnOnce(&mut Settings)) -> Settings {
        let mut settings = self.now.borrow().settings.clone();
        settings.revision = settings.revision.saturating_add(1);
        change(&mut settings);
        settings
    }

    /// The settings with the fan turned off by an error, which the next start still shows.
    fn stopped(&self, reason: &str) -> Settings {
        self.revised(|settings| {
            settings.enabled = false;
            settings.stopped = reason.into();
        })
    }

    async fn load(&self, op: &Op) {
        let known = self.store.borrow().clone();
        let read = op.blocking(move |op| {
            let store =
                known.unwrap_or_else(|| Store::open(&op.diag, &op.env.settings, "fan_settings"));
            let settings = match store.lost() {
                Some(lost) => Err(invalid(&lost)),
                None => store.get("state").and_then(|state| match state {
                    None | Some(Value::Null) => Ok(Settings::default()),
                    Some(state) => Settings::parse(&state),
                }),
            };
            Ok((store, settings))
        });
        let settings = match read.await {
            Ok((store, settings)) => {
                *self.store.borrow_mut() = Some(store);
                settings
            }
            Err(error) => Err(error),
        };
        let mut now = self.now.borrow_mut();
        now.loaded = true;
        now.unreadable = settings.is_err();
        match settings {
            Ok(settings) => {
                now.settings = settings;
                settings_ready(op);
            }
            Err(error) => {
                now.settings = Settings::default();
                now.error = shown(&error);
                op.transition("settings", "unavailable")
                    .warning()
                    .error(&error)
                    .with(Key::Store, "fan_settings")
                    .with(Key::Pending, true)
                    .log();
            }
        }
    }

    async fn ensure_loaded(&self, op: &Op) {
        if !self.now.borrow().loaded {
            self.load(op).await;
        }
    }

    async fn persist(&self, op: &Op, settings: Settings) -> Result<(), Error> {
        let store = self.store.borrow().clone();
        let store = store.ok_or_else(|| fault("Fan settings are not available."))?;
        let value = settings.to_json();
        op.blocking(move |_| {
            store.set("state", value)?;
            store.commit()
        })
        .await?;
        let mut now = self.now.borrow_mut();
        now.settings = settings;
        now.unreadable = false;
        now.loaded = true;
        settings_ready(op);
        Ok(())
    }

    /// The curve to run, and the power preset it belongs to.
    fn selected(&self, env: &Env) -> (Curve, Option<String>) {
        let settings = &self.now.borrow().settings;
        let preset = env.power_preset.lock();
        let preset = preset.unwrap_or_else(PoisonError::into_inner).clone();
        let preset = preset.filter(|_| settings.assign);
        let assigned = preset.and_then(|name| Some((*settings.presets.get(&name)?, Some(name))));
        assigned.unwrap_or((settings.global, None))
    }

    fn check_open(&self) -> Result<(), Error> {
        match self.closing.get() {
            true => Err(fault("Fan Control is shutting down.")),
            false => Ok(()),
        }
    }

    /// Tell the session when the choice or the curve is another one now.
    async fn apply(&self, op: &Op) -> Result<(), Error> {
        self.check_open()?;
        let Some(client) = self.client() else {
            let error = self.now.borrow().error.clone();
            return Err(fault(match error.as_str() {
                "" => "Fan Control is unavailable.",
                error => error,
            }));
        };
        let (curve, preset) = self.selected(&op.env);
        let wanted = (self.enabled(), curve);
        if self.now.borrow().applied != Some(wanted) {
            op.blocking(move |_| client.configure(wanted.0, &curve))
                .await?;
            self.now.borrow_mut().applied = Some(wanted);
        }
        self.now.borrow_mut().preset = preset;
        Ok(())
    }

    /// Keep the saved choice going. `pending`: there is no session yet. Every start goes through all the checks of a
    /// first one.
    async fn watch(self: Rc<Self>, op: Op, mut pending: bool) -> Result<(), Error> {
        let mut retries: Vec<Instant> = vec![];
        let mut attempt = 0;
        loop {
            let wait = match pending {
                true => Duration::from_secs(BACKOFF_S[attempt.min(BACKOFF_S.len() - 1)]),
                false => POLL,
            };
            op.wait_stop(wait).await?;
            let _changing = self.changing.lock().await;
            if self.closing.get() || !self.enabled() {
                self.monitoring.set(false);
                return Ok(());
            }
            let step = match pending {
                true => self.start_session(&op).await,
                false => self.follow(&op).await,
            };
            let error = match step {
                Ok(()) => {
                    if pending {
                        (pending, attempt) = (false, 0);
                        self.set_error("");
                        op.event("control_resumed").with(Key::Stage, "rearm").log();
                    }
                    continue;
                }
                Err(error) => error,
            };
            let unstarted = self.client().is_none();
            let (outcome, reason) = self.end_session(&op, error).await;
            if self.closing.get() {
                return Ok(()); // a stop never changes the saved choice
            }
            if outcome == "retry" {
                retries.retain(|at| at.elapsed() < RETRY_WINDOW);
                retries.push(Instant::now());
            }
            let event = op.event("session_ended");
            let event = match outcome.as_str() {
                "pause" => event,
                _ => event.warning(),
            };
            event
                .with(Key::Outcome, &*outcome)
                .with(Key::Reason, &*reason)
                .with(Key::Count, retries.len())
                .log();
            if outcome == "fault" || retries.len() > RETRY_LIMIT {
                self.monitoring.set(false);
                let reason = match outcome.as_str() {
                    "fault" => reason,
                    _ => format!("Fan Control kept failing and was turned off: {reason}"),
                };
                self.save_off(&op, reason).await;
                drop(_changing);
                // a start that failed proves nothing about what was there before it
                return match unstarted || self.owes(&op).await {
                    true => self.keep_releasing(op).await,
                    false => Ok(()),
                };
            }
            let note = match outcome.as_str() {
                "pause" => "Fan Control paused; resuming automatically.",
                _ => "Fan controller restarted after an internal error.",
            };
            self.set_error(format!("{note} {reason}"));
            if pending {
                attempt += 1;
            }
            pending = true;
        }
    }

    async fn follow(&self, op: &Op) -> Result<(), Error> {
        if let Some(client) = self.client() {
            op.blocking(move |_| client.pump()).await?;
        }
        self.apply(op).await
    }

    fn begin_monitor(self: &Rc<Self>, op: &Op, pending: bool) {
        let me = self.clone();
        self.monitoring.set(true);
        let monitor = op.monitor(move |op| me.watch(op, pending));
        *self.monitor.borrow_mut() = Some(monitor);
    }

    /// End the session and prove that the firmware has the fan. Without that proof (the guardian and its backup both
    /// killed) the override may still be set, also over a warm reboot: a session that only releases frees it. `Some`:
    /// it had to, with the note about it.
    async fn close_client(&self, op: &Op) -> Result<Option<String>, Error> {
        let Err(error) = self.prove(op, |client| client.close()).await else {
            return Ok(None);
        };
        if self.closing.get() {
            return Err(error); // a stop is quick; the next start of the plugin releases what is left
        }
        let error = shown(&error);
        if let Err(failed) = self.release_orphan(op, "session_end").await {
            return Err(fault(format!(
                "{error} {LEFTOVER_FAILED}{}",
                shown(&failed)
            )));
        }
        *self.client.borrow_mut() = None;
        Ok(Some(format!("{error} {RELEASED}")))
    }

    /// A session that only releases: its start takes the override back, its end proves it.
    async fn release_orphan(&self, op: &Op, stage: &str) -> Result<(), Error> {
        let (since, client) = (self.hardware.now(), self.hardware.watchdog());
        let released = op
            .blocking(move |_| {
                let started = client.start();
                match gave_back(&*client) {
                    true => Ok(()), // it could not go on, but gave the fan back
                    false => started.and_then(|()| client.close()),
                }
            })
            .await;
        match &released {
            Ok(()) => self.owed.set(None),
            Err(_) => self.owe(since),
        }
        if let Err(error) = &released {
            op.event("orphan_release_failed")
                .failure()
                .error(error)
                .with(Key::Stage, stage)
                .log();
        }
        released
    }

    /// How a session that failed with `error` counts, and why; by then the firmware has the fan, or it is a fault.
    async fn end_session(&self, op: &Op, error: Error) -> (String, String) {
        let Some(client) = self.client() else {
            // a start that failed never set a speed
            return (outcome_of(&error).into(), error.message().into());
        };
        let text = |state: &Map<String, Value>, key: &str| {
            let text = state.get(key).and_then(Value::as_str);
            text.filter(|text| !text.is_empty()).map(str::to_owned)
        };
        let state = client.snapshot();
        // the guardian saw only a lost connection, whatever made us give it up
        let error = client.timeout().unwrap_or(error);
        let over = ["closed", "disconnected"].map(str::to_owned).map(Some);
        let ours = error.name() == TIMED_OUT || !over.contains(&text(&state, "kind"));
        let reason = text(&state, "error").unwrap_or_else(|| error.message().into());
        let unproven = match self.close_client(op).await {
            Ok(None) => None,
            Ok(Some(note)) => Some(note),
            Err(failed) => Some(failed.message().to_owned()),
        };
        if let Some(note) = unproven {
            let reason = match note.starts_with(&reason) {
                true => note,
                false => format!("{reason} {note}"),
            };
            return ("fault".into(), reason);
        }
        if ours {
            return (outcome_of(&error).into(), error.message().into());
        }
        let state = client.snapshot();
        (
            text(&state, "outcome").unwrap_or_else(|| "fault".into()),
            text(&state, "error").unwrap_or(reason),
        )
    }

    /// The fan is proven to be with the firmware and stays there, also when that cannot be saved.
    async fn save_off(&self, op: &Op, mut reason: String) {
        let off = self.stopped(&reason);
        self.forget_applied();
        if let Err(error) = self.persist(op, off.clone()).await {
            self.now.borrow_mut().settings = off;
            reason = format!("{reason} {}", error.message());
        }
        self.set_error(&*reason);
        op.event("control_fault")
            .failure()
            .with(Key::Stage, "monitor")
            .with(Key::Enabled, false)
            .with(Key::Reason, reason)
            .log();
    }

    async fn start_session(&self, op: &Op) -> Result<(), Error> {
        self.check_open()?;
        self.prove(op, |client| client.close()).await?;
        self.check_open()?;
        self.owes(op).await;
        let client = self.hardware.watchdog();
        *self.client.borrow_mut() = Some(client.clone());
        self.forget_applied();
        let starting = client.clone();
        if let Err(error) = op.blocking(move |_| starting.start()).await {
            op.event("watchdog_start_failed")
                .failure()
                .error(&error)
                .with(Key::Stage, "readiness")
                .with(Key::Outcome, outcome_of(&error))
                .with(Key::Returncode, client.returncode())
                .log();
            *self.client.borrow_mut() = None;
            if gave_back(&*client) {
                self.owed.set(None);
            }
            return Err(error);
        }
        self.owed.set(None);
        op.event("watchdog_ready")
            .with(Key::Stage, "readiness")
            .log();
        self.apply(op).await
    }

    fn live(&self) -> bool {
        let kind = self.snapshot().and_then(|state| state.get("kind").cloned());
        let live = ["ready", "configured", "telemetry"].map(|kind| Some(json!(kind)));
        self.monitoring.get() && live.contains(&kind)
    }

    async fn stop_monitor(&self) {
        self.monitoring.set(false);
        let monitor = self.monitor.borrow_mut().take();
        if let Some(monitor) = monitor {
            monitor.stop().await;
        }
    }

    /// No monitor and no session any more, the firmware proven to have the fan. The caller holds `changing`.
    async fn shutdown(&self, op: &Op) -> Result<(), Error> {
        self.stop_monitor().await;
        self.forget_applied();
        self.prove(op, |client| client.close()).await
    }

    /// End the session, if there is one, with `end`. A proof that comes only now, from a backup that needed longer
    /// than the last question waited, ends what is owed too.
    async fn prove(
        &self,
        op: &Op,
        end: impl FnOnce(&dyn Watchdog) -> Result<(), Error> + Send + 'static,
    ) -> Result<(), Error> {
        let Some(client) = self.client() else {
            return Ok(());
        };
        let (known, asked) = (gave_back(&*client), client.clone());
        let ended = op.blocking(move |_| end(&*asked)).await;
        if !known && gave_back(&*client) {
            self.owed.set(None);
        }
        ended
    }

    async fn begin(self: &Rc<Self>, op: &Op) {
        self.closing.set(op.stopped());
        self.load(op).await;
        if let Err(error) = self.resume_choice(op).await {
            self.set_error(shown(&error));
            let supported = self.now.borrow().supported;
            let event = op.transition("availability", "unavailable");
            let event = match supported {
                true => event.warning(),
                false => event,
            };
            event
                .error(&error)
                .with(Key::Supported, supported)
                .with(Key::Stage, "startup")
                .log();
            let off = match self.enabled() {
                true => self.stopped(&shown(&error)),
                false => self.revised(|_| {}),
            };
            self.now.borrow_mut().settings.enabled = false;
            if !self.now.borrow().unreadable
                && let Err(unsaved) = self.persist(op, off).await
            {
                let text = format!(" {}", unsaved.message());
                self.now.borrow_mut().error.push_str(&text);
            }
        }
    }

    async fn resume_choice(self: &Rc<Self>, op: &Op) -> Result<(), Error> {
        let hardware = self.hardware.clone();
        let beta = op.blocking(move |_| hardware.platform()).await?;
        {
            let mut now = self.now.borrow_mut();
            (now.beta, now.supported) = (beta, true);
        }
        op.transition("availability", "supported")
            .with(Key::Supported, true)
            .log();
        // what cannot be read stays as it is, and the fan off, until the user saves a curve
        if !self.now.borrow().unreadable && self.enabled() {
            let hardware = self.hardware.clone();
            let last = op.blocking(move |_| Ok(hardware.last_session())).await?;
            if last.get("outcome") == Some(&json!("fault")) {
                // what went wrong in this boot counts more than the saved choice
                let reason = last.get("reason").and_then(Value::as_str);
                let reason = reason.filter(|reason| !reason.is_empty());
                let reason = reason.unwrap_or("Fan Control stopped after a fault.");
                self.save_off(op, reason.into()).await;
            } else {
                self.set_error("Resuming Fan Control after startup.");
                self.begin_monitor(op, true);
                return Ok(()); // its start releases what is left
            }
        }
        // the fan stays off
        let _changing = self.changing.lock().await;
        if self.closing.get() || self.enabled() {
            return Ok(());
        }
        let stopped = self.now.borrow().settings.stopped.clone();
        if self.now.borrow().error.is_empty() {
            self.set_error(stopped);
        }
        self.free_leftover(op, "startup").await;
        Ok(())
    }

    /// Whether a release is still owed, also by the record of a session that ended without one.
    async fn owes(&self, op: &Op) -> bool {
        let hardware = self.hardware.clone();
        let look = move |_: &Op| Ok((hardware.last_session(), hardware.unproven()));
        let (last, unproven) = op.blocking(look).await.unwrap_or_default();
        let proven = last.get("automatic") == Some(&json!(true)) && last.contains_key("outcome");
        let at = last.get("monotonic").and_then(Value::as_f64);
        if proven && at >= self.owed.get() {
            self.owed.set(None); // a backup that nobody could ask any more did it after all
        }
        if unproven {
            self.owe(self.hardware.now());
        }
        self.owed.get().is_some()
    }

    fn owe(&self, since: f64) {
        self.owed.set(self.owed.get().or(Some(since)));
    }

    /// The fan was turned off without a session that could prove it: free it, if need be with a few more tries.
    async fn free_leftover(self: &Rc<Self>, op: &Op, stage: &str) {
        match self.release_leftover(op, stage).await {
            Ok(Some(freed)) => self.released(freed),
            Ok(None) => self.begin_releasing(op),
            Err(error) => {
                self.set_error(format!("{LEFTOVER_FAILED}{}", shown(&error)));
                self.begin_releasing(op);
            }
        }
    }

    /// Nothing is owed any more.
    fn released(&self, freed: bool) {
        let error = self.now.borrow().error.clone();
        if let Some((before, _)) = error.split_once(LEFTOVER_FAILED) {
            self.set_error(match before {
                "" => String::new(), // that was all there was to say
                before => format!("{before}{RELEASED}"),
            });
        } else if freed && !error.is_empty() {
            self.set_error(format!("{error} {RELEASED}"));
        }
    }

    /// Free the fan from what a killed session left, or one whose release the EC refused. `Some`: the firmware has the
    /// fan, or nothing of ours is left; `true` if it had to be freed. `None`: look again.
    async fn release_leftover(&self, op: &Op, stage: &str) -> Result<Option<bool>, Error> {
        let ours = self.owes(op).await;
        let Ok(seen) = self.read_automatic(op).await else {
            return Ok(None);
        };
        let state = seen.pointer("/ownership/state").and_then(Value::as_str);
        match state.unwrap_or("unavailable") {
            "firmware_auto" => {
                self.owed.set(None);
                return Ok(Some(false));
            }
            // nobody holds the owner's lock or the ports, and yet there is an override
            "external_override" => {}
            // one failed look says nothing about the fan
            "unavailable" if ours => {}
            "unavailable" => return Ok(None),
            // another program has the ports: nothing is written, and what is owed stays so
            _ => return Ok((!ours).then_some(false)),
        }
        self.release_orphan(op, stage).await?;
        Ok(Some(true))
    }

    /// The same for a caller with no later try of its own: an error while the release is still owed.
    async fn release_now(&self, op: &Op, stage: &str) -> Result<(), Error> {
        let freed = self.release_leftover(op, stage).await?;
        if self.owed.get().is_some() {
            return Err(fault(
                "Another program is using the fan controller, so the fan is not back with the firmware yet.",
            ));
        }
        let hardware = self.hardware.clone();
        if freed.is_none() && op.blocking(move |_| hardware.platform()).await.is_ok() {
            // told once: a guardian reads the same way before its first write, so it could not release anything either
            if !self.unseen.replace(true) {
                return Err(fault(
                    "The fan controller could not be read, so it is not known whether the firmware has the fan. \
                     Retry the cleanup to turn the module off anyway.",
                ));
            }
            op.event("release_unconfirmed")
                .warning()
                .with(Key::Stage, stage)
                .log();
        }
        Ok(())
    }

    fn begin_releasing(self: &Rc<Self>, op: &Op) {
        let me = self.clone();
        *self.monitor.borrow_mut() = Some(op.monitor(move |op| me.keep_releasing(op)));
    }

    /// The fan is off, and yet it may still run at an old speed: a few more tries.
    async fn keep_releasing(self: Rc<Self>, op: Op) -> Result<(), Error> {
        for seconds in BACKOFF_S {
            op.wait_stop(Duration::from_secs(seconds)).await?;
            let _changing = self.changing.lock().await;
            if self.closing.get() || self.enabled() {
                return Ok(());
            }
            if let Ok(Some(freed)) = self.release_leftover(&op, "retry").await {
                self.released(freed);
                return Ok(());
            }
        }
        Ok(())
    }

    async fn read_automatic(&self, op: &Op) -> Result<Value, Error> {
        let hardware = self.hardware.clone();
        let seen = op
            .blocking(move |op| Ok(hardware.read_automatic(&op.diag)))
            .await?;
        if seen["ownership"]["state"] != "unavailable" {
            self.unseen.set(false);
        }
        Ok(seen)
    }

    async fn unload(&self, op: &Op) -> Result<(), Error> {
        self.withdraw_lease();
        self.stop_monitor().await;
        let _changing = self.changing.lock().await;
        self.prove(op, |client| client.close()).await
    }

    /// The guardian releases the fan when the connection ends, whatever else the plugin still waits for.
    fn withdraw_lease(&self) {
        self.closing.set(true);
        if let Some(client) = self.client() {
            client.withdraw();
        }
    }

    async fn state(&self, op: &Op) -> Result<Value, Error> {
        if !self.now.borrow().loaded {
            let _changing = self.changing.lock().await;
            self.ensure_loaded(op).await;
        }
        let mut telemetry = self.snapshot();
        let unreadable = |error: &str| json!({"valid": false, "error": error});
        let active = |telemetry: &Option<Map<String, Value>>| {
            let telemetry = telemetry.as_ref();
            telemetry.is_some_and(|t| t.get("active") == Some(&json!(true)))
        };
        let readings = if !self.now.borrow().supported {
            unreadable("Fan Control unavailable on this platform.")
        } else if self.enabled() {
            match &telemetry {
                Some(sample) if active(&telemetry) => {
                    measured_readings(sample, "controller", self.hardware.now())
                }
                _ => unreadable("Waiting for fresh controller readings."),
            }
        } else if let Ok(_changing) = self.changing.try_lock() {
            let readings = self.read_automatic(op).await?;
            telemetry = self.snapshot();
            // the state only: its reason can name another program
            let state = readings.pointer("/ownership/state").and_then(Value::as_str);
            let state = state.unwrap_or("unavailable");
            let event = op.transition("ownership", state).baseline();
            match state {
                "firmware_auto" => event.log(),
                _ => event.warning().log(),
            }
            readings
        } else {
            // a release can take seconds; the panel does not wait for it
            unreadable("Fan control is changing; waiting for fresh readings.")
        };
        let ownership = match readings.get("ownership") {
            _ if readings["valid"] == true && active(&telemetry) => {
                json!({"blocked": false, "state": "companion", "reason": ""})
            }
            Some(ownership) => ownership.clone(),
            None => {
                let reason = readings.get("error").cloned();
                let reason = reason.unwrap_or_else(|| json!("Ownership has not been verified."));
                json!({"blocked": true, "state": "unavailable", "reason": reason})
            }
        };
        let now = self.now.borrow();
        let error = match (now.error.as_str(), &telemetry) {
            // once the fan is off, the error of a closed session is history; a fault keeps its own
            ("", Some(telemetry)) if now.settings.enabled => {
                telemetry.get("error").cloned().unwrap_or_default()
            }
            (error, _) => json!(error),
        };
        Ok(json!({
            "supported": now.supported, "beta": now.beta, "settings": now.settings.to_json(),
            "readings": readings, "ownership": ownership, "needs_curve_review": now.unreadable, "error": error,
            "active_curve": now.preset.as_deref().unwrap_or("global"), "telemetry": telemetry,
            "limits": {"min_rpm": policy::MIN_RPM, "last_min_rpm": policy::LAST_MIN_RPM,
                "max_rpm": policy::MAX_RPM, "step": 1, "hard_max": policy::HARD_MAX_C},
            "presets": PRESETS,
            "templates": {"silent": policy::SILENT, "balanced": policy::BALANCED, "aggressive": policy::AGGRESSIVE},
        }))
    }

    async fn set_enabled(
        self: &Rc<Self>,
        op: &Op,
        enabled: bool,
        take_over: bool,
    ) -> Result<(), Error> {
        let _changing = self.changing.lock().await;
        self.ensure_loaded(op).await;
        if enabled {
            self.may_enable(op, take_over).await?;
        }
        let wanted = self.revised(|settings| {
            settings.enabled = enabled;
            if enabled {
                settings.stopped.clear();
            }
        });
        self.change(op, wanted, true).await
    }

    /// The module is being turned off: a fan that is on goes off, but the saved choice stays, for when the module is on
    /// again. The panel ignores a state older than one it has seen, so the revision stays too.
    async fn give_back(self: &Rc<Self>, op: &Op) -> Result<(), Error> {
        let _changing = self.changing.lock().await;
        self.ensure_loaded(op).await;
        if !self.enabled() {
            // off by the user or an error, and maybe not saved then
            return self.change(op, self.revised(|_| {}), true).await;
        }
        let mut wanted = self.now.borrow().settings.clone();
        wanted.enabled = false;
        self.change(op, wanted, false).await
    }

    /// The caller holds `changing`. Only turning off can go without `save`.
    async fn change(self: &Rc<Self>, op: &Op, wanted: Settings, save: bool) -> Result<(), Error> {
        let enabled = wanted.enabled;
        let unproven = self.unproven_off();
        if !enabled {
            // already now, so that the monitor starts nothing again even when the disk is full
            let mut now = self.now.borrow_mut();
            if now.settings.enabled {
                // notes about resuming belong to a fan that is on; a fault, which turned it off, keeps its reason
                now.error.clear();
            }
            now.settings = wanted.clone();
            now.applied = None;
        }
        let switched = match enabled {
            true => self.turn_on(op, wanted).await,
            false => self.turn_off(op, wanted, save).await,
        };
        let Err(error) = switched else {
            if !enabled && unproven && !self.closing.get() {
                self.free_leftover(op, "switched_off").await;
            }
            return Ok(());
        };
        self.set_error(shown(&error));
        let ended = self.end_failed(op, enabled).await;
        self.release_later(op).await;
        ended?;
        Err(error)
    }

    /// Turned off now, no session would show that the firmware has the fan.
    fn unproven_off(&self) -> bool {
        self.client().is_none() || self.owed.get().is_some()
    }

    /// After a change that failed: what is owed is not forgotten, nor what was there before a start that failed.
    async fn release_later(self: &Rc<Self>, op: &Op) {
        if self.monitor.borrow().is_none() && (self.owes(op).await || self.client().is_none()) {
            self.begin_releasing(op);
        }
    }

    /// What is left of a change that failed: no session, and the fan off.
    async fn end_failed(&self, op: &Op, enabled: bool) -> Result<(), Error> {
        if enabled {
            let error = self.now.borrow().error.clone();
            let off = self.stopped(&error);
            self.now.borrow_mut().settings.enabled = false;
            self.forget_applied();
            if !self.closing.get()
                && let Err(unsaved) = self.persist(op, off).await
            {
                let text = format!(" {}", unsaved.message());
                self.now.borrow_mut().error.push_str(&text);
            }
            self.shutdown(op).await?;
        } else if let Err(open) = self.shutdown(op).await {
            let text = format!(" {}", open.message());
            self.now.borrow_mut().error.push_str(&text);
        }
        Ok(())
    }

    async fn may_enable(&self, op: &Op, take_over: bool) -> Result<(), Error> {
        self.check_open()?;
        let error = self.now.borrow().error.clone();
        if !self.now.borrow().supported {
            return Err(fault(match error.as_str() {
                "" => "Unsupported fan platform.",
                error => error,
            }));
        }
        if self.now.borrow().unreadable {
            return Err(fault(
                "Review and save a valid curve before enabling Fan Control.",
            ));
        }
        if take_over {
            // One start without the look beforehand. The guardian's own checks still refuse a living owner by name and
            // prove the EC before the first write.
            op.event("take_over").with(Key::Stage, "requested").log();
            return Ok(());
        }
        let active = self
            .snapshot()
            .and_then(|state| state.get("active").cloned());
        if active == Some(json!(true)) {
            return Ok(());
        }
        let seen = self.read_automatic(op).await?;
        if seen.pointer("/ownership/blocked") == Some(&json!(false)) {
            return Ok(());
        }
        let reason = seen.pointer("/ownership/reason").and_then(Value::as_str);
        let reason = reason.filter(|reason| !reason.is_empty());
        Err(fault(
            reason.unwrap_or("Fresh exclusive fan ownership is required."),
        ))
    }

    async fn turn_on(self: &Rc<Self>, op: &Op, wanted: Settings) -> Result<(), Error> {
        self.persist(op, wanted).await?;
        if self.live() {
            self.apply(op).await?;
        } else {
            // in place of a start that is still pending, with a new budget of retries
            self.set_error("");
            if let Err(error) = self.shutdown(op).await {
                // A session that died without a proof of its release must not block every later one. The new guardian
                // gets the fan only when no backup holds it any more, and its own start releases what is left.
                if !self.client().is_some_and(|client| client.gone()) {
                    return Err(error);
                }
                *self.client.borrow_mut() = None;
            }
            self.start_session(op).await?;
            self.begin_monitor(op, false);
        }
        self.set_error("");
        Ok(())
    }

    async fn turn_off(&self, op: &Op, wanted: Settings, save: bool) -> Result<(), Error> {
        let readable = !self.now.borrow().unreadable;
        if let Some(client) = self.client() {
            let curve = wanted.global;
            let released = self.prove(op, move |asked| match asked.connected() {
                true => asked.configure(false, &curve),
                false if asked.snapshot().get("automatic") == Some(&json!(true)) => Ok(()),
                false => asked.close(),
            });
            if let Err(error) = released.await {
                // a guardian that does not answer: release and prove it some other way
                let note = match self.close_client(op).await {
                    Ok(note) => note,
                    Err(unproven) => {
                        if readable {
                            self.persist(op, wanted).await?; // off also after the next start
                        }
                        return Err(unproven);
                    }
                };
                let state = client.snapshot();
                let reason = state.get("error").and_then(Value::as_str);
                let reason = reason.filter(|reason| !reason.is_empty());
                let reason = reason.unwrap_or(error.message()).to_owned();
                self.set_error(note.unwrap_or(reason));
            }
        }
        if save && readable {
            self.persist(op, wanted).await?;
        }
        // nothing owns the EC, reads sensors or waits while the fan is off
        self.shutdown(op).await
    }

    fn check_revision(&self, expected: &Value, text: &str) -> Result<(), Error> {
        match expected.as_i64() == Some(self.now.borrow().settings.revision) {
            true => Ok(()),
            false => Err(invalid(text)),
        }
    }

    async fn save_unit(&self, op: &Op, unit: &Value, expected: &Value) -> Result<(), Error> {
        let unit = unit
            .as_str()
            .filter(|unit| ["rpm", "percent"].contains(unit));
        let unit = unit.ok_or_else(|| invalid("Unknown fan display unit."))?;
        let _changing = self.changing.lock().await;
        self.ensure_loaded(op).await;
        let text = "Fan settings changed elsewhere. Reload before changing units.";
        self.check_revision(expected, text)?;
        if self.now.borrow().unreadable {
            return Err(invalid(text));
        }
        let wanted = self.revised(|settings| settings.unit = unit.into());
        self.persist(op, wanted).await
    }

    async fn save_curve(
        &self,
        op: &Op,
        scope: &Value,
        curve: &Value,
        expected: &Value,
    ) -> Result<(), Error> {
        let scope = scope.as_str().unwrap_or_default();
        if scope != "global" && !PRESETS.contains(&scope) {
            return Err(invalid("Unknown curve scope."));
        }
        let curve = match curve.is_null() && scope != "global" {
            true => None,
            false => Some(validate_curve(curve)?),
        };
        let _changing = self.changing.lock().await;
        self.ensure_loaded(op).await;
        let text = "The curve changed elsewhere. Reload before saving.";
        self.check_revision(expected, text)?;
        let wanted = self.revised(|settings| match curve {
            Some(curve) if scope == "global" => settings.global = curve,
            Some(curve) => drop(settings.presets.insert(scope.into(), curve)),
            None => drop(settings.presets.remove(scope)),
        });
        let reviewed = self.now.borrow().unreadable;
        self.persist(op, wanted).await?;
        if reviewed && self.now.borrow().supported {
            self.set_error("");
        }
        match self.live() {
            true => self.apply(op).await,
            false => Ok(()),
        }
    }

    async fn save_assignment(
        self: &Rc<Self>,
        op: &Op,
        assign: &Value,
        expected: &Value,
    ) -> Result<(), Error> {
        let assign = assign.as_bool();
        let assign = assign.ok_or_else(|| invalid("TDP curve assignments must be a boolean."))?;
        let _changing = self.changing.lock().await;
        self.ensure_loaded(op).await;
        let text = "Fan settings changed elsewhere. Reload before changing assignments.";
        self.check_revision(expected, text)?;
        if self.now.borrow().unreadable {
            return Err(invalid(text));
        }
        let wanted = self.revised(|settings| settings.assign = assign);
        self.persist(op, wanted).await?;
        if !self.live() {
            self.now.borrow_mut().preset = None;
            return Ok(());
        }
        let Err(error) = self.apply(op).await else {
            return Ok(());
        };
        // the fan must not go on with the curve the user just left
        self.set_error(shown(&error));
        self.forget_applied();
        let off = self.stopped(&shown(&error));
        self.now.borrow_mut().settings = off.clone();
        let saved = self.persist(op, off).await;
        let ended = self.shutdown(op).await;
        self.release_later(op).await;
        ended.and(saved)?;
        Err(error)
    }

    async fn call(self: &Rc<Self>, op: &Op, rpc: &str, args: Vec<Value>) -> Result<Value, Error> {
        let arg = |i: usize| args.get(i).unwrap_or(&Value::Null);
        match rpc {
            "fan_get_state" => {}
            "fan_set_enabled" => {
                let take_over = args.get(1).map_or(Some(false), Value::as_bool);
                let (Some(enabled), Some(take_over)) = (arg(0).as_bool(), take_over) else {
                    return Err(invalid("Enabled must be a boolean."));
                };
                self.set_enabled(op, enabled, take_over).await?;
            }
            GIVE_BACK => self.give_back(op).await?,
            "fan_save_unit" => self.save_unit(op, arg(0), arg(1)).await?,
            "fan_save_curve" => self.save_curve(op, arg(0), arg(1), arg(2)).await?,
            "fan_save_assignment_mode" => self.save_assignment(op, arg(0), arg(1)).await?,
            _ => return Err(fault("Unknown fan call.")),
        }
        self.state(op).await
    }
}

/// Whether the session has ended with the fan proven to be with the firmware.
fn gave_back(client: &dyn Watchdog) -> bool {
    let state = client.snapshot();
    let last = (state.get("kind"), state.get("automatic"));
    last == (Some(&json!("closed")), Some(&json!(true)))
}

fn settings_ready(op: &Op) {
    op.transition("settings", "ready")
        .with(Key::Store, "fan_settings")
        .with(Key::Pending, false)
        .log();
}

/// Hidden, with the EC never opened, only where the machine is surely none of the models. A DMI that cannot be read
/// keeps it visible, with the error of the model gate.
fn applicable(root: &Root) -> bool {
    let read = |name: &str| root.text(&format!("sys/class/dmi/id/{name}"));
    match (read("sys_vendor"), read("product_name")) {
        (Ok(vendor), Ok(product)) => {
            vendor == "LENOVO" && MODELS.iter().any(|model| model.product == product)
        }
        (Err(error), _) | (_, Err(error)) => error.errno() != Some(dk::ENOENT),
    }
}

impl Module for Fan {
    fn applicable<'a>(&'a self, env: &'a Env, _device: &'a Device) -> Fut<'a, bool> {
        Box::pin(async { Ok(applicable(&env.root)) })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            self.0.begin(&op).await;
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        Box::pin(async move {
            let answer = self.0.call(&op, rpc, args).await;
            answer.map_err(|error| match for_user(&error) {
                true => error.into_refusal(),
                false => error,
            })
        })
    }

    fn closing(&self) {
        self.0.withdraw_lease();
    }

    fn unload(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move { self.0.unload(&op).await })
    }

    /// `unload` gave the fan back, unless both processes had been killed: then nothing else would any more. The choice
    /// stays saved.
    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move { self.0.release_now(&op, "uninstall").await })
    }

    /// The saved choice stays: turned on again, the module goes on as after a start of the console.
    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            self.0.unload(&op).await?;
            match self.0.unproven_off() {
                true => self.0.release_now(&op, "module_off").await,
                false => Ok(()),
            }
        })
    }
}
