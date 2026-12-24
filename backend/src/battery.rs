// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Battery charging limit through the Linux `power_supply/*/charge_types` attribute.
//!
//! Only the kernel's advertised Standard/Fast/Long_Life modes are used. No EC, WMI, charge-behaviour
//! commands, probing writes, or percentage emulation.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dk::rpc::{fail, ok};
use dk::{Error, Map, Value, json};
use tokio::time::Instant;

use crate::core::root::read_text;
use crate::core::work::{LOCK_LIMIT, STOPPED};
use crate::core::{
    Console, Device, Env, Fut, Module, Monitor, Op, ResumeWatch, Root, Store, require_ok,
};
use crate::diag::{Key, shown};

const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const RESUME_CHECK: Duration = Duration::from_secs(5);
const ALLOWED_MODES: [&str; 3] = ["Standard", "Fast", "Long_Life"];
const MODE_CONFLICT: &str = "The firmware reports fast charging and battery protection as both on, \
so the charging mode cannot be read.";
const EINVAL: i32 = 22;
/// The class of a mode that is given back while the settings cannot be saved.
const UNSAVED: &str = "BatteryUnsaved";
/// The core's own call when the module cannot be saved as off, with the reason: the mode goes back, and the saved choice
/// stays for when the module is turned off again or the plugin starts again.
pub(crate) const GIVE_BACK: &str = "battery_give_back";
const RELEASED: &str = "Companion no longer limits charging, but this could not be saved";

fn battery_err(message: impl Into<String>) -> Error {
    Error::new("BatteryError", message).into_refusal()
}

fn conflict_err() -> Error {
    Error::new("ModeConflict", MODE_CONFLICT).into_refusal()
}

fn unsaved_err(state: &BatteryState, error: &Error) -> Error {
    let done = match state.managed {
        true => "Battery protection is off, but the choice could not be saved",
        false => RELEASED,
    };
    Error::new(UNSAVED, format!("{done}: {}", shown(error))).into_refusal()
}

/// Pure parsing of `charge_types`: returns `(options, active_mode)`.
pub(crate) fn parse_modes(value: &str) -> Result<(Vec<String>, String), Error> {
    let tokens: Vec<&str> = value.split_whitespace().collect();
    if tokens.is_empty() || tokens.iter().any(|t| !is_mode_token(t)) {
        return Err(battery_err(
            "The battery returned malformed charging modes.",
        ));
    }
    let mut selected = Vec::new();
    for &t in &tokens {
        let starts = t.starts_with('[');
        let ends = t.ends_with(']');
        if starts != ends {
            return Err(battery_err(
                "The battery did not report one active charging mode.",
            ));
        }
        if starts {
            selected.push(&t[1..t.len() - 1]);
        }
    }
    if selected.len() != 1 {
        return Err(battery_err(
            "The battery did not report one active charging mode.",
        ));
    }
    let options: Vec<String> = tokens
        .iter()
        .map(|t| t.trim_matches(|c| c == '[' || c == ']').to_owned())
        .collect();
    let unique: HashSet<&str> = options.iter().map(String::as_str).collect();
    if unique.len() != options.len()
        || !unique.contains("Standard")
        || !unique.contains("Long_Life")
    {
        return Err(battery_err(
            "The battery does not advertise the required protection modes.",
        ));
    }
    if !ALLOWED_MODES.contains(&selected[0]) {
        return Err(battery_err(
            "The current charging mode cannot be safely preserved.",
        ));
    }
    Ok((options, selected[0].to_owned()))
}

fn is_mode_token(token: &str) -> bool {
    let s = token.strip_prefix('[').unwrap_or(token);
    let inner = s.strip_suffix(']').unwrap_or(s);
    let mut chars = inner.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => chars.all(|c| c.is_ascii_alphabetic() || c == '_'),
        _ => false,
    }
}

