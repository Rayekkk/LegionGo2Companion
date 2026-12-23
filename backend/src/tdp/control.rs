// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The control core: one way to apply limits, the pass that keeps them, the rounds after a charger change, the
//! transaction around every user change, and giving the hardware back.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dk::Error;
use dk::net::Cancel;
use dk::rpc::{fail, ok};
use serde_json::{Value, json};

use super::cpu::{WriteOutcome, apply_cpu_boost_hw, apply_epp_hw, capture_cpu_boost, capture_epp};
use super::hw::{Applied, Hw, RaplTracker};
use super::io::Io;
use super::limits::{
    CPU_FIELDS, Cpu, FIELD_CPU_BOOST, FIELD_EPP, Limits, Object, flag, on_ac, profile_of, put, text,
};
use super::presets::{
    DRIFT_TOLERANCE_WMI_W, Mw, NO_FIRMWARE_TDP, RYZENADJ_UNSUPPORTED_CPU, UNSUPPORTED_MODEL,
    canonical_epp_str, canonical_epp_syntax, extras_ceilings_mw, limits_match_target,
};
use super::ryzenadj::{CANCELLED, Ryzenadj, UNAVAILABLE};
use crate::core::Env;
use crate::core::active_app::{reported, scan};
use crate::core::clock::ResumeWatch;
use crate::core::device::Console;
use crate::core::store::Store;
use crate::core::work::{Op, STOPPED};
use crate::diag::{Key, shown};

pub(crate) const SETTINGS: &str = "settings";
pub(crate) const PROFILES: &str = "game_profiles";
/// Profiles the user turned off: a key of their own, so that no lookup can apply them.
pub(crate) const INACTIVE: &str = "inactive_game_profiles";
/// What release puts back: `{"pending": true[, "after_boot": id]}` until it is read, then the system's own values.
pub(crate) const BASELINE: &str = "baseline";

const PANEL_LEASE: Duration = Duration::from_secs(90);
const CPU_CHECK: Duration = Duration::from_secs(60);
const LIMITS_CACHE: Duration = Duration::from_secs(15);
const WMI_VERIFY: Duration = Duration::from_secs(30);
/// How long the charger's state is kept while its events are watched; the limit heals a missed one.
const AC_CACHE: Duration = Duration::from_secs(60);
/// Measured on a Legion Go 2: within 0.5 s of a ppt_* write the firmware puts its own limits into the SMU, over what
/// RyzenAdj wrote meanwhile. Twice that.
pub(crate) const FIRMWARE_SETTLE: Duration = Duration::from_secs(1);
/// After a charger change the firmware moves the limits again for some seconds: the waits before each look at them.
pub(crate) const AC_ROUNDS: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_millis(1500),
    Duration::from_secs(3),
    Duration::from_secs(6),
];
const AC_ROUNDS_TIME: Duration = Duration::from_secs(11);
const DRIFT_ATTEMPTS: u32 = 3;
/// After this many failed corrections the firmware may refuse for good: they leave its mode alone.
const GENTLE_AFTER: u32 = 3;
/// Why [`Control::keep`] writes.
const DRIFT: &str = "drift";
/// How long the mode has to stay ours after a try before a loss of it counts as a new one.
const MODE_HELD: Duration = Duration::from_secs(60);
/// No game has this id: the next pass applies whatever is wanted.
const NOT_APPLIED: &str = "\0";

#[derive(Default)]
pub(crate) struct Inner {
    store: Option<Store>,
    pub limits: Limits,
    pub ready: bool,
    pub setup_error: String,
    /// RyzenAdj does not know this processor.
    pub helper_unsupported: bool,
    pub helper_error: String,
    /// Which way the last limits went: "wmi", "ryzenadj", or "" when the firmware has them.
    source: &'static str,
    applied: Mw,
    applied_at: Option<Duration>,
    limits_cache: Option<(Duration, BTreeMap<String, f64>)>,
    /// When the firmware's limits were last written.
    firmware_at: Option<Duration>,
    /// The panel's last sample.
    pub info: Object,
    pub info_at: Option<Duration>,
    rapl: RaplTracker,
    resume: Option<ResumeWatch>,
    cpu_checked: Option<Duration>,
    pub panel_at: Option<Duration>,
    pub reported_app: String,
    pub reported_at: Option<Duration>,
    /// The game whose target runs, [`NOT_APPLIED`] after a failure.
    game: String,
    ac: bool,
    ac_changed_at: Option<Duration>,
    ac_cache: Option<(Duration, bool)>,
    /// Grows with each event: a read that began before one is not kept.
    ac_events: u64,
    ac_watched: bool,
    /// Which rounds after a charger change are the current ones, and their target.
    round: u64,
    round_target: Option<Mw>,
    transition: Option<Transition>,
    drift: Drift,
    wmi_verified_at: Option<Duration>,
    wmi_live: Option<(f64, f64)>,
}

/// A new target on its way to the hardware.
struct Transition {
    key: (String, bool, Mw),
    failures: u32,
    retry_at: Duration,
}

/// Some targets cannot be reached (the SMU stops SPPT near 50 W): after a few tries what was reached is accepted until
/// the hardware moves again. A write that failed is no such try: it is made again until one works.
#[derive(Default)]
struct Drift {
    target: Option<Mw>,
    settled: Option<(f64, f64, f64)>,
    attempts: u32,
    /// The mode the last failed write left behind.
    left: Option<String>,
    /// Failed writes in a row, and when the next one is due.
    failures: u32,
    retry_at: Duration,
    profile_lost: bool,
    /// The tries ended or wait a minute each, and the limits are not ours: the panels say so.
    gave_up: bool,
    live: Option<(f64, f64)>,
    /// The last try without a readable table.
    tried_at: Option<Duration>,
}

impl Drift {
    /// Another target starts anew.
    fn aim(&mut self, want: Mw) {
        if self.target != Some(want) {
            *self = Self {
                target: Some(want),
                ..Self::default()
            };
        }
    }
}

/// The wait after this many failures in a row.
fn retry_wait(failures: u32) -> Duration {
    Duration::from_secs(if failures >= 3 { 60 } else { 5 })
}

impl Inner {
    pub(crate) fn panel_open(&self, now: Duration) -> bool {
        self.panel_at
            .is_some_and(|at| now.saturating_sub(at) < PANEL_LEASE)
    }

