// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The gyro source, the sleep time and the mouse mode of the controllers, and their diagnostics. The controller Steam
//! sees belongs to this module too; the work is in `remap/target.rs`.

mod hw;
mod packets;
mod pads;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::core::clock::ResumeWatch;
use crate::core::device::{Console, Device};
use crate::core::root::Root;
use crate::core::store::Store;
use crate::core::work::{Monitor, Op, PAUSED};
use crate::core::{Env, Fut, Module};
use crate::diag::{Key, shown};
use crate::inputplumber::{INTERFACE, ProcessWatch, SERVICE, is_composite_device_path};
use crate::remap::PadType;
use hw::{ControllerHw, HidRecord, PacketReader, RealHw};
use packets::{
    IMU_KEYS, ImuPair, MOUSE_DPI, SIDES, SLEEP_MINUTES, SOURCES, choice_pending_err, ctl_err,
    desired_filters, filter_map, imu_values, mapped_button_pressed, parse_physical_report,
    parse_virtual_report, selects,
};
use pads::Pads;

const LEASE: Duration = Duration::from_secs(3);
const CAPTURE_DURATION: Duration = Duration::from_secs(30);
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const WATCH_TICK: Duration = Duration::from_secs(5);
const RECOVERY_RETRY: Duration = Duration::from_secs(5);
const BATTERY_SAMPLE_TIMEOUT: Duration = Duration::from_millis(250);
const BATTERY_CACHE: Duration = Duration::from_secs(15);
const STATUS_CACHE: Duration = Duration::from_secs(5);
const SLEEP_CHECK: Duration = Duration::from_secs(120);
const BUSCTL_TIMEOUT: Duration = Duration::from_secs(5);
/// The class of a release that is saved but not finished; the module keeps trying.
const RESTORE_PENDING: &str = "RestorePending";

/// A number the controllers keep themselves: nothing is written until the user picks one, and then only where they
/// report another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Sleep,
    Mouse,
}

impl Choice {
    const ALL: [Self; 2] = [Self::Sleep, Self::Mouse];

    fn key(self) -> &'static str {
        match self {
            Self::Sleep => "sleep_minutes",
            Self::Mouse => "mouse_dpi",
        }
    }

    fn values(self) -> &'static [i64] {
        match self {
            Self::Sleep => &SLEEP_MINUTES,
            Self::Mouse => &MOUSE_DPI,
        }
    }

    fn action(self) -> &'static str {
        match self {
            Self::Sleep => "sleep_time",
            Self::Mouse => "mouse_dpi",
        }
    }

    fn missing(self) -> &'static str {
        match self {
            Self::Sleep => "These controllers do not offer a sleep timer.",
            Self::Mouse => "The controllers do not offer a mouse sensitivity now.",
        }
    }

    fn waiting(self) -> &'static str {
        match self {
            Self::Sleep => {
                "The controllers have not confirmed the sleep time yet. Companion tries again when they respond."
            }
            Self::Mouse => {
                "The controllers have not confirmed the mouse sensitivity yet. Companion tries again when they respond."
            }
        }
    }

    fn unsupported(self) -> &'static str {
        match self {
            Self::Sleep => "Unsupported controller sleep time.",
            Self::Mouse => "Unsupported mouse sensitivity.",
        }
    }
}

fn inputplumber_name(console: Console) -> Option<&'static str> {
    match console {
        Console::Go1 => Some("Lenovo Legion Go"),
        Console::Go2 => Some("Lenovo Legion Go 2"),
        Console::GoS => None,
    }
}

fn capture_time(env: &Env) -> Duration {
    env.clock.now() + env.clock.suspended().unwrap_or(Duration::ZERO)
}

/// Random: the keys of a [`RandomState`] come from the system.
fn new_token() -> String {
    (0..2)
        .map(|n| format!("{:016x}", RandomState::new().hash_one(n)))
        .collect()
}

/// What Companion changed, kept on the disk before the hardware changes: the values it found (`baseline`), the ones
/// it sets (`applied`) and the ones it changes from (`previous`, which count while `pending`).
///
/// The identity is the receiver's USB interface. 2.5.0 compares it, so it is kept; here it decides nothing: there is
/// one receiver, built into the console, and its path may change with a kernel.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Ownership {
    identity: String,
    baseline: Vec<String>,
    applied: Vec<String>,
    previous: Vec<String>,
    pending: bool,
    imu_baseline: ImuPair,
    imu_applied: ImuPair,
    imu_previous: ImuPair,
    /// Pads that never answered: their own value is not known, and nothing was written to them.
    unread: Vec<&'static str>,
}

impl Ownership {
    fn parse(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let owner = Self::parse_one(obj)?;
        match obj.get("release_pending") {
            None | Some(Value::Bool(false)) => Some(owner),
            // 2.5.0 was interrupted giving the hardware back. What it got to is at the baseline, the rest as the owner
            // it came from says, and a start accepts either.
            Some(Value::Bool(true)) => {
                let from = obj.get("resume_owner")?.as_object()?;
                let nested =
                    !matches!(from.get("release_pending"), None | Some(Value::Bool(false)));
                Self::parse_one(from).filter(|from| !nested && from.identity == owner.identity)
            }
            Some(_) => None,
        }
    }

    fn parse_one(obj: &Map<String, Value>) -> Option<Self> {
        let identity = obj.get("identity")?.as_str()?;
        if identity.is_empty() || identity.chars().count() > 4096 {
            return None;
        }
        let keys = |key: &str| -> Option<Vec<String>> {
            let saved = obj.get(key)?.as_array()?;
            if !saved
                .iter()
                .all(|v| v.as_str().is_some_and(|v| IMU_KEYS.contains(&v)))
            {
                return None;
            }
            let has = |key: &&str| saved.iter().any(|v| v == *key);
            Some(
                IMU_KEYS
                    .into_iter()
                    .filter(has)
                    .map(str::to_owned)
                    .collect(),
            )
        };
        let unread = obj.get("imu_unread").and_then(Value::as_array);
        Some(Self {
            identity: identity.to_owned(),
            baseline: keys("baseline")?,
            applied: keys("applied")?,
            previous: keys("previous")?,
            pending: obj.get("pending")?.as_bool()?,
            imu_baseline: ImuPair::from_value(obj.get("imu_baseline")?)?,
            imu_applied: ImuPair::from_value(obj.get("imu_applied")?)?,
            imu_previous: ImuPair::from_value(obj.get("imu_previous")?)?,
            unread: SIDES
                .into_iter()
                .filter(|side| unread.is_some_and(|u| u.iter().any(|v| v == side)))
                .collect(),
        })
    }

    fn to_json(&self) -> Value {
        let mut map = json!({
            "identity": self.identity,
            "baseline": self.baseline,
            "applied": self.applied,
            "previous": self.previous,
            "pending": self.pending,
            "imu_baseline": self.imu_baseline.to_json(),
            "imu_applied": self.imu_applied.to_json(),
            "imu_previous": self.imu_previous.to_json(),
        });
        if !self.unread.is_empty() {
            map["imu_unread"] = json!(self.unread);
        }
        map
    }

    /// Whether these filters are the ones Companion set.
    fn ours(&self, filters: &[String]) -> bool {
        filters == self.applied || (self.pending && filters == self.previous)
    }

    fn pad_ours(&self, side: &str, value: bool) -> bool {
        value == self.imu_applied.get(side)
            || (self.pending && value == self.imu_previous.get(side))
    }

    /// Whether the filters may still be Companion's.
    fn filters_changed(&self) -> bool {
        self.applied != self.baseline || (self.pending && self.previous != self.baseline)
    }

    /// Whether the pad may still have Companion's value.
    fn pad_changed(&self, side: &str) -> bool {
        !self.unread.contains(&side) && self.pad_ours(side, !self.imu_baseline.get(side))
    }