fn is_bat_name(name: &str) -> bool {
    name.strip_prefix("BAT")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Persisted battery ownership and choice inside `battery_settings.json["state"]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BatteryState {
    pub managed: bool,
    pub requested_enabled: Option<bool>,
    pub baseline: Option<String>,
    pub normal_mode: Option<String>,
    pub last_applied: Option<String>,
}

impl BatteryState {
    pub(crate) fn parse(raw: &Value) -> Result<Self, Error> {
        let Some(obj) = raw.as_object() else {
            return Err(battery_err(
                "Saved battery settings are invalid; no setting was applied.",
            ));
        };
        let managed = match obj.get("managed") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err(battery_err(
                    "Saved battery settings are invalid; no setting was applied.",
                ));
            }
        };
        if !managed {
            return Ok(Self::default());
        }
        let version_ok = obj
            .get("schema_version")
            .and_then(|v| v.as_i64())
            .is_some_and(|v| v == 1);
        let requested_enabled = obj.get("requested_enabled").and_then(Value::as_bool);
        let baseline = obj
            .get("baseline")
            .and_then(Value::as_str)
            .filter(|m| ALLOWED_MODES.contains(m));
        let normal_mode = obj
            .get("normal_mode")
            .and_then(Value::as_str)
            .filter(|m| matches!(*m, "Standard" | "Fast"));
        let last_applied = obj
            .get("last_applied")
            .and_then(Value::as_str)
            .filter(|m| ALLOWED_MODES.contains(m));
        match (
            version_ok,
            requested_enabled,
            baseline,
            normal_mode,
            last_applied,
        ) {
            (true, Some(req), Some(base), Some(norm), Some(last)) => Ok(Self {
                managed: true,
                requested_enabled: Some(req),
                baseline: Some(base.to_owned()),
                normal_mode: Some(norm.to_owned()),
                last_applied: Some(last.to_owned()),
            }),
            _ => Err(battery_err(
                "Saved battery settings lack a valid restoration state.",
            )),
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            "schema_version": 1,
            "managed": self.managed,
            "requested_enabled": self.requested_enabled,
            "baseline": self.baseline,
            "normal_mode": self.normal_mode,
            "last_applied": self.last_applied,
        })
    }
}

/// Low-level sysfs access replaced by tests to inject EINVAL, readback mismatches, or write failures.
trait Sysfs: Send + Sync {
    /// `op` is `None` only while the modules of this console are chosen, before any runs.
    fn read_attr(&self, env: &Env, op: Option<&Op>, path: &Path) -> Result<String, Error>;
    fn write_mode(&self, root: &Root, op: &Op, path: &Path, mode: &str) -> Result<(), Error>;
    fn is_writable(&self, root: &Root, path: &Path) -> Result<bool, Error>;
}

struct RealSysfs;

fn checked_path(root: &Root, path: &Path) -> Result<PathBuf, Error> {
    let sys_root = std::fs::canonicalize(root.path("sys"))?;
    let resolved = std::fs::canonicalize(path)?;
    if !resolved.starts_with(&sys_root) {
        return Err(battery_err("Battery interface resolves outside sysfs."));
    }
    // Class/device parent links are part of sysfs; an attribute itself must be
    // a real regular kernel attribute, never an additional link.
    let info = std::fs::symlink_metadata(path)?;
    if info.file_type().is_symlink() || !info.is_file() {
        return Err(battery_err(
            "Battery interface is not a regular sysfs attribute.",
        ));
    }
    Ok(resolved)
}

impl Sysfs for RealSysfs {
    fn read_attr(&self, env: &Env, op: Option<&Op>, path: &Path) -> Result<String, Error> {
        let resolved = checked_path(&env.root, path)?;
        let _held = match op {
            Some(op) => op.firmware()?,
            None => env.shared.firmware(LOCK_LIMIT)?,
        };
        read_text(&resolved, 512)
    }

    fn write_mode(&self, root: &Root, op: &Op, path: &Path, mode: &str) -> Result<(), Error> {
        if !ALLOWED_MODES.contains(&mode) {
            return Err(battery_err("Unsupported battery mode."));
        }
        let resolved = checked_path(root, path)?;
        let _held = op.firmware()?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(
                nix::fcntl::OFlag::O_NOFOLLOW.bits() | nix::fcntl::OFlag::O_CLOEXEC.bits(),
            );
        }
        let mut file = options.open(&resolved)?;
        if !file.metadata()?.is_file() {
            return Err(battery_err("Battery interface changed during access."));
        }
        let payload = format!("{mode}\n");
        let written = file.write(payload.as_bytes())?;
        if written != payload.len() {
            return Err(battery_err(
                "The kernel accepted only part of the battery setting.",
            ));
        }
        Ok(())
    }

    fn is_writable(&self, root: &Root, path: &Path) -> Result<bool, Error> {
        let resolved = checked_path(root, path)?;
        let meta = std::fs::metadata(&resolved)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            Ok((meta.permissions().mode() & 0o222) != 0)
        }
        #[cfg(not(unix))]
        {
            Ok(!meta.permissions().readonly())
        }
    }
}

struct Detected {
    path: PathBuf,
    battery: PathBuf,
    options: Vec<String>,
    current: String,
}

enum DetectError {
    Conflict(PathBuf),
    Other(Error),
}

impl DetectError {
    fn into_error(self) -> Error {
        match self {
            DetectError::Conflict(_) => conflict_err(),
            DetectError::Other(err) => err,
        }
    }
}

fn optional_attr(
    sysfs: &dyn Sysfs,
    env: &Env,
    op: Option<&Op>,
    path: &Path,
) -> Result<Option<String>, Error> {
    match sysfs.read_attr(env, op, path) {
        Ok(val) => Ok(Some(val)),
        Err(err) if err.errno() == Some(dk::ENOENT) => Ok(None),
        Err(err) => Err(err),
    }
}

fn detect_device(sysfs: &dyn Sysfs, env: &Env, op: Option<&Op>) -> Result<Detected, DetectError> {
    let root = &env.root;
    if Device::detect(root).console.is_none() {
        return Err(DetectError::Other(battery_err(
            "Battery protection is supported only on the Lenovo Legion Go consoles.",
        )));
    }
    let sys_root =
        std::fs::canonicalize(root.path("sys")).map_err(|e| DetectError::Other(Error::from(e)))?;
    let supplies = std::fs::read_dir(root.path("sys/class/power_supply"))
        .map_err(|e| DetectError::Other(Error::from(e)))?;
    let mut batteries = Vec::new();
    for entry in supplies {
        let candidate = entry
            .map_err(|e| DetectError::Other(Error::from(e)))?
            .path();
        let resolved =
            std::fs::canonicalize(&candidate).map_err(|e| DetectError::Other(Error::from(e)))?;
        if !resolved.starts_with(&sys_root) {
            return Err(DetectError::Other(battery_err(
                "A power-supply device resolves outside sysfs.",
            )));
        }
        if !candidate.is_dir() {
            continue;
        }
        let kind = sysfs
            .read_attr(env, op, &candidate.join("type"))
            .map_err(DetectError::Other)?;
        if kind != "Battery" {
            continue;
        }
        let scope =
            optional_attr(sysfs, env, op, &candidate.join("scope")).map_err(DetectError::Other)?;
        let name = candidate
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        // ACPI system batteries often omit scope. BAT* avoids mistaking a
        // controller's HID battery for the console battery in that case.
        if scope.as_deref() != Some("System") && (scope.is_some() || !is_bat_name(name)) {
            continue;
        }
        let present = optional_attr(sysfs, env, op, &candidate.join("present"))
            .map_err(DetectError::Other)?;
        if present.as_deref() == Some("0") {
            continue;
        }
        if !matches!(present.as_deref(), None | Some("1")) {
            return Err(DetectError::Other(battery_err(
                "The system battery reported an invalid presence state.",
            )));
        }
        batteries.push(candidate);
    }
    if batteries.len() != 1 {
        let msg = if batteries.is_empty() {
            "No system battery was found."
        } else {
            "More than one system battery was found; no battery was selected."
        };
        return Err(DetectError::Other(battery_err(msg)));
    }
    let battery = batteries.remove(0);
    let attribute = battery.join("charge_types");
    let raw = match sysfs.read_attr(env, op, &attribute) {
        Ok(raw) => raw,
        Err(err) if err.errno() == Some(EINVAL) => return Err(DetectError::Conflict(attribute)),
        Err(err) => return Err(DetectError::Other(err)),
    };
    let (options, current) = parse_modes(&raw).map_err(DetectError::Other)?;
    if !sysfs
        .is_writable(root, &attribute)
        .map_err(DetectError::Other)?
    {
        return Err(DetectError::Other(battery_err(
            "The kernel exposes battery charging modes as read-only.",
        )));
    }
    Ok(Detected {
        path: attribute,
        battery,
        options,
        current,
    })
}

/// A change of the mode that did not end.
struct Pending {
    before: String,
    target: String,
    previous: Map<String, Value>,
    /// What `previous` holds.
    state: BatteryState,
}

struct Inner {
    store: Option<Store>,
    running: bool,
    error: String,
    /// What holds in place of the saved state since the mode was given back, until it can be saved: else the monitor
    /// would turn the protection on again.
    unsaved: Option<BatteryState>,
    /// The mode was given back by [`GIVE_BACK`]: the monitor leaves it until the user chooses again.
    given_back: bool,
}

impl Inner {
    fn store(&mut self, env: &Env) -> Store {
        let reopen = self.store.as_ref().is_none_or(|s| s.lost().is_some());
        if reopen {
            self.store = Some(Store::open(&env.diag, &env.settings, "battery_settings"));
        }
        self.store.as_ref().unwrap().clone()
    }
}

/// Battery charging protection module.
pub struct Battery {
    inner: Arc<Mutex<Inner>>,
    op_lock: Arc<Mutex<()>>,
    sysfs: Arc<dyn Sysfs>,
    monitor: RefCell<Option<Monitor>>,
}

impl Battery {
    /// Create the module.
    pub fn new(_env: &Env) -> Self {
        Self::with_sysfs(Arc::new(RealSysfs))
    }

    fn with_sysfs(sysfs: Arc<dyn Sysfs>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                store: None,
                running: false,
                error: String::new(),
                unsaved: None,
                given_back: false,
            })),
            op_lock: Arc::new(Mutex::new(())),
            sysfs,
            monitor: RefCell::new(None),
        }
    }

    fn worker(&self) -> Worker {
        Worker {
            inner: self.inner.clone(),
            op_lock: self.op_lock.clone(),
            sysfs: self.sysfs.clone(),
        }
    }
}

#[derive(Clone)]
struct Worker {
    inner: Arc<Mutex<Inner>>,
    op_lock: Arc<Mutex<()>>,
    sysfs: Arc<dyn Sysfs>,
}

impl Worker {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn op_guard(&self) -> MutexGuard<'_, ()> {
        self.op_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn store(&self, env: &Env) -> Store {
        self.lock().store(env)
    }

    fn load(&self, env: &Env) -> Result<BatteryState, Error> {
        let store = self.store(env);
        if let Some(lost) = store.lost() {
            return Err(battery_err(format!(
                "Saved battery ownership could not be recovered. {lost}"
            )));
        }
        if let Some(state) = self.unsaved() {
            return Ok(state);
        }
        let raw = store
            .get("state")?
            .unwrap_or_else(|| BatteryState::default().to_json());
        BatteryState::parse(&raw)
    }

    fn unsaved(&self) -> Option<BatteryState> {
        self.lock().unsaved.clone()
    }

    fn save(&self, store: &Store, state: &BatteryState) -> Result<(), Error> {
        let mut payload = store.all()?;
        payload.remove("pending");
        payload.insert("state".into(), state.to_json());
        store.replace(payload)?;
        self.lock().unsaved = None;
        Ok(())
    }

    /// The record of an interrupted change, checked.
    fn pending(&self, store: &Store) -> Result<Option<Pending>, Error> {
        if let Some(lost) = store.lost() {
            return Err(battery_err(format!(
                "Saved battery ownership could not be recovered. {lost}"
            )));
        }
        let Some(record) = store.get("pending")?.filter(|record| !record.is_null()) else {
            return Ok(None);
        };
        let mode = |key: &str| {
            let mode = record.get(key).and_then(Value::as_str);
            mode.filter(|mode| ALLOWED_MODES.contains(mode))
                .map(str::to_owned)
        };
        let version = record.get("version").and_then(Value::as_i64);
        let previous = record.get("previous").and_then(Value::as_object);
        let previous = previous.filter(|previous| !previous.contains_key("pending"));
        let (Some(1), Some(before), Some(target), Some(previous)) =
            (version, mode("before_mode"), mode("target"), previous)
        else {
            return Err(battery_err(
                "The interrupted battery change has an invalid recovery record; no hardware was changed.",
            ));
        };
        let state = match previous.get("state") {
            Some(state) => BatteryState::parse(state)?,
            None => BatteryState::default(),
        };
        Ok(Some(Pending {
            before,
            target,
            previous: previous.clone(),
            state,
        }))
    }

    fn recover_pending(&self, op: &Op) -> Result<(), Error> {
        let store = self.store(&op.env);
        if let Some(state) = self.unsaved() {
            // a record left on the disk is of the change that gave the mode back: it is not undone
            let saved = self.save(&store, &state);
            return saved.map_err(|exc| unsaved_err(&state, &exc));
        }
        let Some(Pending {
            before,
            target,
            previous,
            ..
        }) = self.pending(&store)?
        else {
            return Ok(());
        };
        let device =
            detect_device(&*self.sysfs, &op.env, Some(op)).map_err(DetectError::into_error)?;
        if device.current == target && target != before {
            if !device.options.contains(&before) {
                return Err(battery_err(
                    "The original charging mode is unavailable; recovery remains pending.",
                ));
            }
            self.sysfs
                .write_mode(&op.env.root, op, &device.path, &before)?;
            let raw = self.sysfs.read_attr(&op.env, Some(op), &device.path)?;
            let (_, actual) = parse_modes(&raw)?;
            if actual != before {
                return Err(battery_err(
                    "The battery did not confirm recovery of its original mode.",
                ));
            }
        }
        store.replace(previous).map_err(|exc| {
            let text = format!("Battery recovery could not be saved: {}", shown(&exc));
            Error::new(UNSAVED, text).into_refusal()
        })?;
        self.lock().error.clear();
        Ok(())
    }

    /// The state after [`Self::recover_pending`]. Giving a managed mode `back` goes on when that cannot be saved.
    fn recovered(&self, op: &Op, back: bool) -> Result<BatteryState, Error> {
        let recovered = self.recover_pending(op);
        let state = self.load(&op.env)?;
        match recovered {
            Err(exc) if !(back && state.managed && exc.name() == UNSAVED) => Err(exc),
            _ => Ok(state),
        }
    }

    fn status(&self, op: &Op) -> Value {
        let _op = self.op_guard();
        self.status_locked(op)
    }

    fn status_locked(&self, op: &Op) -> Value {
        let (error, given_back) = {
            let inner = self.lock();
            (inner.error.clone(), inner.given_back)
        };
        let mut out = Map::new();
        out.insert("supported".into(), json!(false));
        out.insert("managed".into(), json!(false));
        out.insert("enabled".into(), Value::Null);
        out.insert("requested_enabled".into(), Value::Null);
        out.insert("charging_status".into(), Value::Null);
        out.insert("capacity".into(), Value::Null);
        out.insert("reason".into(), json!(""));
        out.insert("error".into(), json!(error));
        out.insert("backend".into(), json!("charge_types"));
        out.insert("options".into(), json!([]));
        out.insert("current_mode".into(), Value::Null);
        out.insert("baseline".into(), Value::Null);
        out.insert("recovery_pending".into(), json!(false));
        out.insert("mode_conflict".into(), json!(false));

        let store = self.store(&op.env);
        let state = match self.load(&op.env) {
            Ok(state) => state,
            Err(exc) => {
                let text = shown(&exc);
                let text = if text.is_empty() {
                    "Battery status could not be read.".to_owned()
                } else {
                    text
                };
                out.insert("error".into(), json!(text));
                out.insert("reason".into(), json!("Saved settings could not be read."));
                return Value::Object(out);
            }
        };
        out.insert("managed".into(), json!(state.managed));
        let requested = state.requested_enabled.map(|on| on && !given_back);
        out.insert("requested_enabled".into(), json!(requested));
        out.insert("baseline".into(), json!(state.baseline));
        if self.unsaved().is_none() && matches!(store.get("pending"), Ok(Some(v)) if !v.is_null()) {
            out.insert("recovery_pending".into(), json!(true));
            if error.is_empty() {
                out.insert(
                    "error".into(),
                    json!("An interrupted battery change needs recovery before further changes."),
                );
            }
        }
        match detect_device(&*self.sysfs, &op.env, Some(op)) {
            Ok(device) => {
                out.insert("supported".into(), json!(true));
                out.insert("enabled".into(), json!(device.current == "Long_Life"));
                out.insert("current_mode".into(), json!(device.current));
                out.insert("options".into(), json!(device.options));
                if let Ok(Some(cap)) = optional_attr(
                    &*self.sysfs,
                    &op.env,
                    Some(op),
                    &device.battery.join("capacity"),
                ) && let Ok(n) = cap.parse::<u8>()
                    && n <= 100
                {
                    out.insert("capacity".into(), json!(n));
                }
                if let Ok(status) = optional_attr(
                    &*self.sysfs,
                    &op.env,
                    Some(op),
                    &device.battery.join("status"),
                ) {
                    out.insert("charging_status".into(), json!(status));
                }
            }
            Err(DetectError::Conflict(_)) => {
                out.insert("reason".into(), json!(MODE_CONFLICT));
                out.insert("mode_conflict".into(), json!(true));
            }
            Err(DetectError::Other(exc)) => {
                out.insert("reason".into(), json!(shown(&exc)));
            }
        }
        Value::Object(out)
    }

    fn restore_mode(&self, op: &Op, path: &Path, before: &str, target: &str) -> Result<(), Error> {
        let actual = self
            .sysfs
            .read_attr(&op.env, Some(op), path)
            .and_then(|raw| parse_modes(&raw).map(|(_, cur)| cur))
            .ok();
        if let Some(ref cur) = actual
            && cur != target
            && cur != before
        {
            return Err(battery_err(
                "Charging mode changed externally; rollback did not overwrite it.",
            ));
        }
        if actual.as_deref() != Some(before) {
            self.sysfs.write_mode(&op.env.root, op, path, before)?;
        }
        let raw = self.sysfs.read_attr(&op.env, Some(op), path)?;
        let (_, restored) = parse_modes(&raw)?;
        if restored != before {
            return Err(battery_err(
                "The original charging mode could not be confirmed.",
            ));
        }
        Ok(())
    }

    /// Write `target` and save `state`; what fails is undone. `back` gives a mode back that is saved already: that is
    /// done also when nothing can be saved, or a full disk would keep the battery from charging.
    fn transact(
        &self,
        op: &Op,
        device: &Detected,
        target: Option<&str>,
        state: &BatteryState,
        back: bool,
    ) -> Result<(), Error> {
        let store = self.store(&op.env);
        let mut snapshot = store.all()?;
        let interrupted = snapshot.remove("pending").is_some_and(|v| !v.is_null());
        if interrupted && !back {
            return Err(battery_err(
                "An interrupted battery change must be recovered first.",
            ));
        }
        let before = device.current.as_str();
        let mut attempted = false;
        let mut journal = snapshot.clone();
        journal.insert(
            "pending".into(),
            json!({
                "version": 1,
                "before_mode": before,
                "target": target,
                "previous": snapshot,
            }),
        );

        let result: Result<(), Error> = (|| {
            if let Some(target) = target {
                if !device.options.iter().any(|o| o == target) {
                    return Err(battery_err(
                        "The original charging mode is no longer supported by the kernel.",
                    ));
                }
                if target != before {
                    // Store the exact original mode (including Fast) before its
                    // first possible loss during a process or power failure.
                    match store.replace(journal.clone()) {
                        Err(_) if back => {}
                        saved => saved?,
                    }
                    attempted = true;
                    self.sysfs
                        .write_mode(&op.env.root, op, &device.path, target)?;
                    let raw = self.sysfs.read_attr(&op.env, Some(op), &device.path)?;
                    let (_, actual) = parse_modes(&raw)?;
                    if actual != target {
                        return Err(battery_err(
                            "The battery did not confirm the requested charging mode.",
                        ));
                    }
                }
            }
            let Err(exc) = self.save(&store, state) else {
                return Ok(());
            };
            if !back {
                return Err(exc);
            }
            let kept = store.all()?;
            if !kept.contains_key("pending") && kept.get("state") == Some(&state.to_json()) {
                return Ok(()); // saved before
            }
            self.lock().unsaved = Some(state.clone());
            Err(unsaved_err(state, &exc))
        })();

        let Err(exc) = result else {
            return Ok(());
        };
        if exc.name() == UNSAVED {
            return Err(exc);
        }

        let mut failures = Vec::new();
        let mut hardware_restored = true;
        if attempted && let Some(target) = target {
            // A stop during startup refuses further firmware calls, never this restoration.
            let cleanup = op.rollback();
            if let Err(rollback) = self.restore_mode(&cleanup, &device.path, before, target) {
                hardware_restored = false;
                failures.push(format!("Hardware rollback failed: {}", rollback.message()));
            }
        }
        let rollback_snapshot = if hardware_restored { snapshot } else { journal };
        if let Err(rollback) = store.replace(rollback_snapshot) {
            failures.push(format!("Settings rollback failed: {}", rollback.message()));
        }
        let suffix = if failures.is_empty() {
            " Previous settings were restored.".to_owned()
        } else {
            format!(" {}", failures.join(" "))
        };
        let mut ev = op
            .event("transaction_recovery")
            .with(Key::Stage, "rollback")
            .with(Key::Restored, hardware_restored && failures.is_empty())
            .with(Key::Pending, !hardware_restored || !failures.is_empty());
        if !failures.is_empty() {
            ev = ev.failure().error(&exc);
        }
        ev.log();

        if exc.name() == STOPPED && failures.is_empty() {
            return Err(exc);
        }
        Err(battery_err(format!(
            "Battery setting failed: {}.{}",
            shown(&exc),
            suffix
        )))
    }

    fn set_enabled(&self, op: &Op, arg: Option<&Value>) -> Result<Value, Error> {
        let _op = self.op_guard();
        let Some(Value::Bool(enabled)) = arg else {
            return Err(battery_err(
                "Battery protection must be enabled or disabled with a boolean value.",
            ));
        };
        let mut state = self.recovered(op, !enabled)?;
        let back = !enabled && state.managed;
        let device =
            detect_device(&*self.sysfs, &op.env, Some(op)).map_err(DetectError::into_error)?;
        if !state.managed {
            state.managed = true;
            state.baseline = Some(device.current.clone());
            state.normal_mode = Some(if matches!(device.current.as_str(), "Fast" | "Standard") {
                device.current.clone()
            } else {
                "Standard".to_owned()
            });
        }
        let target = if *enabled {
            "Long_Life".to_owned()
        } else {
            state
                .normal_mode
                .clone()
                .unwrap_or_else(|| "Standard".into())
        };
        state.requested_enabled = Some(*enabled);
        state.last_applied = Some(target.clone());
        self.transact(op, &device, Some(&target), &state, back)?;
        let mut inner = self.lock();
        inner.given_back = false;
        inner.error.clear();
        drop(inner);
        Ok(self.status_locked(op))
    }

    fn clear_conflict(&self, op: &Op, path: &Path) -> Result<(), Error> {
        let res = (|| {
            self.sysfs.write_mode(&op.env.root, op, path, "Standard")?;
            match detect_device(&*self.sysfs, &op.env, Some(op)) {
                Ok(dev) if dev.current == "Standard" => Ok(()),
                Ok(_) | Err(DetectError::Conflict(_)) => Err(battery_err(
                    "The battery did not confirm the Standard charging mode.",
                )),
                Err(DetectError::Other(err)) => Err(err),
            }
        })();
        match res {
            Ok(()) => {
                op.event("mode_reset").with(Key::Outcome, "confirmed").log();
                Ok(())
            }
            Err(exc) => {
                op.event("mode_reset")
                    .warning()
                    .error(&exc)
                    .with(Key::Outcome, "failed")
                    .log();
                Err(exc)
            }
        }
    }

    /// Leave a mode conflict for the mode the system had. It comes before any recovery, which has to read the mode; a
    /// record of its own lets an interrupted one go on.
    fn leave_conflict(&self, op: &Op) -> Result<(), Error> {
        let store = self.store(&op.env);
        let pending = self.pending(&store)?;
        let state = match &pending {
            Some(pending) => pending.state.clone(),
            None => self.load(&op.env)?,
        };
        let Some(before) = state
            .baseline
            .or(pending.as_ref().map(|p| p.before.clone()))
        else {
            return Ok(()); // not ours
        };
        let Err(DetectError::Conflict(path)) = detect_device(&*self.sysfs, &op.env, Some(op))
        else {
            return Ok(());
        };
        let saved = store.all()?;
        let mut previous = match pending {
            Some(pending) => pending.previous,
            None => saved.clone(),
        };
        previous.remove("pending");
        let mut journal = previous.clone();
        journal.insert(
            "pending".into(),
            json!({"version": 1, "before_mode": before, "target": "Standard", "previous": previous}),
        );
        let recorded = store.replace(journal);
        self.clear_conflict(op, &path).inspect_err(|_| {
            let now = detect_device(&*self.sysfs, &op.env, Some(op));
            if matches!(now, Err(DetectError::Conflict(_))) {
                let _ = store.replace(saved); // nothing changed, nothing to recover
            }
        })?;
        if recorded.is_err() || self.unsaved().is_some() {
            self.restore_mode(op, &path, &before, "Standard")?; // no recovery will do it
        }
        Ok(())
    }

    fn release(&self, op: &Op, keep_choice: bool) -> Result<Value, Error> {
        let _op = self.op_guard();
        self.release_locked(op, keep_choice)
    }

    fn give_back(&self, op: &Op, why: &str) -> Result<Value, Error> {
        let _op = self.op_guard();
        match self.release_locked(op, true) {
            Ok(status) if status["managed"] == json!(false) => return Ok(status),
            Err(error) if error.name() != UNSAVED => return Err(error),
            _ => {}
        }
        self.lock().given_back = true;
        Err(battery_err(format!("{RELEASED}: {why}")))
    }

    fn release_locked(&self, op: &Op, keep_choice: bool) -> Result<Value, Error> {
        if !keep_choice {
            self.lock().given_back = false;
        }
        self.leave_conflict(op)?;
        let state = self.recovered(op, true)?;
        if !state.managed {
            self.lock().error.clear();
            return Ok(self.status_locked(op));
        }
        let device =
            detect_device(&*self.sysfs, &op.env, Some(op)).map_err(DetectError::into_error)?;
        // only our own mode is replaced
        let ours = state.last_applied.as_ref() == Some(&device.current);
        let target = state.baseline.as_deref().filter(|_| ours);
        let next = if keep_choice {
            state.clone()
        } else {
            BatteryState::default()
        };
        self.transact(op, &device, target, &next, true)?;
        self.lock().error.clear();
        Ok(self.status_locked(op))
    }

    fn reset_charging_mode(&self, op: &Op) -> Result<Value, Error> {
        let _op = self.op_guard();
        let path = match detect_device(&*self.sysfs, &op.env, Some(op)) {
            Err(DetectError::Conflict(path)) => path,
            Ok(_) => {
                return Err(battery_err(
                    "The charging mode can be read, so it was not reset.",
                ));
            }
            Err(DetectError::Other(err)) => return Err(err),
        };
        self.clear_conflict(op, &path)?;
        self.lock().error.clear();
        self.repair_locked(op)?;
        Ok(self.status_locked(op))
    }

    fn repair(&self, op: &Op) -> Result<(), Error> {
        let _op = self.op_guard();
        self.repair_locked(op)
    }

    fn repair_locked(&self, op: &Op) -> Result<(), Error> {
        if !self.lock().running {
            return Ok(());
        }
        let res = (|| -> Result<(), Error> {
            self.recover_pending(op)?;
            if self.lock().given_back {
                return Ok(());
            }
            let mut state = self.load(&op.env)?;
            if !state.managed {
                self.lock().error.clear();
                op.transition("managed_profile", "unmanaged")
                    .with(Key::Outcome, "unmanaged")
                    .baseline()
                    .log();
                return Ok(());
            }
            let device =
                detect_device(&*self.sysfs, &op.env, Some(op)).map_err(DetectError::into_error)?;
            let on = state.requested_enabled == Some(true);
            let target = if on {
                "Long_Life".to_owned()
            } else {
                state
                    .normal_mode
                    .clone()
                    .unwrap_or_else(|| "Standard".into())
            };
            if device.current != target {
                state.last_applied = Some(target.clone());
                self.transact(op, &device, Some(&target), &state, !on)?;
            }
            self.lock().error.clear();
            op.transition("managed_profile", "confirmed")
                .with(Key::Outcome, "confirmed")
                .baseline()
                .log();
            Ok(())
        })();
        match res {
            Ok(()) => Ok(()),
            Err(exc) if exc.name() == STOPPED => Err(exc),
            Err(exc) => {
                let message = shown(&exc);
                op.transition("managed_profile", "deferred")
                    .warning()
                    .error(&exc)
                    .with(Key::Outcome, "deferred")
                    .with(Key::Retryable, true)
                    .log();
                self.lock().error = message;
                Ok(())
            }
        }
    }

    fn has_error(&self) -> bool {
        !self.lock().error.is_empty()
    }
}

async fn watch(op: Op, worker: Worker) -> Result<(), Error> {
    let mut last_check = Instant::now();
    let mut interval = if worker.has_error() {
        RESUME_CHECK
    } else {
        CHECK_INTERVAL
    };
    let mut retry_delay = RESUME_CHECK;
    let mut resume = ResumeWatch::new(&op.env.clock);
    loop {
        op.sleep(RESUME_CHECK).await?;
        let now = Instant::now();
        let resumed = resume.resumed();
        if resumed || now.saturating_duration_since(last_check) >= interval {
            if resumed {
                retry_delay = RESUME_CHECK;
            }
            let w = worker.clone();
            op.blocking(move |op| w.repair(op)).await?;
            last_check = now;
            if worker.has_error() {
                interval = retry_delay;
                retry_delay = (retry_delay * 2).min(CHECK_INTERVAL);
            } else {
                interval = CHECK_INTERVAL;
                retry_delay = RESUME_CHECK;
            }
        }
    }
}

async fn run_change(
    op: &Op,
    worker: Worker,
    action: impl FnOnce(&Worker, &Op) -> Result<Value, Error> + Send + 'static,
) -> Result<Value, Error> {
    let w = worker.clone();
    match op.blocking(move |op| action(&w, op)).await {
        Ok(status) => Ok(ok(Some(status))),
        Err(exc) => {
            let msg = shown(&exc);
            worker.lock().error = msg.clone();
            op.event("change_failed").warning().error(&exc).log();
            let w = worker.clone();
            let status = op.blocking(move |op| Ok(w.status(op))).await?;
            Ok(fail(msg, Some(status)))
        }
    }
}

impl Module for Battery {
    fn applicable<'a>(&'a self, env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        let console = device.console;
        let env = env.clone();
        let sysfs = self.sysfs.clone();
        Box::pin(async move {
            match console {
                None => Ok(false),
                Some(Console::Go2) => Ok(true),
                Some(Console::Go1 | Console::GoS) => {
                    dk::blocking(move || {
                        Ok(matches!(
                            detect_device(&*sysfs, &env, None),
                            Ok(_) | Err(DetectError::Conflict(_))
                        ))
                    })
                    .await
                }
            }
        })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let w = worker.clone();
            op.blocking(move |op| w.load(&op.env).map(|_| ())).await?;
            worker.lock().running = true;
            let w = worker.clone();
            if let Err(err) = op.blocking(move |op| w.repair(op)).await {
                worker.lock().running = false;
                return Err(err);
            }
            if self.monitor.borrow().is_none() {
                let w = worker.clone();
                let handle = op.monitor(move |op| watch(op, w));
                *self.monitor.borrow_mut() = Some(handle);
            }
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        let worker = self.worker();
        Box::pin(async move {
            match rpc {
                "battery_get_status" => {
                    let status = op.blocking(move |op| Ok(worker.status(op))).await?;
                    let error = status
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if error.is_empty() {
                        Ok(ok(Some(status)))
                    } else {
                        Ok(fail(error, Some(status)))
                    }
                }
                "battery_set_enabled" => {
                    let arg = args.into_iter().next();
                    run_change(&op, worker, move |w, op| w.set_enabled(op, arg.as_ref())).await
                }
                GIVE_BACK => {
                    let why = args.first().and_then(Value::as_str).unwrap_or_default();
                    let why = why.to_owned();
                    run_change(&op, worker, move |w, op| w.give_back(op, &why)).await
                }
                "battery_release_control" => {
                    run_change(&op, worker, |w, op| w.release(op, false)).await
                }
                "battery_reset_charging_mode" => {
                    run_change(&op, worker, |w, op| w.reset_charging_mode(op)).await
                }
                _ => Err(Error::refusal(format!("Unknown battery call: {rpc}"))),
            }
        })
    }

    fn unload(&self, _op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            let handle = self.monitor.borrow_mut().take();
            if let Some(handle) = handle {
                handle.stop().await;
            }
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).running = false;
            Ok(())
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            self.unload(op.clone()).await?;
            let w = worker.clone();
            if let Err(exc) = op.blocking(move |op| w.release(op, true)).await {
                worker.lock().error = shown(&exc);
                op.event("restore_failed")
                    .warning()
                    .with(Key::Stage, "uninstall")
                    .with(Key::Reason, "operation_unconfirmed")
                    .with(Key::Pending, true)
                    .with(Key::Restored, false)
                    .log();
            }
            Ok(())
        })
    }

    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let answer = run_change(&op, worker, |w, op| w.release(op, false)).await?;
            require_ok(&answer)
        })
    }

    fn resume(&self, op: Op) -> Fut<'_, Map<String, Value>> {
        let worker = self.worker();
        Box::pin(async move {
            op.blocking(move |op| {
                let store = worker.store(&op.env);
                let state = match worker.unsaved() {
                    Some(state) => state.to_json(),
                    None => store.get("state")?.unwrap_or_default(),
                };
                let managed = state
                    .get("managed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let enabled = state
                    .get("requested_enabled")
                    .cloned()
                    .unwrap_or(Value::Null);
                let mut out = Map::new();
                out.insert("managed".into(), json!(managed));
                out.insert("enabled".into(), enabled);
                Ok(out)
            })
            .await
        })
    }

    fn restore(&self, op: Op, resume: Map<String, Value>) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            if resume.get("managed") == Some(&Value::Bool(true))
                && let Some(Value::Bool(enabled)) = resume.get("enabled")
            {
                let enabled = *enabled;
                let answer = run_change(&op, worker, move |w, op| {
                    w.set_enabled(op, Some(&json!(enabled)))
                })
                .await?;
                require_ok(&answer)?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