    /// Note which way holds which limits (`None`: given back to the firmware).
    fn record(&mut self, source: &'static str, applied: Option<Mw>, now: Duration) {
        self.source = source;
        self.applied = applied.unwrap_or_default();
        self.applied_at = applied.map(|_| now);
        self.limits_cache = None;
    }

    /// New rounds for this target end the ones before; `None` only ends them.
    fn rounds(&mut self, target: Option<Mw>) -> u64 {
        self.round += 1;
        self.round_target = target;
        self.round
    }

    /// The charger may have come or gone.
    pub(crate) fn forget_ac(&mut self) {
        self.ac_events += 1;
        self.ac_cache = None;
    }

    /// Whether its events are watched: only then its state is kept.
    pub(crate) fn watch_ac(&mut self, on: bool) {
        self.ac_watched = on;
        self.forget_ac();
    }
}

/// What a pass leaves to the event loop.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Passed {
    /// The charger came or went: tell the panel.
    pub ac: Option<bool>,
    /// Rounds to run.
    pub rounds: Option<u64>,
}

/// Why a user's change ends early.
pub(crate) enum Halt {
    /// It does not fit: nothing was written.
    Refused(String),
    /// The hardware did not take it.
    Hardware(Applied),
    Failed(Error),
}

impl From<Error> for Halt {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Everything TDP's threads share. Whoever changes the hardware or the settings holds [`Control::changes`] for the
/// whole change.
#[derive(Clone)]
pub(crate) struct Control {
    inner: Arc<Mutex<Inner>>,
    changes: Arc<Mutex<()>>,
    /// Grows with each write to the hardware: a change that made none has nothing to undo.
    writes: Arc<AtomicU64>,
    pub io: Arc<dyn Io>,
    pub helper: Ryzenadj,
}

impl Control {
    pub(crate) fn new(env: &Env, io: Arc<dyn Io>, helper_sha256: &str) -> Self {
        let writes = Arc::<AtomicU64>::default();
        Self {
            inner: Arc::default(),
            changes: Arc::default(),
            helper: Ryzenadj::new(io.clone(), &env.root, helper_sha256, writes.clone()),
            writes,
            io,
        }
    }

    /// Whether the limits shown are kept on the hardware.
    pub(crate) fn held(&self) -> bool {
        !self.inner().drift.gave_up
    }

    /// For a moment only: no hardware, program or other lock while it is held.
    pub(crate) fn inner(&self) -> MutexGuard<'_, Inner> {
        locked(&self.inner)
    }

