// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The gyro source, the sleep time of the controllers and their diagnostics.

mod hw;
mod packets;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::core::clock::ResumeWatch;
use crate::core::device::{Console, Device};
use crate::core::store::Store;
use crate::core::work::{Monitor, Op};
use crate::core::{Env, Fut, Module};
use crate::diag::{Key, shown};
use crate::inputplumber::{INTERFACE, ProcessWatch, SERVICE};
use hw::{ControllerHw, HidRecord, ImuStatus, PacketReader, RealHw};
use packets::{
    IMU_KEYS, ImuPair, SLEEP_MINUTES, SOURCES, ctl_err, desired_filters, desired_imu_for_source,
    filter_map, imu_values, parse_physical_report, parse_virtual_report, sleep_pending_err,
};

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

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn inputplumber_name(console: Console) -> Option<&'static str> {
    match console {
        Console::Go1 => Some("Lenovo Legion Go"),
        Console::Go2 => Some("Lenovo Legion Go 2"),
        Console::GoS => None,
    }
}

fn is_device_path(line: &str) -> bool {
    line.strip_prefix("/org/shadowblip/InputPlumber/CompositeDevice")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn capture_time(env: &Env) -> Duration {
    env.clock.now() + env.clock.suspended().unwrap_or(Duration::ZERO)
}

fn new_token() -> String {
    let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dk::fs::sha256(format!("ctl-{seq}-{now}").as_bytes())[..32].to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Ownership {
    identity: String,
    baseline: Vec<String>,
    applied: Vec<String>,
    previous: Vec<String>,
    pending: bool,
    release_pending: bool,
    imu_baseline: ImuPair,
    imu_applied: ImuPair,
    imu_previous: ImuPair,
    resume_owner: Option<Box<Ownership>>,
}

impl Ownership {
    fn parse(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let identity = obj.get("identity")?.as_str()?;
        if identity.is_empty() || identity.len() > 4096 {
            return None;
        }
        let pending = obj.get("pending")?.as_bool()?;
        let release_pending = match obj.get("release_pending") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return None,
        };
        let parse_keys = |key: &str| -> Option<Vec<String>> {
            let arr = obj.get(key)?.as_array()?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str()?;
                if !IMU_KEYS.contains(&s) {
                    return None;
                }
                out.push(s.to_owned());
            }
            out.sort();
            out.dedup();
            Some(out)
        };
        let baseline = parse_keys("baseline")?;
        let applied = parse_keys("applied")?;
        let previous = parse_keys("previous")?;
        let imu_baseline = ImuPair::from_value(obj.get("imu_baseline")?)?;
        let imu_applied = ImuPair::from_value(obj.get("imu_applied")?)?;
        let imu_previous = ImuPair::from_value(obj.get("imu_previous")?)?;
        let resume_owner = if release_pending {
            let ro = Self::parse(obj.get("resume_owner")?)?;
            if ro.release_pending || ro.identity != identity {
                return None;
            }
            Some(Box::new(ro))
        } else {
            None
        };
        Some(Self {
            identity: identity.to_owned(),
            baseline,
            applied,
            previous,
            pending,
            release_pending,
            imu_baseline,
            imu_applied,
            imu_previous,
            resume_owner,
        })
    }

    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("identity".into(), json!(self.identity));
        map.insert("baseline".into(), json!(self.baseline));
        map.insert("applied".into(), json!(self.applied));
        map.insert("previous".into(), json!(self.previous));
        map.insert("pending".into(), json!(self.pending));
        if self.release_pending {
            map.insert("release_pending".into(), json!(true));
        }
        map.insert("imu_baseline".into(), self.imu_baseline.to_json());
        map.insert("imu_applied".into(), self.imu_applied.to_json());
        map.insert("imu_previous".into(), self.imu_previous.to_json());
        if let Some(ro) = &self.resume_owner {
            map.insert("resume_owner".into(), ro.to_json());
        }
        Value::Object(map)
    }
}

#[derive(Clone, Debug)]
struct ControllerState {
    gyro_source: String,
    ownership: Option<Ownership>,
}

