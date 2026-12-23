// SPDX-License-Identifier: GPL-3.0-or-later AND MIT
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Portions copyright (c) 2026 piyush-tyagi-13 and M4ttiA, MIT - see LICENSE.MIT

//! Vibration strength and mode, touchpad feedback, per-game profiles, and force-feedback test.
//!
//! Go 2 and Go 1 (on the 2025 controller firmware) use `hid-lenovo-go` sysfs attributes with
//! `settled_read` verification; Go S (beta) sends allowlisted 64-byte raw output reports over
//! `hidraw` only for settings the user changed here.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dk::rpc::{fail, ok};
use dk::{Error, Map, Value, json};
use tokio::time::Instant;

use crate::core::active_app::{DEFAULT_APP, app_id, reported, scan};
use crate::core::device::processes;
use crate::core::root::read_text;
#[cfg(any(target_os = "linux", test))]
use crate::core::uevent::Uevent;
use crate::core::work::{PAUSED, STOPPED};
use crate::core::{
    Console, Device, Env, Fut, Module, Monitor, Op, ResumeWatch, Root, Store, settled_read,
    settled_read_past_errors,
};
use crate::diag::{Key, shown};

const LEVEL_NAMES: [&str; 4] = ["off", "low", "medium", "high"];
const RUMBLE_MODES: [&str; 5] = ["fps", "racing", "standard", "spg", "rpg"];
const MAX_GAME_PROFILES: usize = 512;
const MAX_NAME_LENGTH: usize = 128;

const NOT_CONNECTED: &str =
    "Controller not connected. The change is saved and applies when it connects.";
const NOT_CONFIRMED: &str = "The change wasn't confirmed. Check the current value.";
const NO_ANSWER: &str = "The controllers don't answer. Press a button on either one to wake it.";

const REAPPLY_WAIT: Duration = Duration::from_secs(12);
const REAPPLY_STEP: Duration = Duration::from_millis(500);
const DRIFT_INTERVAL: Duration = Duration::from_secs(30);
const DRIFT_MAX_INTERVAL: Duration = Duration::from_secs(300);
const RESUME_CHECK: Duration = Duration::from_secs(5);

const PKEY_LEVEL: &str = "level";
const PKEY_MODE: &str = "mode";
const PKEY_TP_INT: &str = "touchpadIntensity";
const PKEY_TP_EN: &str = "touchpadEnabled";
const PKEYS: [&str; 4] = [PKEY_LEVEL, PKEY_MODE, PKEY_TP_INT, PKEY_TP_EN];

const SETTINGS_KEY_GAME_PROFILES: &str = "game_profiles";
const SETTINGS_KEY_BASELINE: &str = "baseline";
const SETTINGS_KEY_GO_S_SET: &str = "go_s_set";
/// What was chosen in each profile before the pads were first read.
const SETTINGS_KEY_CHOSEN: &str = "chosen";

const SIGNATURE_ATTR: &str = "rumble_intensity";
const PROFILE_ATTRS: [&str; 5] = [
    "rumble_intensity",
    "left_handle/rumble_mode",
    "right_handle/rumble_mode",
    "touchpad/vibration_intensity",
    "touchpad/vibration_enabled",
];

/// The attributes the driver asks each pad for on its own: one that sleeps holds up only its own.
const PAD_ATTRS: [&str; 2] = ["left_handle/rumble_mode", "right_handle/rumble_mode"];
/// What hid-lenovo-go says for a pad that has not answered yet.
const UNKNOWN: &str = "unknown";
const ETIMEDOUT: i32 = 110;

const GO_S_LED_REL: &str = "sys/class/leds/go_s:rgb:joystick_rings";
const GO_S_DRIVER: &str = "hid-lenovo-go-s";
const GO_S_DRIVERS_REL: &str = "sys/bus/hid/drivers/hid-lenovo-go-s";
const GO_S_HID_IDS: [(&str, &str); 2] = [("1a86", "e310"), ("1a86", "e311")];
const GO_S_USAGE_PAGE: [u8; 3] = [0x06, 0xA0, 0xFF];
const GO_S_FRAME_SIZE: usize = 64;
const GO_S_SETTINGS: [&str; 2] = [PKEY_LEVEL, PKEY_TP_EN];
const GO_S_SETTLE: Duration = Duration::from_secs(2);
const GO_S_GAP: Duration = Duration::from_millis(20);

// ---------------------------------------------------------------------------
// Pure data & coercion (vector-tested against 2.5.0)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Profile {
    pub level: i64,
    pub mode: i64,
    pub tp_intensity: i64,
    pub tp_enabled: bool,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            level: 2,
            mode: 0,
            tp_intensity: 2,
            tp_enabled: true,
        }
    }
}

impl Profile {
    /// What the pads had before the first write; a value the driver does not list becomes the default.
    fn from_pad(caps: &Caps, held: &Map<String, Value>) -> Self {
        let at = |names: &[String], attr: &str, default: i64| {
            let found = names
                .iter()
                .position(|name| held.get(attr) == Some(&json!(name)));
            found.map_or(default, |at| at as i64)
        };
        let def = Self::default();
        Self {
            level: at(&caps.intensity, "rumble_intensity", def.level),
            mode: match held.contains_key(PAD_ATTRS[0]) {
                true => at(&caps.mode, PAD_ATTRS[0], def.mode),
                false => at(&caps.mode, PAD_ATTRS[1], def.mode), // only this pad answered
            },
            tp_intensity: at(
                &caps.tp_intensity,
                "touchpad/vibration_intensity",
                def.tp_intensity,
            ),
            tp_enabled: coerce_bool(held.get("touchpad/vibration_enabled"), def.tp_enabled),
        }
    }