    pub(crate) fn changes(&self) -> MutexGuard<'_, ()> {
        locked(&self.changes)
    }

    pub(crate) fn hw<'a>(&'a self, op: &'a Op) -> Hw<'a> {
        Hw {
            io: &*self.io,
            op,
            writes: &self.writes,
        }
    }

    // ---- what is saved ----

    fn store(&self, env: &Env) -> Result<Store, Error> {
        let mut inner = self.inner();
        let store = match inner.store.take().filter(|store| store.lost().is_none()) {
            Some(store) => store,
            None => Store::open(&env.diag, &env.settings, "tdp_settings"),
        };
        inner.store = Some(store.clone());
        match store.lost() {
            None => Ok(store),
            Some(why) => Err(Error::refusal(format!(
                "TDP settings recovery failed; saved power controls were left untouched. {why}"
            ))),
        }
    }

    fn read(&self, env: &Env, key: &str) -> Result<Option<Object>, Error> {
        Ok(match self.store(env)?.get(key)? {
            Some(Value::Object(value)) => Some(value),
            _ => None,
        })
    }

    pub(crate) fn save(&self, env: &Env, values: &[(&str, &Object)]) -> Result<(), Error> {
        let store = self.store(env)?;
        for (key, value) in values {
            store.set(key, Value::Object((*value).clone()))?;
        }
        store.commit()
    }

    /// A saved key as it is, to put back.
    pub(crate) fn raw(&self, env: &Env, key: &str) -> Result<Object, Error> {
        if let Some(saved) = self.read(env, key)? {
            return Ok(saved);
        }
        Ok(match key {
            SETTINGS => {
                let fresh = self.read(env, PROFILES)?.is_none();
                self.shown()
                    .defaults(fresh && self.read(env, INACTIVE)?.is_none())
            }
            _ => Object::new(),
        })
    }

    pub(crate) fn settings(&self, env: &Env) -> Result<Object, Error> {
        Ok(self.shown().settings(self.raw(env, SETTINGS)?))
    }

    pub(crate) fn profiles(&self, env: &Env, key: &str) -> Result<Object, Error> {
        Ok(self.shown().profiles(self.raw(env, key)?))
    }

    /// Mark the system's own values as not read yet, once.
    pub(crate) fn migrate(&self, env: &Env) -> Result<(), Error> {
        let store = self.store(env)?;
        if store.get(BASELINE)?.is_some_and(|marker| !marker.is_null()) {
            return Ok(());
        }
        let fresh = store.get(SETTINGS)?.is_none() && store.get(PROFILES)?.is_none();
        let marker = match fresh {
            true => json!({"pending": true}),
            // the hardware may hold our own values until a boot resets it
            false => json!({"pending": true, "after_boot": boot_id(env)}),
        };
        store.set(BASELINE, marker)?;
        store.commit()
    }

    /// Save the system's own power controls once, before the first write to any of them. An error stops that write:
    /// without them nothing could be given back. A CPU control that cannot be read now is returned with the reason and
    /// read later: until then it must not be written, or the next read would take our own value for the system's.
    pub(crate) fn capture_baseline(&self, op: &Op) -> Result<Vec<(&'static str, String)>, Error> {
        let mut marker = self.read(&op.env, BASELINE)?.unwrap_or_default();
        if !flag(&marker, "pending") {
            let known = marker.len();
            let unread = match known {
                0 => vec![], // of an old version: never read at all
                _ => self.read_missing(&op.env, &mut marker),
            };
            if marker.len() > known {
                self.save(&op.env, &[(BASELINE, &marker)])?;
            }
            return Ok(unread);
        }
        if let Some(after) = marker.get("after_boot") {
            let (after, now) = (after.as_str().unwrap_or_default(), boot_id(&op.env));
            if after.is_empty() || now.is_empty() || after == now {
                return Ok(vec![]);
            }
        }
        // "custom" is the plugin's own mode
        let profile = self.hw(op).profile()?;
        let profile = profile.filter(|name| !name.is_empty() && name != "custom");
        let mut baseline = Object::new();
        baseline.insert("platform_profile".into(), json!(profile));
        let unread = self.read_missing(&op.env, &mut baseline);
        self.save(&op.env, &[(BASELINE, &baseline)])?;
        Ok(unread)
    }

    /// Read the CPU controls the baseline does not have yet; returned are those that cannot be read, and why.
    fn read_missing(&self, env: &Env, baseline: &mut Object) -> Vec<(&'static str, String)> {
        let mut unread = vec![];
        for field in CPU_FIELDS {
            if baseline.contains_key(field) {
                continue;
            }
            match self.cpu_read(env, field) {
                Ok(now) => drop(baseline.insert(field.into(), now)),
                Err(why) => unread.push((field, why)),
            }
        }
        unread
    }

    /// The system's own values, empty when they were never read.
    fn baseline(&self, env: &Env) -> Result<Object, Error> {
        let baseline = self.read(env, BASELINE)?.unwrap_or_default();
        Ok(match flag(&baseline, "pending") {
            true => Object::new(),
            false => baseline,
        })
    }

    // ---- what is now ----

    /// The range as last read: for naming and showing, never for applying.
    pub(crate) fn shown(&self) -> Limits {
        let limits = self.inner().limits.clone();
        Limits {
            live: limits.caps,
            ..limits
        }
    }

    /// The range now. The last good answer stays for presets and minimums when the firmware does not give one.
    pub(crate) fn live(&self, op: &Op) -> Result<Limits, Error> {
        let live = self.hw(op).caps()?;
        let mut inner = self.inner();
        inner.limits.caps = live.or(inner.limits.caps);
        Ok(Limits {
            live,
            ..inner.limits.clone()
        })
    }

    pub(crate) fn supported(&self) -> bool {
        self.inner().limits.console.is_some()
    }

    /// The game in front, "" for none: the panel's report while it is fresh, since a scan misses some containers.
    pub(crate) fn game(&self, env: &Env) -> String {
        let (app, at) = {
            let inner = self.inner();
            (inner.reported_app.clone(), inner.reported_at)
        };
        reported(&app, at, env.clock.now()).unwrap_or_else(|| scan(&env.root))
    }

    /// Whether this game's target is the one that runs.
    pub(crate) fn follows(&self, game: &str) -> bool {
        self.inner().game == game
    }

    pub(crate) fn ac_online(&self, op: &Op) -> Result<bool, Error> {
        let began = {
            let inner = self.inner();
            if let Some((at, online)) = inner.ac_cache
                && op.env.clock.now().saturating_sub(at) < AC_CACHE
            {
                return Ok(online);
            }
            inner.ac_events
        };
        let online = self.hw(op).ac_online()?;
        let mut inner = self.inner();
        if inner.ac_watched && inner.ac_events == began {
            inner.ac_cache = Some((op.env.clock.now(), online));
        }
        Ok(online)
    }

    /// The charger as the last pass saw it.
    pub(crate) fn last_ac(&self) -> bool {
        self.inner().ac
    }

    /// CPU Boost or EPP as the hardware has it, null when it cannot be changed or policies differ.
    pub(crate) fn cpu_now(&self, env: &Env, field: &str) -> Value {
        self.cpu_read(env, field).unwrap_or_default()
    }

    /// The same, or why it cannot be changed now.
    fn cpu_read(&self, env: &Env, field: &str) -> Result<Value, String> {
        let supported = self.supported();
        let (can_set, now, error, otherwise) = match field {
            FIELD_CPU_BOOST => {
                let boost = capture_cpu_boost(&env.root, &*self.io, supported);
                let now = json!(boost.enabled);
                (boost.can_set, now, boost.error, "CPU Boost is unsupported")
            }
            _ => {
                let epp = capture_epp(&env.root, &*self.io, supported);
                let now = epp.value.filter(|now| canonical_epp_str(now).is_some());
                (epp.can_set, json!(now), epp.error, "EPP is unsupported")
            }
        };
        match can_set {
            true => Ok(now),
            false if error.is_empty() => Err(otherwise.into()),
            false => Err(error),
        }
    }

    /// The limits in watts, from the way they were last applied: neither sees the other's, so the wrong one would name
    /// limits that do not run.
    fn read_limits(&self, op: &Op) -> Result<BTreeMap<String, f64>, Error> {
        const NAMES: [&str; 3] = ["spl_limit", "sppt_limit", "fppt_limit"];
        if self.inner().source == "wmi"
            && let [Some(spl), Some(sppt), Some(fppt)] = self.hw(op).limits()?
        {
            let values = [spl, sppt, fppt].map(|watts| watts as f64);
            return Ok(NAMES.map(str::to_owned).into_iter().zip(values).collect());
        }
        let now = op.env.clock.now();
        if let Some((at, limits)) = &self.inner().limits_cache
            && now.saturating_sub(*at) < LIMITS_CACHE
        {
            return Ok(limits.clone());
        }
        let limits = self.helper_info(op)?;
        if !limits.is_empty() {
            self.inner().limits_cache = Some((now, limits.clone()));
        }
        Ok(limits)
    }

    fn helper_info(&self, op: &Op) -> Result<BTreeMap<String, f64>, Error> {
        let helper = self.inner().limits.helper;
        match helper {
            true => self.helper.info(op),
            false => Ok(BTreeMap::new()),
        }
    }

    /// A new sample for the panel.
    pub(crate) fn refresh_info(&self, op: &Op) -> Result<Object, Error> {
        let limits = self.read_limits(op)?;
        let energy = self.hw(op).energy();
        let now = op.env.clock.now();
        let mut inner = self.inner();
        let watts = energy.and_then(|(energy, wraps)| inner.rapl.sample(energy, wraps, now));
        // made anew: a sensor that failed leaves no old value
        let mut info: Object = limits.into_iter().map(|(k, v)| (k, json!(v))).collect();
        if let Some(watts) = watts {
            let rounded = (watts * 10.0).round_ties_even() / 10.0;
            info.insert("package_draw".into(), json!(rounded));
        }
        let source = match inner.source {
            "" => "wmi",
            source => source,
        };
        info.insert("source".into(), json!(source));
        inner.info_at = Some(now);
        inner.info = info.clone();
        Ok(info)
    }

    /// Tell the fan whose assigned curve belongs to what runs.
    pub(crate) fn tell_preset(&self, env: &Env) {
        const PRESETS: [&str; 5] = ["silent", "balanced", "performance", "max", "custom"];
        let name = || -> Result<Option<String>, Error> {
            let (game, ready) = {
                let inner = self.inner();
                (inner.game.clone(), inner.ready)
            };
            let state = self.settings(env)?;
            if !ready || !flag(&state, "enabled") {
                return Ok(None);
            }
            let profiles = self.profiles(env, PROFILES)?;
            let name = match profile_of(&profiles, &game) {
                Some(profile) if on_ac(profile, self.last_ac()) => text(profile, "ac_preset"),
                Some(profile) => text(profile, "preset"),
                None => text(&state, "active_preset"),
            };
            Ok(PRESETS.contains(&name).then(|| name.to_owned()))
        };
        let name = name().unwrap_or_default();
        *locked(&env.power_preset) = name;
    }

    // ---- applying ----

    /// The firmware inside the range it accepts. RyzenAdj only beyond it (`extras`), or on a Go 2 whose firmware has no
    /// attributes. A refusal inside the range is told as it is: no second way around it.
    fn apply_limits(
        &self,
        op: &Op,
        target: Mw,
        extras: bool,
        gentle: bool,
    ) -> Result<Applied, Error> {
        if !self.supported() {
            return Ok(Applied::fail(UNSUPPORTED_MODEL));
        }
        self.capture_baseline(op)?; // an unreadable CPU control holds up only itself
        let limits = self.live(op)?;
        let ceilings = match extras {
            true => extras_ceilings_mw(limits.std()),
            false => limits.std(),
        };
        let target = limits.clamp(target, ceilings);
        let [spl, sppt, fppt] = [target.0, target.1, target.2].map(|mw| mw / 1000);
        let hw = self.hw(op);
        let firmware = |watts| {
            let applied = hw.apply(watts, gentle);
            self.inner().firmware_at = Some(op.env.clock.now());
            applied
        };
        let (source, applied) = match limits.live {
            Some(caps) if caps.contains_w(spl, sppt, fppt) => ("wmi", firmware([spl, sppt, fppt])?),
            None if limits.console != Some(Console::Go2) => ("", Applied::fail(NO_FIRMWARE_TDP)),
            _ if !limits.helper => ("", Applied::fail(UNAVAILABLE)),
            None => ("ryzenadj", self.helper.apply(op, target)?),
            Some(caps) => {
                // first the firmware's custom mode with the nearest limits it accepts, so that its own mode cannot
                // override ours; a write there that changes nothing would still bring its limits back
                let nearest = [
                    spl.min(caps.spl.1),
                    sppt.min(caps.sppt.1),
                    fppt.min(caps.fppt.1),
                ];
                let there =
                    hw.profile()?.as_deref() == Some("custom") && hw.limits()? == nearest.map(Some);
                let mut applied = match there {
                    true => Applied::ok(),
                    false => firmware(nearest)?,
                };
                if applied.success {
                    // also after a write of the change before this one
                    let settled = self.inner().firmware_at.map(|at| at + FIRMWARE_SETTLE);
                    let left = settled
                        .unwrap_or_default()
                        .saturating_sub(op.env.clock.now());
                    if !left.is_zero() {
                        op.pause(left)?;
                    }
                    applied = self.helper.apply(op, target)?;
                }
                ("ryzenadj", applied)
            }
        };
        if applied.success {
            let mut inner = self.inner();
            inner.record(source, Some(target), op.env.clock.now());
            let drift = &mut inner.drift;
            (drift.profile_lost, drift.gave_up) = (false, false);
            (drift.failures, drift.retry_at) = (0, Duration::ZERO);
            if drift.settled.take().is_some() || drift.attempts >= DRIFT_ATTEMPTS {
                drift.attempts = 0; // applied anew after the tries had ended
            }
        }
        Ok(applied)
    }

    pub(crate) fn write_cpu(
        &self,
        op: &Op,
        field: &str,
        value: &Value,
    ) -> Result<WriteOutcome, Error> {
        let unread = self.capture_baseline(op)?;
        drop(op.firmware()?); // a stopped start writes nothing more
        if let Some((_, error)) = unread.into_iter().find(|(unread, _)| *unread == field) {
            return Ok(WriteOutcome {
                success: false,
                error,
                restored: true,
                wrote: false,
            });
        }
        let (root, supported) = (&op.env.root, self.supported());
        let outcome = match field {
            FIELD_CPU_BOOST => {
                let on = value.as_bool().unwrap_or(true);
                apply_cpu_boost_hw(root, &*self.io, &op.diag, supported, on)
            }
            _ => {
                let epp = value.as_str().unwrap_or_default();
                apply_epp_hw(root, &*self.io, &op.diag, supported, epp)
            }
        };
        if outcome.wrote {
            self.writes.fetch_add(1, Ordering::SeqCst);
        }
        Ok(outcome)
    }

    /// CPU Boost and EPP of what runs now, from the saved choices.
    fn cpu_wanted(&self, op: &Op, state: &Object) -> Result<Cpu, Error> {
        let profiles = self.profiles(&op.env, PROFILES)?;
        self.cpu_for(op, state, &profiles, &self.game(&op.env))
    }

    /// The same from choices that may not be saved yet.
    pub(crate) fn cpu_for(
        &self,
        op: &Op,
        state: &Object,
        profiles: &Object,
        game: &str,
    ) -> Result<Cpu, Error> {
        let profile = profile_of(profiles, game).filter(|_| flag(state, "enabled"));
        let ac = match profile {
            Some(profile) if flag(profile, "ac_separate") => self.ac_online(op)?,
            _ => false,
        };
        Ok(Cpu::of(state, profile, ac))
    }

    /// Put CPU Boost and EPP where they belong (`None`: the saved choices). They are optional: what fails is told,
    /// and fails nothing else.
    pub(crate) fn apply_cpu(
        &self,
        op: &Op,
        state: &Object,
        cpu: Option<Cpu>,
    ) -> Result<Vec<String>, Error> {
        let apply = || -> Result<Vec<String>, Error> {
            let cpu = match cpu {
                Some(cpu) => cpu,
                None => self.cpu_wanted(op, state)?,
            };
            let mut errors = vec![];
            for field in CPU_FIELDS {
                let value = cpu.get(field);
                if value.is_null() {
                    continue;
                }
                let written = self.write_cpu(op, field, &value)?;
                if !written.success {
                    errors.push(written.error);
                }
            }
            Ok(errors)
        };
        let event = || {
            op.event("cpu_power_restore_failed")
                .warning()
                .with(Key::Stage, "saved_cpu_controls")
                .repeat()
        };
        match apply() {
            Err(error) if error.name() == STOPPED => Err(error),
            Err(error) => {
                event().error(&error).log();
                Ok(vec![format!("CPU power restore failed: {}", shown(&error))])
            }
            Ok(errors) => {
                if !errors.is_empty() {
                    event()
                        .with(Key::Count, errors.len() as i64)
                        .with(Key::Reason, "hardware_unconfirmed")
                        .log();
                }
                Ok(errors)
            }
        }
    }

    /// Apply limits, then CPU Boost and EPP: a platform profile can reset EPP, so these come last, also when the
    /// limits failed half way. `reason`: what did it when no call of the user did.
    pub(crate) fn apply(
        &self,
        op: &Op,
        state: &Object,
        target: Mw,
        cpu: Option<Cpu>,
        reason: Option<&str>,
    ) -> Result<Applied, Error> {
        let extras = self.inner().limits.extras(state);
        let gentle = reason == Some(DRIFT) && self.inner().drift.failures > GENTLE_AFTER;
        let mut applied = self.apply_limits(op, target, extras, gentle)?;
        if applied.success {
            let (source, now) = {
                let inner = self.inner();
                (inner.source, inner.applied)
            };
            op.event("limits_applied")
                .with(Key::Reason, reason)
                .with(Key::Source, source)
                .with(Key::Spl, now.0 / 1000)
                .with(Key::Sppt, now.1 / 1000)
                .with(Key::Fppt, now.2 / 1000)
                .log();
        }
        applied.cpu_errors = self.apply_cpu(op, state, cpu)?;
        Ok(applied)
    }

    /// Apply a target and, once it holds, save it as the one to keep.
    pub(crate) fn apply_and_keep(
        &self,
        op: &Op,
        mut state: Object,
        target: Mw,
        reason: Option<&str>,
    ) -> Result<Applied, Error> {
        let limits = self.live(op)?;
        let target = limits.clamp(target, limits.ceilings(&state));
        let applied = self.apply(op, &state, target, None, reason)?;
        if applied.success {
            put(&mut state, "active_", target);
            self.save(&op.env, &[(SETTINGS, &state)])?;
            self.inner().transition = None; // the next pass does not wait for a retry
        } else {
            op.event("limits_apply_failed")
                .warning()
                .with(Key::Returncode, applied.code)
                .with(Key::Reason, "hardware_unconfirmed")
                .repeat()
                .log();
        }
        Ok(applied)
    }

    /// The game in front and what should run for it.
    pub(crate) fn wanted_now(&self, op: &Op, state: &Object) -> Result<(String, Mw), Error> {
        let game = self.game(&op.env);
        let profiles = self.profiles(&op.env, PROFILES)?;
        let target = self.wanted(op, state, profile_of(&profiles, &game))?;
        Ok((game, target))
    }

    pub(crate) fn wanted(
        &self,
        op: &Op,
        state: &Object,
        profile: Option<&Object>,
    ) -> Result<Mw, Error> {
        let ac = self.ac_online(op)?;
        Ok(self.live(op)?.wanted(state, profile, ac))
    }

    // ---- keeping ----

    /// Where the passes start from.
    pub(crate) fn seed(&self, op: &Op) -> Result<(), Error> {
        let ac = self.ac_online(op)?;
        let mut inner = self.inner();
        inner.ac = ac; // else the first pass reports a charger that did not change
        inner.resume = Some(ResumeWatch::new(&op.env.clock));
        Ok(())
    }

    /// The limits and CPU choices of a start; with TDP turned off only the CPU choices.
    pub(crate) fn begin(&self, op: &Op) -> Result<(), Error> {
        let _changes = self.changes();
        op.check()?;
        let state = self.settings(&op.env)?;
        let (game, target) = self.wanted_now(op, &state)?;
        // until it is applied the passes have to try again
        self.inner().game = NOT_APPLIED.into();
        let cpu_errors = if flag(&state, "enabled") {
            let applied = self.apply_and_keep(op, state, target, Some("startup"))?;
            if applied.success {
                self.inner().game = game;
            } else {
                op.event("startup_limits_unconfirmed")
                    .warning()
                    .with(Key::Reason, "hardware_unconfirmed")
                    .with(Key::Returncode, applied.code)
                    .log();
            }
            applied.cpu_errors
        } else {
            self.apply_cpu(op, &state, None)?
        };
        self.inner().cpu_checked = Some(op.env.clock.now());
        if !cpu_errors.is_empty() {
            op.event("startup_cpu_unconfirmed")
                .warning()
                .with(Key::Reason, "hardware_unconfirmed")
                .with(Key::Count, cpu_errors.len() as i64)
                .log();
        }
        Ok(())
    }

    /// One pass: follow the game and the charger, else keep what was applied.
    pub(crate) fn pass(&self, op: &Op) -> Result<Passed, Error> {
        let _changes = self.changes();
        op.check()?;
        let before = self.last_ac();
        let passed = self.pass_once(op);
        if passed.is_err() {
            // nothing was applied: the next pass has to see the charger change again, and tell the panel
            self.inner().ac = before;
        }
        self.tell_preset(&op.env);
        passed
    }

    fn pass_once(&self, op: &Op) -> Result<Passed, Error> {
        let state = self.settings(&op.env)?;
        let now = op.env.clock.now();
        let check_cpu = {
            let mut inner = self.inner();
            let resumed = inner.resume.as_mut().is_some_and(ResumeWatch::resumed);
            if resumed {
                inner.transition = None;
                inner.limits_cache = None;
                inner.rapl.reset();
                inner.forget_ac();
                inner.game = NOT_APPLIED.into();
            }
            let checked = inner.cpu_checked;
            resumed || checked.is_none_or(|at| now.saturating_sub(at) >= CPU_CHECK)
        };
        if check_cpu {
            self.apply_cpu(op, &state, None)?;
            self.inner().cpu_checked = Some(now);
        }
        if !flag(&state, "enabled") {
            // a fresh report of the panel counts as seen, so that its heartbeat runs no more passes
            let mut inner = self.inner();
            if let Some(game) = reported(&inner.reported_app, inner.reported_at, now) {
                inner.game = game;
            }
            return Ok(Passed::default());
        }

        let game = self.game(&op.env);
        let ac = self.ac_online(op)?;
        let (ac_changed, game_changed, recent) = {
            let mut inner = self.inner();
            let ac_changed = std::mem::replace(&mut inner.ac, ac) != ac;
            if ac_changed {
                inner.ac_changed_at = Some(now);
            }
            let changed_at = inner.ac_changed_at;
            let recent = changed_at.is_some_and(|at| now.saturating_sub(at) < AC_ROUNDS_TIME);
            (ac_changed, inner.game != game, recent)
        };
        if !ac_changed && !game_changed {
            let target = self.live(op)?.active(&state);
            self.keep(op, &state, target)?;
            return Ok(Passed::default());
        }
        let profiles = self.profiles(&op.env, PROFILES)?;
        let profile = profile_of(&profiles, &game);
        let target = self.live(op)?.wanted(&state, profile, ac);
        // a game that starts while the rounds run needs them for its own target
        let round = self.inner().rounds(recent.then_some(target));
        let reason = match profile {
            _ if ac_changed && !game_changed => "ac",
            Some(_) => "game",
            None => "global",
        };
        let reached = self.reach(op, state, target, (game.clone(), ac, target), reason)?;
        self.inner().game = if reached { game } else { NOT_APPLIED.into() };
        Ok(Passed {
            ac: ac_changed.then_some(ac),
            rounds: recent.then_some(round),
        })
    }

    /// Apply a new target; one that fails is tried again after 5 s, from the third time after a minute.
    fn reach(
        &self,
        op: &Op,
        state: Object,
        target: Mw,
        key: (String, bool, Mw),
        reason: &str,
    ) -> Result<bool, Error> {
        {
            let mut inner = self.inner();
            let same = inner.transition.as_ref().filter(|t| t.key == key);
            if same.is_some_and(|t| op.env.clock.now() < t.retry_at) {
                return Ok(false);
            }
            if same.is_none() {
                inner.transition = Some(Transition {
                    key,
                    failures: 0,
                    retry_at: Duration::ZERO,
                });
            }
        }
        let shown = self.live(op)?.active(&state) == target;
        let result = self.apply_and_keep(op, state, target, Some(reason));
        let reached = result.as_ref().is_ok_and(|applied| applied.success);
        // as near as the hardware goes is no refusal, unless the panels still show the limits from before
        let refused = !(shown && result.as_ref().is_ok_and(|applied| applied.unreached));
        let mut inner = self.inner();
        let inner = &mut *inner;
        if let Some(transition) = &mut inner.transition {
            // still there: it did not work
            transition.failures += 1;
            transition.retry_at = op.env.clock.now() + retry_wait(transition.failures);
            inner.drift.gave_up |= refused && transition.failures >= GENTLE_AFTER;
        }
        result.map(|_| reached)
    }

    /// Whether the limits that can be read are the wanted ones.
    fn holds(&self, op: &Op, target: Mw) -> Result<bool, Error> {
        let limits = self.read_limits(op)?;
        let source = self.inner().source;
        Ok(triple(&limits).is_some_and(|now| limits_match_target(now, watts(target), source)))
    }

    /// One look after a charger change; `true`: these rounds are over.
    pub(crate) fn round(&self, op: &Op, round: u64) -> Result<bool, Error> {
        let _changes = self.changes();
        op.check()?;
        let target = {
            let inner = self.inner();
            if inner.round != round {
                return Ok(true);
            }
            inner.round_target
        };
        let state = self.settings(&op.env)?;
        if !flag(&state, "enabled") {
            self.end_rounds();
            return Ok(true);
        }
        let target = match target {
            Some(target) => target,
            None => self.live(op)?.active(&state),
        };
        if !self.holds(op, target)? {
            let want = self.live(op)?.active(&state);
            {
                // until a write works: where the limits cannot be read, only this tells the passes to go on
                let drift = &mut self.inner().drift;
                drift.aim(want);
                drift.profile_lost = true;
            }
            self.apply_and_keep(op, state.clone(), target, Some("ac"))?;
            if !self.holds(op, target)? {
                return Ok(false);
            }
        }
        self.apply_cpu(op, &state, None)?;
        self.inner().round_target = None;
        Ok(true)
    }

    /// A change of the user's ends the rounds, and the wait after failed writes.
    pub(crate) fn end_rounds(&self) {
        let mut inner = self.inner();
        inner.rounds(None);
        inner.transition = None;
    }

    /// Whether a live read disagrees with the attributes, which keep the driver's own writes and not what runs.
    /// `None`: no fresh read, which proves nothing. RyzenAdj is a process, so it is asked rarely.
    fn overridden(&self, op: &Op, want: (f64, f64, f64)) -> Result<Option<bool>, Error> {
        let now = op.env.clock.now();
        {
            let mut inner = self.inner();
            let recent = |at| now.saturating_sub(at) < WMI_VERIFY;
            if !inner.limits.helper || inner.wmi_verified_at.is_some_and(recent) {
                return Ok(None);
            }
            inner.wmi_verified_at = Some(now);
        }
        let live = self.helper_info(op)?;
        // SPL is left out: the firmware's own reading of it is what is in doubt
        let (Some(sppt), Some(fppt)) = (live.get("sppt_limit"), live.get("fppt_limit")) else {
            return Ok(None);
        };
        self.inner().wmi_live = Some((*sppt, *fppt));
        Ok(Some(!near((*sppt, *fppt), (want.1, want.2))))
    }

    /// Apply `want` again when the hardware has moved off it.
    fn keep(&self, op: &Op, state: &Object, want: Mw) -> Result<(), Error> {
        let (cached, source) = {
            let mut inner = self.inner();
            inner.drift.aim(want);
            // the panel's sample serves only when it is younger than the last apply: an older one shows a drift that
            // is none
            let fresh = inner.panel_open(op.env.clock.now()) && inner.info_at > inner.applied_at;
            let numbers = inner.info.iter();
            let numbers = numbers.filter_map(|(key, value)| Some((key.clone(), value.as_f64()?)));
            let sample = fresh.then(|| triple(&numbers.collect())).flatten();
            (sample, inner.source)
        };
        let now = match cached {
            Some(now) => now,
            None => match triple(&self.read_limits(op)?) {
                Some(now) => now,
                None => return self.keep_unread(op, state, want),
            },
        };
        let want_w = watts(want);
        // something else (Steam, amd_pmf) took the profile off "custom": the attributes keep their values, which no
        // longer bind
        let hw = self.hw(op);
        let lost =
            source == "wmi" && hw.has_profile() && hw.profile()?.as_deref() != Some("custom");
        let overridden = match source {
            "wmi" => self.overridden(op, want_w)?,
            _ => Some(false),
        };
        {
            let mut inner = self.inner();
            let live = match overridden {
                Some(true) => inner.wmi_live,
                Some(false) => None,
                None => inner.drift.live, // the last confirmed one, or the next read looks like a new cause
            };
            let drift = &mut inner.drift;
            if let Some(settled) = drift.settled {
                let same_live = match (live, drift.live) {
                    (Some(a), Some(b)) => near(a, b),
                    (a, b) => a.is_none() && b.is_none(),
                };
                let same = limits_match_target(now, settled, source);
                if same && same_live && lost == drift.profile_lost {
                    return Ok(());
                }
                (drift.settled, drift.attempts) = (None, 0);
            }
            if !lost && overridden != Some(true) && limits_match_target(now, want_w, source) {
                // attributes nobody checked cannot end a disagreement that is known
                if source != "wmi" || overridden == Some(false) || drift.live.is_none() {
                    (drift.attempts, drift.profile_lost, drift.live) = (0, false, None);
                    drift.gave_up = false;
                }
                return Ok(());
            }
            (drift.profile_lost, drift.live) = (lost, live);
            if drift.attempts >= DRIFT_ATTEMPTS {
                drift.settled = Some(now);
                drift.gave_up = lost || live.is_some(); // else it is as near as the hardware goes
                return Ok(());
            }
        }
        self.apply_again(op, state, want)
    }

    /// [`Control::keep`] for Extras whose table RyzenAdj cannot read: only the mode tells that they are gone, because
    /// a mode of the firmware brings its own limits. In "custom" nothing is written, unless the last try failed.
    fn keep_unread(&self, op: &Op, state: &Object, want: Mw) -> Result<(), Error> {
        // without the attributes the plugin never took the mode
        let limits = self.live(op)?;
        let failed = self.inner().drift.profile_lost;
        if self.inner().source != "ryzenadj"
            || limits.live.is_none() && (limits.silent() || !failed)
        {
            return Ok(());
        }
        let mode = self.hw(op).profile()?;
        let lost = mode.is_some_and(|mode| mode != "custom");
        let now = op.env.clock.now();
        {
            let drift = &mut self.inner().drift;
            if !lost && !drift.profile_lost {
                if drift
                    .tried_at
                    .is_none_or(|at| now.saturating_sub(at) >= MODE_HELD)
                {
                    drift.attempts = 0;
                }
                drift.gave_up = false;
                return Ok(());
            }
            if drift.attempts >= DRIFT_ATTEMPTS {
                (drift.profile_lost, drift.gave_up) = (false, lost);
                return Ok(());
            }
            drift.profile_lost = true;
            drift.tried_at = Some(now);
        }
        self.apply_again(op, state, want)
    }

    fn apply_again(&self, op: &Op, state: &Object, want: Mw) -> Result<(), Error> {
        let mode = self.hw(op).profile()?;
        let attempt = {
            let now = op.env.clock.now();
            let drift = &mut self.inner().drift;
            if now < drift.retry_at {
                return Ok(());
            }
            let ours = mode.as_deref() == Some("custom") || mode == drift.left;
            if drift.failures >= GENTLE_AFTER && !ours {
                return Ok(()); // somebody chose this mode since
            }
            drift.failures += 1; // until it worked
            drift.retry_at = now + retry_wait(drift.failures);
            drift.attempts + drift.failures
        };
        let applied = self.apply(op, state, want, None, Some(DRIFT));
        let left = self.hw(op).profile()?;
        self.inner().drift.left = left;
        let applied = applied?;
        if applied.success || applied.unreached {
            let drift = &mut self.inner().drift;
            drift.attempts += 1;
            (drift.failures, drift.retry_at) = (0, Duration::ZERO);
            drift.gave_up = false;
        } else {
            let drift = &mut self.inner().drift;
            drift.gave_up = drift.failures >= GENTLE_AFTER;
        }
        if !applied.success {
            let event = op
                .event("drift_apply_failed")
                .with(Key::Returncode, applied.code)
                .with(Key::Reason, "hardware_unconfirmed")
                .with(Key::Count, attempt)
                .repeat();
            // one miss is expected while Steam restarts its session
            match attempt > 1 {
                true => event.warning().log(),
                false => event.log(),
            }
        }
        Ok(())
    }

    // ---- the user's changes ----

    /// One change of the user, made while [`Control::changes`] is held: what it did to the hardware is undone when the
    /// hardware refuses it or it cannot be saved. `edit` gets the settings as they are and gives the answer's fields.
    pub(crate) fn change(
        &self,
        op: &Op,
        edit: impl FnOnce(&Op, Object) -> Result<Object, Halt>,
    ) -> Result<Value, Error> {
        let before = self.settings(&op.env)?;
        let mut cpu = self.cpu_wanted(op, &before)?;
        // what nobody manages may change too: a game's first profile brings its own
        if cpu.boost.is_none() {
            cpu.boost = self.cpu_now(&op.env, FIELD_CPU_BOOST).as_bool();
        }
        if cpu.epp.is_none() {
            cpu.epp = canonical_epp_syntax(Some(&self.cpu_now(&op.env, FIELD_EPP)));
        }
        let writes = self.writes.load(Ordering::SeqCst);
        let result = edit(op, before.clone());
        let untouched = || self.writes.load(Ordering::SeqCst) == writes;
        let undo = || match untouched() {
            true => "", // nothing was written, so nothing had to be restored
            false => match self.undo(&op.rollback(), &before, cpu) {
                true => "; previous target restored",
                false => "; hardware rollback failed; check limits",
            },
        };
        let result = match result {
            Ok(fields) if fields.is_empty() => Ok(ok(None)),
            Ok(fields) => Ok(ok(Some(Value::Object(fields)))),
            Err(Halt::Refused(text)) => Ok(fail(text, None)),
            Err(Halt::Hardware(applied)) => {
                let text = match applied.error.as_str() {
                    "" => "TDP apply failed",
                    text => text,
                };
                Ok(fail(format!("{text}{}", undo()), None))
            }
            Err(Halt::Failed(error)) => {
                let undone = undo();
                Err(match error.name() == STOPPED {
                    true => error,
                    false => {
                        Error::refusal(format!("TDP operation failed: {}{undone}", shown(&error)))
                    }
                })
            }
        };
        self.tell_preset(&op.env);
        result
    }

    fn undo(&self, op: &Op, before: &Object, cpu: Cpu) -> bool {
        let restore = || -> Result<bool, Error> {
            let limits = self.live(op)?;
            // where nothing sets limits, only the CPU settings were changed
            let without = !self.sets_limits(op, &limits);
            if flag(before, "enabled") {
                let target = limits.active(before);
                let applied = self.apply(op, before, target, Some(cpu), Some("rollback"))?;
                return Ok((applied.success || without) && applied.cpu_errors.is_empty());
            }
            let given_back = self.give_back_limits(op)?;
            let errors = self.apply_cpu(op, before, Some(cpu))?;
            Ok((given_back.success || without) && errors.is_empty())
        };
        restore().unwrap_or_else(|error| {
            op.event("rollback")
                .failure()
                .error(&error)
                .with(Key::Restored, false)
                .with(Key::Stage, "hardware")
                .repeat()
                .log();
            false
        })
    }

    /// Apply a target of a change that is not saved yet, and note it as the one to keep.
    pub(crate) fn apply_active(
        &self,
        op: &Op,
        state: &mut Object,
        target: Mw,
        cpu: Cpu,
    ) -> Result<Applied, Halt> {
        let applied = self.apply(op, state, target, Some(cpu), None)?;
        if !applied.success {
            return Err(Halt::Hardware(applied));
        }
        put(state, "active_", target);
        self.end_rounds();
        Ok(applied)
    }

    // ---- giving back ----

    /// Hand the limits back to the firmware.
    pub(crate) fn give_back_limits(&self, op: &Op) -> Result<Applied, Error> {
        if !self.supported() {
            return Ok(Applied::ok()); // never written
        }
        self.capture_baseline(op)?;
        let baseline = self.baseline(&op.env)?;
        self.inner().drift = Drift::default();
        let saved = baseline.get("platform_profile").and_then(Value::as_str);
        let applied = match self.hw(op).release(saved)? {
            Some(applied) => applied,
            None => {
                let limits = self.live(op)?;
                // the firmware's limits may have been written before its profile went, RyzenAdj's once it was fetched
                let written = limits.caps.is_some()
                    || !matches!(self.helper.folder().try_exists(), Ok(false));
                match limits.console {
                    Some(Console::Go2) if limits.helper => self.helper.max_performance(op)?,
                    Some(Console::Go2) if written => Applied::fail(UNAVAILABLE),
                    _ => return Ok(Applied::ok()), // no way to write them, so never written
                }
            }
        };
        if applied.success {
            self.inner().record("", None, op.env.clock.now());
        }
        Ok(applied)
    }

    /// Hand back everything the user's choices manage; the choices stay saved. Each part is tried.
    pub(crate) fn release(&self, op: &Op) -> Result<(), Error> {
        let _changes = self.changes();
        if !self.supported() {
            return Ok(());
        }
        let state = self.settings(&op.env)?;
        let profiles = self.profiles(&op.env, PROFILES)?;
        // else the defaults below would replace the system's own values; what was never read was never written either
        let unread = self.capture_baseline(op)?;
        let baseline = self.baseline(&op.env)?;
        let mut errors = vec![];
        let mut note = |name: &str, done: Result<(bool, String), Error>| match done {
            Ok((true, _)) => {}
            Ok((false, error)) if error.is_empty() => {
                errors.push(format!("{name}: restoration was not confirmed"))
            }
            Ok((false, error)) => errors.push(format!("{name}: {error}")),
            Err(error) => errors.push(format!("{name}: {}", shown(&error))),
        };
        if flag(&state, "enabled") {
            let done = self.give_back_limits(op);
            note("TDP", done.map(|done| (done.success, done.error)));
        }
        let boost = baseline.get(FIELD_CPU_BOOST).and_then(Value::as_bool);
        let epp = canonical_epp_syntax(baseline.get(FIELD_EPP));
        for (field, name, value) in [
            (FIELD_CPU_BOOST, "CPU Boost", json!(boost.unwrap_or(true))),
            (
                FIELD_EPP,
                "EPP",
                json!(epp.as_deref().unwrap_or("balance_performance")),
            ),
        ] {
            // a game may manage a control that has no global choice
            let mut choices = profiles
                .values()
                .filter_map(Value::as_object)
                .chain([&state]);
            let keys = [field.to_owned(), format!("ac_{field}")];
            let set = |choice: &Object, key: &str| choice.get(key).is_some_and(|v| !v.is_null());
            let unread = unread.iter().any(|(unread, _)| *unread == field);
            if !unread && choices.any(|choice| keys.iter().any(|key| set(choice, key))) {
                let done = self.write_cpu(op, field, &value);
                note(name, done.map(|done| (done.success, done.error)));
            }
        }
        match errors.is_empty() {
            true => Ok(()),
            false => Err(Error::refusal(errors.join("; "))),
        }
    }

    // ---- RyzenAdj ----

    /// Whether RyzenAdj knows this processor; noted for the panel.
    pub(crate) fn check_helper(&self, op: &Op) -> Result<(), Error> {
        let known = self.helper.knows_cpu(op)?;
        self.inner().helper_unsupported = !known;
        match known {
            true => Ok(()),
            false => Err(Error::refusal(RYZENADJ_UNSUPPORTED_CPU)),
        }
    }

    /// The helper is verified: the next pass applies what it could not before.
    pub(crate) fn use_helper(&self, cancel: &Cancel) -> Result<(), Error> {
        let _changes = self.changes();
        if cancel.is_cancelled() {
            return Err(Error::other(CANCELLED));
        }
        let mut inner = self.inner();
        inner.limits.helper = true;
        inner.helper_error.clear();
        inner.game = NOT_APPLIED.into();
        inner.transition = None;
        Ok(())
    }
}

fn boot_id(env: &Env) -> String {
    env.root
        .text("proc/sys/kernel/random/boot_id")
        .unwrap_or_default()
}

fn watts((spl, sppt, fppt): Mw) -> (f64, f64, f64) {
    let watts = |mw| mw as f64 / 1000.0;
    (watts(spl), watts(sppt), watts(fppt))
}

fn triple(limits: &BTreeMap<String, f64>) -> Option<(f64, f64, f64)> {
    let get = |key| limits.get(key).copied();
    Some((get("spl_limit")?, get("sppt_limit")?, get("fppt_limit")?))
}

fn near(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() <= DRIFT_TOLERANCE_WMI_W && (a.1 - b.1).abs() <= DRIFT_TOLERANCE_WMI_W
}