impl Default for ControllerState {
    fn default() -> Self {
        Self {
            gyro_source: "system".into(),
            ownership: None,
        }
    }
}

impl ControllerState {
    fn parse(raw: &Value) -> Self {
        let Some(obj) = raw.as_object() else {
            return Self::default();
        };
        let ownership = obj.get("ownership").and_then(Ownership::parse);
        let source = obj
            .get("gyro_source")
            .and_then(Value::as_str)
            .filter(|s| SOURCES.contains(s) && (*s == "system" || ownership.is_some()))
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
    sleep_error: String,
    sleep_retry: Duration,
    sleep_due: Instant,
    gyro_due: Instant,
    reconnected: bool,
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
            sleep_error: String::new(),
            sleep_retry: RECOVERY_RETRY,
            sleep_due: now,
            gyro_due: now + CHECK_INTERVAL,
            reconnected: false,
        }
    }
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

    fn sleep_minutes(&self, env: &Env) -> Option<i64> {
        let store = self.open_store(env).ok()?;
        let val = store.get("sleep_minutes").ok()??;
        let n = val.as_i64()?;
        SLEEP_MINUTES.contains(&n).then_some(n)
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
            if !is_device_path(path) {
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

    fn write_owned(
        &self,
        op: &Op,
        device: &DiscoveredDevice,
        expected: &[String],
        desired: &[String],
    ) -> Result<(), Error> {
        let mut exp_sorted = expected.to_vec();
        exp_sorted.sort();
        let mut des_sorted = desired.to_vec();
        des_sorted.sort();

        let current = self.filters(&device.path)?;
        if imu_values(&current, &device.source) != exp_sorted {
            return Err(ctl_err(
                "Motion settings were changed by another application.",
            ));
        }
        if exp_sorted == des_sorted {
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
        new_src.extend(des_sorted.iter().cloned());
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
            if imu_values(&self.filters(&device.path)?, &device.source) == des_sorted {
                return Ok(());
            }
            if attempt < 5 {
                let _ = op.pause(Duration::from_millis(50));
            }
        }
        Err(ctl_err("InputPlumber did not confirm the motion settings."))
    }

    fn require_imu_actual(&self, op: &Op, console: Console) -> Result<ImuPair, Error> {
        let status = self.hw.read_imu_status(op, console);
        if status.available
            && let Some(actual) = status.actual
        {
            return Ok(actual);
        }
        Err(ctl_err(if status.reason.is_empty() {
            "Controller motion controls are unavailable.".to_owned()
        } else {
            status.reason
        }))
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

    fn recover_release(
        &self,
        op: &Op,
        console: Console,
        state: &ControllerState,
        device: &DiscoveredDevice,
    ) -> Result<ControllerState, Error> {
        let owner = state.ownership.as_ref().ok_or_else(|| {
            ctl_err("The controller required for motion recovery is unavailable.")
        })?;
        if owner.identity != device.identity {
            return Err(ctl_err(
                "The controller required for motion recovery is unavailable.",
            ));
        }
        let current = imu_values(&self.filters(&device.path)?, &device.source);
        if current == owner.applied {
            self.write_owned(op, device, &current, &owner.previous)?;
        }
        if let Ok(imu_now) = self.require_imu_actual(op, console) {
            let prev = desired_imu_for_source(
                "system",
                owner.imu_previous,
                imu_now,
                Some(owner.imu_applied),
            )?;
            self.hw.apply_imu(op, console, imu_now, prev)?;
        }
        let recovered = ControllerState {
            gyro_source: state.gyro_source.clone(),
            ownership: owner.resume_owner.as_deref().cloned(),
        };
        self.save_key(&op.env, "state", recovered.to_json())?;
        Ok(recovered)
    }

    fn select(&self, op: &Op, requested_source: &str, reconcile: bool) -> Result<(), Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.lock().closed {
            return Err(ctl_err("Controller support is stopped."));
        }
        let console = self.console()?;
        let mut old = self.load_state(&op.env)?;
        let source = if reconcile {
            old.gyro_source.clone()
        } else {
            requested_source.to_owned()
        };
        if source == "system" {
            self.release_locked(op, true)?;
            return Ok(());
        }
        let (physical, _) = self.hw.hid_inventory(&op.env.root, console);
        let Some(physical) = physical else {
            return Err(ctl_err(
                "The supported Legion Go controller is unavailable.",
            ));
        };
        let release_pending = old.ownership.as_ref().is_some_and(|o| o.release_pending);
        let mut device = self.discover(console, &physical, !release_pending)?;
        if release_pending {
            old = self.recover_release(op, console, &old, &device)?;
            device = self.discover(console, &physical, true)?;
        }
        let imu_actual = self.require_imu_actual(op, console)?;
        let current = imu_values(&device.filters, &device.source);
        let mut owner = old.ownership.clone();
        let desired = desired_filters(&source);

        let (prev_gen, reconnected) = {
            let g = self.lock();
            (g.generation.clone(), g.reconnected)
        };
        let restarted = prev_gen.as_deref() != Some(device.generation.as_str());

        // CTL 1: bus-independent identity + graceful adoption of legacy / changed connection.
        if let Some(ref o) = owner
            && o.identity != device.identity
        {
            let at_baseline = current == o.baseline && imu_actual == o.imu_baseline;
            if reconcile && !at_baseline && !reconnected {
                return Err(ctl_err(
                    "The saved motion settings belong to another controller connection.",
                ));
            }
            owner = None;
        }

        if let Some(ref o) = owner {
            let filter_ok = current == o.applied || (o.pending && current == o.previous);
            if !filter_ok
                && !((reconcile || !reconcile)
                    && (restarted || reconnected)
                    && current == o.baseline)
            {
                self.lock().conflict = true;
                return Err(ctl_err(
                    "Motion settings changed outside Companion. Choose System before taking control again.",
                ));
            }
            // CTL 3 & CTL 4: compare left and right sides independently so a single reconnected pad
            // (reset to baseline) never raises a false conflict.
            let side_ok = |side: &str| {
                let actual = imu_actual.get(side);
                if actual == o.imu_applied.get(side) {
                    return true;
                }
                if o.pending && actual == o.imu_previous.get(side) {
                    return true;
                }
                if (restarted || reconnected || !reconcile) && actual == o.imu_baseline.get(side) {
                    return true;
                }
                false
            };
            if !side_ok("left") || !side_ok("right") {
                self.lock().conflict = true;
                return Err(ctl_err(
                    "Controller motion controls changed outside Companion. Choose System before taking control again.",
                ));
            }
        }

        let baseline = owner
            .as_ref()
            .map_or_else(|| current.clone(), |o| o.baseline.clone());
        let imu_baseline = owner.as_ref().map_or(imu_actual, |o| o.imu_baseline);
        let imu_desired = desired_imu_for_source(
            &source,
            imu_baseline,
            imu_actual,
            owner.as_ref().map(|o| o.imu_applied),
        )?;

        if let Some(ref o) = owner
            && current == desired
            && imu_actual == imu_desired
            && old.gyro_source == source
            && !o.pending
        {
            {
                let mut g = self.lock();
                g.generation = Some(device.generation.clone());
                g.conflict = false;
                g.error.clear();
                g.reconnected = false;
            }
            self.capture_service(&op.env, &device.service_owner);
            return Ok(());
        }

        let journal_owner = Ownership {
            identity: device.identity.clone(),
            baseline,
            applied: desired.clone(),
            previous: current.clone(),
            pending: true,
            release_pending: false,
            imu_baseline,
            imu_applied: imu_desired,
            imu_previous: imu_actual,
            resume_owner: None,
        };
        let journal = ControllerState {
            gyro_source: source.clone(),
            ownership: Some(journal_owner.clone()),
        };
        self.save_key(&op.env, "state", journal.to_json())?;

        let apply_res: Result<(), Error> = (|| {
            self.hw.apply_imu(op, console, imu_actual, imu_desired)?;
            self.write_owned(op, &device, &current, &desired)?;
            let mut completed_owner = journal_owner;
            completed_owner.previous = desired.clone();
            completed_owner.imu_previous = imu_desired;
            completed_owner.pending = false;
            let completed = ControllerState {
                gyro_source: source,
                ownership: Some(completed_owner),
            };
            self.save_key(&op.env, "state", completed.to_json())?;
            Ok(())
        })();

        if let Err(exc) = apply_res {
            let mut failures = Vec::new();
            let rb_op = op.rollback();
            let rb_filters: Result<(), Error> = (|| {
                let actual = imu_values(&self.filters(&device.path)?, &device.source);
                if actual == desired {
                    self.write_owned(&rb_op, &device, &desired, &current)?;
                } else if actual != current {
                    return Err(ctl_err("An external change prevents rollback."));
                }
                Ok(())
            })();
            if let Err(rb) = rb_filters {
                failures.push(shown(&rb));
            }
            let rb_imu: Result<(), Error> = (|| {
                let imu_now = self.require_imu_actual(&rb_op, console)?;
                if imu_now == imu_desired {
                    self.hw
                        .apply_imu(&rb_op, console, imu_desired, imu_actual)?;
                } else if imu_now != imu_actual {
                    return Err(ctl_err(
                        "An external motion-control change prevents rollback.",
                    ));
                }
                Ok(())
            })();
            if let Err(rb) = rb_imu {
                failures.push(shown(&rb));
            }
            if failures.is_empty()
                && let Err(rb) = self.save_key(&op.env, "state", old.to_json())
            {
                failures.push(shown(&rb));
            }
            if !failures.is_empty() {
                let msg = format!(
                    "{} Recovery is pending: {}",
                    shown(&exc),
                    failures.join("; ")
                );
                self.lock().error = msg.clone();
                return Err(ctl_err(msg));
            }
            return Err(exc);
        }

        {
            let mut g = self.lock();
            g.generation = Some(device.generation.clone());
            g.conflict = false;
            g.error.clear();
            g.reconnected = false;
            g.status_cache = None;
        }
        self.capture_service(&op.env, &device.service_owner);
        Ok(())
    }

    fn release(&self, op: &Op, persist: bool) -> Result<(), Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.release_locked(op, persist)
    }

    fn release_locked(&self, op: &Op, persist: bool) -> Result<(), Error> {
        let mut old = self.load_state(&op.env)?;
        let Some(mut owner) = old.ownership.clone() else {
            let mut g = self.lock();
            g.service_watch.clear();
            g.conflict = false;
            g.error.clear();
            g.status_cache = None;
            return Ok(());
        };
        let console = self.console()?;
        let (physical, _) = self.hw.hid_inventory(&op.env.root, console);
        let Some(physical) = physical else {
            // CTL 1: explicit System / withdraw never traps the user when the controller is gone.
            if persist {
                self.save_key(&op.env, "state", ControllerState::default().to_json())?;
                let mut g = self.lock();
                g.service_watch.clear();
                g.conflict = false;
                g.error.clear();
                g.status_cache = None;
                return Ok(());
            }
            return Err(ctl_err(
                "The controller is unavailable; restoration remains pending.",
            ));
        };

        let mut device = self.discover(console, &physical, false)?;
        if owner.release_pending {
            old = self.recover_release(op, console, &old, &device)?;
            let Some(o) = old.ownership.clone() else {
                return Ok(());
            };
            owner = o;
            device.filters = self.filters(&device.path)?;
        }

        // CTL 1: if identity changed (e.g. legacy path), still allow explicit System/withdraw to clear journal.
        if owner.identity != device.identity && !persist {
            return Err(ctl_err(
                "The saved controller connection is unavailable; restoration remains pending.",
            ));
        }

        let current = imu_values(&device.filters, &device.source);
        let owned = current == owner.applied || (owner.pending && current == owner.previous);
        let changed = owned && current != owner.baseline;

        // CTL 2: restore InputPlumber filters independently of pad IMU bypass reads/writes.
        // A failing pad read never rolls back already-restored InputPlumber filters.
        let imu_res = self.require_imu_actual(op, console);
        let imu_plan = imu_res.as_ref().ok().and_then(|&imu_current| {
            let imu_expected = if owner.pending && imu_current == owner.imu_previous {
                owner.imu_previous
            } else {
                owner.imu_applied
            };
            desired_imu_for_source(
                "system",
                owner.imu_baseline,
                imu_current,
                Some(imu_expected),
            )
            .ok()
            .map(|restored| (imu_current, restored))
        });

        let mut release_owner = owner.clone();
        release_owner.applied = if changed {
            owner.baseline.clone()
        } else {
            current.clone()
        };
        release_owner.previous = current.clone();
        if let Some((imu_cur, imu_rest)) = imu_plan {
            release_owner.imu_applied = imu_rest;
            release_owner.imu_previous = imu_cur;
        }
        release_owner.pending = true;
        release_owner.release_pending = true;
        release_owner.resume_owner = Some(Box::new(owner.clone()));
        self.save_key(
            &op.env,
            "state",
            ControllerState {
                gyro_source: old.gyro_source.clone(),
                ownership: Some(release_owner),
            }
            .to_json(),
        )?;

        if changed && let Err(exc) = self.write_owned(op, &device, &current, &owner.baseline) {
            if let Ok(after) = self
                .filters(&device.path)
                .map(|f| imu_values(&f, &device.source))
                && self.write_owned(op, &device, &after, &current).is_ok()
            {
                let _ = self.save_key(&op.env, "state", old.to_json());
            }
            return Err(exc);
        }

        let imu_err_out = match (imu_res, imu_plan) {
            (Ok(_), Some((imu_cur, imu_rest))) => {
                self.hw.apply_imu(op, console, imu_cur, imu_rest).err()
            }
            (Err(e), _) => Some(e),
            _ => None,
        };

        if let Some(exc) = imu_err_out {
            // Filters are already safely restored; do NOT roll them back.
            if persist {
                self.save_key(&op.env, "state", ControllerState::default().to_json())?;
                let mut g = self.lock();
                g.service_watch.clear();
                g.conflict = false;
                g.error = shown(&exc);
                g.status_cache = None;
                return Ok(());
            }
            let _ = self.save_key(&op.env, "state", old.to_json());
            return Err(exc);
        }

        if persist {
            self.save_key(&op.env, "state", ControllerState::default().to_json())?;
        } else {
            self.save_key(&op.env, "state", old.to_json())?;
        }

        let mut g = self.lock();
        g.service_watch.clear();
        g.conflict = false;
        g.error.clear();
        g.status_cache = None;
        Ok(())
    }

    fn sleep_status(&self, env: &Env) -> Value {
        let console = self.lock().console;
        let available = console.is_some_and(|c| self.hw.sleep_supported(&env.root, c));
        let minutes = self.sleep_minutes(env);
        let error = self.lock().sleep_error.clone();
        json!({
            "available": available,
            "minutes": minutes,
            "error": error,
        })
    }

    fn apply_sleep(&self, op: &Op) -> bool {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.apply_sleep_locked(op)
    }

    fn apply_sleep_locked(&self, op: &Op) -> bool {
        let Some(minutes) = self.sleep_minutes(&op.env) else {
            let mut g = self.lock();
            if !g.sleep_error.is_empty() {
                g.sleep_error.clear();
                g.status_cache = None;
            }
            return true;
        };
        let Ok(console) = self.console() else {
            return false;
        };
        let m = minutes as u8;
        let (ok, error) = match self.hw.apply_sleep(op, console, m, m) {
            Ok(true) => (true, String::new()),
            Ok(false) => (
                false,
                "The controllers have not confirmed the sleep time yet. Companion tries again when they respond.".to_owned(),
            ),
            Err(exc) => (false, shown(&exc)),
        };
        let mut ev = op
            .env
            .diag
            .transition(
                "controller",
                "sleep_time",
                if ok { "confirmed" } else { "deferred" },
            )
            .with(Key::Outcome, if ok { "confirmed" } else { "deferred" });
        if !ok {
            ev = ev.warning();
        }
        ev.log();
        let mut g = self.lock();
        if error != g.sleep_error {
            g.sleep_error = error;
            g.status_cache = None;
        }
        ok
    }

    fn set_sleep(&self, op: &Op, minutes: i64) -> Result<(), Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.lock().closed {
            return Err(ctl_err("Controller support is stopped."));
        }
        let console = self.console()?;
        if !self.hw.sleep_supported(&op.env.root, console) {
            return Err(ctl_err("These controllers do not offer a sleep timer."));
        }
        self.save_key(&op.env, "sleep_minutes", json!(minutes))?;
        self.lock().status_cache = None;
        if !self.apply_sleep_locked(op) {
            let msg = {
                let mut g = self.lock();
                g.sleep_retry = RECOVERY_RETRY;
                g.sleep_due = Instant::now() + RECOVERY_RETRY;
                g.sleep_error.clone()
            };
            return Err(sleep_pending_err(msg));
        }
        Ok(())
    }

    fn release_sleep(&self, env: &Env) {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.sleep_minutes(env).is_some() {
            let _ = self.save_key(env, "sleep_minutes", Value::Null);
        }
        let mut g = self.lock();
        g.sleep_error.clear();
        g.status_cache = None;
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
                (Some(c), Some(_)) => self.hw.read_imu_status(op, c),
                _ => ImuStatus::unavailable(""),
            };
            if let (Some(c), Some(phys)) = (console, physical.as_ref()) {
                match self.discover(c, phys, true) {
                    Ok(device) => {
                        let active = imu_values(&device.filters, &device.source);
                        applied = ["combined", "left", "right"]
                            .into_iter()
                            .find(|s| active == desired_filters(s));
                        if let Some(ref owner) = state.ownership {
                            controlled = owner.identity == device.identity
                                && active == owner.applied
                                && imu.actual == Some(owner.imu_applied)
                                && !owner.pending
                                && state.gyro_source != "system";
                        }
                        available = imu.available;
                        if !available {
                            reason = if imu.reason.is_empty() {
                                "Controller motion controls are unavailable.".to_owned()
                            } else {
                                imu.reason.clone()
                            };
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
                "imu": imu.to_json(),
                "recovery_pending": state.ownership.as_ref().is_some_and(|o| o.pending),
                "sleep": self.sleep_status(&op.env),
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
                let res = Self::battery_result(Some(sample), "");
                self.lock().battery_cache = Some((now, res.clone()));
                return res;
            }
        }
        let Some(console) = self.lock().console else {
            let res = Self::battery_result(None, "This console has no supported controllers.");
            self.lock().battery_cache = Some((now, res.clone()));
            return res;
        };
        let (physical, _) = self.hw.hid_inventory(&env.root, console);
        let Some(physical) = physical else {
            let res =
                Self::battery_result(None, "The supported Legion Go controller is unavailable.");
            self.lock().battery_cache = Some((now, res.clone()));
            return res;
        };
        let result =
            match self
                .hw
                .sample_battery(&env.root, console, &physical, BATTERY_SAMPLE_TIMEOUT)
            {
                Ok(Some(sample)) => Self::battery_result(Some(&sample), ""),
                Ok(None) => {
                    Self::battery_result(None, "No controller battery report was received.")
                }
                Err(exc) => {
                    env.diag
                        .event("controller", "battery_read_failed")
                        .warning()
                        .error(&exc)
                        .repeat()
                        .log();
                    Self::battery_result(None, &shown(&exc))
                }
            };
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

    fn stop_capture(&self) -> Result<(), Error> {
        self.capture_stop.store(true, Ordering::SeqCst);
        let handle = self
            .capture_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        Ok(())
    }

    fn start_capture(&self, env: &Env) -> Result<Value, Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.lock().closed {
            return Err(ctl_err("Controller support is stopped."));
        }
        self.stop_capture()?;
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
                    s.error = "The controller report endpoint is unavailable.".into();
                }
                continue;
            };
            match self.hw.open_stream(&env.root, console, &record) {
                Ok(reader) => readers.push((kind, reader)),
                Err(exc) => {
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

async fn watch(op: Op, worker: Worker, wake: Arc<Notify>) -> Result<(), Error> {
    let mut resume = ResumeWatch::new(&op.env.clock);
    let mut retry_delay = RECOVERY_RETRY;
    {
        let now = Instant::now();
        let mut g = worker.lock();
        g.sleep_due = now;
        g.gyro_due = now
            + if !g.error.is_empty() && !g.conflict {
                retry_delay
            } else {
                CHECK_INTERVAL
            };
    }

    loop {
        let woken = tokio::select! {
            sleep = op.sleep(WATCH_TICK) => {
                sleep?;
                false
            }
            _ = wake.notified() => true,
        };
        if worker.lock().closed {
            return Ok(());
        }
        if op.env.shared.paused() {
            continue;
        }
        let now = Instant::now();
        let resumed = resume.resumed();
        let sleep_due = {
            let mut g = worker.lock();
            if resumed {
                g.sleep_retry = RECOVERY_RETRY;
            }
            resumed || woken || now >= g.sleep_due
        };
        if sleep_due {
            let w = worker.clone();
            let ok = op
                .blocking(move |op| Ok(w.apply_sleep(op)))
                .await
                .unwrap_or(false);
            let mut g = worker.lock();
            if ok {
                g.sleep_retry = RECOVERY_RETRY;
                g.sleep_due = now + SLEEP_CHECK;
            } else {
                let d = g.sleep_retry;
                g.sleep_due = now + d;
                g.sleep_retry = (d * 2).min(SLEEP_CHECK);
            }
        }

        let service_exited = worker.lock().service_watch.consume_exit(&op.env.root);
        let gyro_due = {
            let g = worker.lock();
            resumed || service_exited || g.reconnected || now >= g.gyro_due
        };
        if !gyro_due {
            continue;
        }
        if service_exited || resumed {
            retry_delay = RECOVERY_RETRY;
        }
        worker.lock().gyro_due = now + CHECK_INTERVAL;

        let w = worker.clone();
        let check_res = op
            .blocking(move |op| {
                if resumed {
                    let _ = w.stop_capture();
                    w.lock().generation = None;
                }
                let state = w.load_state(&op.env)?;
                if state.gyro_source != "system" {
                    w.select(op, &state.gyro_source, true)?;
                } else {
                    // CTL 5: clear stale error on healthy check even when gyro_source == "system".
                    let mut g = w.lock();
                    g.error.clear();
                    g.conflict = false;
                    g.reconnected = false;
                }
                Ok(())
            })
            .await;

        match check_res {
            Ok(()) => {
                op.env
                    .diag
                    .transition("controller", "managed_profile", "confirmed")
                    .with(Key::Outcome, "confirmed")
                    .log();
                retry_delay = RECOVERY_RETRY;
            }
            Err(exc) => {
                let conflict = {
                    let mut g = worker.lock();
                    g.error = shown(&exc);
                    g.conflict
                };
                op.env
                    .diag
                    .transition(
                        "controller",
                        "managed_profile",
                        if conflict { "conflict" } else { "deferred" },
                    )
                    .warning()
                    .error(&exc)
                    .with(Key::Outcome, "deferred")
                    .with(Key::Pending, !conflict)
                    .log();
                if !conflict {
                    worker.lock().gyro_due = now + retry_delay;
                    retry_delay = (retry_delay * 2).min(CHECK_INTERVAL);
                }
            }
        }
        worker.lock().status_cache = None;
    }
}

/// Controller gyro source, sleep timer, battery levels and diagnostics module.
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
}

impl Controller {
    /// Create the module.
    pub fn new(_env: &Env) -> Self {
        Self::with_hw(Arc::new(RealHw))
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
                g.status_cache = None;
            }
            if state.gyro_source != "system" {
                let w = worker.clone();
                let src = state.gyro_source.clone();
                match op.blocking(move |op| w.select(op, &src, true)).await {
                    Ok(()) => {
                        op.env
                            .diag
                            .transition("controller", "managed_profile", "confirmed")
                            .with(Key::Outcome, "confirmed")
                            .log();
                    }
                    Err(exc) => {
                        let conflict = {
                            let mut g = worker.lock();
                            g.error = shown(&exc);
                            g.conflict
                        };
                        op.env
                            .diag
                            .transition(
                                "controller",
                                "managed_profile",
                                if conflict { "conflict" } else { "deferred" },
                            )
                            .warning()
                            .error(&exc)
                            .with(Key::Outcome, "deferred")
                            .with(Key::Pending, !conflict)
                            .log();
                    }
                }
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
                "controller_get_status" => op.blocking(move |op| worker.status(op, false)).await,
                "controller_set_gyro_source" => {
                    let Some(source) = args.first().and_then(Value::as_str).map(str::to_owned)
                    else {
                        return Err(Error::refusal("Unknown motion source."));
                    };
                    if !SOURCES.contains(&source.as_str()) {
                        return Err(Error::refusal("Unknown motion source."));
                    }
                    let w = worker.clone();
                    if let Err(exc) = op.blocking(move |op| w.select(op, &source, false)).await {
                        let mut g = worker.lock();
                        g.error = shown(&exc);
                        g.status_cache = None;
                        return Err(exc);
                    }
                    self.ensure_watch(&op);
                    op.blocking(move |op| worker.status(op, true)).await
                }
                "controller_release_control" => {
                    let w = worker.clone();
                    if let Err(exc) = op.blocking(move |op| w.select(op, "system", false)).await {
                        let mut g = worker.lock();
                        g.error = shown(&exc);
                        g.status_cache = None;
                        return Err(exc);
                    }
                    self.ensure_watch(&op);
                    op.blocking(move |op| worker.status(op, true)).await
                }
                "controller_set_sleep_time" => {
                    let Some(minutes) = args.first().and_then(Value::as_i64) else {
                        return Err(Error::refusal("Unsupported controller sleep time."));
                    };
                    if !SLEEP_MINUTES.contains(&minutes) {
                        return Err(Error::refusal("Unsupported controller sleep time."));
                    }
                    let w = worker.clone();
                    op.blocking(move |op| w.set_sleep(op, minutes)).await?;
                    op.blocking(move |op| worker.status(op, true)).await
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
                        worker.stop_capture()?;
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
            let w = worker.clone();
            let _ = op.blocking(move |_| w.stop_capture()).await;
            let w = worker.clone();
            let res = op.blocking(move |op| w.release(op, false)).await;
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
        let worker = self.worker();
        Box::pin(async move {
            let w = worker.clone();
            op.blocking(move |op| {
                w.release(op, true)?;
                w.release_sleep(&op.env);
                Ok(())
            })
            .await
        })
    }

    fn resume(&self, op: Op) -> Fut<'_, Map<String, Value>> {
        let worker = self.worker();
        Box::pin(async move {
            op.blocking(move |op| {
                let state = worker.load_state(&op.env)?;
                let sleep = worker.sleep_minutes(&op.env);
                let mut out = Map::new();
                out.insert("source".into(), json!(state.gyro_source));
                out.insert("sleep".into(), json!(sleep));
                Ok(out)
            })
            .await
        })
    }

    fn restore(&self, op: Op, resume: Map<String, Value>) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            if let Some(src) = resume.get("source").and_then(Value::as_str)
                && matches!(src, "left" | "right" | "combined")
            {
                let src = src.to_owned();
                let w = worker.clone();
                op.blocking(move |op| w.select(op, &src, false)).await?;
            }
            if let Some(mins) = resume.get("sleep").and_then(Value::as_i64)
                && SLEEP_MINUTES.contains(&mins)
            {
                let w = worker.clone();
                match op.blocking(move |op| w.set_sleep(op, mins)).await {
                    Ok(()) => {}
                    Err(err) if err.name() == "SleepPending" => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        })
    }

    fn controller_event(&self) {
        let now = Instant::now();
        let w = self.worker();
        {
            let mut g = w.lock();
            g.sleep_retry = RECOVERY_RETRY;
            g.sleep_due = now;
            g.gyro_due = now;
            g.reconnected = true;
        }
        self.wake.notify_one();
    }

    fn resumed(&self) {
        let now = Instant::now();
        let w = self.worker();
        {
            let mut g = w.lock();
            g.sleep_retry = RECOVERY_RETRY;
            g.sleep_due = now;
            g.gyro_due = now;
            g.reconnected = true;
        }
        self.wake.notify_one();
    }
}