    /// The pad is back at its own value, or (`false`) still has to get there.
    fn pad_returns(&mut self, side: &str, done: bool) {
        let own = self.imu_baseline.get(side);
        self.imu_applied.set(side, own);
        self.imu_previous.set(side, own == done);
        self.pending |= !done;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ControllerState {
    gyro_source: String,
    ownership: Option<Ownership>,
}

impl ControllerState {
    fn system(ownership: Option<Ownership>) -> Self {
        Self {
            gyro_source: "system".into(),
            ownership,
        }
    }

    fn parse(raw: &Value) -> Self {
        let ownership = raw.get("ownership").and_then(Ownership::parse);
        let source = raw
            .get("gyro_source")
            .and_then(Value::as_str)
            .filter(|s| SOURCES.contains(s) && ownership.is_some())
            .unwrap_or("system")
            .to_owned();
        Self {
            gyro_source: source,
            ownership,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "gyro_source": self.gyro_source,
            "ownership": self.ownership.as_ref().map(Ownership::to_json),
        })
    }
}

#[derive(Clone, Debug)]
struct DiscoveredDevice {
    path: String,
    source: String,
    filters: BTreeMap<String, Vec<String>>,
    identity: String,
    generation: String,
    service_owner: String,
}

fn put_back(pads: &Pads<'_>, side: &str, value: bool) -> Result<(), Error> {
    match pads.read(side)? == value {
        true => Ok(()),
        false => pads.change(side, !value, value),
    }
}

#[derive(Clone, Default)]
struct StreamState {
    reports: u64,
    invalid_reports: u64,
    sample: Option<Value>,
    last: Option<Duration>,
    error: String,
    times: VecDeque<Duration>,
}

struct CaptureState {
    token: String,
    active: bool,
    reason: String,
    started: Duration,
    deadline: Duration,
    lease: Duration,
    ended: Option<Duration>,
    physical: StreamState,
    virtual_s: StreamState,
}

struct Inner {
    store: Option<Store>,
    console: Option<Console>,
    closed: bool,
    error: String,
    conflict: bool,
    generation: Option<String>,
    service_watch: ProcessWatch,
    status_cache: Option<(Instant, Value)>,
    battery_cache: Option<(Duration, Value)>,
    /// Why each [`Choice`] is not confirmed.
    choice_errors: [String; 2],
    sleep_retry: Duration,
    sleep_due: Instant,
    gyro_retry: Duration,
    gyro_due: Instant,
    /// The last check failed. `error` does not tell: a pad that sleeps is no error, and its setting still waits.
    failed: bool,
    /// How often the pads may have come back with their own values, and how many of those the gyro source was
    /// confirmed after.
    reconnects: u64,
    reconnects_seen: u64,
    /// Pads that did not answer since the gyro source was last confirmed with them: they may have had no power.
    silent: [bool; 2],
}

impl Inner {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            store: None,
            console: None,
            closed: false,
            error: String::new(),
            conflict: false,
            generation: None,
            service_watch: ProcessWatch::default(),
            status_cache: None,
            battery_cache: None,
            choice_errors: Default::default(),
            sleep_retry: RECOVERY_RETRY,
            sleep_due: now,
            gyro_retry: RECOVERY_RETRY,
            gyro_due: now + CHECK_INTERVAL,
            failed: false,
            reconnects: 0,
            reconnects_seen: 0,
            silent: [false; 2],
        }
    }
}

fn battery_result(sample: Option<&Value>, reason: &str) -> Value {
    let Some(sample) = sample else {
        return json!({
            "available": false,
            "left": Value::Null,
            "right": Value::Null,
            "connection_left": Value::Null,
            "connection_right": Value::Null,
            "reason": if reason.is_empty() { "Controller battery levels are unavailable." } else { reason },
        });
    };
    let left = sample.get("battery_left").cloned().unwrap_or(Value::Null);
    let right = sample.get("battery_right").cloned().unwrap_or(Value::Null);
    let available = !left.is_null() || !right.is_null();
    json!({
        "available": available,
        "left": left,
        "right": right,
        "connection_left": sample.get("connection_left").cloned().unwrap_or(Value::Null),
        "connection_right": sample.get("connection_right").cloned().unwrap_or(Value::Null),
        "reason": if available { "" } else { "The controller report did not include battery levels." },
    })
}

fn read_batteries(hw: &dyn ControllerHw, env: &Env, console: Console) -> Value {
    let Some(physical) = hw.hid_inventory(&env.root, console).0 else {
        return battery_result(None, "The supported Legion Go controller is unavailable.");
    };
    match hw.sample_battery(&env.root, console, &physical, BATTERY_SAMPLE_TIMEOUT) {
        Ok(Some(sample)) => battery_result(Some(&sample), ""),
        Ok(None) => battery_result(None, "No controller battery report was received."),
        Err(error) => {
            env.diag
                .event("controller", "battery_read_failed")
                .warning()
                .error(&error)
                .repeat()
                .log();
            battery_result(None, &shown(&error))
        }
    }
}

/// The batteries and connections of both pads as they report them now, never from a cache: what a firmware update
/// decides by. The answer of `battery_get_controller_levels`. Blocking; it only listens, so it also works during
/// controller maintenance.
pub fn fresh_batteries(env: &Env, console: Console) -> Value {
    read_batteries(&RealHw, env, console)
}

/// Wait until Desktop, Page, M1 and M2 are released, at most `limit`; false when one is still pressed. Pads that
/// report nothing hold nothing back. Blocking; it only listens.
pub fn wait_released(root: &Root, console: Console, limit: Duration) -> bool {
    released_within(&RealHw, root, console, limit)
}

/// Whether the switch on the right controller surely stands on FPS. Blocking.
pub fn fps_mode(op: &Op, console: Console) -> bool {
    pads::switch_position(&RealHw, op, console) == Some("fps")
}

fn released_within(hw: &dyn ControllerHw, root: &Root, console: Console, limit: Duration) -> bool {
    let Some(physical) = hw.hid_inventory(root, console).0 else {
        return true;
    };
    let Ok(mut reader) = hw.open_stream(root, console, &physical) else {
        return true;
    };
    let deadline = std::time::Instant::now() + limit;
    let mut pressed = false;
    while std::time::Instant::now() < deadline {
        match reader.read_packet(BATTERY_SAMPLE_TIMEOUT) {
            Ok(Some(packet)) => match mapped_button_pressed(&packet) {
                Some(false) => return true,
                Some(true) => pressed = true,
                None => {}
            },
            Ok(None) | Err(_) => return true,
        }
    }
    !pressed
}

#[derive(Clone)]
struct Worker {
    inner: Arc<Mutex<Inner>>,
    op_lock: Arc<Mutex<()>>,
    battery_lock: Arc<Mutex<()>>,
    capture: Arc<Mutex<Option<CaptureState>>>,
    capture_stop: Arc<AtomicBool>,
    capture_thread: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    hw: Arc<dyn ControllerHw>,
}

impl Worker {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn console(&self) -> Result<Console, Error> {
        self.lock()
            .console
            .ok_or_else(|| ctl_err("The supported Legion Go controller is unavailable."))
    }

    fn open_store(&self, env: &Env) -> Result<Store, Error> {
        let mut g = self.lock();
        let reopen = g.store.as_ref().is_none_or(|s| s.lost().is_some());
        if reopen {
            g.store = Some(Store::open(&env.diag, &env.settings, "controller_settings"));
        }
        let store = g.store.as_ref().unwrap().clone();
        if let Some(err) = store.lost() {
            return Err(ctl_err(format!(
                "Saved controller ownership could not be recovered. {err}"
            )));
        }
        Ok(store)
    }

    fn load_state(&self, env: &Env) -> Result<ControllerState, Error> {
        let store = self.open_store(env)?;
        let raw = store.get("state")?.unwrap_or_else(|| json!({}));
        Ok(ControllerState::parse(&raw))
    }

    fn save_key(&self, env: &Env, key: &str, value: Value) -> Result<(), Error> {
        let store = self.open_store(env)?;
        let previous = store.get(key)?;
        if let Err(err) = store.set(key, value).and_then(|()| store.commit()) {
            if let Some(prev) = previous {
                let _ = store.set(key, prev);
            }
            return Err(err);
        }
        Ok(())
    }

    fn chosen(&self, env: &Env, choice: Choice) -> Option<i64> {
        let store = self.open_store(env).ok()?;
        let n = store.get(choice.key()).ok()??.as_i64()?;
        choice.values().contains(&n).then_some(n)
    }