    pub(crate) fn coerce(raw: Option<&Value>) -> Self {
        let empty = Map::new();
        let obj = raw.and_then(Value::as_object).unwrap_or(&empty);
        let def = Self::default();
        Self {
            level: coerce_int(obj.get(PKEY_LEVEL), def.level, 0, Some(3)),
            mode: coerce_int(obj.get(PKEY_MODE), def.mode, 0, None),
            tp_intensity: coerce_int(obj.get(PKEY_TP_INT), def.tp_intensity, 0, Some(3)),
            tp_enabled: coerce_bool(obj.get(PKEY_TP_EN), def.tp_enabled),
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            PKEY_LEVEL: self.level,
            PKEY_MODE: self.mode,
            PKEY_TP_INT: self.tp_intensity,
            PKEY_TP_EN: self.tp_enabled,
        })
    }

    fn set_field(&mut self, field: &str, value: &Value) {
        match field {
            PKEY_LEVEL => {
                if let Some(n) = value.as_i64() {
                    self.level = n.clamp(0, 3);
                }
            }
            PKEY_MODE => {
                if let Some(n) = value.as_i64() {
                    self.mode = n.max(0);
                }
            }
            PKEY_TP_INT => {
                if let Some(n) = value.as_i64() {
                    self.tp_intensity = n.clamp(0, 3);
                }
            }
            PKEY_TP_EN => {
                if let Some(b) = value.as_bool() {
                    self.tp_enabled = b;
                }
            }
            _ => {}
        }
    }

    fn field_value(&self, field: &str) -> Value {
        match field {
            PKEY_LEVEL => json!(self.level),
            PKEY_MODE => json!(self.mode),
            PKEY_TP_INT => json!(self.tp_intensity),
            PKEY_TP_EN => json!(self.tp_enabled),
            _ => Value::Null,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProfileEntry {
    overwrite: bool,
    settings: Profile,
    name: Option<String>,
}

impl ProfileEntry {
    fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("overwrite".into(), json!(self.overwrite));
        obj.insert("settings".into(), self.settings.to_json());
        if let Some(name) = &self.name {
            obj.insert("name".into(), json!(name));
        }
        Value::Object(obj)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Caps {
    pub intensity: Vec<String>,
    pub mode: Vec<String>,
    pub tp_intensity: Vec<String>,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            intensity: LEVEL_NAMES.iter().map(|s| (*s).to_owned()).collect(),
            mode: RUMBLE_MODES.iter().map(|s| (*s).to_owned()).collect(),
            tp_intensity: LEVEL_NAMES.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

impl Caps {
    fn to_json(&self) -> Value {
        json!({
            "intensity": self.intensity,
            "mode": self.mode,
            "tp_intensity": self.tp_intensity,
        })
    }
}

pub(crate) fn coerce_int(value: Option<&Value>, default: i64, low: i64, high: Option<i64>) -> i64 {
    let Some(v) = value else {
        return default;
    };
    let parsed = match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    let Some(n) = parsed else {
        return default;
    };
    let clamped = n.max(low);
    match high {
        Some(hi) => clamped.min(hi),
        None => clamped,
    }
}

pub(crate) fn coerce_bool(value: Option<&Value>, default: bool) -> bool {
    let Some(v) = value else {
        return default;
    };
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) if n.as_i64() == Some(0) => false,
        Value::Number(n) if n.as_i64() == Some(1) => true,
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

pub(crate) fn enum_at(values: &[String], index: i64) -> &str {
    let clamped = index.clamp(0, (values.len().saturating_sub(1)) as i64) as usize;
    values[clamped].as_str()
}

pub(crate) fn device_ids(sys_path: &Path) -> Option<(String, String)> {
    let name = sys_path.file_name()?.to_str()?;
    let mut parts = name.split(':');
    let bus = parts.next()?;
    let vendor = parts.next()?;
    let rest = parts.next()?;
    let product = rest.get(..4)?;
    if bus.is_empty()
        || !bus.bytes().all(|b| b.is_ascii_hexdigit())
        || vendor.len() != 4
        || !vendor.bytes().all(|b| b.is_ascii_hexdigit())
        || !product.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some((vendor.to_ascii_lowercase(), product.to_ascii_lowercase()))
}

pub(crate) fn profile_targets(caps: &Caps, profile: &Profile) -> [(&'static str, String); 5] {
    let mode = enum_at(&caps.mode, profile.mode).to_owned();
    [
        (
            "rumble_intensity",
            enum_at(&caps.intensity, profile.level).to_owned(),
        ),
        ("left_handle/rumble_mode", mode.clone()),
        ("right_handle/rumble_mode", mode),
        (
            "touchpad/vibration_intensity",
            enum_at(&caps.tp_intensity, profile.tp_intensity).to_owned(),
        ),
        (
            "touchpad/vibration_enabled",
            if profile.tp_enabled { "true" } else { "false" }.to_owned(),
        ),
    ]
}

/// Allowlisted 64-byte raw output report for Legion Go S; anything else is rejected before sending.
pub(crate) fn go_s_frame(setting: &str, value: i64) -> Result<[u8; GO_S_FRAME_SIZE], Error> {
    let sub = match setting {
        "strength" if (0..=3).contains(&value) => 0x01u8,
        "touchpad" if (0..=1).contains(&value) => 0x03u8,
        _ => {
            return Err(Error::other(format!(
                "Not a Go S vibration frame: {setting}={value}"
            )));
        }
    };
    let mut frame = [0u8; GO_S_FRAME_SIZE];
    frame[0] = 0x08;
    frame[1] = sub;
    frame[2] = value as u8;
    Ok(frame)
}

fn resolve_app_id(profiles: &BTreeMap<String, ProfileEntry>, running: &str) -> String {
    if running != DEFAULT_APP && profiles.get(running).is_some_and(|entry| entry.overwrite) {
        return running.to_owned();
    }
    DEFAULT_APP.to_owned()
}

// ---------------------------------------------------------------------------
// Hardware seam (real sysfs / hidraw / evdev, replaceable in tests)
// ---------------------------------------------------------------------------

trait VibeHw: Send + Sync {
    fn discover_go2(&self, root: &Root) -> Option<(PathBuf, &'static str)>;
    fn discover_go_s(&self, root: &Root) -> Option<PathBuf>;
    fn attr_exists(&self, path: &Path) -> bool;
    fn read_attr(&self, path: &Path) -> Result<String, Error>;
    fn write_attr(&self, path: &Path, value: &str) -> Result<(), Error>;
    fn go_s_hidraw(&self, root: &Root, hid: &Path) -> Option<(PathBuf, String)>;
    fn go_s_send(
        &self,
        node: &Path,
        dev_num: &str,
        frame: &[u8; GO_S_FRAME_SIZE],
    ) -> Result<bool, Error>;
    fn hhd_running(&self, root: &Root) -> bool;
    fn find_ff_device(&self, root: &Root, want: &(String, String)) -> Option<PathBuf>;
    fn ff_matches(&self, root: &Root, node: &Path, want: &(String, String)) -> bool {
        let Some(base) = node.file_name().and_then(|s| s.to_str()) else {
            return false;
        };
        let vendor = read_text(
            &root.path(&format!("sys/class/input/{base}/device/id/vendor")),
            32,
        )
        .ok()
        .map(|s| s.to_ascii_lowercase());
        let product = read_text(
            &root.path(&format!("sys/class/input/{base}/device/id/product")),
            32,
        )
        .ok()
        .map(|s| s.to_ascii_lowercase());
        vendor.as_deref() == Some(want.0.as_str()) && product.as_deref() == Some(want.1.as_str())
    }
    fn play_rumble(
        &self,
        node: &Path,
        want: &(String, String),
        duration_ms: u16,
        magnitude: u16,
    ) -> Result<(), Error>;
}

struct RealHw;

impl RealHw {
    /// The lowest numbered event node with these ids and rumble; only nodes with the ids are opened.
    fn first_ff_device(
        &self,
        root: &Root,
        want: &(String, String),
        has_rumble: impl Fn(&Path) -> bool,
    ) -> Option<PathBuf> {
        let mut nodes: Vec<(u64, PathBuf)> = std::fs::read_dir(root.path("dev/input"))
            .ok()?
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let num = name.strip_prefix("event")?.parse::<u64>().ok()?;
                Some((num, e.path()))
            })
            .collect();
        nodes.sort_by_key(|(num, _)| *num);
        let mut nodes = nodes.into_iter().map(|(_, node)| node);
        nodes.find(|node| self.ff_matches(root, node, want) && has_rumble(node))
    }
}

impl VibeHw for RealHw {
    fn discover_go2(&self, root: &Root) -> Option<(PathBuf, &'static str)> {
        // Resolved to /sys/devices/...: the path the kernel's events name the pad by.
        let found = std::fs::read_dir(root.path("sys/bus/hid/devices"))
            .ok()?
            .flatten()
            .filter_map(|dev| std::fs::canonicalize(dev.path()).ok())
            .filter(|dev| dev.join(SIGNATURE_ATTR).exists())
            .min()?;
        // The panel shows the method; 2.5.0 called this same search "pyudev".
        Some((found, "pyudev"))
    }

    fn discover_go_s(&self, root: &Root) -> Option<PathBuf> {
        let led = root.path(GO_S_LED_REL);
        if std::fs::symlink_metadata(&led).is_err() {
            return None;
        }
        let real = std::fs::canonicalize(&led).ok()?;
        let sys_devices = std::fs::canonicalize(root.path("sys/devices")).ok()?;
        if !real.starts_with(&sys_devices) {
            return None;
        }
        let hid = real
            .ancestors()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some("leds"))
            .and_then(Path::parent)?
            .to_path_buf();
        let ids = device_ids(&hid)?;
        if !GO_S_HID_IDS.iter().any(|&(v, p)| ids.0 == v && ids.1 == p) {
            return None;
        }
        let drv = std::fs::canonicalize(hid.join("driver"))
            .ok()?
            .file_name()?
            .to_string_lossy()
            .into_owned();
        if drv != GO_S_DRIVER {
            return None;
        }
        if !hid.join("touchpad/linux_mode").is_file() {
            return None;
        }
        let desc = std::fs::read(hid.join("report_descriptor")).ok()?;
        let slice = &desc[..desc.len().min(4096)];
        if !slice
            .windows(GO_S_USAGE_PAGE.len())
            .any(|w| w == GO_S_USAGE_PAGE)
        {
            return None;
        }
        Some(hid)
    }

    fn attr_exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn read_attr(&self, path: &Path) -> Result<String, Error> {
        read_text(path, 512)
    }

    fn write_attr(&self, path: &Path, value: &str) -> Result<(), Error> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).truncate(true);
        let mut file = opts.open(path)?;
        file.write_all(format!("{value}\n").as_bytes())?;
        Ok(())
    }

    fn go_s_hidraw(&self, root: &Root, hid: &Path) -> Option<(PathBuf, String)> {
        let entries: Vec<String> = std::fs::read_dir(hid.join("hidraw"))
            .ok()?
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        if entries.len() != 1 {
            return None;
        }
        let name = &entries[0];
        let rest = name.strip_prefix("hidraw")?;
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let dev_num = read_text(&hid.join("hidraw").join(name).join("dev"), 16).ok()?;
        let (maj, min) = dev_num.split_once(':')?;
        if maj.is_empty()
            || min.is_empty()
            || !maj.bytes().all(|b| b.is_ascii_digit())
            || !min.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        Some((root.path(&format!("dev/{name}")), dev_num))
    }

    fn go_s_send(
        &self,
        node: &Path,
        dev_num: &str,
        frame: &[u8; GO_S_FRAME_SIZE],
    ) -> Result<bool, Error> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).custom_flags(
                nix::fcntl::OFlag::O_NONBLOCK.bits()
                    | nix::fcntl::OFlag::O_CLOEXEC.bits()
                    | nix::fcntl::OFlag::O_NOFOLLOW.bits(),
            );
            let mut file = opts.open(node)?;
            let meta = file.metadata()?;
            if !meta.file_type().is_char_device() {
                return Ok(false);
            }
            let rdev = meta.rdev();
            let actual = format!(
                "{}:{}",
                nix::sys::stat::major(rdev),
                nix::sys::stat::minor(rdev)
            );
            if actual != dev_num {
                return Ok(false);
            }
            if file.write(frame)? != GO_S_FRAME_SIZE {
                return Ok(false);
            }
            std::thread::sleep(GO_S_GAP);
            Ok(true)
        }
        #[cfg(not(unix))]
        {
            let _ = (node, dev_num, frame);
            Ok(false)
        }
    }

    fn hhd_running(&self, root: &Root) -> bool {
        processes(root).any(|dir| read_text(&dir.join("comm"), 32).is_ok_and(|c| c == "hhd"))
    }

    fn find_ff_device(&self, root: &Root, want: &(String, String)) -> Option<PathBuf> {
        self.first_ff_device(root, want, |node| {
            legion_sys::evdev_has_rumble(node).unwrap_or(false)
        })
    }

    fn play_rumble(
        &self,
        node: &Path,
        want: &(String, String),
        duration_ms: u16,
        magnitude: u16,
    ) -> Result<(), Error> {
        let vendor = u16::from_str_radix(&want.0, 16)
            .map_err(|_| Error::refusal("Invalid controller vendor id."))?;
        let product = u16::from_str_radix(&want.1, 16)
            .map_err(|_| Error::refusal("Invalid controller product id."))?;
        legion_sys::evdev_play_rumble(node, vendor, product, duration_ms, magnitude)
            .map_err(Error::from)
    }
}

// ---------------------------------------------------------------------------
// Module state & worker
// ---------------------------------------------------------------------------

struct Inner {
    store: Option<Store>,
    setup_error: Option<String>,
    migration_error: Option<String>,
    device_path: Option<PathBuf>,
    discovery_method: Option<String>,
    caps_cache: HashMap<PathBuf, Caps>,
    attr_cache: HashMap<(PathBuf, String), String>,
    last_applied_values: Option<Profile>,
    ff_node: Option<PathBuf>,
    go_s_seen: Option<(PathBuf, Duration)>,
    active_app_id: String,
    active_app_ts: Option<Duration>,
    drift_interval: Duration,
    /// Go S: what the controller should have did not all reach it; only then does the periodic check send.
    go_s_unsent: bool,
    is_go_s: Option<bool>,
}

