// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The plugin's life: the state of every module, starting them, and what the panel is told.
//!
//! - Modules start one after another (the firmware aborts calls that run at once); one that takes longer than
//!   [`START_LIMIT`] goes on alone while the next starts. Calls wait until all had their turn, no longer.
//! - What an update or an unfinished switch left to do (bringing choices back, giving hardware back) runs beside the
//!   calls, for each module alone: only calls to that module are refused until it is done.
//! - `conflict`, `switch`, `stop` and `calls` hold the rest of [`Core`].

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::{Error, Map, Value, json};
use tokio::sync::{Mutex as Queue, Notify, OwnedMutexGuard};
use tokio::time::Instant;

use super::conflict::Conflicts;
use super::device::updater_busy;
use super::work::{Kind, Op, Stop, spawn};
use super::{Device, Env, Module, Name, Store};
use crate::desktop::Desktop;
use crate::diag::{Key, shown};
use crate::firmware::Firmware;
use crate::report::Report;
use crate::updates::Updates;

mod calls;
mod guard;
mod stop;
mod switch;

pub use calls::Source;
pub use stop::Maintenance;

/// How long a start may hold back the next module. All nine start in about 1.2 s; one can take much longer (Wi-Fi
/// undoing an interrupted band change: iwd 15 s, reconnecting 33 s, each nmcli edit 8 s).
pub const START_LIMIT: Duration = Duration::from_secs(15);
/// One fwupdtool run: how long a write that outlives its Companion is waited for.
const UPDATER_LIMIT: Duration = Duration::from_secs(1800);
const UPDATER_POLL: Duration = Duration::from_secs(2);

const LOST_CHOICES: &str =
    "Saved module choices could not be recovered. Review the module before enabling it again.";
const INVALID_CHOICE: &str = "Invalid module settings. Review before enabling.";

/// What the user chose for a module, as saved in `module_settings.json`.
#[derive(Clone, Debug, Default, PartialEq)]
struct Choice {
    enabled: bool,
    /// Turning it off is not finished: the hardware was not confirmed as given back.
    pending: bool,
    /// Kept through an update of the plugin: `resume` is to be brought back, and the module runs until then.
    update: bool,
    /// What turning it on (again) brings back.
    resume: Map<String, Value>,
    /// Why the last switch failed.
    error: String,
    /// The file could not be read: what it says of this module stays, until the user switches the module.
    unread: bool,
}

impl Choice {
    /// The user wants it on.
    fn wanted(&self) -> bool {
        self.enabled && !self.pending
    }

    fn on() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    fn off(error: &str) -> Self {
        Self {
            error: error.to_owned(),
            ..Self::default()
        }
    }

    fn parse(value: &Value) -> Self {
        let invalid = || Self::off(INVALID_CHOICE);
        let Some(entry) = value.as_object() else {
            return invalid();
        };
        let flag = |key: &str| entry.get(key).map_or(Some(false), Value::as_bool);
        let resume = match entry.get("resume") {
            None => Some(Map::new()),
            Some(resume) => resume.as_object().cloned(),
        };
        match (
            entry.get("enabled").and_then(Value::as_bool),
            flag("pending"),
            resume,
        ) {
            (Some(enabled), Some(pending), Some(resume)) => Self {
                enabled,
                pending,
                update: flag("update") == Some(true),
                resume,
                error: entry
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                unread: false,
            },
            _ => invalid(),
        }
    }

    fn to_json(&self) -> Value {
        let mut entry = Map::new();
        entry.insert("enabled".into(), json!(self.enabled));
        for (key, on) in [("pending", self.pending), ("update", self.update)] {
            if on {
                entry.insert(key.into(), json!(true));
            }
        }
        if self.pending || !self.resume.is_empty() {
            entry.insert("resume".into(), Value::Object(self.resume.clone()));
        }
        if !self.error.is_empty() {
            entry.insert("error".into(), json!(self.error));
        }
        Value::Object(entry)
    }
}