    fn filters(&self, path: &str) -> Result<BTreeMap<String, Vec<String>>, Error> {
        let raw =
            self.hw
                .busctl_json(&["get-property", SERVICE, path, INTERFACE, "FilteredEvents"])?;
        filter_map(&raw)
    }

    fn discover(
        &self,
        console: Console,
        physical: &HidRecord,
        require_exclusive: bool,
    ) -> Result<DiscoveredDevice, Error> {
        let expected_name = inputplumber_name(console).ok_or_else(|| {
            ctl_err("A single supported InputPlumber controller could not be identified.")
        })?;
        let leaf = physical.path.rsplit('/').next().unwrap_or(&physical.path);
        let source = format!("hidraw://{leaf}");
        let tree = self
            .hw
            .busctl_text(&["tree", SERVICE, "--list", "--no-pager"], BUSCTL_TIMEOUT)?;
        let mut found = Vec::new();
        for line in tree.lines() {
            let path = line.trim();
            if !is_composite_device_path(path) {
                continue;
            }
            let raw = self.hw.busctl_json(&[
                "call",
                SERVICE,
                path,
                "org.freedesktop.DBus.Properties",
                "GetAll",
                "s",
                INTERFACE,
            ])?;
            let Some(arr) = raw.as_array() else {
                return Err(ctl_err(
                    "InputPlumber returned invalid controller properties.",
                ));
            };
            let Some(props_obj) = (arr.len() == 1).then(|| arr[0].as_object()).flatten() else {
                return Err(ctl_err(
                    "InputPlumber returned invalid controller properties.",
                ));
            };
            let prop = |k: &str| props_obj.get(k).and_then(|v| v.get("data"));
            if prop("Name").and_then(Value::as_str) != Some(expected_name) {
                continue;
            }
            let filterable = filter_map(prop("FilterableEvents").unwrap_or(&Value::Null))?;
            let Some(src_caps) = filterable.get(&source) else {
                continue;
            };
            if !IMU_KEYS.iter().all(|k| src_caps.iter().any(|c| c == k)) {
                continue;
            }
            let filters = filter_map(prop("FilteredEvents").unwrap_or(&Value::Null))?;
            if require_exclusive {
                for (other, caps) in &filterable {
                    if other == &source {
                        continue;
                    }
                    let other_filtered = filters.get(other);
                    let active_imu = caps.iter().any(|cap| {
                        (cap.starts_with("Gyroscope:") || cap.starts_with("Accelerometer:"))
                            && !other_filtered.is_some_and(|f| f.iter().any(|x| x == cap))
                    });
                    if active_imu {
                        return Err(ctl_err(
                            "Another motion sensor is active in this controller; automatic selection is unavailable.",
                        ));
                    }
                }
            }
            found.push(DiscoveredDevice {
                path: path.to_owned(),
                source: source.clone(),
                filters,
                identity: physical.identity.clone(),
                generation: physical.sysfs.clone(),
                service_owner: String::new(),
            });
        }
        if found.len() != 1 {
            return Err(ctl_err(
                "A single supported InputPlumber controller could not be identified.",
            ));
        }
        let owner_val = self.hw.busctl_json(&[
            "call",
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            "s",
            SERVICE,
        ])?;
        let owner = owner_val
            .as_array()
            .filter(|a| a.len() == 1)
            .and_then(|a| a[0].as_str())
            .ok_or_else(|| ctl_err("InputPlumber service identity could not be verified."))?;
        let mut dev = found.into_iter().next().unwrap();
        dev.generation.push('|');
        dev.generation.push_str(owner);
        dev.service_owner = owner.to_owned();
        Ok(dev)
    }

    fn write_filters(
        &self,
        op: &Op,
        device: &DiscoveredDevice,
        expected: &[String],
        desired: &[String],
    ) -> Result<(), Error> {
        let current = self.filters(&device.path)?;
        if imu_values(&current, &device.source) != expected {
            return Err(ctl_err(
                "Motion settings were changed by another application.",
            ));
        }
        if expected == desired {
            return Ok(());
        }
        let mut merged = current.clone();
        let mut new_src: Vec<String> = current
            .get(&device.source)
            .into_iter()
            .flatten()
            .filter(|k| !IMU_KEYS.contains(&k.as_str()))
            .cloned()
            .collect();
        new_src.extend(desired.iter().cloned());
        new_src.sort();
        new_src.dedup();
        merged.insert(device.source.clone(), new_src);

        let len_s = merged.len().to_string();
        let mut owned_args: Vec<String> = vec![
            "set-property".into(),
            SERVICE.into(),
            device.path.clone(),
            INTERFACE.into(),
            "FilteredEvents".into(),
            "a{sas}".into(),
            len_s,
        ];
        for (k, vals) in &merged {
            owned_args.push(k.clone());
            owned_args.push(vals.len().to_string());
            owned_args.extend(vals.iter().cloned());
        }
        let refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
        self.hw.busctl_text(&refs, BUSCTL_TIMEOUT)?;

        for attempt in 0..6 {
            if imu_values(&self.filters(&device.path)?, &device.source) == desired {
                return Ok(());
            }
            if attempt < 5 {
                let _ = op.pause(Duration::from_millis(50));
            }
        }
        Err(ctl_err("InputPlumber did not confirm the motion settings."))
    }

    fn capture_service(&self, env: &Env, owner: &str) {
        let hw = self.hw.clone();
        let watch = self.lock().service_watch.clone();
        watch.capture(
            &env.root,
            |args| hw.busctl_json(args),
            (!owner.is_empty()).then_some(owner),
        );
    }

    fn receiver(&self, op: &Op, console: Console) -> Option<HidRecord> {
        self.hw.hid_inventory(&op.env.root, console).0
    }

    /// Give the gyro to this source, or with `None` check the saved choice and repair it.
    fn select(&self, op: &Op, requested: Option<&str>) -> Result<(), Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.lock().closed {
            return Err(ctl_err("Controller support is stopped."));
        }
        let old = self.load_state(&op.env)?;
        let source = requested.unwrap_or(&old.gyro_source).to_owned();
        if source == "system" {
            return self.release_locked(op, true);
        }
        let console = self.console()?;
        let reconnects = self.lock().reconnects;
        let physical = self
            .receiver(op, console)
            .ok_or_else(|| ctl_err("The supported Legion Go controller is unavailable."))?;
        let device = self.discover(console, &physical, true)?;
        let pads = Pads::open(&*self.hw, op, console)?;
        let reads = SIDES.map(|side| pads.read(side));
        op.check()?;
        let silent = {
            let mut g = self.lock();
            for (silent, read) in g.silent.iter_mut().zip(&reads) {
                *silent |= read.is_err();
            }
            g.silent
        };
        let current = imu_values(&device.filters, &device.source);
        let desired = desired_filters(&source);

        // After a new connection, or when the user chooses, values back at the baseline are no one else's change, and
        // neither is a pad's switch that is off: so it is whenever the pad had no power, whatever the baseline.
        let returned = requested.is_some() || {
            let g = self.lock();
            g.generation.as_ref() != Some(&device.generation) || reconnects != g.reconnects_seen
        };
        let mut owner = old.ownership.clone().unwrap_or_else(|| Ownership {
            identity: String::new(),
            baseline: current.clone(),
            applied: current.clone(),
            previous: current.clone(),
            pending: false,
            imu_baseline: ImuPair::default(),
            imu_applied: ImuPair::default(),
            imu_previous: ImuPair::default(),
            unread: SIDES.to_vec(),
        });
        if !owner.ours(&current) && !(returned && current == owner.baseline) {
            self.lock().conflict = true;
            return Err(ctl_err(
                "Another app changed the motion settings. Use Restore previous controller settings, then choose the gyro source again.",
            ));
        }
        let mut unfinished = false;
        let mut writes = Vec::new();
        let mut still_silent = [false; 2];
        for (n, (side, read)) in SIDES.into_iter().zip(reads).enumerate() {
            let selected = selects(&source, side);
            let actual = match read {
                Ok(actual) => actual,
                Err(error) if selected => return Err(error),
                // It sleeps, and is not the one chosen: it gets its own value back when it answers.
                Err(_) => {
                    still_silent[n] = true;
                    let left = owner.pad_changed(side);
                    owner.pad_returns(side, !left);
                    unfinished |= left;
                    continue;
                }
            };
            if owner.unread.contains(&side) {
                owner.unread.retain(|unread| *unread != side);
                owner.imu_baseline.set(side, actual);
            } else if !owner.pad_ours(side, actual)
                && !((returned || silent[n]) && (!actual || owner.imu_baseline.get(side)))
            {
                self.lock().conflict = true;
                return Err(ctl_err(
                    "Another app changed the motion settings. Use Restore previous controller settings, then choose the gyro source again.",
                ));
            }
            let wanted = selected || owner.imu_baseline.get(side);
            owner.imu_applied.set(side, wanted);
            owner.imu_previous.set(side, actual);
            if actual != wanted {
                writes.push((side, actual));
            }
        }
        owner.identity = device.identity.clone();
        owner.applied = desired.clone();
        owner.previous = current.clone();
        owner.pending = true;