impl Inner {
    fn new() -> Self {
        Self {
            store: None,
            setup_error: None,
            migration_error: None,
            device_path: None,
            discovery_method: None,
            caps_cache: HashMap::new(),
            attr_cache: HashMap::new(),
            last_applied_values: None,
            ff_node: None,
            go_s_seen: None,
            active_app_id: DEFAULT_APP.to_owned(),
            active_app_ts: None,
            drift_interval: DRIFT_INTERVAL,
            go_s_unsent: false,
            is_go_s: None,
        }
    }

    fn store(&mut self, env: &Env) -> Store {
        let reopen = self.store.as_ref().is_none_or(|s| s.lost().is_some());
        if reopen {
            self.store = Some(Store::open(&env.diag, &env.settings, "vibration_settings"));
        }
        self.store.as_ref().unwrap().clone()
    }

    fn is_go_s(&mut self, root: &Root) -> bool {
        *self
            .is_go_s
            .get_or_insert_with(|| Device::detect(root).console == Some(Console::GoS))
    }

    fn forget_device(&mut self) {
        if let Some(p) = self.device_path.take() {
            self.attr_cache.retain(|(path, _), _| path != &p);
            self.caps_cache.remove(&p);
        }
        self.discovery_method = None;
        self.last_applied_values = None;
        self.ff_node = None;
        self.go_s_seen = None;
    }
}

/// Vibration module.
pub struct Vibration {
    inner: Arc<Mutex<Inner>>,
    hw: Arc<dyn VibeHw>,
    settings_lock: Arc<Mutex<()>>,
    apply_lock: Arc<Mutex<()>>,
    ff_busy: Arc<AtomicBool>,
    monitors: RefCell<Vec<Monitor>>,
}

impl Vibration {
    /// Create the module.
    pub fn new(_env: &Env) -> Self {
        Self::with_hw(Arc::new(RealHw))
    }

    fn with_hw(hw: Arc<dyn VibeHw>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new())),
            hw,
            settings_lock: Arc::new(Mutex::new(())),
            apply_lock: Arc::new(Mutex::new(())),
            ff_busy: Arc::new(AtomicBool::new(false)),
            monitors: RefCell::new(Vec::new()),
        }
    }

    fn worker(&self) -> Worker {
        Worker {
            inner: self.inner.clone(),
            hw: self.hw.clone(),
            settings_lock: self.settings_lock.clone(),
            apply_lock: self.apply_lock.clone(),
        }
    }
}

/// The pads whose own value is still to be read; nothing was written to them.
fn unread_pads(baseline: Option<&Value>) -> Vec<&'static str> {
    let read = baseline.and_then(Value::as_object);
    let read = read.filter(|read| read.contains_key(SIGNATURE_ATTR));
    PAD_ATTRS
        .into_iter()
        .filter(|attr| read.is_some_and(|read| !read.contains_key(*attr)))
        .collect()
}

/// No vibration setting was ever saved here.
fn nothing_chosen(store: &Store) -> Result<bool, Error> {
    let saved = store.get(SETTINGS_KEY_GAME_PROFILES)?;
    Ok(saved.is_none_or(|saved| saved.is_null()))
}

#[derive(Clone)]
struct Worker {
    inner: Arc<Mutex<Inner>>,
    hw: Arc<dyn VibeHw>,
    settings_lock: Arc<Mutex<()>>,
    apply_lock: Arc<Mutex<()>>,
}

impl Worker {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn settings_guard(&self) -> MutexGuard<'_, ()> {
        self.settings_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_go_s(&self, root: &Root) -> bool {
        self.lock().is_go_s(root)
    }

    fn valid_store(&self, env: &Env) -> Result<Store, Error> {
        let store = self.lock().store(env);
        if let Some(lost) = store.lost() {
            return Err(Error::new(
                "CorruptSettings",
                format!(
                    "Vibration settings recovery failed; saved controller controls were left untouched. {lost}"
                ),
            )
            .into_refusal());
        }
        Ok(store)
    }

    fn migrate(&self, env: &Env) -> Result<(), Error> {
        let store = self.valid_store(env)?;
        if store.get(SETTINGS_KEY_BASELINE)?.is_none() {
            let fresh = store.all()?.is_empty();
            let baseline = if fresh {
                json!({"pending": true})
            } else {
                json!({})
            };
            store.set(SETTINGS_KEY_BASELINE, baseline)?;
            store.commit()?;
        }
        Ok(())
    }

    /// On a new installation whose pads were never read: what was chosen in each profile since. The rest of the profiles
    /// only stands in for what the pads have.
    fn waiting(&self, env: &Env) -> Result<Option<Map<String, Value>>, Error> {
        let store = self.valid_store(env)?;
        if self.is_go_s(&env.root)
            || store.get(SETTINGS_KEY_BASELINE)? != Some(json!({"pending": true}))
        {
            return Ok(None);
        }
        let chosen = store.get(SETTINGS_KEY_CHOSEN)?;
        let chosen = chosen.and_then(|chosen| chosen.as_object().cloned());
        Ok(match nothing_chosen(&store)? {
            true => Some(chosen.unwrap_or_default()),
            false => chosen,
        })
    }

    /// Keep that these fields of a profile were chosen, while the pads are waited for. Saved with the profiles.
    fn choose(&self, env: &Env, profile: &str, fields: &[&str]) -> Result<(), Error> {
        let Some(mut chosen) = self.waiting(env)? else {
            return Ok(());
        };
        let before = chosen.get(profile).cloned().unwrap_or_default();
        let all = PKEYS.iter().filter(|key| {
            fields.contains(key) || before.as_array().is_some_and(|b| b.contains(&json!(key)))
        });
        chosen.insert(profile.into(), all.copied().collect());
        self.valid_store(env)?.set(SETTINGS_KEY_CHOSEN, chosen)
    }

    /// Before a change on a new installation: what the pads have comes first, so that the change adds to it. `true`
    /// when they are connected and do not answer.
    fn asleep(&self, op: &Op) -> Result<bool, Error> {
        if self.waiting(&op.env)?.is_none() {
            return Ok(false);
        }
        let Some(p) = self.get_device_path(&op.env.root) else {
            return Ok(false);
        };
        let _apply = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        Ok(!self.capture_baseline(op, &p)?)
    }