/// A module and where it is in its life.
struct Slot {
    name: Name,
    module: Rc<dyn Module>,
    /// `None`: the default, on.
    choice: RefCell<Option<Choice>>,
    /// It starts, or its choices are being brought back: its calls are refused.
    starting: Cell<bool>,
    /// Its last start worked and nothing has stopped it since.
    running: Cell<bool>,
    /// Why its last start failed, "" when it did not or there was none.
    failure: RefCell<String>,
    /// Why turning it on last failed. It is still said once the hardware is given back, until the user turns it off.
    reason: RefCell<String>,
    /// How many times it was asked to be on or off: an older request that still waits is dropped.
    asked: Cell<u64>,
    /// Held while turning it off is being saved, which may go on beside a start.
    marking: Queue<()>,
    /// `None` until the console is known.
    applies: Cell<Option<bool>>,
    /// Held by whatever runs in the module. Controller and remap share one: both use InputPlumber's filters and
    /// profiles and the HID diagnostics.
    queue: Arc<Queue<()>>,
    /// The stop signal of its work; a new one with each start.
    stop: RefCell<Stop>,
    /// The plugin's stop reached it, and its unload ended.
    unloading: Cell<bool>,
    unloaded: Stop,
}

impl Slot {
    fn choice(&self) -> Choice {
        self.choice.borrow().clone().unwrap_or_else(Choice::on)
    }

    fn enabled(&self) -> bool {
        self.choice().wanted()
    }

    fn failed(&self) -> bool {
        !self.failure.borrow().is_empty()
    }

    fn applies(&self) -> bool {
        self.applies.get().unwrap_or(true)
    }
}

/// Queues held: nothing else runs in these modules.
type Held = Vec<OwnedMutexGuard<()>>;

/// The plugin.
pub struct Core {
    /// What every module gets.
    pub env: Env,
    slots: Vec<Slot>,
    store: RefCell<Option<Store>>,
    saving: Queue<()>,
    device: RefCell<Option<Device>>,
    /// One module starts at a time.
    turn: Queue<()>,
    /// One pass over the modules at a time (startup, a new controller, an ended updater).
    pass: Queue<()>,
    conflicts: Arc<Mutex<Conflicts>>,
    scan: Queue<()>,
    scans: Cell<u64>,
    /// The predecessors found by the last scan.
    installed: RefCell<Vec<&'static str>>,
    scan_error: RefCell<String>,
    scan_failures: Cell<u32>,
    /// A conflict was found (or scans kept failing): the modules stay stopped until the plugin starts again.
    blocked: Cell<bool>,
    /// Startup had its turn with every module: calls go on.
    startup: Stop,
    started: Cell<bool>,
    ever_started: Cell<bool>,
    closing: Stop,
    stop_by: Cell<Option<Instant>>,
    /// Counts the waits for Wi-Fi to bring the band policy back: a new one ends the one before.
    band_wait: Cell<u64>,
    /// Until when the panel and the Desktop app said they are open.
    open_until: Cell<[Option<Instant>; 2]>,
    /// The running game as the panel reported it to TDP, and when.
    game: RefCell<(String, Option<std::time::Duration>)>,
    jobs: Cell<usize>,
    job_ended: Notify,
    /// The plugin's own updates.
    pub updates: Updates,
    /// Controller firmware.
    pub firmware: Firmware,
    /// The device report.
    pub report: Report,
    /// The Desktop app's connection.
    pub desktop: Desktop,
}

impl Core {
    /// The plugin with these modules, one for each [`Name`] in its order. Nothing runs before [`Core::start`].
    pub fn new(env: Env, modules: Vec<Rc<dyn Module>>) -> Rc<Self> {
        let shared = Arc::new(Queue::new(()));
        let slots = Name::ALL
            .into_iter()
            .zip(modules)
            .map(|(name, module)| Slot {
                name,
                module,
                choice: RefCell::default(),
                starting: Cell::default(),
                running: Cell::default(),
                failure: RefCell::default(),
                reason: RefCell::default(),
                asked: Cell::default(),
                marking: Queue::default(),
                applies: Cell::default(),
                queue: match name {
                    Name::Controller | Name::Remap => shared.clone(),
                    _ => Arc::default(),
                },
                stop: RefCell::default(),
                unloading: Cell::default(),
                unloaded: Stop::default(),
            })
            .collect();
        Rc::new(Self {
            slots,
            store: RefCell::default(),
            saving: Queue::default(),
            device: RefCell::default(),
            turn: Queue::default(),
            pass: Queue::default(),
            conflicts: Arc::new(Mutex::new(Conflicts::new(&env.plugin))),
            scan: Queue::default(),
            scans: Cell::default(),
            installed: RefCell::default(),
            scan_error: RefCell::default(),
            scan_failures: Cell::default(),
            blocked: Cell::default(),
            startup: Stop::default(),
            started: Cell::default(),
            ever_started: Cell::default(),
            closing: Stop::default(),
            stop_by: Cell::default(),
            band_wait: Cell::default(),
            open_until: Cell::default(),
            game: RefCell::default(),
            jobs: Cell::default(),
            job_ended: Notify::default(),
            updates: Updates::new(&env),
            firmware: Firmware::new(&env),
            report: Report::new(&env),
            desktop: Desktop::new(&env),
            env,
        })
    }