        let mut done = owner.clone();
        done.previous = desired.clone();
        done.pending = unfinished;
        for &(side, actual) in &writes {
            done.imu_previous.set(side, !actual);
        }
        let mut done = ControllerState {
            gyro_source: source.clone(),
            ownership: Some(done),
        };
        if current == desired && writes.is_empty() {
            if done != old {
                self.save_key(&op.env, "state", done.to_json())?;
            }
        } else {
            // What undoes the change is on the disk before the hardware changes.
            let journal = ControllerState {
                gyro_source: source.clone(),
                ownership: Some(owner),
            };
            self.save_key(&op.env, "state", journal.to_json())?;
            let mut tried = Vec::new();
            let mut pad_failed = false;
            let applied = (|| {
                for (side, actual) in writes {
                    tried.push((side, actual));
                    match pads.change(side, actual, !actual) {
                        Err(_) if !selects(&source, side) && op.check().is_ok() => {
                            if let Some(owner) = &mut done.ownership {
                                owner.pad_returns(side, false);
                            }
                        }
                        changed => changed.inspect_err(|_| pad_failed = true)?,
                    }
                }
                self.write_filters(op, &device, &current, &desired)?;
                self.save_key(&op.env, "state", done.to_json())
            })();
            if let Err(error) = applied {
                return Err(self.undo(op, &old, &device, &desired, &pads, tried, pad_failed, error));
            }
        }
        {
            let mut g = self.lock();
            g.generation = Some(device.generation.clone());
            g.reconnects_seen = reconnects;
            g.silent = still_silent;
            g.conflict = false;
            g.error.clear();
            g.status_cache = None;
        }
        self.capture_service(&op.env, &device.service_owner);
        Ok(())
    }

    /// Put back what a failed change did. Where that fails too, the journal stays and the next check goes on from it.
    #[expect(
        clippy::too_many_arguments,
        reason = "all that the failed change had at hand"
    )]
    fn undo(
        &self,
        op: &Op,
        old: &ControllerState,
        device: &DiscoveredDevice,
        desired: &[String],
        pads: &Pads<'_>,
        tried: Vec<(&'static str, bool)>,
        pad_failed: bool,
        error: Error,
    ) -> Error {
        let undo = op.rollback();
        // the pads first, as in `give_back`
        let pads = pads.with_op(&undo);
        let mut left = Vec::new();
        for (side, before) in tried.into_iter().rev() {
            if let Err(failed) = put_back(&pads, side, before) {
                left.push(format!("{side}: {}", shown(&failed)));
            }
        }
        let mut failures = Vec::new();
        let previous = imu_values(&device.filters, &device.source);
        let filters = self.filters(&device.path).and_then(|filters| {
            match imu_values(&filters, &device.source) {
                now if now == previous => Ok(()),
                now if now == desired => self.write_filters(&undo, device, desired, &previous),
                _ => Err(ctl_err("An external change prevents rollback.")),
            }
        });
        if let Err(failed) = filters {
            failures.push(shown(&failed));
        }
        failures.extend(left);
        if failures.is_empty()
            && let Err(failed) = self.save_key(&op.env, "state", old.to_json())
        {
            failures.push(shown(&failed));
        }
        if error.name() == PAUSED {
            return error;
        }
        let mut text = shown(&error);
        if pad_failed {
            text = format!("IMU bypass update failed: {text}");
            if failures.is_empty() {
                text.push_str(" Previous IMU values were restored.");
            }
        }
        if !failures.is_empty() {
            text = format!("{text} Recovery is pending: {}", failures.join("; "));
        } else if !pad_failed {
            return error;
        }
        ctl_err(text)
    }

    fn release(&self, op: &Op, persist: bool) -> Result<(), Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.release_locked(op, persist)
    }

    /// Give the filters and the pads back, each on its own: one that does not answer holds nothing else up.
    ///
    /// `persist`: System default is the choice from now on. It is saved first, so what cannot be given back now is
    /// finished by the next check ([`RESTORE_PENDING`]) and never taken again. Otherwise the choice stays for the next
    /// start, which accepts the values given back.
    fn release_locked(&self, op: &Op, persist: bool) -> Result<(), Error> {
        let old = self.load_state(&op.env)?;
        let mut failures = Vec::new();
        let mut asleep = false;
        if let Some(mut owner) = old.ownership.clone() {
            let chosen = ControllerState::system(Some(owner.clone()));
            if persist && chosen != old {
                self.save_key(&op.env, "state", chosen.to_json())?;
            }
            let console = self.console()?;
            let held: Vec<_> = SIDES
                .into_iter()
                .filter(|side| owner.pad_changed(side))
                .collect();
            if owner.filters_changed() || !held.is_empty() {
                match self.receiver(op, console) {
                    Some(physical) => {
                        (failures, asleep) =
                            self.give_back(op, console, &physical, &mut owner, &held)
                    }
                    None => failures.push(
                        "The controller is unavailable; restoration remains pending.".to_owned(),
                    ),
                }
            }
            if persist && !failures.is_empty() {
                owner.pending = true;
                let left = ControllerState::system(Some(owner));
                if left != chosen {
                    // what is saved already says at least as much
                    let _ = self.save_key(&op.env, "state", left.to_json());
                }
            } else if persist
                && let Err(error) =
                    self.save_key(&op.env, "state", ControllerState::system(None).to_json())
            {
                failures.push(shown(&error));
            }
        }
        let text = failures.join(" ");
        let mut g = self.lock();
        g.service_watch.clear();
        g.conflict = false;
        // a pad that only sleeps is no error: `recovery_pending` tells that the rest finishes by itself
        g.error = match persist && asleep {
            true => String::new(),
            false => text.clone(),
        };
        g.status_cache = None;
        match failures.is_empty() {
            true => Ok(()),
            false => Err(Error::new(RESTORE_PENDING, text).into_refusal()),
        }
    }

    /// What could not be given back, and whether only because a pad sleeps; `owner` then says what is left.
    fn give_back(
        &self,
        op: &Op,
        console: Console,
        physical: &HidRecord,
        owner: &mut Ownership,
        held: &[&'static str],
    ) -> (Vec<String>, bool) {
        let mut failures = Vec::new();
        let mut asleep = 0;
        // the pads first: they answer at once, an InputPlumber that hangs uses up the time of a stop
        if !held.is_empty() {
            match Pads::open(&*self.hw, op, console) {
                Err(error) => failures.push(shown(&error)),
                Ok(pads) => {
                    for side in held {
                        let own = owner.imu_baseline.get(side);
                        let given = match pads.read(side) {
                            Ok(actual) if actual == own => Ok(()),
                            Ok(_) => pads.change(side, !own, own),
                            Err(error) => {
                                asleep += 1;
                                Err(error)
                            }
                        };
                        owner.pad_returns(side, given.is_ok());
                        if let Err(error) = given {
                            failures.push(shown(&error));
                        }
                    }
                }
            }
        }
        if owner.filters_changed() {
            match self.give_back_filters(op, console, physical, owner) {
                Ok(()) => {
                    owner.applied = owner.baseline.clone();
                    owner.previous = owner.baseline.clone();
                }
                Err(error) => failures.push(shown(&error)),
            }
        }
        let only_asleep = asleep > 0 && failures.len() == asleep;
        if !failures.is_empty() {
            failures.push("Restoration remains pending.".into());
        }
        (failures, only_asleep)
    }

    fn give_back_filters(
        &self,
        op: &Op,
        console: Console,
        physical: &HidRecord,
        owner: &Ownership,
    ) -> Result<(), Error> {
        // Another application's new sensor must not prevent giving up our own filters.
        let device = self.discover(console, physical, false)?;
        let current = imu_values(&device.filters, &device.source);
        if current == owner.baseline || !owner.ours(&current) {
            return Ok(());
        }
        let Err(error) = self.write_filters(op, &device, &current, &owner.baseline) else {
            return Ok(());
        };
        match self.filters(&device.path) {
            Ok(after) if imu_values(&after, &device.source) == owner.baseline => Ok(()),
            _ => Err(error),
        }
    }

    /// Keep and log how a check of the saved choice went.
    fn note(&self, env: &Env, checked: Result<(), Error>) {
        let conflict = {
            let mut g = self.lock();
            g.failed = checked.is_err();
            // what is still to be given back has said so itself
            if !matches!(&checked, Err(error) if error.name() == RESTORE_PENDING) {
                g.error = checked.as_ref().err().map(shown).unwrap_or_default();
            }
            g.status_cache = None;
            g.conflict
        };
        let profile = |state: &'static str| {
            env.diag
                .transition("controller", "managed_profile", state)
                .with(
                    Key::Outcome,
                    if state == "confirmed" {
                        "confirmed"
                    } else {
                        "deferred"
                    },
                )
        };
        match checked {
            Ok(()) => profile("confirmed").log(),
            Err(error) => profile(if conflict { "conflict" } else { "deferred" })
                .warning()
                .error(&error)
                .with(Key::Pending, !conflict)
                .log(),
        }
    }

    fn supported(&self, op: &Op, console: Console, choice: Choice) -> bool {
        match choice {
            Choice::Sleep => pads::sleep_supported(&*self.hw, op, console),
            Choice::Mouse => pads::mouse_supported(&*self.hw, op, console),
        }
    }

    /// The saved choice, whether the controllers offer it, and why it is not confirmed.
    fn choice_status(&self, op: &Op, choice: Choice, name: &str) -> Value {
        let console = self.lock().console;
        json!({
            "available": console.is_some_and(|c| self.supported(op, c, choice)),
            name: self.chosen(&op.env, choice),
            "error": self.lock().choice_errors[choice as usize],
        })
    }

    fn mouse_status(&self, op: &Op) -> Value {
        let mut status = self.choice_status(op, Choice::Mouse, "dpi");
        let console = self.lock().console;
        status["switch"] = json!(console.and_then(|c| pads::switch_position(&*self.hw, op, c)));
        status
    }

    fn apply_choice(&self, op: &Op, choice: Choice) -> bool {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.apply_choice_locked(op, choice)
    }

    fn apply_choice_locked(&self, op: &Op, choice: Choice) -> bool {
        let Some(wanted) = self.chosen(&op.env, choice) else {
            self.note_choice(choice, String::new());
            return true;
        };
        let Ok(console) = self.console() else {
            return false;
        };
        let applied = match choice {
            Choice::Sleep => pads::apply_sleep(&*self.hw, op, console, wanted as u16).map(Some),
            Choice::Mouse => pads::apply_mouse(&*self.hw, op, console, wanted as u16),
        };
        let (outcome, error) = match applied {
            Ok(Some(true)) => ("confirmed", String::new()),
            Ok(Some(false)) => ("deferred", choice.waiting().to_owned()),
            // not offered now, which is no failure: the controllers' next event looks again
            Ok(None) => ("unavailable", String::new()),
            Err(exc) => ("deferred", shown(&exc)),
        };
        let ok = outcome != "deferred";
        let mut ev = op
            .env
            .diag
            .transition("controller", choice.action(), outcome)
            .with(Key::Outcome, outcome);
        if !ok {
            ev = ev.warning();
        }
        ev.log();
        self.note_choice(choice, error);
        ok
    }

    fn note_choice(&self, choice: Choice, error: String) {
        let mut g = self.lock();
        if error != g.choice_errors[choice as usize] {
            g.choice_errors[choice as usize] = error;
            g.status_cache = None;
        }
    }

    fn set_choice(&self, op: &Op, choice: Choice, wanted: i64) -> Result<(), Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.lock().closed {
            return Err(ctl_err("Controller support is stopped."));
        }
        let console = self.console()?;
        if !self.supported(op, console, choice) {
            return Err(ctl_err(choice.missing()));
        }
        self.save_key(&op.env, choice.key(), json!(wanted))?;
        self.lock().status_cache = None;
        if !self.apply_choice_locked(op, choice) {
            let msg = {
                let mut g = self.lock();
                g.sleep_retry = RECOVERY_RETRY;
                g.sleep_due = Instant::now() + RECOVERY_RETRY;
                g.choice_errors[choice as usize].clone()
            };
            return Err(choice_pending_err(msg));
        }
        Ok(())
    }

    /// Turning the module off only stops managing: the controllers keep their values. One read back to restore could
    /// be the driver's stale one.
    fn release_choices(&self, env: &Env) -> Result<(), Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        for choice in Choice::ALL {
            if self.chosen(env, choice).is_some() {
                self.save_key(env, choice.key(), Value::Null)?;
            }
        }
        let mut g = self.lock();
        g.choice_errors = Default::default();
        g.status_cache = None;
        Ok(())
    }

    fn status(&self, op: &Op, fresh: bool) -> Result<Value, Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let mut result = if !fresh
            && let Some((at, cached)) = &self.lock().status_cache
            && now.saturating_duration_since(*at) < STATUS_CACHE
        {
            cached.clone()
        } else {
            let state = self.load_state(&op.env)?;
            let console = self.lock().console;
            let (physical, virtual_rec) = console
                .map(|c| self.hw.hid_inventory(&op.env.root, c))
                .unwrap_or((None, None));
            let mut reason = if physical.is_some() {
                String::new()
            } else {
                "The supported Legion Go controller is unavailable.".to_owned()
            };
            let mut applied: Option<&str> = None;
            let mut available = false;
            let mut controlled = false;
            let imu = match (console, physical.as_ref()) {
                (Some(c), Some(_)) => match Pads::open(&*self.hw, op, c) {
                    Ok(pads) => pads.status(),
                    Err(error) => pads::unavailable(&shown(&error)),
                },
                _ => pads::unavailable(""),
            };
            if let (Some(c), Some(phys)) = (console, physical.as_ref()) {
                match self.discover(c, phys, true) {
                    Ok(device) => {
                        let active = imu_values(&device.filters, &device.source);
                        applied = ["combined", "left", "right"]
                            .into_iter()
                            .find(|s| active == desired_filters(s));
                        if let Some(ref owner) = state.ownership {
                            let confirmed = |side: &&str| match imu["actual"][side].as_bool() {
                                Some(actual) => actual == owner.imu_applied.get(side),
                                None => !selects(&state.gyro_source, side),
                            };
                            controlled = active == owner.applied
                                && SIDES.iter().all(confirmed)
                                && !owner.pending
                                && state.gyro_source != "system";
                        }
                        available = imu["available"] == true;
                        if !available {
                            reason = imu["reason"]
                                .as_str()
                                .filter(|reason| !reason.is_empty())
                                .unwrap_or("Controller motion controls are unavailable.")
                                .to_owned();
                        }
                    }
                    Err(exc) => {
                        reason = shown(&exc);
                    }
                }
            }
            let (conflict, error) = {
                let g = self.lock();
                (g.conflict, g.error.clone())
            };
            let built = json!({
                "available": available,
                "reason": reason,
                "gyro_source": state.gyro_source,
                "applied_source": applied,
                "controlled": controlled,
                "conflict": conflict,
                "error": error,
                "physical": physical.as_ref().map(HidRecord::to_json),
                "virtual": virtual_rec.as_ref().map(HidRecord::to_json),
                "imu": imu,
                "recovery_pending": state.ownership.as_ref().is_some_and(|o| o.pending),
                "sleep": self.choice_status(op, Choice::Sleep, "minutes"),
                "mouse": self.mouse_status(op),
            });
            self.lock().status_cache = Some((now, built.clone()));
            built
        };

        let diag_active = self
            .capture
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|c| c.active);
        if let Some(obj) = result.as_object_mut() {
            obj.insert("diagnostics_active".into(), json!(diag_active));
        }
        Ok(result)
    }

    fn controller_batteries(&self, env: &Env, max_age: Duration) -> Value {
        let _guard = self.battery_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = capture_time(env);
        if let Some((at, cached)) = &self.lock().battery_cache
            && now.saturating_sub(*at) < max_age
        {
            return cached.clone();
        }
        {
            let cap = self.capture.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = cap.as_ref()
                && let (Some(sample), Some(last)) = (&c.physical.sample, c.physical.last)
                && now.saturating_sub(last) < max_age
            {
                let res = battery_result(Some(sample), "");
                self.lock().battery_cache = Some((now, res.clone()));
                return res;
            }
        }
        let Some(console) = self.lock().console else {
            return battery_result(None, "This console has no supported controllers.");
        };
        let result = read_batteries(&*self.hw, env, console);
        self.lock().battery_cache = Some((now, result.clone()));
        result
    }

    fn snapshot(&self, env: &Env, token: &str, renew: bool) -> Result<Value, Error> {
        let mut cap = self.capture.lock().unwrap_or_else(|e| e.into_inner());
        let Some(c) = cap.as_mut() else {
            return Err(Error::refusal(
                "This controller test is no longer available.",
            ));
        };
        if token.len() > 128 || c.token != token {
            return Err(Error::refusal(
                "This controller test is no longer available.",
            ));
        }
        let now = capture_time(env);
        if c.active && (now >= c.deadline || now >= c.lease) {
            c.active = false;
            c.reason = if now >= c.deadline {
                "completed".into()
            } else {
                "lease_expired".into()
            };
            self.capture_stop.store(true, Ordering::SeqCst);
        }
        if renew && c.active {
            c.lease = now + LEASE;
        }
        let end = c.ended.unwrap_or(now).min(now);
        let elapsed = end.saturating_sub(c.started).as_secs_f64();
        let remaining = if c.active {
            c.deadline.saturating_sub(now).as_secs_f64()
        } else {
            0.0
        };

        let build_stream = |s: &mut StreamState| -> Value {
            while let Some(&front) = s.times.front() {
                if front + Duration::from_secs(1) < now {
                    s.times.pop_front();
                } else {
                    break;
                }
            }
            let dur = now
                .saturating_sub(c.started)
                .as_secs_f64()
                .clamp(0.001, 1.0);
            let rate = if s.reports > 0 {
                json!((s.times.len() as f64 / dur * 10.0).round() / 10.0)
            } else {
                Value::Null
            };
            let age_ms = s
                .last
                .map(|l| json!((now.saturating_sub(l).as_secs_f64() * 1000.0).round() as i64))
                .unwrap_or(Value::Null);
            json!({
                "received": s.reports > 0,
                "reports": s.reports,
                "rate_hz": rate,
                "age_ms": age_ms,
                "sample": s.sample,
                "error": s.error,
                "invalid_reports": s.invalid_reports,
            })
        };

        Ok(json!({
            "token": token,
            "active": c.active,
            "reason": c.reason,
            "elapsed_s": (elapsed * 1000.0).round() / 1000.0,
            "remaining_s": (remaining * 1000.0).round() / 1000.0,
            "physical": build_stream(&mut c.physical),
            "virtual": build_stream(&mut c.virtual_s),
        }))
    }

    fn stop_capture(&self) {
        self.capture_stop.store(true, Ordering::SeqCst);
        let handle = self
            .capture_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    fn start_capture(&self, env: &Env) -> Result<Value, Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.lock().closed {
            return Err(ctl_err("Controller support is stopped."));
        }
        self.stop_capture();
        let console = self.console()?;
        let records = self.hw.hid_inventory(&env.root, console);
        if records.0.is_none() {
            return Err(ctl_err(
                "The supported Legion Go controller is unavailable.",
            ));
        }
        let now = capture_time(env);
        let token = new_token();
        let state = CaptureState {
            token: token.clone(),
            active: true,
            reason: String::new(),
            started: now,
            deadline: now + CAPTURE_DURATION,
            lease: now + LEASE,
            ended: None,
            physical: StreamState::default(),
            virtual_s: StreamState::default(),
        };
        self.capture_stop.store(false, Ordering::SeqCst);
        *self.capture.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);

        let w = self.clone();
        let env_c = env.clone();
        let handle = std::thread::Builder::new()
            .name("companion-controller-test".into())
            .spawn(move || w.run_capture_worker(&env_c, console, records))
            .map_err(Error::from)?;
        *self
            .capture_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(handle);
        self.snapshot(env, &token, false)
    }

    fn run_capture_worker(
        &self,
        env: &Env,
        console: Console,
        records: (Option<HidRecord>, Option<HidRecord>),
    ) {
        let mut readers: Vec<(&'static str, Box<dyn PacketReader>)> = Vec::new();
        for (kind, rec) in [("physical", records.0), ("virtual", records.1)] {
            let Some(record) = rec else {
                let mut cap = self.capture.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = cap.as_mut() {
                    let s = if kind == "physical" {
                        &mut c.physical
                    } else {
                        &mut c.virtual_s
                    };
                    s.error = match kind {
                        "physical" => "The controller report endpoint is unavailable.",
                        _ => "Steam readings are available only while Steam sees a Steam Deck controller.",
                    }
                    .into();
                }
                drop(cap);
                env.diag
                    .event("controller", "diagnostics_stream")
                    .warning()
                    .with(Key::Source, kind)
                    .with(Key::Reason, "endpoint_unavailable")
                    .repeat()
                    .log();
                continue;
            };
            match self.hw.open_stream(&env.root, console, &record) {
                Ok(reader) => readers.push((kind, reader)),
                Err(exc) => {
                    stream_failed(env, kind, "open", &exc);
                    let mut cap = self.capture.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(c) = cap.as_mut() {
                        let s = if kind == "physical" {
                            &mut c.physical
                        } else {
                            &mut c.virtual_s
                        };
                        s.error = shown(&exc);
                    }
                }
            }
        }

        while !readers.is_empty() && !self.capture_stop.load(Ordering::SeqCst) {
            let now = capture_time(env);
            {
                let mut cap = self.capture.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = cap.as_mut()
                    && (now >= c.deadline || now >= c.lease)
                {
                    c.reason = if now >= c.deadline {
                        "completed".into()
                    } else {
                        "lease_expired".into()
                    };
                    break;
                }
            }
            #[cfg(unix)]
            let ready_mask: Option<Vec<bool>> = {
                use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
                let all_fd = readers.iter().all(|(_, r)| r.borrowed_fd().is_some());
                if all_fd && !readers.is_empty() {
                    let mut pfds: Vec<PollFd<'_>> = readers
                        .iter()
                        .filter_map(|(_, r)| r.borrowed_fd())
                        .map(|fd| PollFd::new(fd, PollFlags::POLLIN))
                        .collect();
                    let _ = poll(&mut pfds, PollTimeout::from(50u16));
                    Some(
                        pfds.iter()
                            .map(|p| p.revents().is_some_and(|f| !f.is_empty()))
                            .collect(),
                    )
                } else {
                    None
                }
            };
            #[cfg(not(unix))]
            let ready_mask: Option<Vec<bool>> = None;

            let mut idx = 0;
            let mut orig_idx = 0;
            while idx < readers.len() {
                if let Some(ref mask) = ready_mask
                    && !mask.get(orig_idx).copied().unwrap_or(false)
                {
                    idx += 1;
                    orig_idx += 1;
                    continue;
                }
                let read_timeout = if ready_mask.is_some() {
                    Duration::ZERO
                } else {
                    Duration::from_millis(5)
                };
                let (kind, reader) = &mut readers[idx];
                match reader.read_packet(read_timeout) {
                    Ok(None) => {
                        idx += 1;
                        orig_idx += 1;
                    }
                    Ok(Some(pkt)) => {
                        let sample = if *kind == "physical" {
                            parse_physical_report(&pkt)
                        } else {
                            parse_virtual_report(&pkt)
                        };
                        let ts = capture_time(env);
                        let mut cap = self.capture.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(c) = cap.as_mut() {
                            let s = if *kind == "physical" {
                                &mut c.physical
                            } else {
                                &mut c.virtual_s
                            };
                            if let Some(samp) = sample {
                                s.sample = Some(samp);
                                s.reports += 1;
                                s.last = Some(ts);
                                if s.times.len() >= 4096 {
                                    s.times.pop_front();
                                }
                                s.times.push_back(ts);
                            } else {
                                s.invalid_reports += 1;
                            }
                        }
                        idx += 1;
                        orig_idx += 1;
                    }
                    Err(exc) => {
                        stream_failed(env, kind, "read", &exc);
                        let mut cap = self.capture.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(c) = cap.as_mut() {
                            let s = if *kind == "physical" {
                                &mut c.physical
                            } else {
                                &mut c.virtual_s
                            };
                            s.error = shown(&exc);
                        }
                        readers.remove(idx);
                        orig_idx += 1;
                    }
                }
            }
        }

        let (reason, count) = {
            let mut cap = self.capture.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = cap.as_mut() {
                if readers.is_empty() && c.reason.is_empty() {
                    c.reason = "unavailable".into();
                }
                c.active = false;
                c.ended = Some(capture_time(env));
                if c.reason.is_empty() {
                    c.reason = "stopped".into();
                }
                let r = if matches!(
                    c.reason.as_str(),
                    "completed" | "lease_expired" | "stopped" | "unavailable"
                ) {
                    c.reason.clone()
                } else {
                    "failed".into()
                };
                (r, c.physical.reports + c.virtual_s.reports)
            } else {
                ("stopped".into(), 0)
            }
        };
        env.diag
            .event("controller", "diagnostics_complete")
            .with(Key::Reason, reason)
            .with(Key::Count, count as i64)
            .log();
    }
}