    fn load_profiles(&self, env: &Env) -> Result<BTreeMap<String, ProfileEntry>, Error> {
        let store = self.valid_store(env)?;
        let raw = store.get(SETTINGS_KEY_GAME_PROFILES)?;
        let mut profiles = BTreeMap::new();
        if let Some(obj) = raw.and_then(|v| v.as_object().cloned()) {
            for (raw_id, raw_entry) in obj {
                let Some(id) = app_id(&json!(raw_id)) else {
                    continue;
                };
                let Some(entry_obj) = raw_entry.as_object() else {
                    continue;
                };
                let overwrite = if id == DEFAULT_APP {
                    false
                } else {
                    coerce_bool(entry_obj.get("overwrite"), false)
                };
                let settings = Profile::coerce(entry_obj.get("settings"));
                let name = entry_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|s| s.chars().take(MAX_NAME_LENGTH).collect());
                profiles.insert(
                    id,
                    ProfileEntry {
                        overwrite,
                        settings,
                        name,
                    },
                );
            }
        }
        profiles
            .entry(DEFAULT_APP.to_owned())
            .or_insert_with(|| ProfileEntry {
                overwrite: false,
                settings: Profile::default(),
                name: None,
            });
        Ok(profiles)
    }

    fn save_profiles(
        &self,
        env: &Env,
        profiles: &BTreeMap<String, ProfileEntry>,
    ) -> Result<(), Error> {
        let store = self.valid_store(env)?;
        let mut obj = Map::new();
        for (id, entry) in profiles {
            obj.insert(id.clone(), entry.to_json());
        }
        store.set(SETTINGS_KEY_GAME_PROFILES, Value::Object(obj))?;
        store.commit()
    }

    fn running_app_id(&self, env: &Env) -> String {
        let (app, at) = {
            let inner = self.lock();
            (inner.active_app_id.clone(), inner.active_app_ts)
        };
        if let Some(rep) = reported(&app, at, env.clock.now()) {
            return if rep.is_empty() {
                DEFAULT_APP.to_owned()
            } else {
                rep
            };
        }
        let scanned = scan(&env.root);
        if scanned.is_empty() {
            DEFAULT_APP.to_owned()
        } else {
            scanned
        }
    }

    fn active_values(&self, env: &Env) -> Result<Profile, Error> {
        let profiles = self.load_profiles(env)?;
        let running = self.running_app_id(env);
        let pid = resolve_app_id(&profiles, &running);
        Ok(profiles
            .get(&pid)
            .map(|e| e.settings.clone())
            .unwrap_or_default())
    }

    fn go_s_set(&self, env: &Env) -> Result<Vec<String>, Error> {
        if !self.is_go_s(&env.root) {
            return Ok(GO_S_SETTINGS.iter().map(|s| (*s).to_owned()).collect());
        }
        let store = self.valid_store(env)?;
        let stored = store.get(SETTINGS_KEY_GO_S_SET)?;
        let list = stored
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        Ok(GO_S_SETTINGS
            .iter()
            .filter(|k| list.iter().any(|v| v.as_str() == Some(**k)))
            .map(|s| (*s).to_owned())
            .collect())
    }

    fn go_s_remember(&self, env: &Env, fields: &[&str]) -> Result<(), Error> {
        if !self.is_go_s(&env.root) {
            return Ok(());
        }
        let stored = self.go_s_set(env)?;
        if fields.iter().all(|f| stored.iter().any(|s| s == f)) {
            return Ok(());
        }
        let merged: Vec<String> = GO_S_SETTINGS
            .iter()
            .filter(|k| stored.iter().any(|s| s == *k) || fields.contains(k))
            .map(|s| (*s).to_owned())
            .collect();
        let store = self.valid_store(env)?;
        store.set(SETTINGS_KEY_GO_S_SET, json!(merged))?;
        store.commit()
    }

    fn profile_context(&self, env: &Env) -> Result<(BTreeMap<String, ProfileEntry>, Value), Error> {
        let profiles = self.load_profiles(env)?;
        let running = self.running_app_id(env);
        let profile_id = resolve_app_id(&profiles, &running);
        let values = profiles
            .get(&profile_id)
            .map(|e| e.settings.clone())
            .unwrap_or_default();
        let configured = !self.go_s_set(env)?.is_empty();
        let payload = json!({
            "configured": configured,
            "settings": values.to_json(),
            "app_id": running,
            "profile_id": profile_id,
            "overwrite": profile_id != DEFAULT_APP,
        });
        Ok((profiles, payload))
    }

    fn get_device_path(&self, root: &Root) -> Option<PathBuf> {
        if self.is_go_s(root) {
            let found = self.hw.discover_go_s(root);
            let mut inner = self.lock();
            inner.device_path = found.clone();
            inner.discovery_method = found.as_ref().map(|_| "led".to_owned());
            return found;
        }
        {
            let mut inner = self.lock();
            if let Some(p) = &inner.device_path {
                if self.hw.attr_exists(&p.join(SIGNATURE_ATTR)) {
                    return Some(p.clone());
                }
                inner.forget_device();
            }
        }
        let discovered = self.hw.discover_go2(root);
        let mut inner = self.lock();
        if let Some((path, method)) = discovered {
            inner.device_path = Some(path.clone());
            inner.discovery_method = Some(method.to_owned());
            Some(path)
        } else {
            inner.device_path = None;
            inner.discovery_method = None;
            None
        }
    }

    fn device_status(&self, root: &Root) -> Value {
        let path = self.get_device_path(root);
        let ids = path.as_ref().and_then(|p| device_ids(p));
        let method = self.lock().discovery_method.clone().unwrap_or_default();
        json!({
            "found": path.is_some(),
            "paths": path.as_ref().map(|p| vec![p.to_string_lossy().into_owned()]).unwrap_or_default(),
            "method": method,
            "ids": ids.map(|(v, p)| format!("{v}:{p}")).unwrap_or_default(),
        })
    }

    fn read_enum(&self, sys_path: &Path, rel: &str, fallback: &[&str]) -> Vec<String> {
        let index_path = sys_path.join(format!("{rel}_index"));
        if let Ok(raw) = self.hw.read_attr(&index_path) {
            let values: Vec<String> = raw.split_whitespace().map(ToOwned::to_owned).collect();
            if !values.is_empty() {
                return values;
            }
        }
        fallback.iter().map(|s| (*s).to_owned()).collect()
    }

    fn capabilities(&self, sys_path: &Path) -> Caps {
        if let Some(caps) = self.lock().caps_cache.get(sys_path).cloned() {
            return caps;
        }
        let caps = Caps {
            intensity: self.read_enum(sys_path, "rumble_intensity", &LEVEL_NAMES),
            mode: self.read_enum(sys_path, "left_handle/rumble_mode", &RUMBLE_MODES),
            tp_intensity: self.read_enum(sys_path, "touchpad/vibration_intensity", &LEVEL_NAMES),
        };
        self.lock()
            .caps_cache
            .insert(sys_path.to_path_buf(), caps.clone());
        caps
    }

    fn write_attr(
        &self,
        op: &Op,
        sys_path: &Path,
        rel: &str,
        value: &str,
        force: bool,
        verify: bool,
    ) -> bool {
        let Ok(_held) = op.controller() else {
            return false;
        };
        let key = (sys_path.to_path_buf(), rel.to_owned());
        let path = sys_path.join(rel);
        let read = || self.hw.read_attr(&path);

        if verify {
            let current = settled_read(op, read).ok().flatten();
            if current.as_deref() == Some(value) {
                self.lock().attr_cache.insert(key, value.to_owned());
                return true;
            }
            if current.is_none() {
                return false;
            }
        } else if !force
            && self.lock().attr_cache.get(&key).map(String::as_str) == Some(value)
            && (read().ok().as_deref() == Some(value)
                || settled_read(op, read).ok().flatten().as_deref() == Some(value))
        {
            return true;
        }

        let res: Result<(), Error> = (|| {
            // hid-lenovo-go can report a timeout for a value the pad took, so the reads decide.
            let timeout = match self.hw.write_attr(&path, value) {
                Ok(()) => None,
                Err(error) if error.errno() == Some(ETIMEDOUT) => Some(error),
                Err(error) => return Err(error),
            };
            match settled_read_past_errors(op, read) {
                Ok(Some(actual)) if actual == value => Ok(()),
                other => Err(timeout.or(other.err()).unwrap_or_else(|| {
                    Error::os(None, "The controller did not confirm the requested value")
                })),
            }
        })();
        match res {
            Ok(()) => {
                self.lock().attr_cache.insert(key, value.to_owned());
                true
            }
            Err(exc) => {
                self.lock().attr_cache.remove(&key);
                op.event("attribute_write")
                    .failure()
                    .error(&exc)
                    .with(Key::Attribute, rel)
                    .with(Key::Outcome, "failed")
                    .repeat()
                    .log();
                false
            }
        }
    }

    /// Capture the driver's pre-plugin values using `settled_read`.
    /// Returns `Ok(true)` if baseline is already captured or captured now; `Ok(false)` if an
    /// attribute failed to settle, leaving `{"pending": true}` intact so no write proceeds yet.
    /// One pad is enough: the value of the other is added when it answers ([`unread_pads`]).
    fn capture_baseline(&self, op: &Op, sys_path: &Path) -> Result<bool, Error> {
        let store = self.valid_store(&op.env)?;
        let own = |attr: &str| {
            let path = sys_path.join(attr);
            let value = settled_read(op, || self.hw.read_attr(&path)).ok().flatten();
            value.filter(|value| value != UNKNOWN)
        };
        let saved = store.get(SETTINGS_KEY_BASELINE)?;
        if saved != Some(json!({"pending": true})) {
            let unread = unread_pads(saved.as_ref());
            let Some(mut read) = saved.and_then(|saved| saved.as_object().cloned()) else {
                return Ok(true);
            };
            let known = read.len();
            if !unread.is_empty() {
                let _held = op.controller()?;
                for attr in unread {
                    if let Some(value) = own(attr) {
                        read.insert(attr.to_owned(), json!(value));
                    }
                }
            }
            if read.len() > known {
                store.set(SETTINGS_KEY_BASELINE, Value::Object(read))?;
                store.commit()?;
            }
            return Ok(true);
        }
        let mut values = Map::new();
        {
            let _held = op.controller()?;
            for attr in PROFILE_ATTRS {
                match own(attr) {
                    Some(value) => drop(values.insert(attr.to_owned(), json!(value))),
                    None if PAD_ATTRS.contains(&attr) => {}
                    None => return Ok(false),
                }
            }
        }
        if !PAD_ATTRS.iter().any(|attr| values.contains_key(*attr)) {
            return Ok(false);
        }
        // A new installation goes on with what the pads have; a choice that is already saved stays.
        let adopted = match self.waiting(&op.env)? {
            Some(chosen) => {
                let own = Profile::from_pad(&self.capabilities(sys_path), &values);
                let mut profiles = self.load_profiles(&op.env)?;
                for (app, entry) in &mut profiles {
                    let kept = chosen.get(app).and_then(Value::as_array);
                    for key in PKEYS {
                        if !kept.is_some_and(|kept| kept.contains(&json!(key))) {
                            entry.settings.set_field(key, &own.field_value(key));
                        }
                    }
                }
                store.set(SETTINGS_KEY_CHOSEN, Value::Null)?;
                Some(profiles)
            }
            None => None,
        };
        store.set(SETTINGS_KEY_BASELINE, Value::Object(values))?;
        match adopted {
            Some(profiles) => self.save_profiles(&op.env, &profiles)?,
            None => store.commit()?,
        }
        Ok(true)
    }

    fn apply_go_s(&self, op: &Op, values: &Profile, new_fields: &[&str]) -> Result<bool, Error> {
        let stored = self.go_s_set(&op.env)?;
        let fields: Vec<&str> = GO_S_SETTINGS
            .iter()
            .copied()
            .filter(|k| new_fields.contains(k) || stored.iter().any(|s| s == k))
            .collect();
        if fields.is_empty() {
            let mut inner = self.lock();
            inner.last_applied_values = None;
            inner.go_s_unsent = false;
            return Ok(true);
        }
        let _apply = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut inner = self.lock();
            inner.last_applied_values = None;
            inner.go_s_unsent = true;
        }
        let Some(hid) = self.hw.discover_go_s(&op.env.root) else {
            return Ok(false);
        };
        let now = op.env.clock.now();
        let wait = {
            let mut inner = self.lock();
            let seen_at = match &inner.go_s_seen {
                Some((p, t)) if p == &hid => *t,
                _ => {
                    inner.go_s_seen = Some((hid.clone(), now));
                    now
                }
            };
            (seen_at + GO_S_SETTLE).saturating_sub(now)
        };
        if !wait.is_zero()
            && (op.pause(wait).is_err()
                || self.hw.discover_go_s(&op.env.root).as_ref() != Some(&hid))
        {
            return Ok(false);
        }
        if self.hw.hhd_running(&op.env.root) {
            op.event("go_s_write")
                .warning()
                .with(Key::Reason, "hhd_running")
                .with(Key::Outcome, "skipped")
                .repeat()
                .log();
            return Ok(false);
        }
        let Some((node, dev_num)) = self.hw.go_s_hidraw(&op.env.root, &hid) else {
            op.event("go_s_write")
                .failure()
                .error(&Error::os(None, "The Go S controller has no hidraw node."))
                .with(Key::Outcome, "failed")
                .repeat()
                .log();
            return Ok(false);
        };
        let mut frames = Vec::with_capacity(fields.len());
        for field in fields {
            let frame = if field == PKEY_LEVEL {
                go_s_frame("strength", values.level)?
            } else {
                go_s_frame("touchpad", i64::from(values.tp_enabled))?
            };
            frames.push(frame);
        }
        for frame in &frames {
            let ok = {
                let _held = op.controller()?;
                match self.hw.go_s_send(&node, &dev_num, frame) {
                    Ok(ok) => ok,
                    Err(exc) => {
                        op.event("go_s_write")
                            .failure()
                            .error(&exc)
                            .with(Key::Outcome, "failed")
                            .repeat()
                            .log();
                        return Ok(false);
                    }
                }
            };
            if !ok {
                op.event("go_s_write")
                    .failure()
                    .with(Key::Reason, "short_write_or_node_changed")
                    .with(Key::Outcome, "failed")
                    .repeat()
                    .log();
                return Ok(false);
            }
        }
        let mut inner = self.lock();
        inner.last_applied_values = Some(values.clone());
        inner.go_s_unsent = false;
        Ok(true)
    }

    /// The profile in effect now, for a pass nobody asked for (start, hotplug, wake, periodic check). Read and applied
    /// under one lock: an edit in between must not be overwritten by what it replaced.
    fn apply_active(&self, op: &Op, sys_path: Option<&Path>) -> Result<(bool, Profile), Error> {
        let _settings = self.settings_guard();
        let values = self.active_values(&op.env)?;
        let applied = self.apply_settings_locked(op, &values, sys_path, false, &[], true)?;
        Ok((applied, self.active_values(&op.env)?))
    }

    /// The periodic check; a failing one backs off, for every write to a sleeping pad may be felt.
    fn check_profile(&self, op: &Op) -> Result<bool, Error> {
        let _settings = self.settings_guard();
        let applied = self
            .active_values(&op.env)
            .and_then(|values| self.apply_settings_locked(op, &values, None, false, &[], true));
        let mut inner = self.lock();
        inner.drift_interval = match applied {
            Ok(true) => DRIFT_INTERVAL,
            _ => (inner.drift_interval * 2).min(DRIFT_MAX_INTERVAL),
        };
        applied
    }

    #[cfg(test)]
    fn apply_settings(
        &self,
        op: &Op,
        values: &Profile,
        sys_path: Option<&Path>,
        force: bool,
        new_fields: &[&str],
        verify: bool,
    ) -> Result<bool, Error> {
        let _settings = self.settings_guard();
        self.apply_settings_locked(op, values, sys_path, force, new_fields, verify)
    }

    /// The pad that does not answer while the other one does, or whose own value was not read before the write.
    fn silent_pads(&self, op: &Op, sys_path: &Path) -> Result<Vec<&'static str>, Error> {
        let baseline = self.valid_store(&op.env)?.get(SETTINGS_KEY_BASELINE)?;
        let mut silent = unread_pads(baseline.as_ref());
        for attr in self.unknown_pads(op, sys_path) {
            if !silent.contains(&attr) {
                silent.push(attr);
            }
        }
        if silent.len() == PAD_ATTRS.len() {
            silent = unread_pads(baseline.as_ref()); // none answers: the write tells
        }
        Ok(silent)
    }

    /// The mode attributes of the pads that say they have not answered yet.
    fn unknown_pads(&self, op: &Op, sys_path: &Path) -> Vec<&'static str> {
        let Ok(_held) = op.controller() else {
            return vec![];
        };
        let mut pads = PAD_ATTRS.to_vec();
        pads.retain(|attr| {
            let answer = self.hw.read_attr(&sys_path.join(attr));
            answer.is_ok_and(|answer| answer == UNKNOWN)
        });
        pads
    }

    /// Whether a change now would leave out a pad that is still to answer.
    fn pad_missing(&self, op: &Op) -> Result<bool, Error> {
        let Some(path) = self.get_device_path(&op.env.root) else {
            return Ok(false);
        };
        let baseline = self.valid_store(&op.env)?.get(SETTINGS_KEY_BASELINE)?;
        Ok(!unread_pads(baseline.as_ref()).is_empty() || !self.unknown_pads(op, &path).is_empty())
    }

    /// The text for a change that did not reach the pads.
    fn refusal(&self, env: &Env) -> Result<&'static str, Error> {
        let baseline = self.valid_store(env)?.get(SETTINGS_KEY_BASELINE)?;
        Ok(match baseline == Some(json!({"pending": true})) {
            true => NO_ANSWER,
            false => NOT_CONFIRMED,
        })
    }

    fn apply_settings_locked(
        &self,
        op: &Op,
        values: &Profile,
        sys_path: Option<&Path>,
        force: bool,
        new_fields: &[&str],
        verify: bool,
    ) -> Result<bool, Error> {
        if self.is_go_s(&op.env.root) {
            return self.apply_go_s(op, values, new_fields);
        }
        let _ = self.valid_store(&op.env)?;
        let _apply = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        let p = sys_path
            .map(Path::to_path_buf)
            .or_else(|| self.get_device_path(&op.env.root));
        let Some(p) = p else {
            self.lock().last_applied_values = None;
            return Ok(false);
        };
        let unknown = self.valid_store(&op.env)?.get(SETTINGS_KEY_BASELINE)?;
        if !self.capture_baseline(op, &p)? {
            self.lock().last_applied_values = None;
            return Ok(false);
        }
        // The first look at the pads may have just made their values the profile.
        let first = unknown == Some(json!({"pending": true}));
        let values = match first {
            true => &self.active_values(&op.env)?,
            false => values,
        };
        let caps = self.capabilities(&p);
        let silent = self.silent_pads(op, &p)?;
        let mut all_ok = true;
        for (attr, val) in profile_targets(&caps, values) {
            if silent.contains(&attr) {
                continue; // it gets the profile when it answers
            }
            if verify && op.stopped() {
                all_ok = false;
                break;
            }
            if !self.write_attr(op, &p, attr, &val, force, verify) {
                all_ok = false;
            }
        }
        self.lock().last_applied_values = all_ok.then(|| values.clone());
        Ok(all_ok)
    }

    fn restore_baseline(&self, op: &Op) -> Result<bool, Error> {
        if self.is_go_s(&op.env.root) {
            return Ok(true); // its own values cannot be read: nothing to go back to, so nothing is sent
        }
        let _settings = self.settings_guard();
        let store = self.valid_store(&op.env)?;
        let _apply = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.lock().last_applied_values = None;
        let Some(p) = self.get_device_path(&op.env.root) else {
            return Ok(false);
        };
        if !self.capture_baseline(op, &p)? {
            // Baseline is still pending (controller was never modified by us): do not overwrite with defaults.
            let pending = store
                .get(SETTINGS_KEY_BASELINE)?
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(|obj| obj.get("pending") == Some(&json!(true)));
            if pending {
                return Ok(false);
            }
        }
        let baseline = store.get(SETTINGS_KEY_BASELINE)?;
        let caps = self.capabilities(&p);
        let bool_vals = vec!["true".to_owned(), "false".to_owned()];
        let allowed: [(&str, &[String]); 5] = [
            ("rumble_intensity", &caps.intensity),
            ("left_handle/rumble_mode", &caps.mode),
            ("right_handle/rumble_mode", &caps.mode),
            ("touchpad/vibration_intensity", &caps.tp_intensity),
            ("touchpad/vibration_enabled", &bool_vals),
        ];
        // never read, so never written
        let unread = unread_pads(baseline.as_ref());
        let allowed = allowed
            .into_iter()
            .filter(|(attr, _)| !unread.contains(attr));
        let valid_baseline = baseline.as_ref().and_then(Value::as_object).filter(|obj| {
            obj.len() + unread.len() == PROFILE_ATTRS.len()
                && allowed.clone().all(|(attr, vals)| {
                    obj.get(attr)
                        .and_then(Value::as_str)
                        .is_some_and(|v| vals.iter().any(|a| a == v))
                })
        });
        let mut targets: Vec<(&str, String)> = match valid_baseline {
            Some(obj) => PROFILE_ATTRS
                .iter()
                .filter(|attr| !unread.contains(attr))
                .map(|a| (*a, obj[*a].as_str().unwrap().to_owned()))
                .collect(),
            None => profile_targets(&caps, &Profile::default())
                .into_iter()
                .collect(),
        };
        targets.retain(|(attr, _)| !unread.contains(attr));
        let mut all_ok = true;
        for (attr, val) in targets {
            if !self.write_attr(op, &p, attr, &val, false, true) {
                all_ok = false;
            }
        }
        Ok(all_ok)
    }

    fn set_active_app(&self, op: &Op, raw_app_id: Option<&Value>) -> Result<Value, Error> {
        let _settings = self.settings_guard();
        let normalized = match raw_app_id {
            None | Some(Value::Null) => Some(DEFAULT_APP.to_owned()),
            Some(Value::String(s)) if s.is_empty() => Some(DEFAULT_APP.to_owned()),
            Some(v) => app_id(v),
        };
        let Some(new_app_id) = normalized else {
            let (_, mut payload) = self.profile_context(&op.env)?;
            payload
                .as_object_mut()
                .unwrap()
                .insert("changed".into(), json!(false));
            return Ok(fail("invalid app id", Some(payload)));
        };

        let profiles = self.load_profiles(&op.env)?;
        let prev_running = self.running_app_id(&op.env);
        let prev_profile = resolve_app_id(&profiles, &prev_running);
        let prev_reported = {
            let mut inner = self.lock();
            let old = std::mem::replace(&mut inner.active_app_id, new_app_id.clone());
            inner.active_app_ts = Some(op.env.clock.now());
            old
        };
        let (_, mut payload) = self.profile_context(&op.env)?;
        let new_running = payload["app_id"].as_str().unwrap_or(DEFAULT_APP).to_owned();
        let new_profile = payload["profile_id"]
            .as_str()
            .unwrap_or(DEFAULT_APP)
            .to_owned();
        let changed = new_app_id != prev_reported
            || new_running != prev_running
            || new_profile != prev_profile;

        payload
            .as_object_mut()
            .unwrap()
            .insert("changed".into(), json!(changed));

        let values = Profile::coerce(payload.get("settings"));
        // Heartbeat with no app or profile change only renews the lease.
        // Retries for an unresponsive pad belong exclusively to the drift loop's backoff.
        if !changed {
            let mut inner = self.lock();
            // A wake or hotplug while no report came may have sent the Go S another profile: its loop has to know.
            let other = inner.last_applied_values.as_ref();
            if other.is_some_and(|applied| *applied != values) {
                inner.go_s_unsent = true;
            }
            return Ok(ok(Some(payload)));
        }
        self.lock().drift_interval = DRIFT_INTERVAL;
        let applied = self.apply_settings_locked(op, &values, None, false, &[], true)?;
        payload["settings"] = self.active_values(&op.env)?.to_json();
        if applied {
            Ok(ok(Some(payload)))
        } else {
            Ok(fail(self.refusal(&op.env)?, Some(payload)))
        }
    }

    fn set_field(
        &self,
        op: &Op,
        field: &'static str,
        value: Value,
        expected_app: Option<&Value>,
        expected_profile: Option<&Value>,
    ) -> Result<Value, Error> {
        let _settings = self.settings_guard();
        let asleep = self.asleep(op)?;
        let (mut profiles, mut payload) = self.profile_context(&op.env)?;
        let cur_app = payload["app_id"].as_str().unwrap_or(DEFAULT_APP);
        let cur_profile = payload["profile_id"].as_str().unwrap_or(DEFAULT_APP);
        if expected_app.is_some_and(|v| !v.is_null() && v.as_str() != Some(cur_app))
            || expected_profile.is_some_and(|v| !v.is_null() && v.as_str() != Some(cur_profile))
        {
            return Ok(fail(
                "Active profile changed; reload and try again",
                Some(payload),
            ));
        }
        if asleep {
            return Ok(fail(NO_ANSWER, Some(payload)));
        }
        let profile_id = cur_profile.to_owned();
        let prev_values = Profile::coerce(payload.get("settings"));
        let prev_field_val = prev_values.field_value(field);
        let entry = profiles
            .entry(profile_id.clone())
            .or_insert_with(|| ProfileEntry {
                overwrite: profile_id != DEFAULT_APP,
                settings: Profile::default(),
                name: None,
            });
        entry.settings.set_field(field, &value);
        let updated = entry.settings.clone();
        self.choose(&op.env, &profile_id, &[field])?;
        self.save_profiles(&op.env, &profiles)?;

        if self.apply_settings_locked(op, &updated, None, false, &[field], false)? {
            self.go_s_remember(&op.env, &[field])?;
            let obj = payload.as_object_mut().unwrap();
            obj.insert("settings".into(), updated.to_json());
            if self.is_go_s(&op.env.root) {
                obj.insert("configured".into(), json!(true));
            }
            return Ok(ok(Some(payload)));
        }
        if self.get_device_path(&op.env.root).is_none() {
            self.go_s_remember(&op.env, &[field])?;
            let obj = payload.as_object_mut().unwrap();
            obj.insert("settings".into(), updated.to_json());
            if self.is_go_s(&op.env.root) {
                obj.insert("configured".into(), json!(true));
            }
            return Ok(fail(NOT_CONNECTED, Some(payload)));
        }
        // Rejected: restore previous setting so both UIs match the controller.
        let mut profiles = self.load_profiles(&op.env)?;
        if let Some(entry) = profiles.get_mut(&profile_id) {
            entry.settings.set_field(field, &prev_field_val);
            let reverted = entry.settings.clone();
            self.save_profiles(&op.env, &profiles)?;
            let _ = self.apply_settings_locked(op, &reverted, None, false, &[], false);
            payload
                .as_object_mut()
                .unwrap()
                .insert("settings".into(), reverted.to_json());
        }
        Ok(fail(self.refusal(&op.env)?, Some(payload)))
    }

    fn reset_to_default(
        &self,
        op: &Op,
        expected_app: Option<&Value>,
        expected_profile: Option<&Value>,
    ) -> Result<Value, Error> {
        let _settings = self.settings_guard();
        let (mut profiles, mut payload) = self.profile_context(&op.env)?;
        let cur_app = payload["app_id"].as_str().unwrap_or(DEFAULT_APP);
        let cur_profile = payload["profile_id"].as_str().unwrap_or(DEFAULT_APP);
        if expected_app.is_some_and(|v| !v.is_null() && v.as_str() != Some(cur_app))
            || expected_profile.is_some_and(|v| !v.is_null() && v.as_str() != Some(cur_profile))
        {
            return Ok(fail(
                "Active profile changed; reload and try again",
                Some(payload),
            ));
        }
        let pid = cur_profile.to_owned();
        let entry = profiles.entry(pid.clone()).or_insert_with(|| ProfileEntry {
            overwrite: pid != DEFAULT_APP,
            settings: Profile::default(),
            name: None,
        });
        entry.settings = Profile::default();
        let defaults = entry.settings.clone();
        self.choose(&op.env, &pid, &PKEYS)?;
        self.save_profiles(&op.env, &profiles)?;
        let applied =
            self.apply_settings_locked(op, &defaults, None, true, &GO_S_SETTINGS, false)?;
        let offline = !applied && self.get_device_path(&op.env.root).is_none();
        if applied || offline {
            self.go_s_remember(&op.env, &GO_S_SETTINGS)?;
            if self.is_go_s(&op.env.root) {
                payload
                    .as_object_mut()
                    .unwrap()
                    .insert("configured".into(), json!(true));
            }
        }
        payload
            .as_object_mut()
            .unwrap()
            .insert("settings".into(), defaults.to_json());
        if applied {
            Ok(ok(Some(payload)))
        } else {
            Ok(fail(
                if offline {
                    NOT_CONNECTED
                } else {
                    self.refusal(&op.env)?
                },
                Some(payload),
            ))
        }
    }

    fn set_profile_overwrite(
        &self,
        op: &Op,
        raw_app_id: Option<&Value>,
        enabled: Option<&Value>,
        name: Option<&Value>,
    ) -> Result<Value, Error> {
        let _settings = self.settings_guard();
        let parsed_id = raw_app_id.and_then(app_id).filter(|id| id != DEFAULT_APP);
        let enabled = enabled.and_then(Value::as_bool);
        let (Some(target_id), Some(enabled)) = (parsed_id, enabled) else {
            return Ok(fail("invalid profile request", None));
        };
        let clean_name: String = name
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .take(MAX_NAME_LENGTH)
            .collect();
        self.asleep(op)?; // the switch is kept either way
        let (mut profiles, context) = self.profile_context(&op.env)?;
        let running = context["app_id"].as_str().unwrap_or(DEFAULT_APP).to_owned();
        if !profiles.contains_key(&target_id) {
            if profiles.len() >= MAX_GAME_PROFILES {
                return Ok(fail(
                    "The vibration profile limit has been reached.",
                    Some(context),
                ));
            }
            let seed = Profile::coerce(context.get("settings"));
            let from = context["profile_id"].as_str().unwrap_or(DEFAULT_APP);
            let waiting = self.waiting(&op.env)?.unwrap_or_default();
            let chosen = waiting.get(from).and_then(Value::as_array);
            let chosen = chosen.into_iter().flatten().filter_map(Value::as_str);
            self.choose(&op.env, &target_id, &chosen.collect::<Vec<_>>())?;
            profiles.insert(
                target_id.clone(),
                ProfileEntry {
                    overwrite: enabled,
                    settings: seed,
                    name: (!clean_name.is_empty()).then_some(clean_name),
                },
            );
        } else if let Some(entry) = profiles.get_mut(&target_id) {
            entry.overwrite = enabled;
            if !clean_name.is_empty() {
                entry.name = Some(clean_name);
            }
        }
        self.save_profiles(&op.env, &profiles)?;
        let profile_id = resolve_app_id(&profiles, &running);
        let values = profiles
            .get(&profile_id)
            .map(|e| e.settings.clone())
            .unwrap_or_default();
        self.lock().drift_interval = DRIFT_INTERVAL;
        let applied = self.apply_settings_locked(op, &values, None, false, &[], false)?;
        let state = json!({
            // the apply may have taken over the pads' own values
            "settings": self.active_values(&op.env)?.to_json(),
            "app_id": running,
            "configured": context["configured"],
            "profile_id": profile_id,
            "overwrite": profile_id != DEFAULT_APP,
        });
        if applied {
            Ok(ok(Some(state)))
        } else if self.get_device_path(&op.env.root).is_none() {
            Ok(fail(NOT_CONNECTED, Some(state)))
        } else {
            Ok(fail(self.refusal(&op.env)?, Some(state)))
        }
    }

    fn emit_device_status(&self, env: &Env) {
        let status = self.device_status(&env.root);
        (env.emit)("device", status);
    }

    fn find_ff_device(&self, root: &Root) -> Option<PathBuf> {
        let sys_path = self.get_device_path(root)?;
        let want = device_ids(&sys_path)?;
        let cached = self.lock().ff_node.clone();
        if let Some(node) = cached
            && node.exists()
            && self.hw.ff_matches(root, &node, &want)
        {
            return Some(node);
        }
        let found = self.hw.find_ff_device(root, &want);
        if let Some(ref node) = found {
            self.lock().ff_node = Some(node.clone());
        } else {
            self.lock().ff_node = None;
        }
        found
    }
}