    fn slot(&self, name: Name) -> &Slot {
        &self.slots[name as usize]
    }

    /// It starts, or will: it is on and neither runs nor has failed, and nothing keeps it closed.
    fn starting(&self, slot: &Slot) -> bool {
        let closed = self.blocked.get() || self.closing.requested() || self.paused(slot.name);
        let waits = slot.enabled() && slot.applies() && !slot.running.get() && !slot.failed();
        slot.starting.get() || waits && !closed
    }

    fn op(&self, name: Name, kind: Kind) -> Op {
        Op::new(&self.env, name, kind, &self.slot(name).stop.borrow())
    }

    /// The running game as the panel says, "" for none; `None` when it does not say: ask `active_app::scan`.
    pub fn reported_game(&self) -> Option<String> {
        let (app, at) = &*self.game.borrow();
        super::active_app::reported(app, *at, self.env.clock.now())
    }

    /// The console, once it is known.
    pub fn device(&self) -> Option<Device> {
        self.device.borrow().clone()
    }

    /// The signal that the plugin stops: long work outside the modules ends at it.
    pub fn closing(&self) -> &Stop {
        &self.closing
    }

    /// `_main`: find the console, check for conflicts, start the modules.
    pub async fn start(self: &Rc<Self>) {
        self.begin().await;
        self.startup.request(); // whatever happened: waiting calls get their answer
    }

    async fn begin(self: &Rc<Self>) {
        let env = self.env.clone();
        let choices = dk::blocking(move || {
            env.diag.open();
            log_startup(&env);
            Ok(load_choices(&env))
        })
        .await;
        match choices {
            Ok((store, choices)) => {
                *self.store.borrow_mut() = Some(store);
                for (slot, choice) in self.slots.iter().zip(choices) {
                    *slot.choice.borrow_mut() = choice;
                }
            }
            Err(error) => {
                // a bug: unknown choices start nothing
                self.plugin_event("startup_failed")
                    .failure()
                    .error(&error)
                    .log();
                for slot in &self.slots {
                    *slot.choice.borrow_mut() = Some(Choice::off(LOST_CHOICES));
                }
            }
        }
        let (device, applies) = self.detect().await;
        let legion = device.console.is_some();
        *self.device.borrow_mut() = Some(device);
        for (slot, applies) in self.slots.iter().zip(applies) {
            slot.applies.set(Some(applies));
        }
        if legion && !self.closing.requested() {
            // a system repair that does not depend on the modules
            spawn(&self.env.diag, crate::inputplumber::watch(self.clone()));
        }
        let me = self.clone();
        spawn(&self.env.diag, async move { me.watch_updaters().await });
        let me = self.clone();
        spawn(&self.env.diag, async move { me.watch_conflicts().await });
        self.check_conflicts().await;
        if self.shut() {
            // the modules never start in this process, so a later clean scan must not open it
            self.blocked.set(true);
        } else if !self.closing.requested() {
            self.start_all().await;
        }
        self.startup.request();
        self.publish();
        self.check_conflicts().await;
        if !self.closing.requested() {
            self.desktop.start(self).await;
        }
    }

    async fn start_all(self: &Rc<Self>) {
        self.started.set(true);
        self.ever_started.set(true);
        if self.updater_running().await {
            // fwupdtool outlives the Companion that started it, and Steam has an updater of its own
            self.env.shared.pause();
            self.env
                .diag
                .event("firmware", "startup_waits_for_updater")
                .warning()
                .log();
            let me = self.clone();
            spawn(&self.env.diag, async move { me.wait_for_updater().await });
        }
        self.start_modules(&Name::ALL).await;
        if self.closing.requested() {
            return;
        }
        let names = |pick: &dyn Fn(&Slot) -> bool| {
            let names: Vec<&str> = self
                .slots
                .iter()
                .filter(|s| pick(s))
                .map(|s| s.name.as_str())
                .collect();
            Some(names.join(",")).filter(|names| !names.is_empty())
        };
        self.plugin_event("startup_complete")
            .with(Key::Ready, names(&|s| s.enabled() && s.running.get()))
            .with(Key::NotApplicable, names(&|s| !s.applies()))
            .with(
                Key::Failed,
                names(&|s| s.failed() && !self.starting(s) || s.choice().pending),
            )
            .with(Key::Starting, names(&|s| self.starting(s)))
            .log();
    }