fn stream_failed(env: &Env, kind: &str, stage: &'static str, error: &Error) {
    env.diag
        .event("controller", "diagnostics_stream")
        .warning()
        .error(error)
        .with(Key::Source, kind)
        .with(Key::Stage, stage)
        .repeat()
        .log();
}

async fn watch(op: Op, worker: Worker, wake: Arc<Notify>) -> Result<(), Error> {
    let mut resume = ResumeWatch::new(&op.env.clock);
    {
        let now = Instant::now();
        let mut g = worker.lock();
        g.sleep_due = now;
        g.gyro_due = now
            + match g.failed && !g.conflict {
                true => g.gyro_retry,
                false => CHECK_INTERVAL,
            };
    }
    loop {
        tokio::select! {
            waited = op.wait_stop(WATCH_TICK) => waited?,
            _ = wake.notified() => {}
        }
        if worker.lock().closed {
            return Ok(());
        }
        if op.env.shared.paused() {
            continue;
        }
        let now = Instant::now();
        let resumed = resume.resumed();
        let exited = worker.lock().service_watch.consume_exit(&op.env.root);
        // Each due time is set before its check: an event that comes meanwhile sets an earlier one, which stays.
        let (sleep_due, gyro_due) = {
            let mut g = worker.lock();
            if resumed {
                g.sleep_retry = RECOVERY_RETRY;
            }
            if resumed || exited {
                g.gyro_retry = RECOVERY_RETRY;
            }
            let due = (
                resumed || now >= g.sleep_due,
                resumed || exited || now >= g.gyro_due,
            );
            if due.0 {
                g.sleep_due = now + SLEEP_CHECK;
            }
            if due.1 {
                g.gyro_due = now + CHECK_INTERVAL;
            }
            due
        };
        if sleep_due {
            let w = worker.clone();
            let ok = op
                .blocking(move |op| {
                    // both, also when the first one fails
                    let applied = Choice::ALL.map(|choice| w.apply_choice(op, choice));
                    Ok(applied == [true; 2])
                })
                .await;
            let mut g = worker.lock();
            if ok == Ok(true) {
                g.sleep_retry = RECOVERY_RETRY;
            } else if !op.env.shared.paused() {
                g.sleep_due = g.sleep_due.min(now + g.sleep_retry);
                g.sleep_retry = (g.sleep_retry * 2).min(SLEEP_CHECK);
            }
        }
        if !gyro_due {
            continue;
        }
        let w = worker.clone();
        let checked = op
            .blocking(move |op| {
                if resumed {
                    w.stop_capture();
                    w.lock().generation = None;
                }
                w.select(op, None)
            })
            .await;
        if op.env.shared.paused() {
            continue; // no failure of the pads: the end of the maintenance asks for a new check
        }
        let mut g = worker.lock();
        if checked.is_ok() {
            g.gyro_retry = RECOVERY_RETRY;
        } else if !g.conflict {
            g.gyro_due = g.gyro_due.min(now + g.gyro_retry);
            g.gyro_retry = (g.gyro_retry * 2).min(CHECK_INTERVAL);
        }
        drop(g);
        worker.note(&op.env, checked);
    }
}