/// After a wake (`woke`) also a pad that answers later than the other is waited for.
async fn run_reapply(op: &Op, worker: &Worker, woke: bool) -> Result<Value, Error> {
    let deadline = Instant::now() + REAPPLY_WAIT;
    let mut first = true;
    loop {
        let w = worker.clone();
        let do_forget = first || w.is_go_s(&op.env.root);
        first = false;
        let (applied, values, late) = op
            .blocking(move |op| {
                if do_forget {
                    w.lock().forget_device();
                }
                // before the apply: a pad that answers only during it may have been left out
                let late = woke && w.pad_missing(op)?;
                let (applied, values) = w.apply_active(op, None)?;
                Ok((applied, values, late))
            })
            .await?;
        let state = json!({"settings": values.to_json()});
        if applied && !late || Instant::now() >= deadline {
            let ev = op
                .transition(
                    "profile_apply",
                    if applied { "confirmed" } else { "deferred" },
                )
                .with(Key::Stage, "resume")
                .with(Key::Outcome, if applied { "confirmed" } else { "deferred" })
                .baseline();
            if applied {
                ev.log();
                return Ok(ok(Some(state)));
            }
            ev.warning().log();
            return Ok(fail(worker.refusal(&op.env)?, Some(state)));
        }
        op.sleep(REAPPLY_STEP).await?;
    }
}