    /// An event of the plugin itself.
    fn plugin_event(&self, action: &str) -> crate::diag::Event {
        self.env.diag.event("plugin", action)
    }

    async fn updater_running(&self) -> bool {
        let root = self.env.root.clone();
        dk::blocking(move || Ok(updater_busy(&root)))
            .await
            .unwrap_or(true)
    }

    async fn wait_for_updater(self: Rc<Self>) {
        let deadline = Instant::now() + UPDATER_LIMIT;
        while self.updater_running().await {
            if Instant::now() > deadline {
                // stay paused: the controllers are never written while an updater runs; a restart tries again
                self.env
                    .diag
                    .event("firmware", "startup_updater_timeout")
                    .failure()
                    .log();
                return;
            }
            if self.wait_or_close(UPDATER_POLL).await {
                return;
            }
        }
        drop(Maintenance::end(&self));
        self.publish();
    }

    /// An updater that begins while the plugin runs: the first work with the controllers that meets it pauses them
    /// ([`Op::controller`]), and here they come back once it has ended. Nothing is polled before that.
    async fn watch_updaters(self: Rc<Self>) {
        loop {
            tokio::select! {
                _ = self.closing.wait() => return,
                _ = self.env.shared.gave_way() => {}
            }
            let diag = &self.env.diag;
            diag.event("firmware", "controllers_wait_for_updater")
                .warning()
                .log();
            self.publish();
            while self.updater_running().await {
                if self.wait_or_close(UPDATER_POLL).await {
                    return;
                }
            }
            drop(Maintenance::end(&self));
            self.publish();
        }
    }

    /// Wait this long; `true` at once when the plugin stops.
    async fn wait_or_close(&self, time: Duration) -> bool {
        tokio::select! {
            _ = self.closing.wait() => true,
            _ = tokio::time::sleep(time) => false,
        }
    }

    async fn detect(&self) -> (Device, Vec<bool>) {
        let root = self.env.root.clone();
        let device = dk::blocking(move || Ok(Device::detect(&root))).await;
        let device = device.unwrap_or_else(|error| {
            self.plugin_event("device_unknown")
                .warning()
                .error(&error)
                .log();
            Device::default()
        });
        let mut applies = vec![];
        for slot in &self.slots {
            let answer = slot.module.applicable(&self.env, &device).await;
            applies.push(answer.unwrap_or_else(|error| {
                self.env
                    .diag
                    .event(slot.name.as_str(), "applicability_unknown")
                    .warning()
                    .error(&error)
                    .log();
                false
            }));
        }
        (device, applies)
    }

    /// A controller came, or its driver bound: a module that did not apply at startup may now (a Go whose
    /// hid-lenovo-go bound after Decky started). It starts as at startup; none is ever stopped here.
    pub async fn controller_event(self: &Rc<Self>) {
        for slot in &self.slots {
            slot.module.controller_event();
        }
        if self.slots.iter().all(|s| s.applies.get() != Some(false)) {
            return;
        }
        let (device, applies) = self.detect().await;
        let new: Vec<Name> = self
            .slots
            .iter()
            .zip(applies)
            .filter(|(slot, applies)| *applies && !slot.applies())
            .map(|(slot, _)| slot.name)
            .collect();
        if new.is_empty() || self.closing.requested() {
            return;
        }
        for name in &new {
            self.slot(*name).applies.set(Some(true));
        }
        if let Some(known) = self.device.borrow_mut().as_mut() {
            known.controller_driver |= device.controller_driver;
        }
        self.plugin_event("modules_now_applicable")
            .with(Key::Modules, join(&new))
            .log();
        if self.shut() {
            // the start waits for a clean scan, the caller does not
            let me = self.clone();
            spawn(&self.env.diag, async move {
                me.start_modules(&new).await;
                me.publish();
            });
        } else {
            self.start_modules(&new).await;
        }
        self.publish();
    }