/// Controller gyro source, sleep timer, mouse mode, battery levels and diagnostics module.
pub struct Controller {
    inner: Arc<Mutex<Inner>>,
    op_lock: Arc<Mutex<()>>,
    battery_lock: Arc<Mutex<()>>,
    capture: Arc<Mutex<Option<CaptureState>>>,
    capture_stop: Arc<AtomicBool>,
    capture_thread: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    hw: Arc<dyn ControllerHw>,
    monitor: RefCell<Option<Monitor>>,
    wake: Arc<Notify>,
    /// The controller Steam sees; `None` only in tests.
    pad: Option<PadType>,
    pad_monitor: RefCell<Option<Monitor>>,
}

impl Controller {
    /// Create the module.
    pub fn new(_env: &Env, pad: PadType) -> Self {
        Self {
            pad: Some(pad),
            ..Self::with_hw(Arc::new(RealHw))
        }
    }

    fn with_hw(hw: Arc<dyn ControllerHw>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new())),
            op_lock: Arc::new(Mutex::new(())),
            battery_lock: Arc::new(Mutex::new(())),
            capture: Arc::new(Mutex::new(None)),
            capture_stop: Arc::new(AtomicBool::new(false)),
            capture_thread: Arc::new(Mutex::new(None)),
            hw,
            monitor: RefCell::new(None),
            wake: Arc::new(Notify::new()),
            pad: None,
            pad_monitor: RefCell::new(None),
        }
    }

    fn worker(&self) -> Worker {
        Worker {
            inner: self.inner.clone(),
            op_lock: self.op_lock.clone(),
            battery_lock: self.battery_lock.clone(),
            capture: self.capture.clone(),
            capture_stop: self.capture_stop.clone(),
            capture_thread: self.capture_thread.clone(),
            hw: self.hw.clone(),
        }
    }

    async fn status(&self, op: &Op, fresh: bool) -> Result<Value, Error> {
        let (worker, pad) = (self.worker(), self.pad.clone());
        op.blocking(move |op| {
            let mut status = worker.status(op, fresh)?;
            status["type"] = json!(pad.map(|pad| pad.status(&op.env)));
            Ok(status)
        })
        .await
    }

    fn ensure_watch(&self, op: &Op) {
        if !self.worker().lock().closed && self.monitor.borrow().is_none() {
            let w = self.worker();
            let wake = self.wake.clone();
            let handle = op.monitor(move |op| watch(op, w, wake));
            *self.monitor.borrow_mut() = Some(handle);
        }
    }
}