async fn drift_loop(op: Op, worker: Worker) -> Result<(), Error> {
    let mut last_check = Instant::now();
    // The Go S cannot be read back: nothing to compare, so only a failed send is tried again.
    let periodic = !worker.is_go_s(&op.env.root);
    let mut resume = ResumeWatch::new(&op.env.clock);
    loop {
        op.wait_stop(RESUME_CHECK).await?;
        if op.env.shared.paused() {
            continue;
        }
        if resume.resumed() {
            match run_reapply(&op, &worker, true).await {
                Ok(answer) => {
                    if answer["ok"] == json!(true) {
                        worker.lock().drift_interval = DRIFT_INTERVAL;
                    }
                }
                Err(exc) if exc.name() == STOPPED => return Err(exc),
                Err(exc) => {
                    if exc.name() != PAUSED {
                        op.event("resume_reapply")
                            .warning()
                            .error(&exc)
                            .repeat()
                            .log();
                    }
                }
            }
            last_check = Instant::now();
            continue;
        }
        let now = Instant::now();
        let (interval, unsent) = {
            let inner = worker.lock();
            (inner.drift_interval, inner.go_s_unsent)
        };
        if !periodic && !unsent {
            last_check = now; // a failed send is tried again an interval after it failed
            continue;
        }
        if now.saturating_duration_since(last_check) < interval {
            continue;
        }
        let w = worker.clone();
        let applied = match op.blocking(move |op| w.check_profile(op)).await {
            Ok(a) => a,
            Err(exc) if exc.name() == STOPPED => return Err(exc),
            Err(exc) if exc.name() == PAUSED => continue,
            Err(exc) => {
                op.event("drift_verification")
                    .warning()
                    .error(&exc)
                    .with(Key::Outcome, "failed")
                    .repeat()
                    .log();
                false
            }
        };
        let ev = op
            .transition(
                "profile_apply",
                if applied { "confirmed" } else { "deferred" },
            )
            .with(Key::Stage, "periodic")
            .with(Key::Outcome, if applied { "confirmed" } else { "deferred" })
            .baseline();
        if applied {
            ev.log();
        } else {
            ev.warning().log();
        }
        last_check = now;
    }
}