    /// InputPlumber's virtual pad came or may be gone.
    pub fn virtual_pad(&self) {
        for slot in &self.slots {
            slot.module.virtual_pad();
        }
    }

    /// Whether the conflict guard keeps everything closed.
    pub(crate) fn shut(&self) -> bool {
        self.blocked.get() || !self.scan_error.borrow().is_empty()
    }

    fn message(&self) -> String {
        let error = self.scan_error.borrow();
        let installed = self.installed.borrow();
        if !error.is_empty() {
            format!("Companion is paused: installed plugins could not be verified. {error}")
        } else if !installed.is_empty() {
            format!(
                "All Companion modules are paused. Uninstall {} in Decky Settings, then restart Decky or the console.",
                installed.join(", ")
            )
        } else {
            "Companion is paused. Restart Decky or the console to resume safely.".into()
        }
    }

    /// Every module for the panel and the Desktop app.
    pub fn modules(&self) -> Value {
        let entries = self.slots.iter().map(|slot| {
            let (choice, enabled) = (slot.choice(), slot.enabled());
            let error = match choice.error.is_empty() && enabled {
                true => slot.failure.borrow().clone(), // no longer matters once the module is off
                false => choice.error,
            };
            let mut entry = json!({
                "enabled": enabled,
                // null until the console is known: both wait rather than show every module
                "applicable": slot.applies.get(),
                // one that is off lacks nothing
                "ready": slot.running.get() || !enabled && !slot.failed(),
                "pending": choice.pending,
                "error": error,
                "note": "",
            });
            if self.starting(slot) {
                // also once turned off meanwhile: it is withdrawn when the start ends
                entry["ready"] = json!(false);
                entry["starting"] = json!(true);
                entry["error"] = json!("");
            }
            if enabled && slot.name.is_controller() && self.env.shared.paused() {
                entry["ready"] = json!(false);
                entry["maintenance"] = json!(true);
                entry["note"] = json!(super::work::PAUSED_TEXT);
            }
            (slot.name.as_str().to_owned(), entry)
        });
        Value::Object(entries.collect())
    }

    /// What `get_version` answers and the `companion_guard` event carries.
    pub fn status(&self) -> Value {
        let home = self
            .env
            .account
            .as_ref()
            .map(|a| a.home.to_string_lossy().into_owned());
        let shut = self.shut();
        let error = self.scan_error.borrow().clone();
        let installed = self.installed.borrow().clone();
        json!({
            "version": self.env.version,
            // saved files (the update, the device report) are shown as ~/… below it
            "home": home.unwrap_or_default(),
            "modules": self.modules(),
            "device": self.device.borrow().as_ref().map_or_else(|| json!({}), Device::status),
            "standalone_plugins": installed,
            "blocked": shut,
            // only this survives a later clean scan; guard_error alone passes
            "latched": self.blocked.get(),
            "restart_required": self.blocked.get() && installed.is_empty() && error.is_empty(),
            "guard_error": error,
            "message": if shut { self.message() } else { String::new() },
        })
    }

    fn publish(&self) {
        (self.env.emit)("companion_guard", self.status());
    }

    /// Write every module's choice; `saving` is held.
    async fn write_choices(&self) -> Result<(), Error> {
        let store = self.store.borrow().clone();
        let store = store.ok_or_else(|| Error::refusal(LOST_CHOICES))?;
        let choices: Vec<_> = self
            .slots
            .iter()
            .filter_map(|slot| Some((slot.name.as_str(), slot.choice.borrow().clone()?)))
            .collect();
        dk::blocking(move || {
            let saved = match choices.iter().any(|(_, choice)| choice.unread) {
                true => store.get("modules")?,
                false => None,
            };
            // lost after all, or senseless: as at a start, what is not known stays off
            let mut saved = match saved {
                None if store.lost().is_none() => Some(Map::new()),
                Some(Value::Object(saved)) => Some(saved),
                _ => None,
            };
            let modules: Map<String, Value> = choices
                .into_iter()
                .filter_map(|(name, choice)| {
                    let entry = match &mut saved {
                        Some(saved) if choice.unread => saved.get_mut(name)?.take(),
                        _ => choice.to_json(),
                    };
                    Some((name.to_owned(), entry))
                })
                .collect();
            store.set("modules", Value::Object(modules))?;
            store.commit()
        })
        .await
    }