impl Module for Controller {
    fn applicable<'a>(&'a self, _env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        let supported = match device.console {
            Some(Console::Go2) => true,
            Some(Console::Go1) => device.controller_driver,
            _ => false,
        };
        if supported {
            self.worker().lock().console = device.console;
        }
        Box::pin(async move { Ok(supported) })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let w = worker.clone();
            let state = match op.blocking(move |op| w.load_state(&op.env)).await {
                Ok(s) => s,
                Err(exc) => {
                    worker.lock().error = shown(&exc);
                    return Err(exc);
                }
            };
            {
                let mut g = worker.lock();
                g.closed = false;
                g.generation = None;
                g.service_watch.clear();
                g.error.clear();
                g.failed = false;
                g.status_cache = None;
            }
            if let Some(pad) = &self.pad
                && self.pad_monitor.borrow().is_none()
            {
                let watch = pad.start(&op).await;
                *self.pad_monitor.borrow_mut() = watch;
            }
            if state.ownership.is_some() {
                let w = worker.clone();
                let checked = op.blocking(move |op| w.select(op, None)).await;
                worker.note(&op.env, checked);
            }
            self.ensure_watch(&op);
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        let worker = self.worker();
        Box::pin(async move {
            match rpc {
                "battery_get_controller_levels" => {
                    op.blocking(move |op| Ok(worker.controller_batteries(&op.env, BATTERY_CACHE)))
                        .await
                }
                "controller_get_status" => self.status(&op, false).await,
                "controller_set_type" | "controller_keep_type" => {
                    let Some(pad) = &self.pad else {
                        return Err(Error::refusal("Unsupported controller type."));
                    };
                    match rpc {
                        "controller_keep_type" => pad.keep(&op).await?,
                        _ => {
                            let kind = args.into_iter().next().unwrap_or_default();
                            pad.choose(&op, kind).await?
                        }
                    }
                    self.status(&op, false).await
                }
                "controller_set_gyro_source" | "controller_release_control" => {
                    let source = match rpc {
                        "controller_release_control" => Some("system"),
                        _ => args.first().and_then(Value::as_str),
                    };
                    let Some(source) = source.filter(|s| SOURCES.contains(s)).map(str::to_owned)
                    else {
                        return Err(Error::refusal("Unknown motion source."));
                    };
                    let w = worker.clone();
                    match op.blocking(move |op| w.select(op, Some(&source))).await {
                        // System default is the choice now; the status says what is still to be given back.
                        Err(error) if error.name() == RESTORE_PENDING => {
                            let mut g = worker.lock();
                            g.gyro_retry = RECOVERY_RETRY;
                            g.gyro_due = g.gyro_due.min(Instant::now() + RECOVERY_RETRY);
                        }
                        Err(error) => {
                            let mut g = worker.lock();
                            g.error = shown(&error);
                            g.status_cache = None;
                            return Err(error);
                        }
                        Ok(()) => {}
                    }
                    self.ensure_watch(&op);
                    self.status(&op, true).await
                }
                "controller_set_sleep_time" | "controller_set_mouse_dpi" => {
                    let choice = match rpc {
                        "controller_set_sleep_time" => Choice::Sleep,
                        _ => Choice::Mouse,
                    };
                    let wanted = args.first().and_then(Value::as_i64);
                    let Some(wanted) = wanted.filter(|n| choice.values().contains(n)) else {
                        return Err(Error::refusal(choice.unsupported()));
                    };
                    let w = worker.clone();
                    op.blocking(move |op| w.set_choice(op, choice, wanted))
                        .await?;
                    self.status(&op, true).await
                }
                "controller_start_diagnostics" => {
                    op.blocking(move |op| worker.start_capture(&op.env)).await
                }
                "controller_get_diagnostics" => {
                    let Some(token) = args.first().and_then(Value::as_str) else {
                        return Err(Error::refusal(
                            "This controller test is no longer available.",
                        ));
                    };
                    worker.snapshot(&op.env, token, true)
                }
                "controller_stop_diagnostics" => {
                    let Some(token) = args.first().and_then(Value::as_str).map(str::to_owned)
                    else {
                        return Err(Error::refusal(
                            "This controller test is no longer available.",
                        ));
                    };
                    op.blocking(move |op| {
                        worker.snapshot(&op.env, &token, false)?;
                        worker.stop_capture();
                        worker.snapshot(&op.env, &token, false)
                    })
                    .await
                }
                _ => Err(Error::refusal(format!("Unknown controller call: {rpc}"))),
            }
        })
    }

    fn unload(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            worker.lock().closed = true;
            let monitor = self.monitor.borrow_mut().take();
            if let Some(m) = monitor {
                m.stop().await;
            }
            let monitor = self.pad_monitor.borrow_mut().take();
            if let Some(m) = monitor {
                m.stop().await;
            }
            let w = worker.clone();
            let _ = op
                .blocking(move |_| {
                    w.stop_capture();
                    Ok(())
                })
                .await;
            let w = worker.clone();
            let steam_deck = async {
                if let Some(pad) = &self.pad {
                    pad.unload(&op).await;
                }
            };
            let release = op.blocking(move |op| w.release(op, false));
            let (res, ()) = tokio::join!(release, steam_deck);
            worker.lock().service_watch.clear();
            if let Err(exc) = res {
                worker.lock().error = shown(&exc);
                op.env
                    .diag
                    .event("controller", "restore_failed")
                    .warning()
                    .error(&exc)
                    .with(Key::Stage, "unload")
                    .with(Key::Pending, true)
                    .with(Key::Restored, false)
                    .log();
            }
            Ok(())
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        self.unload(op)
    }

    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        let (worker, pad) = (self.worker(), self.pad.clone());
        Box::pin(async move {
            op.blocking(move |op| {
                // all of it, also when one part fails
                let released = worker.release(op, true);
                let choices = worker.release_choices(&op.env);
                let steam_deck = pad.map_or(Ok(()), |pad| pad.withdraw(&op.env));
                choices.and(released).and(steam_deck)
            })
            .await
        })
    }

    fn resume(&self, op: Op) -> Fut<'_, Map<String, Value>> {
        let worker = self.worker();
        Box::pin(async move {
            op.blocking(move |op| {
                let state = worker.load_state(&op.env)?;
                let sleep = worker.chosen(&op.env, Choice::Sleep);
                let dpi = worker.chosen(&op.env, Choice::Mouse);
                let mut out = Map::new();
                out.insert("source".into(), json!(state.gyro_source));
                out.insert("sleep".into(), json!(sleep));
                out.insert("dpi".into(), json!(dpi));
                Ok(out)
            })
            .await
        })
    }

    fn restore(&self, op: Op, resume: Map<String, Value>) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            // First, and without asking whether it is offered now: a switch at FPS must not lose the choice.
            if let Some(dpi) = resume.get("dpi").and_then(Value::as_i64)
                && MOUSE_DPI.contains(&dpi)
            {
                let w = worker.clone();
                op.blocking(move |op| {
                    w.save_key(&op.env, Choice::Mouse.key(), json!(dpi))?;
                    w.apply_choice(op, Choice::Mouse);
                    Ok(())
                })
                .await?;
            }
            if let Some(src) = resume.get("source").and_then(Value::as_str)
                && matches!(src, "left" | "right" | "combined")
            {
                let src = src.to_owned();
                let w = worker.clone();
                op.blocking(move |op| w.select(op, Some(&src))).await?;
            }
            if let Some(mins) = resume.get("sleep").and_then(Value::as_i64)
                && SLEEP_MINUTES.contains(&mins)
            {
                let w = worker.clone();
                match op
                    .blocking(move |op| w.set_choice(op, Choice::Sleep, mins))
                    .await
                {
                    Ok(()) => {}
                    Err(err) if err.name() == "ChoicePending" => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        })
    }

    fn controller_event(&self) {
        {
            let worker = self.worker();
            let now = Instant::now();
            let mut g = worker.lock();
            g.sleep_retry = RECOVERY_RETRY;
            g.sleep_due = now;
            g.gyro_retry = RECOVERY_RETRY;
            g.gyro_due = now;
            g.reconnects += 1;
            g.status_cache = None; // the switch may have moved
        }
        self.wake.notify_one();
        if let Some(pad) = &self.pad {
            pad.fresh();
        }
    }

    fn virtual_pad(&self) {
        if let Some(pad) = &self.pad {
            pad.look();
        }
    }

    fn resumed(&self) {
        self.controller_event();
    }
}