/// `next` waits for the kernel's next event. After an error or [`Uevent::lost`] some may be missing.
#[cfg(any(target_os = "linux", test))]
async fn hotplug_loop(
    op: Op,
    worker: Worker,
    next: impl AsyncFn() -> std::io::Result<Uevent>,
) -> Result<(), Error> {
    const WAIT: Duration = Duration::from_millis(500);
    let mut lost = false;
    loop {
        // once events were lost everything is looked at again, also when none follows
        let event = match lost {
            true => tokio::time::timeout(WAIT, next()).await.ok(),
            false => Some(next().await),
        };
        op.wait_stop(Duration::ZERO).await?;
        while op.env.shared.paused() {
            op.wait_stop(WAIT).await?;
        }
        let event = match event.transpose() {
            Ok(event) if event != Some(Uevent::lost()) => event,
            failed => {
                let exc = match failed {
                    Err(exc) => exc,
                    Ok(_) => std::io::Error::other("kernel events were lost"),
                };
                op.event("hotplug_read_failed")
                    .warning()
                    .error(&exc.into())
                    .repeat()
                    .log();
                lost = true;
                op.wait_stop(Duration::from_secs(1)).await?;
                continue;
            }
        };
        if std::mem::take(&mut lost) {
            handled(&op, device_rescan(&op, &worker).await);
        }
        let Some(event) = event.filter(|e| e.subsystem() == "hid") else {
            continue;
        };
        let sys_path = op.env.root.path(&format!("sys{}", event.path));
        let result = match event.action.as_str() {
            "remove" | "unbind" => device_removed(&op, &worker, sys_path).await,
            action @ ("add" | "bind" | "change") => {
                device_added(&op, &worker, sys_path, action).await
            }
            _ => Ok(()),
        };
        handled(&op, result);
    }
}

/// One failed event (a settings read) must not end the watch.
#[cfg(any(target_os = "linux", test))]
fn handled(op: &Op, result: Result<(), Error>) {
    if let Err(exc) = result
        && ![STOPPED, PAUSED].contains(&exc.name())
    {
        op.event("hotplug_event_failed")
            .warning()
            .error(&exc)
            .repeat()
            .log();
    }
}

/// After lost events: one of them may have been the pad's bind.
#[cfg(any(target_os = "linux", test))]
async fn device_rescan(op: &Op, worker: &Worker) -> Result<(), Error> {
    let w = worker.clone();
    let found = op.blocking(move |op| {
        w.lock().go_s_seen = None; // a rebind runs the driver's setup again
        Ok(w.get_device_path(&op.env.root))
    });
    match found.await? {
        Some(path) => device_added(op, worker, path, "bind").await,
        None => Ok(()),
    }
}

#[cfg(any(target_os = "linux", test))]
async fn device_removed(op: &Op, worker: &Worker, sys_path: PathBuf) -> Result<(), Error> {
    {
        let mut inner = worker.lock();
        if inner
            .go_s_seen
            .as_ref()
            .is_some_and(|(p, _)| p == &sys_path)
        {
            inner.go_s_seen = None; // a rebind on the same path runs the driver's setup again
        }
        if inner.device_path.as_ref() != Some(&sys_path) {
            return Ok(());
        }
    }
    let w = worker.clone();
    op.blocking(move |op| {
        // A rebind can deliver the removal after the pad is back: trust sysfs, not the order of events.
        if !w.hw.attr_exists(&sys_path.join(SIGNATURE_ATTR)) {
            w.lock().forget_device();
            w.emit_device_status(&op.env);
        }
        Ok(())
    })
    .await
}

#[cfg(any(target_os = "linux", test))]
async fn device_added(
    op: &Op,
    worker: &Worker,
    sys_path: PathBuf,
    action: &str,
) -> Result<(), Error> {
    // Only "add" and "bind" can race the driver's probe; waiting for another device's "change" would hold up the rest.
    let mut tries = if action == "change" { 0 } else { 10 };
    loop {
        let (w, p) = (worker.clone(), sys_path.clone());
        let present = op.blocking(move |op| {
            Ok(match w.is_go_s(&op.env.root) {
                true => w.hw.discover_go_s(&op.env.root).as_ref() == Some(&p),
                false => w.hw.attr_exists(&p.join(SIGNATURE_ATTR)),
            })
        });
        if present.await? {
            break;
        }
        if tries == 0 {
            return Ok(());
        }
        tries -= 1;
        op.sleep(Duration::from_millis(100)).await?;
    }
    op.check()?;
    op.event("hotplug")
        .with(Key::Source, action)
        .with(Key::Supported, true)
        .log();
    {
        // Also a "change" of the pad in use: its firmware may have been reset.
        let mut inner = worker.lock();
        inner.device_path = Some(sys_path.clone());
        inner.discovery_method = Some(format!("udev-{action}"));
        inner.ff_node = None;
        inner.attr_cache.retain(|(p, _), _| p != &sys_path);
        inner.caps_cache.remove(&sys_path);
    }
    let w = worker.clone();
    let (applied, _) = op
        .blocking(move |op| w.apply_active(op, Some(&sys_path)))
        .await?;
    let ev = op
        .transition(
            "profile_apply",
            if applied { "confirmed" } else { "deferred" },
        )
        .with(Key::Source, action)
        .with(Key::Outcome, if applied { "confirmed" } else { "deferred" })
        .baseline();
    if applied {
        ev.log();
    } else {
        ev.warning().log();
    }
    worker.lock().drift_interval = DRIFT_INTERVAL;
    let w = worker.clone();
    op.blocking(move |op| {
        w.emit_device_status(&op.env);
        Ok(())
    })
    .await
}