    /// Change a module's choice and save it; after an error it is what it was. Changes are made one after another, each
    /// from what the one before left: `change` gets that, and `None` leaves it.
    async fn choose(
        &self,
        name: Name,
        change: impl FnOnce(Choice) -> Option<Choice>,
    ) -> Result<(), Error> {
        let _one = self.saving.lock().await;
        let slot = self.slot(name);
        let Some(choice) = change(slot.choice()) else {
            return Ok(());
        };
        let choice = Choice {
            unread: false,
            ..choice
        };
        let before = slot.choice.replace(Some(choice));
        let saved = self.write_choices().await;
        if saved.is_err() {
            *slot.choice.borrow_mut() = before;
        }
        saved
    }

    /// The hardware is not given back yet: that counts also when it cannot be saved, which is only noted.
    async fn keep_pending(&self, name: Name, resume: Map<String, Value>, error: &Error) {
        let _one = self.saving.lock().await;
        *self.slot(name).choice.borrow_mut() = Some(Choice {
            pending: true,
            resume,
            error: shown(error),
            ..Choice::default()
        });
        if let Err(error) = self.write_choices().await {
            self.env
                .diag
                .event(name.as_str(), "module_recovery_persist_failed")
                .failure()
                .error(&error)
                .log();
        }
    }
}

fn join(names: &[Name]) -> String {
    let names: Vec<&str> = names.iter().map(|n| n.as_str()).collect();
    names.join(",")
}

/// The saved choices, each `None` where nothing was saved. Lost or unreadable ones are not a first install: every
/// module stays off until the user looks at it.
fn load_choices(env: &Env) -> (Store, Vec<Option<Choice>>) {
    let store = Store::open(&env.diag, &env.settings, "module_settings");
    let mut saved = store.get("modules");
    for _ in 0..2 {
        if saved.is_ok() {
            break;
        }
        env.clock.wait(Duration::from_millis(100));
        saved = store.get("modules");
    }
    let all = |error: &str| Name::ALL.map(|_| Some(Choice::off(error))).to_vec();
    let choices = match saved {
        _ if store.lost().is_some() => all(LOST_CHOICES),
        Err(_) => vec![
            Some(Choice {
                unread: true,
                ..Choice::off(LOST_CHOICES)
            });
            Name::ALL.len()
        ],
        Ok(None) => vec![None; Name::ALL.len()],
        Ok(Some(Value::Object(saved))) => Name::ALL
            .map(|name| saved.get(name.as_str()).map(Choice::parse))
            .to_vec(),
        Ok(Some(_)) => all(INVALID_CHOICE),
    };
    (store, choices)
}

/// What a bug report needs first. The firmware versions come from the DMI, never from the EC.
fn log_startup(env: &Env) {
    let log_folder = dk::plugin::log_dir();
    let current = std::env::var_os("DECKY_PLUGIN_LOG");
    if let Some(folder) = log_folder
        && let Err(error) =
            crate::diag::rotate_decky_logs(&folder, current.as_deref().map(Path::new), 10)
    {
        env.diag
            .event("plugin", "rotate_logs_failed")
            .failure()
            .error(&error)
            .log();
    }
    dk::plugin::info!("[legiongo2companion] startup v{}", env.version);
    env.diag
        .event("plugin", "startup")
        .with(Key::Version, env.version.as_str())
        .log();
    let text = |path: &str| env.root.text(path).ok().filter(|t| !t.is_empty());
    let release = std::fs::read_to_string(env.root.path("etc/os-release")).unwrap_or_default();
    let release = |key: &str| {
        release.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix('=')?;
            Some(value.trim().trim_matches('"').to_owned()).filter(|v| !v.is_empty())
        })
    };
    let decky = std::env::var("DECKY_VERSION").ok();
    env.diag
        .event("plugin", "runtime")
        .with(Key::Kernel, text("proc/sys/kernel/osrelease"))
        .with(Key::Architecture, std::env::consts::ARCH)
        .with(Key::Model, text("sys/class/dmi/id/product_name"))
        .with(Key::Bios, text("sys/class/dmi/id/bios_version"))
        .with(Key::Ec, text("sys/class/dmi/id/ec_firmware_release"))
        .with(Key::Steamos, release("VERSION_ID"))
        .with(Key::SteamosBuild, release("BUILD_ID"))
        .with(Key::Decky, decky.filter(|v| !v.is_empty()))
        .log();
}

#[cfg(test)]
mod tests;