impl Module for Vibration {
    fn applicable<'a>(&'a self, env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        let console = device.console;
        let has_drv = device.controller_driver;
        let root = env.root.clone();
        Box::pin(async move {
            match console {
                Some(Console::Go2) => Ok(true),
                Some(Console::Go1) => Ok(has_drv),
                Some(Console::GoS) => {
                    dk::blocking(move || {
                        Ok(root.path(GO_S_DRIVERS_REL).is_dir()
                            && std::fs::symlink_metadata(root.path(GO_S_LED_REL)).is_ok())
                    })
                    .await
                }
                None => Ok(false),
            }
        })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let w = worker.clone();
            if let Err(exc) = op.blocking(move |op| w.migrate(&op.env)).await {
                let msg = format!("settings migration failed: {}", shown(&exc));
                {
                    let mut inner = worker.lock();
                    inner.setup_error = Some(msg.clone());
                    inner.migration_error = Some(msg);
                }
                op.event("migration_failed").failure().error(&exc).log();
            } else {
                let mut inner = worker.lock();
                inner.migration_error = None;
                inner.setup_error = None;
            }
            let w = worker.clone();
            let confirmed = match op.blocking(move |op| Ok(w.apply_active(op, None)?.0)).await {
                Ok(c) => c,
                Err(exc) => {
                    worker.lock().setup_error = Some(shown(&exc));
                    op.event("startup_failed").failure().error(&exc).log();
                    return Err(exc);
                }
            };
            let ev = op
                .transition(
                    "profile_apply",
                    if confirmed { "confirmed" } else { "deferred" },
                )
                .with(Key::Stage, "startup")
                .with(
                    Key::Outcome,
                    if confirmed { "confirmed" } else { "deferred" },
                )
                .baseline();
            if confirmed {
                ev.log();
            } else {
                ev.warning().log();
            }
            let mut mons = self.monitors.borrow_mut();
            if mons.is_empty() {
                let w = worker.clone();
                mons.push(op.monitor(move |op| drift_loop(op, w)));
                #[cfg(target_os = "linux")]
                match crate::core::uevent::Uevents::open() {
                    Ok(events) => {
                        let w = worker.clone();
                        let next = async move || events.next().await;
                        mons.push(op.monitor(move |op| hotplug_loop(op, w, next)));
                    }
                    Err(exc) => op
                        .event("hotplug_unavailable")
                        .warning()
                        .error(&exc.into())
                        .log(),
                }
            }
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        let worker = self.worker();
        let ff_busy = self.ff_busy.clone();
        Box::pin(async move {
            match rpc {
                "vibe_is_ready" => {
                    let err = worker.lock().setup_error.clone();
                    Ok(json!({
                        "ready": err.is_none(),
                        "error": err.unwrap_or_default(),
                    }))
                }
                "vibe_get_capabilities" => {
                    op.blocking(move |op| {
                        let caps = match worker.get_device_path(&op.env.root) {
                            Some(p) => worker.capabilities(&p),
                            None => Caps::default(),
                        };
                        Ok(caps.to_json())
                    })
                    .await
                }
                "vibe_get_settings" => {
                    op.blocking(move |op| Ok(worker.profile_context(&op.env)?.1))
                        .await
                }
                "vibe_set_active_app" => {
                    let arg = args.into_iter().next();
                    op.blocking(move |op| worker.set_active_app(op, arg.as_ref()))
                        .await
                }
                "vibe_set_intensity" => {
                    let Some(level) = args.first().and_then(Value::as_i64) else {
                        return Ok(fail("level must be an integer", None));
                    };
                    let exp_app = args.get(1).cloned();
                    let exp_prof = args.get(2).cloned();
                    let clamped = level.clamp(0, 3);
                    op.blocking(move |op| {
                        worker.set_field(
                            op,
                            PKEY_LEVEL,
                            json!(clamped),
                            exp_app.as_ref(),
                            exp_prof.as_ref(),
                        )
                    })
                    .await
                }
                "vibe_set_rumble_mode" => {
                    if worker.is_go_s(&op.env.root) {
                        return Ok(fail(
                            "Vibration modes are not available on this console.",
                            None,
                        ));
                    }
                    let Some(mode_idx) = args.first().and_then(Value::as_i64) else {
                        return Ok(fail("mode must be an integer", None));
                    };
                    let exp_app = args.get(1).cloned();
                    let exp_prof = args.get(2).cloned();
                    let clamped = mode_idx.clamp(0, 63);
                    op.blocking(move |op| {
                        worker.set_field(
                            op,
                            PKEY_MODE,
                            json!(clamped),
                            exp_app.as_ref(),
                            exp_prof.as_ref(),
                        )
                    })
                    .await
                }
                "vibe_set_touchpad_intensity" => {
                    if worker.is_go_s(&op.env.root) {
                        return Ok(fail(
                            "Touchpad vibration strength is not available on this console.",
                            None,
                        ));
                    }
                    let Some(level) = args.first().and_then(Value::as_i64) else {
                        return Ok(fail("level must be an integer", None));
                    };
                    let exp_app = args.get(1).cloned();
                    let exp_prof = args.get(2).cloned();
                    let clamped = level.clamp(0, 3);
                    op.blocking(move |op| {
                        worker.set_field(
                            op,
                            PKEY_TP_INT,
                            json!(clamped),
                            exp_app.as_ref(),
                            exp_prof.as_ref(),
                        )
                    })
                    .await
                }
                "vibe_set_touchpad_enabled" => {
                    let Some(Value::Bool(enabled)) = args.first() else {
                        return Ok(fail("enabled must be a boolean", None));
                    };
                    let enabled = *enabled;
                    let exp_app = args.get(1).cloned();
                    let exp_prof = args.get(2).cloned();
                    op.blocking(move |op| {
                        worker.set_field(
                            op,
                            PKEY_TP_EN,
                            json!(enabled),
                            exp_app.as_ref(),
                            exp_prof.as_ref(),
                        )
                    })
                    .await
                }
                "vibe_reset_to_default" => {
                    let exp_app = args.first().cloned();
                    let exp_prof = args.get(1).cloned();
                    op.blocking(move |op| {
                        worker.reset_to_default(op, exp_app.as_ref(), exp_prof.as_ref())
                    })
                    .await
                }
                "vibe_reapply" => run_reapply(&op, &worker, false).await,
                "vibe_set_profile_overwrite" => {
                    let app = args.first().cloned();
                    let enabled = args.get(1).cloned();
                    let name = args.get(2).cloned();
                    op.blocking(move |op| {
                        worker.set_profile_overwrite(
                            op,
                            app.as_ref(),
                            enabled.as_ref(),
                            name.as_ref(),
                        )
                    })
                    .await
                }
                "vibe_get_driver_status" => {
                    op.blocking(move |op| Ok(worker.device_status(&op.env.root)))
                        .await
                }
                "vibe_test_vibration" => {
                    if worker.is_go_s(&op.env.root) {
                        return Ok(fail(
                            "Test vibration is not available on this console.",
                            None,
                        ));
                    }
                    if ff_busy.swap(true, Ordering::SeqCst) {
                        return Ok(fail("A vibration is already playing", None));
                    }
                    struct Reset(Arc<AtomicBool>);
                    impl Drop for Reset {
                        fn drop(&mut self) {
                            self.0.store(false, Ordering::SeqCst);
                        }
                    }
                    let _reset = Reset(ff_busy);
                    let duration_ms = args
                        .first()
                        .and_then(Value::as_i64)
                        .unwrap_or(500)
                        .clamp(100, 2000) as u16;
                    let w = worker.clone();
                    let values = op.blocking(move |op| w.active_values(&op.env)).await?;
                    if values.level <= 0 {
                        return Ok(fail("Intensity is Off - raise it to feel the test", None));
                    }
                    let pct = [0u32, 33, 66, 100][values.level.clamp(0, 3) as usize];
                    let magnitude = ((0xFFFFu32 * pct) / 100) as u16;
                    let w = worker.clone();
                    let ff = op
                        .blocking(move |op| {
                            let Some(node) = w.find_ff_device(&op.env.root) else {
                                return Ok(None);
                            };
                            let want = w.get_device_path(&op.env.root).and_then(|p| device_ids(&p));
                            Ok(want.map(|ids| (node, ids)))
                        })
                        .await?;
                    let Some((node, want)) = ff else {
                        return Ok(fail(
                            "No matching Legion controller rumble input was found. Reconnect the controller and retry.",
                            None,
                        ));
                    };
                    let w = worker.clone();
                    match op
                        .blocking(move |_| w.hw.play_rumble(&node, &want, duration_ms, magnitude))
                        .await
                    {
                        Ok(()) => {
                            op.event("test_complete")
                                .with(Key::DurationMs, u64::from(duration_ms))
                                .with(Key::Outcome, "confirmed")
                                .log();
                            Ok(ok(None))
                        }
                        Err(exc) => {
                            worker.lock().ff_node = None;
                            Ok(fail(shown(&exc), None))
                        }
                    }
                }
                _ => Err(Error::refusal(format!("Unknown vibration call: {rpc}"))),
            }
        })
    }

    fn unload(&self, _op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_app_ts = None;
            let handles = std::mem::take(&mut *self.monitors.borrow_mut());
            for handle in handles {
                handle.stop().await;
            }
            Ok(())
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            self.unload(op.clone()).await?;
            if worker.is_go_s(&op.env.root) {
                op.event("restore")
                    .with(Key::Stage, "uninstall")
                    .with(Key::Restored, false)
                    .with(Key::Outcome, "skipped")
                    .log();
                return Ok(());
            }
            let restored = op
                .blocking(move |op| worker.restore_baseline(op))
                .await
                .unwrap_or(false);
            let ev = op
                .event("restore")
                .with(Key::Stage, "uninstall")
                .with(Key::Restored, restored)
                .with(
                    Key::Outcome,
                    if restored { "confirmed" } else { "unconfirmed" },
                );
            if restored {
                ev.log();
            } else {
                ev.warning().log();
            }
            Ok(())
        })
    }

    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let ok = op
                .blocking(move |op| {
                    // before the first values are saved nothing is ever written, so nothing is left to give back
                    Ok(worker.restore_baseline(op)?
                        || worker.valid_store(&op.env)?.get(SETTINGS_KEY_BASELINE)?
                            == Some(json!({"pending": true})))
                })
                .await?;
            if !ok {
                return Err(Error::refusal(
                    "The controller did not confirm the restored vibration settings.",
                ));
            }
            Ok(())
        })
    }

    fn resumed(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget_device();
    }
}

#[cfg(test)]
mod tests;
