// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Joystick-ring lighting (`hid-lenovo-go` / `hid-lenovo-go-s` LED ABI) and power-button LED
//! (single MMIO bit verified against the live DSDT).

pub(crate) mod aml;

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
use crate::core::work::{PAUSED, STOPPED};
use crate::core::{
    Console, Device, Env, Fut, Module, Monitor, Op, ResumeWatch, Root, Store, require_ok,
};
use crate::diag::{Key, shown};
use aml::{PowerLedLayout, power_led_layout, power_led_layout_ok, read_dsdt};

const RGB_LED_REL: &str = "sys/class/leds/go:rgb:joystick_rings";
const RGB_HID_IDS: [&str; 4] = ["17EF:61EB", "17EF:61EC", "17EF:61ED", "17EF:61EE"];
const RGB_DRIVER: &str = "hid-lenovo-go";
const RGB_PROFILE: i64 = 3;
const RGB_EFFECTS: [&str; 4] = ["monocolor", "breathe", "chroma", "rainbow"];
const RGB_EFFECT_LABELS: [(&str, &str); 4] = [
    ("monocolor", "Solid"),
    ("breathe", "Breathing"),
    ("chroma", "Color cycle"),
    ("rainbow", "Rainbow"),
];
const GO_S_RGB_LED_REL: &str = "sys/class/leds/go_s:rgb:joystick_rings";
const GO_S_RGB_HID_IDS: [&str; 2] = ["1A86:E310", "1A86:E311"];
const GO_S_RGB_DRIVER: &str = "hid-lenovo-go-s";

const POWER_LOCK_REL: &str = "run/lock/legiongo2companion-power-led.lock";
const POWER_LOCK_WAIT: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 500 });
const DEV_MEM_REL: &str = "dev/mem";

const SCHEMA_VERSION: i64 = 1;
const DRIFT_INTERVAL: Duration = Duration::from_secs(60);
const STARTUP_SETTLE: Duration = Duration::from_secs(30);
const RESUME_CHECK: Duration = Duration::from_secs(5);
const REAPPLY_WAIT: Duration = Duration::from_secs(12);
const REAPPLY_STEP: Duration = Duration::from_millis(500);
const POWER_CAPABILITY_RETRY: Duration = Duration::from_secs(5);
const EINVAL: i32 = 22;
const ETIMEDOUT: i32 = 110;
/// The name of the error for a driver with another layout: its text is the reason.
const ABI: &str = "AbiError";

const REQUIRED_RW: [&str; 7] = [
    "enabled",
    "profile",
    "mode",
    "effect",
    "brightness",
    "multi_intensity",
    "speed",
];
const REQUIRED_RO: [&str; 7] = [
    "enabled_index",
    "profile_range",
    "mode_index",
    "effect_index",
    "max_brightness",
    "multi_index",
    "speed_range",
];

// ---------------------------------------------------------------------------
// Pure helpers (vector-tested against 2.5.0)
// ---------------------------------------------------------------------------

pub(crate) fn bounded_int(value: Option<&Value>, default: i64, low: i64, high: i64) -> i64 {
    let Some(v) = value else {
        return default;
    };
    let parsed = match v {
        Value::Bool(_) => None,
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => parse_int(s),
        _ => None,
    };
    parsed.map_or(default, |n| n.clamp(low, high))
}

fn parse_int(s: &str) -> Option<i64> {
    s.trim().parse().ok()
}

pub(crate) fn strict_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        _ => default,
    }
}

pub(crate) fn normalise_attr(attr: &str, value: &str) -> Result<String, Error> {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if matches!(attr, "brightness" | "profile" | "speed") {
        let n = parse_int(&collapsed)
            .ok_or_else(|| Error::other(format!("invalid integer for {attr}")))?;
        return Ok(n.to_string());
    }
    Ok(collapsed.to_ascii_lowercase())
}

pub(crate) fn parse_triplet(value: &str) -> Result<[i64; 3], Error> {
    let parts: Vec<i64> = value
        .split_whitespace()
        .map(|s| parse_int(s).ok_or_else(|| Error::other("invalid RGB channel")))
        .collect::<Result<_, _>>()?;
    if parts.len() != 3 {
        return Err(Error::other("expected three RGB channels"));
    }
    Ok([parts[0], parts[1], parts[2]])
}

pub(crate) fn rgb_to_hsv(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let maxc = r.max(g).max(b);
    let minc = r.min(g).min(b);
    let v = maxc;
    if minc == maxc {
        return (0.0, 0.0, v);
    }
    let s = (maxc - minc) / maxc;
    let rc = (maxc - r) / (maxc - minc);
    let gc = (maxc - g) / (maxc - minc);
    let bc = (maxc - b) / (maxc - minc);
    let h = if r == maxc {
        bc - gc
    } else if g == maxc {
        2.0 + rc - bc
    } else {
        4.0 + gc - rc
    };
    let h = (h / 6.0).rem_euclid(1.0);
    (h, s, v)
}

pub(crate) fn hsv_to_rgb(h: f64, s: f64, v: f64) -> (f64, f64, f64) {
    if s == 0.0 {
        return (v, v, v);
    }
    let i = (h * 6.0).floor() as i64;
    let f = (h * 6.0) - (i as f64);
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    match i.rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    }
}

fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

fn value_as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => parse_int(s),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RgbSnapshot {
    pub profile: Option<i64>,
    pub mode: String,
    pub effect: String,
    pub brightness: i64,
    pub brightness_max: i64,
    pub rgb: [i64; 3],
    pub rgb_max: [i64; 3],
    pub speed: i64,
    pub enabled: bool,
}

impl RgbSnapshot {
    pub(crate) fn sanitize(raw: &Value) -> Option<Self> {
        let obj = raw.as_object()?;
        let profile = match obj.get("profile") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let p = value_as_int(v)?;
                if !matches!(p, 1..=3) {
                    return None;
                }
                Some(p)
            }
        };
        let mode = value_as_str_lower(obj.get("mode")?)?;
        let effect = value_as_str_lower(obj.get("effect")?)?;
        let rgb = value_as_triplet(obj.get("rgb")?)?;
        let rgb_max = value_as_triplet(obj.get("rgb_max")?)?;
        let brightness = value_as_int(obj.get("brightness")?)?;
        let brightness_max = value_as_int(obj.get("brightness_max")?)?;
        let speed = value_as_int(obj.get("speed")?)?;
        let Value::Bool(enabled) = obj.get("enabled")? else {
            return None;
        };
        // No accepted driver has a maximum above 255 (`rgb_capability`).
        if !matches!(mode.as_str(), "dynamic" | "custom")
            || !RGB_EFFECTS.contains(&effect.as_str())
            || rgb
                .iter()
                .zip(rgb_max.iter())
                .any(|(&v, &m)| !(1..=255).contains(&m) || v < 0 || v > m)
            || !(1..=255).contains(&brightness_max)
            || brightness < 0
            || brightness > brightness_max
            || !(0..=100).contains(&speed)
        {
            return None;
        }
        Some(Self {
            profile,
            mode,
            effect,
            brightness,
            brightness_max,
            rgb,
            rgb_max,
            speed,
            enabled: *enabled,
        })
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            "profile": self.profile,
            "mode": self.mode,
            "effect": self.effect,
            "brightness": self.brightness,
            "brightness_max": self.brightness_max,
            "rgb": self.rgb,
            "rgb_max": self.rgb_max,
            "speed": self.speed,
            "enabled": self.enabled,
        })
    }

    pub(crate) fn scaled(&self, maxima: [i64; 3], brightness_max: i64) -> Self {
        let mut rgb = [0i64; 3];
        for i in 0..3 {
            rgb[i] = py_round((self.rgb[i] * maxima[i]) as f64 / self.rgb_max[i] as f64);
        }
        let brightness =
            py_round((self.brightness * brightness_max) as f64 / self.brightness_max as f64);
        Self {
            rgb,
            rgb_max: maxima,
            brightness,
            brightness_max,
            ..self.clone()
        }
    }
}

fn value_as_str_lower(v: &Value) -> Option<String> {
    Some(match v {
        Value::String(s) => s.to_ascii_lowercase(),
        Value::Null => "none".into(),
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Number(n) => n.to_string().to_ascii_lowercase(),
        _ => return None,
    })
}

fn value_as_triplet(v: &Value) -> Option<[i64; 3]> {
    let arr = v.as_array()?;
    if arr.len() != 3 {
        return None;
    }
    Some([
        value_as_int(&arr[0])?,
        value_as_int(&arr[1])?,
        value_as_int(&arr[2])?,
    ])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingTx {
    pub previous: Box<RgbState>,
    pub before_rgb: Option<RgbSnapshot>,
    pub before_power: Option<bool>,
}

impl PendingTx {
    fn to_json(&self) -> Value {
        json!({
            "previous": self.previous.to_json(),
            "before_rgb": self.before_rgb.as_ref().map(RgbSnapshot::to_json),
            "before_power": self.before_power,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RgbState {
    pub configured: bool,
    pub control_enabled: bool,
    pub rings_enabled: bool,
    pub effect: String,
    pub hue: i64,
    pub saturation: i64,
    pub brightness: i64,
    pub speed: i64,
    pub original_rgb: Option<RgbSnapshot>,
    pub power_led_managed: bool,
    pub power_led_enabled: bool,
    pub power_led_original_enabled: Option<bool>,
    pub pending: Option<PendingTx>,
}

impl Default for RgbState {
    fn default() -> Self {
        Self {
            configured: false,
            control_enabled: false,
            rings_enabled: false,
            effect: "monocolor".into(),
            hue: 186,
            saturation: 99,
            brightness: 50,
            speed: 50,
            original_rgb: None,
            power_led_managed: false,
            power_led_enabled: true,
            power_led_original_enabled: None,
            pending: None,
        }
    }
}

impl RgbState {
    pub(crate) fn sanitize(raw: &Value, include_pending: bool) -> Self {
        let empty = Map::new();
        let obj = raw.as_object().unwrap_or(&empty);
        let effect = obj
            .get("effect")
            .and_then(value_as_str_lower)
            .filter(|e| RGB_EFFECTS.contains(&e.as_str()))
            .unwrap_or_else(|| "monocolor".into());
        let original_power = obj
            .get("power_led_original_enabled")
            .and_then(Value::as_bool);
        let original_rgb = obj.get("original_rgb").and_then(RgbSnapshot::sanitize);
        let mut control_enabled = strict_bool(obj.get("control_enabled"), false);
        if control_enabled && original_rgb.is_none() {
            control_enabled = false;
        }
        let mut power_led_managed = strict_bool(obj.get("power_led_managed"), false);
        if power_led_managed && original_power.is_none() {
            power_led_managed = false;
        }
        let pending = if include_pending {
            obj.get("pending").and_then(Value::as_object).and_then(|p| {
                let previous = p
                    .get("previous")
                    .map(|v| Self::sanitize(v, false))
                    .unwrap_or_default();
                let before_rgb = p.get("before_rgb").and_then(RgbSnapshot::sanitize);
                let before_power = p.get("before_power").and_then(Value::as_bool);
                if before_rgb.is_some() || before_power.is_some() {
                    Some(PendingTx {
                        previous: Box::new(previous),
                        before_rgb,
                        before_power,
                    })
                } else {
                    None
                }
            })
        } else {
            None
        };
        Self {
            configured: strict_bool(obj.get("configured"), false),
            control_enabled,
            rings_enabled: strict_bool(obj.get("rings_enabled"), false),
            effect,
            hue: bounded_int(obj.get("hue"), 186, 0, 359),
            saturation: bounded_int(obj.get("saturation"), 99, 0, 100),
            brightness: bounded_int(obj.get("brightness"), 50, 0, 100),
            speed: bounded_int(obj.get("speed"), 50, 0, 100),
            original_rgb,
            power_led_managed,
            power_led_enabled: strict_bool(obj.get("power_led_enabled"), true),
            power_led_original_enabled: original_power,
            pending,
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            "schema_version": SCHEMA_VERSION,
            "configured": self.configured,
            "control_enabled": self.control_enabled,
            "rings_enabled": self.rings_enabled,
            "effect": self.effect,
            "hue": self.hue,
            "saturation": self.saturation,
            "brightness": self.brightness,
            "speed": self.speed,
            "original_rgb": self.original_rgb.as_ref().map(RgbSnapshot::to_json),
            "power_led_managed": self.power_led_managed,
            "power_led_enabled": self.power_led_enabled,
            "power_led_original_enabled": self.power_led_original_enabled,
            "pending": self.pending.as_ref().map(PendingTx::to_json),
        })
    }

    pub(crate) fn seed_from_snapshot(&mut self, snapshot: &RgbSnapshot) {
        let r = snapshot.rgb[0] as f64 / snapshot.rgb_max[0] as f64;
        let g = snapshot.rgb[1] as f64 / snapshot.rgb_max[1] as f64;
        let b = snapshot.rgb[2] as f64 / snapshot.rgb_max[2] as f64;
        let (hue, sat, mut val) = rgb_to_hsv(r, g, b);
        if !matches!(snapshot.effect.as_str(), "monocolor" | "breathe") {
            val = 1.0;
        }
        self.hue = 359.min(py_round(hue * 360.0));
        self.saturation = py_round(sat * 100.0);
        self.brightness =
            py_round(snapshot.brightness as f64 * 100.0 * val / snapshot.brightness_max as f64);
        self.speed = snapshot.speed;
        self.effect = snapshot.effect.clone();
        self.rings_enabled = snapshot.enabled;
        self.configured = true;
    }

    /// Turning the lights on or picking a colour or an effect shows light. Dark lights that were taken over read as
    /// brightness 0.
    fn lit(&mut self) {
        if self.brightness == 0 {
            self.brightness = Self::default().brightness;
        }
    }

    pub(crate) fn target_for_maxima(&self, maxima: [i64; 3], brightness_max: i64) -> RgbSnapshot {
        let (r, g, b) = hsv_to_rgb(self.hue as f64 / 360.0, self.saturation as f64 / 100.0, 1.0);
        let rgb = [
            py_round(r * maxima[0] as f64),
            py_round(g * maxima[1] as f64),
            py_round(b * maxima[2] as f64),
        ];
        RgbSnapshot {
            profile: Some(RGB_PROFILE),
            mode: "custom".into(),
            effect: self.effect.clone(),
            brightness: py_round((brightness_max * self.brightness) as f64 / 100.0),
            brightness_max,
            rgb,
            rgb_max: maxima,
            speed: self.speed,
            enabled: self.rings_enabled,
        }
    }

    pub(crate) fn matches_snapshot(
        &self,
        current: &RgbSnapshot,
        maxima: [i64; 3],
        brightness_max: i64,
    ) -> bool {
        if !self.rings_enabled {
            return !current.enabled;
        }
        let target = self.target_for_maxima(maxima, brightness_max);
        current.profile == target.profile
            && current.mode == target.mode
            && current.effect == target.effect
            && current.brightness == target.brightness
            && current.rgb == target.rgb
            && current.speed == target.speed
            && current.enabled == target.enabled
    }

    fn settings_json(&self) -> Value {
        json!({
            "configured": self.configured,
            "control_enabled": self.control_enabled,
            "rings_enabled": self.rings_enabled,
            "effect": self.effect,
            "hue": self.hue,
            "saturation": self.saturation,
            "brightness": self.brightness,
            "speed": self.speed,
            "power_led_managed": self.power_led_managed,
            "power_led_enabled": self.power_led_enabled,
        })
    }
}

// ---------------------------------------------------------------------------
// Hardware seam (real sysfs + legion-sys MMIO, replaceable in tests)
// ---------------------------------------------------------------------------

struct RgbInterface {
    led_rel: &'static str,
    hid_ids: &'static [&'static str],
    driver: &'static str,
}

#[derive(Default)]
struct Identity {
    family: String,
    product: String,
    board: String,
    bios: String,
}

fn read_identity(root: &Root) -> Identity {
    let read =
        |key: &str| read_text(&root.path("sys/class/dmi/id").join(key), 128).unwrap_or_default();
    Identity {
        family: read("product_family"),
        product: read("product_name"),
        board: read("board_name"),
        bios: read("bios_version"),
    }
}

fn rgb_interface(root: &Root) -> Option<RgbInterface> {
    let id = read_identity(root);
    if matches!(
        (id.family.as_str(), id.product.as_str()),
        ("Legion Go 8ASP2", "83N0") | ("Legion Go 8AHP2", "83N1")
    ) {
        return Some(RgbInterface {
            led_rel: RGB_LED_REL,
            hid_ids: &RGB_HID_IDS,
            driver: RGB_DRIVER,
        });
    }
    match Device::detect(root).console {
        Some(Console::Go1) => Some(RgbInterface {
            led_rel: RGB_LED_REL,
            hid_ids: &RGB_HID_IDS,
            driver: RGB_DRIVER,
        }),
        Some(Console::GoS) => Some(RgbInterface {
            led_rel: GO_S_RGB_LED_REL,
            hid_ids: &GO_S_RGB_HID_IDS,
            driver: GO_S_RGB_DRIVER,
        }),
        _ => None,
    }
}

trait RgbHw: Send + Sync {
    fn resolve_led(&self, root: &Root, iface: &RgbInterface) -> Result<PathBuf, String>;
    fn read_attr(&self, path: &Path) -> Result<String, Error>;
    fn write_raw(&self, path: &Path, payload: &[u8]) -> Result<usize, Error>;
    fn is_writable(&self, path: &Path) -> bool;
    fn read_dsdt(&self, root: &Root) -> Result<Vec<u8>, Error>;
    fn dev_mem_ready(&self, root: &Root) -> bool;
    fn read_power_mmio(&self, root: &Root, layout: PowerLedLayout) -> Result<u8, Error>;
    fn write_power_mmio(
        &self,
        root: &Root,
        layout: PowerLedLayout,
        enabled: bool,
    ) -> Result<bool, Error>;
}

struct RealHw;

impl RgbHw for RealHw {
    fn resolve_led(&self, root: &Root, iface: &RgbInterface) -> Result<PathBuf, String> {
        let led = root.path(iface.led_rel);
        if std::fs::symlink_metadata(&led).is_err() {
            return Err(format!(
                "The {} joystick-ring interface is not available.",
                iface.driver
            ));
        }
        let Ok(real) = std::fs::canonicalize(&led) else {
            return Err(format!(
                "The {} joystick-ring interface is not available.",
                iface.driver
            ));
        };
        let Ok(sys_devices) = std::fs::canonicalize(root.path("sys/devices")) else {
            return Err(
                "The joystick-ring interface does not belong to the expected controller.".into(),
            );
        };
        let real_upper = real.to_string_lossy().to_ascii_uppercase();
        if !real.starts_with(&sys_devices)
            || !iface
                .hid_ids
                .iter()
                .any(|hid| real_upper.contains(&format!(":{hid}.")))
        {
            return Err(
                "The joystick-ring interface does not belong to the expected controller.".into(),
            );
        }
        let hid_root = real
            .ancestors()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some("leds"))
            .and_then(Path::parent);
        let driver = hid_root
            .and_then(|h| std::fs::canonicalize(h.join("driver")).ok())
            .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        if driver != iface.driver {
            let shown_drv = if driver.is_empty() {
                "an unknown driver"
            } else {
                driver.as_str()
            };
            return Err(format!(
                "The controller is bound to {shown_drv}, not {}.",
                iface.driver
            ));
        }
        Ok(real)
    }

    fn read_attr(&self, path: &Path) -> Result<String, Error> {
        read_text(path, 512)
    }

    fn write_raw(&self, path: &Path, payload: &[u8]) -> Result<usize, Error> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(
                nix::fcntl::OFlag::O_NOFOLLOW.bits() | nix::fcntl::OFlag::O_CLOEXEC.bits(),
            );
        }
        let mut file = opts.open(path)?;
        Ok(file.write(payload)?)
    }

    fn is_writable(&self, path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            (meta.permissions().mode() & 0o222) != 0
        }
        #[cfg(not(unix))]
        {
            !meta.permissions().readonly()
        }
    }

    fn read_dsdt(&self, root: &Root) -> Result<Vec<u8>, Error> {
        read_dsdt(root)
    }

    fn dev_mem_ready(&self, root: &Root) -> bool {
        let path = root.path(DEV_MEM_REL);
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .is_ok()
    }

    fn read_power_mmio(&self, root: &Root, layout: PowerLedLayout) -> Result<u8, Error> {
        with_power_lock(root, || {
            legion_sys::read_mmio_u8(&root.path(DEV_MEM_REL), layout.address()).map_err(Error::from)
        })
    }

    fn write_power_mmio(
        &self,
        root: &Root,
        layout: PowerLedLayout,
        enabled: bool,
    ) -> Result<bool, Error> {
        with_power_lock(root, || {
            legion_sys::rmw_mmio_bit(
                &root.path(DEV_MEM_REL),
                layout.address(),
                layout.mask(),
                enabled,
            )
            .map_err(Error::from)
        })
    }
}

#[cfg(unix)]
fn with_power_lock<T>(root: &Root, op: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let path = root.path(POWER_LOCK_REL);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(
            nix::fcntl::OFlag::O_CLOEXEC.bits()
                | nix::fcntl::OFlag::O_NOFOLLOW.bits()
                | nix::fcntl::OFlag::O_NONBLOCK.bits(),
        );
    let mut file = opts.open(&path)?;
    let info = file.metadata()?;
    let uid = nix::unistd::geteuid().as_raw();
    if !info.is_file() || info.uid() != uid || info.nlink() != 1 || (info.mode() & 0o077) != 0 {
        return Err(Error::other("Unsafe power-button LED lock."));
    }
    let deadline = std::time::Instant::now() + POWER_LOCK_WAIT;
    let _locked = loop {
        match nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock) {
            Ok(locked) => break locked,
            Err((f, nix::errno::Errno::EWOULDBLOCK)) => {
                file = f;
                if std::time::Instant::now() >= deadline {
                    return Err(Error::other("Power-button LED is busy; retry shortly."));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err((_, err)) => return Err(Error::os(Some(err as i32), err.desc())),
        }
    };
    op()
}

#[cfg(not(unix))]
fn with_power_lock<T>(_root: &Root, op: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    op()
}

// ---------------------------------------------------------------------------
// Module state & worker
// ---------------------------------------------------------------------------

struct PowerCache {
    supported: bool,
    reason: String,
    retry_at: Duration,
    bios: String,
    layout: Option<PowerLedLayout>,
}

struct Inner {
    store: Option<Store>,
    ring_error: String,
    power_error: String,
    pending_error: String,
    last_unreadable: String,
    power_cache: Option<PowerCache>,
    settle_until: Option<Instant>,
    settle_force: bool,
}

impl Inner {
    fn store(&mut self, env: &Env) -> Store {
        let reopen = self.store.as_ref().is_none_or(|s| s.lost().is_some());
        if reopen {
            self.store = Some(Store::open(&env.diag, &env.settings, "rgb_settings"));
        }
        self.store.as_ref().unwrap().clone()
    }

    fn combined_error(&self) -> String {
        if !self.pending_error.is_empty() {
            return self.pending_error.clone();
        }
        match (self.ring_error.is_empty(), self.power_error.is_empty()) {
            (true, true) => String::new(),
            (false, true) => self.ring_error.clone(),
            (true, false) => self.power_error.clone(),
            (false, false) => format!("{} {}", self.ring_error, self.power_error),
        }
    }
}

/// Joystick-ring and power-button lighting module.
pub struct Rgb {
    inner: Arc<Mutex<Inner>>,
    hw: Arc<dyn RgbHw>,
    monitor: RefCell<Option<Monitor>>,
}

impl Rgb {
    /// Create the module.
    pub fn new(_env: &Env) -> Self {
        Self::with_hw(Arc::new(RealHw))
    }

    fn with_hw(hw: Arc<dyn RgbHw>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                store: None,
                ring_error: String::new(),
                power_error: String::new(),
                pending_error: String::new(),
                last_unreadable: String::new(),
                power_cache: None,
                settle_until: None,
                settle_force: false,
            })),
            hw,
            monitor: RefCell::new(None),
        }
    }

    fn worker(&self) -> Worker {
        Worker {
            inner: self.inner.clone(),
            hw: self.hw.clone(),
        }
    }
}

#[derive(Clone)]
struct Worker {
    inner: Arc<Mutex<Inner>>,
    hw: Arc<dyn RgbHw>,
}

impl Worker {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn load_state(&self, env: &Env) -> Result<RgbState, Error> {
        let store = self.lock().store(env);
        if let Some(lost) = store.lost() {
            return Err(Error::refusal(format!(
                "Saved lighting ownership could not be recovered. {lost}"
            )));
        }
        let raw = store.get("state")?.unwrap_or_else(|| json!({}));
        Ok(RgbState::sanitize(&raw, true))
    }

    fn save_state(&self, env: &Env, state: &RgbState) -> Result<(), Error> {
        let clean = RgbState::sanitize(&state.to_json(), true);
        let store = self.lock().store(env);
        store.set("state", clean.to_json())?;
        store.commit()
    }

    fn ensure_settings_file(&self, env: &Env) -> Result<(), Error> {
        let state = self.load_state(env)?;
        if !env.settings.join("rgb_settings.json").exists() {
            self.save_state(env, &state)?;
        }
        Ok(())
    }

    fn channel_maxima(&self, path: &Path) -> Result<[i64; 3], Error> {
        let order: Vec<String> = self
            .hw
            .read_attr(&path.join("multi_index"))?
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        if order != ["red", "green", "blue"] {
            return Err(Error::other("unexpected RGB channel order"));
        }
        let maxima = match self.hw.read_attr(&path.join("multi_max_intensity")) {
            Ok(raw) => parse_triplet(&raw)?,
            Err(err) if err.errno() == Some(dk::ENOENT) => {
                let max_b = parse_int(&self.hw.read_attr(&path.join("max_brightness"))?)
                    .ok_or_else(|| Error::other("invalid max_brightness"))?;
                if max_b != 100 {
                    return Err(Error::other("unexpected legacy brightness range"));
                }
                [255, 255, 255]
            }
            Err(err) => return Err(err),
        };
        if maxima.iter().any(|&v| v <= 0 || v > 255) {
            return Err(Error::other("invalid RGB channel limits"));
        }
        Ok(maxima)
    }

    fn rgb_capability(&self, root: &Root) -> (Option<PathBuf>, String) {
        let Some(iface) = rgb_interface(root) else {
            return (
                None,
                "RGB control requires a Lenovo Legion Go console.".into(),
            );
        };
        let real = match self.hw.resolve_led(root, &iface) {
            Ok(real) => real,
            Err(reason) => return (None, reason),
        };
        for attr in REQUIRED_RW.iter().chain(REQUIRED_RO.iter()) {
            let p = real.join(attr);
            let Ok(info) = std::fs::symlink_metadata(&p) else {
                return (
                    None,
                    format!("The joystick-ring interface is incomplete ({attr} missing)."),
                );
            };
            if info.file_type().is_symlink() || !info.is_file() {
                return (
                    None,
                    format!("Unexpected joystick-ring attribute type: {attr}."),
                );
            }
        }
        for attr in REQUIRED_RW {
            if !self.hw.is_writable(&real.join(attr)) {
                return (
                    None,
                    format!("The joystick-ring attribute {attr} is not writable."),
                );
            }
        }
        let cap: Result<(), Error> = (|| {
            let enabled: HashSet<String> = self
                .hw
                .read_attr(&real.join("enabled_index"))?
                .split_whitespace()
                .map(ToOwned::to_owned)
                .collect();
            let profiles = self.hw.read_attr(&real.join("profile_range"))?;
            let modes: HashSet<String> = self
                .hw
                .read_attr(&real.join("mode_index"))?
                .split_whitespace()
                .map(ToOwned::to_owned)
                .collect();
            let effects: HashSet<String> = self
                .hw
                .read_attr(&real.join("effect_index"))?
                .split_whitespace()
                .map(ToOwned::to_owned)
                .collect();
            let speed_range = self.hw.read_attr(&real.join("speed_range"))?;
            let maxima = self.channel_maxima(&real)?;
            let max_brightness = parse_int(&self.hw.read_attr(&real.join("max_brightness"))?)
                .ok_or_else(|| Error::other("invalid max_brightness"))?;
            if !enabled.contains("true")
                || !enabled.contains("false")
                || profiles != "1-3"
                || !modes.contains("custom")
                || !RGB_EFFECTS.iter().all(|e| effects.contains(*e))
                || speed_range != "0-100"
                || maxima.iter().any(|&v| v <= 0 || v > 255)
                || !(1..=255).contains(&max_brightness)
            {
                return Err(Error::new(
                    ABI,
                    "The joystick-ring driver ABI is not a supported layout.",
                ));
            }
            Ok(())
        })();
        match cap {
            Ok(()) => (Some(real), String::new()),
            Err(err) if err.name() == ABI => (None, err.message().to_owned()),
            Err(_) => (
                None,
                "The joystick-ring capability data could not be read.".into(),
            ),
        }
    }

    fn write_attr(&self, op: &Op, path: &Path, attr: &str, value: &str, force: bool) -> bool {
        let target = path.join(attr);
        let Ok(expected) = normalise_attr(attr, value) else {
            return false;
        };
        if !force {
            let current = match self.hw.read_attr(&target) {
                Ok(raw) => normalise_attr(attr, &raw).ok(),
                // hid-lenovo-go refuses to show a profile outside 1..3 but accepts writing one.
                Err(err) if err.errno() == Some(EINVAL) => None,
                Err(err) => {
                    op.event("attribute_write")
                        .warning()
                        .error(&err)
                        .with(Key::Attribute, attr)
                        .with(Key::Outcome, "failed")
                        .repeat()
                        .log();
                    return false;
                }
            };
            if current.as_deref() == Some(expected.as_str()) {
                return true;
            }
        }
        let payload = format!("{}\n", value.trim());
        let timeout = match self.hw.write_raw(&target, payload.as_bytes()) {
            Ok(written) if written == payload.len() => None,
            Ok(written) => {
                op.event("attribute_write")
                    .warning()
                    .with(Key::Attribute, attr)
                    .with(Key::Reason, "short_write")
                    .with(Key::Bytes, written)
                    .repeat()
                    .log();
                return false;
            }
            // hid-lenovo-go can report a timeout for a value the pad took, so the reads decide.
            Err(err) if err.errno() == Some(ETIMEDOUT) => Some(err),
            Err(err) => {
                op.event("attribute_write")
                    .warning()
                    .error(&err)
                    .with(Key::Attribute, attr)
                    .with(Key::Outcome, "failed")
                    .repeat()
                    .log();
                return false;
            }
        };
        // MCU-backed sysfs reads can briefly report the preceding configuration.
        // Wait only for readback of this write; never replay it.
        let deadline = op.env.clock.now() + Duration::from_millis(250);
        for _ in 0..14 {
            let actual = match self.hw.read_attr(&target) {
                Ok(raw) => normalise_attr(attr, &raw).ok(),
                Err(err) if attr == "profile" && err.errno() == Some(EINVAL) => None,
                Err(err) => {
                    op.event("attribute_write")
                        .warning()
                        .error(timeout.as_ref().unwrap_or(&err))
                        .with(Key::Attribute, attr)
                        .with(Key::Outcome, "failed")
                        .repeat()
                        .log();
                    return false;
                }
            };
            if actual.as_deref() == Some(expected.as_str()) {
                return true;
            }
            if op.env.clock.now() >= deadline {
                break;
            }
            op.env.clock.wait(Duration::from_millis(20));
        }
        let event = op
            .event("attribute_write")
            .warning()
            .with(Key::Attribute, attr)
            .with(Key::Reason, "readback_unconfirmed");
        match &timeout {
            Some(err) => event.error(err),
            None => event,
        }
        .repeat()
        .log();
        false
    }

    fn read_rgb_snapshot_once(&self, path: &Path) -> Option<RgbSnapshot> {
        let mut last_attr = "multi_index";
        let read = |name: &'static str, slot: &mut &'static str| -> Result<String, Error> {
            *slot = name;
            self.hw.read_attr(&path.join(name))
        };
        let res: Result<RgbSnapshot, ()> = (|| {
            let maxima = self.channel_maxima(path).map_err(|_| ())?;
            let rgb = parse_triplet(&read("multi_intensity", &mut last_attr).map_err(|_| ())?)
                .map_err(|_| ())?;
            let brightness_max =
                parse_int(&read("max_brightness", &mut last_attr).map_err(|_| ())?).ok_or(())?;
            let brightness =
                parse_int(&read("brightness", &mut last_attr).map_err(|_| ())?).ok_or(())?;
            let speed = parse_int(&read("speed", &mut last_attr).map_err(|_| ())?).ok_or(())?;
            let enabled_text = read("enabled", &mut last_attr)
                .map_err(|_| ())?
                .to_ascii_lowercase();
            let mode = read("mode", &mut last_attr)
                .map_err(|_| ())?
                .to_ascii_lowercase();
            let effect = read("effect", &mut last_attr)
                .map_err(|_| ())?
                .to_ascii_lowercase();
            let profile = self
                .hw
                .read_attr(&path.join("profile"))
                .ok()
                .and_then(|s| parse_int(&s));
            let enabled = match enabled_text.as_str() {
                "true" => true,
                "false" => false,
                _ => {
                    self.lock().last_unreadable = "enabled invalid".into();
                    return Err(());
                }
            };
            self.lock().last_unreadable = "value out of range".into();
            RgbSnapshot::sanitize(&json!({
                "profile": profile,
                "mode": mode,
                "effect": effect,
                "brightness": brightness,
                "brightness_max": brightness_max,
                "rgb": rgb,
                "rgb_max": maxima,
                "speed": speed,
                "enabled": enabled,
            }))
            .ok_or(())
        })();
        match res {
            Ok(snap) => Some(snap),
            Err(()) => {
                let mut inner = self.lock();
                if inner.last_unreadable != "enabled invalid"
                    && inner.last_unreadable != "value out of range"
                {
                    inner.last_unreadable = format!("{last_attr} unreadable");
                }
                None
            }
        }
    }

    fn read_rgb_snapshot(&self, op: &Op, path: &Path) -> Option<RgbSnapshot> {
        for attempt in 0..3 {
            self.lock().last_unreadable.clear();
            if let Some(snap) = self.read_rgb_snapshot_once(path) {
                return Some(snap);
            }
            if attempt < 2 {
                op.env.clock.wait(Duration::from_millis(20));
            }
        }
        None
    }

    /// When `profile` is out of range (EINVAL), `hid-lenovo-go` also refuses to read `effect`/`speed`
    /// until profile 3 is written. Seed profile 3 once and re-read so enabling control is not stuck.
    fn read_rgb_snapshot_recovering_profile(&self, op: &Op, path: &Path) -> Option<RgbSnapshot> {
        if let Some(snap) = self.read_rgb_snapshot(op, path) {
            return Some(snap);
        }
        let profile_einval = self
            .hw
            .read_attr(&path.join("profile"))
            .is_err_and(|e| e.errno() == Some(EINVAL));
        if profile_einval && self.write_attr(op, path, "profile", &RGB_PROFILE.to_string(), true) {
            return self.read_rgb_snapshot(op, path);
        }
        None
    }

    fn apply_rgb_snapshot(
        &self,
        op: &Op,
        path: &Path,
        snapshot: &RgbSnapshot,
        force: bool,
    ) -> bool {
        let Ok(maxima) = self.channel_maxima(path) else {
            return false;
        };
        let Ok(raw_max) = self.hw.read_attr(&path.join("max_brightness")) else {
            return false;
        };
        let Some(brightness_max) = parse_int(&raw_max).filter(|&b| (1..=255).contains(&b)) else {
            return false;
        };
        let snapshot = snapshot.scaled(maxima, brightness_max);
        let current = self.read_rgb_snapshot(op, path);
        if snapshot.profile.is_none()
            && let Some(cur) = current
            && cur.mode == snapshot.mode
            && cur.effect == snapshot.effect
            && cur.brightness == snapshot.brightness
            && cur.rgb == snapshot.rgb
            && cur.speed == snapshot.speed
            && cur.enabled == snapshot.enabled
        {
            return true;
        }
        if !snapshot.enabled && !self.write_attr(op, path, "enabled", "false", force) {
            return false;
        }
        let profile = snapshot.profile.unwrap_or(RGB_PROFILE).to_string();
        let speed = snapshot.speed.to_string();
        let rgb = format!(
            "{} {} {}",
            snapshot.rgb[0], snapshot.rgb[1], snapshot.rgb[2]
        );
        let brightness = snapshot.brightness.to_string();
        let enabled = if snapshot.enabled { "true" } else { "false" };
        let writes = [
            ("profile", profile.as_str()),
            ("speed", speed.as_str()),
            ("multi_intensity", rgb.as_str()),
            ("brightness", brightness.as_str()),
            ("effect", snapshot.effect.as_str()),
            ("mode", snapshot.mode.as_str()),
            ("enabled", enabled),
        ];
        for (name, val) in writes {
            if !self.write_attr(op, path, name, val, force) {
                return false;
            }
        }
        true
    }

    fn apply_rgb_target(&self, op: &Op, state: &RgbState, force: bool) -> bool {
        let (Some(path), _) = self.rgb_capability(&op.env.root) else {
            return false;
        };
        if !state.rings_enabled {
            return self.write_attr(op, &path, "enabled", "false", force);
        }
        let Ok(maxima) = self.channel_maxima(&path) else {
            return false;
        };
        let Ok(raw_max) = self.hw.read_attr(&path.join("max_brightness")) else {
            return false;
        };
        let Some(brightness_max) = parse_int(&raw_max) else {
            return false;
        };
        let target = state.target_for_maxima(maxima, brightness_max);
        self.apply_rgb_snapshot(op, &path, &target, force)
    }

    fn power_capability(&self, op: &Op) -> (bool, String, Option<PowerLedLayout>, String) {
        let now = op.env.clock.now();
        {
            let inner = self.lock();
            if let Some(cache) = &inner.power_cache
                && (cache.supported || now < cache.retry_at)
            {
                return (
                    cache.supported,
                    cache.reason.clone(),
                    cache.layout,
                    cache.bios.clone(),
                );
            }
        }
        let retry_at = now + POWER_CAPABILITY_RETRY;
        let id = read_identity(&op.env.root);
        let device = Device::detect(&op.env.root);
        let cache = match power_led_layout(&id.family, &id.product, &id.board, &device) {
            None => PowerCache {
                supported: false,
                reason: "Power-button light control is not available on this console.".into(),
                retry_at,
                bios: String::new(),
                layout: None,
            },
            Some(layout) => match self.hw.read_dsdt(&op.env.root) {
                Err(_) => PowerCache {
                    supported: false,
                    reason: "The BIOS ACPI table could not be read.".into(),
                    retry_at,
                    bios: String::new(),
                    layout: None,
                },
                Ok(data) if !power_led_layout_ok(&data, layout) => PowerCache {
                    supported: false,
                    reason: "Power-button light is unavailable: this BIOS uses a different ACPI layout for it.".into(),
                    retry_at,
                    bios: String::new(),
                    layout: None,
                },
                Ok(_) if !self.hw.dev_mem_ready(&op.env.root) => PowerCache {
                    supported: false,
                    reason: "The verified power-button interface is unavailable.".into(),
                    retry_at,
                    bios: String::new(),
                    layout: None,
                },
                Ok(_) => PowerCache {
                    supported: true,
                    reason: String::new(),
                    retry_at,
                    bios: id.bios,
                    layout: Some(layout),
                },
            },
        };
        let result = (
            cache.supported,
            cache.reason.clone(),
            cache.layout,
            cache.bios.clone(),
        );
        self.lock().power_cache = Some(cache);
        result
    }

    fn read_power_led(&self, op: &Op) -> Option<bool> {
        let (supported, _, Some(layout), _) = self.power_capability(op) else {
            return None;
        };
        if !supported {
            return None;
        }
        match self.hw.read_power_mmio(&op.env.root, layout) {
            Ok(byte) => Some((byte & layout.mask()) == 0),
            Err(exc) => {
                op.event("power_led_access")
                    .warning()
                    .error(&exc)
                    .with(Key::Stage, "read")
                    .with(Key::Attribute, "power_led")
                    .repeat()
                    .log();
                None
            }
        }
    }

    fn write_power_led(&self, op: &Op, enabled: bool) -> bool {
        let (supported, _, Some(layout), _) = self.power_capability(op) else {
            return false;
        };
        if !supported {
            return false;
        }
        match self.hw.write_power_mmio(&op.env.root, layout, enabled) {
            Ok(true) => true,
            Ok(false) => {
                op.event("power_led_access")
                    .warning()
                    .with(Key::Stage, "write")
                    .with(Key::Attribute, "power_led")
                    .with(Key::Reason, "readback_unconfirmed")
                    .repeat()
                    .log();
                false
            }
            Err(exc) => {
                op.event("power_led_access")
                    .warning()
                    .error(&exc)
                    .with(Key::Stage, "write")
                    .with(Key::Attribute, "power_led")
                    .repeat()
                    .log();
                false
            }
        }
    }

    fn restore_transaction(&self, op: &Op, pending: &PendingTx) -> Result<bool, Error> {
        let mut ok = true;
        if let Some(before_rgb) = &pending.before_rgb {
            let (path, _) = self.rgb_capability(&op.env.root);
            ok = path
                .as_ref()
                .is_some_and(|p| self.apply_rgb_snapshot(op, p, before_rgb, true))
                && ok;
        }
        if let Some(before_power) = pending.before_power {
            ok = self.write_power_led(op, before_power) && ok;
        }
        if ok {
            self.save_state(&op.env, &pending.previous)?;
        }
        Ok(ok)
    }

    fn recover_pending(&self, op: &Op) -> Result<bool, Error> {
        let state = self.load_state(&op.env)?;
        let Some(pending) = &state.pending else {
            self.lock().pending_error.clear();
            return Ok(true);
        };
        let restored = match self.restore_transaction(op, pending) {
            Ok(r) => r,
            Err(exc) => {
                op.transition("transaction_recovery", "failed")
                    .warning()
                    .error(&exc)
                    .with(Key::Pending, true)
                    .log();
                return Err(exc);
            }
        };
        let ev = op
            .transition(
                "transaction_recovery",
                if restored { "confirmed" } else { "failed" },
            )
            .with(Key::Restored, restored)
            .with(Key::Pending, !restored);
        if restored {
            ev.log();
            self.lock().pending_error.clear();
        } else {
            ev.warning().log();
        }
        Ok(restored)
    }

    fn transaction(
        &self,
        op: &Op,
        current: &RgbState,
        candidate: &RgbState,
        before_rgb: Option<RgbSnapshot>,
        before_power: Option<bool>,
        apply: impl FnOnce() -> bool,
    ) -> (bool, String) {
        let mut previous = current.clone();
        previous.pending = None;
        let mut candidate = candidate.clone();
        candidate.pending = None;

        let pending = if before_rgb.is_some() || before_power.is_some() {
            let p = PendingTx {
                previous: Box::new(previous.clone()),
                before_rgb,
                before_power,
            };
            let mut staged = previous.clone();
            staged.pending = Some(p.clone());
            if let Err(exc) = self.save_state(&op.env, &staged) {
                return (
                    false,
                    format!("Could not create the recovery record: {}", shown(&exc)),
                );
            }
            Some(p)
        } else {
            None
        };

        let applied = apply();
        let detail = if applied {
            match self.save_state(&op.env, &candidate) {
                Ok(()) => return (true, String::new()),
                Err(exc) => format!("Could not save the new setting: {}", shown(&exc)),
            }
        } else {
            "The hardware did not confirm the complete change.".into()
        };

        if let Some(pending) = pending {
            let (rolled_back, rollback_err) = match self.restore_transaction(op, &pending) {
                Ok(r) => (r, None),
                Err(exc) => (false, Some(exc)),
            };
            if !rolled_back {
                let mut ev = op
                    .event("rollback")
                    .with(Key::Reason, "recovery_unconfirmed")
                    .with(Key::Restored, false)
                    .with(Key::Pending, true)
                    .repeat();
                ev = match &rollback_err {
                    Some(e) => ev.failure().error(e),
                    None => ev.warning(),
                };
                ev.log();
                return (
                    false,
                    format!("{detail} Automatic recovery still needs to finish."),
                );
            }
        }
        (false, detail)
    }

    fn status(&self, op: &Op) -> Result<Value, Error> {
        let state = self.load_state(&op.env)?;
        let (path, rgb_reason) = self.rgb_capability(&op.env.root);
        let rgb_current = if let Some(ref p) = path {
            let _held = op.controller()?;
            self.read_rgb_snapshot(op, p)
        } else {
            None
        };
        let (power_supported, power_reason, power_layout, power_bios) = self.power_capability(op);
        let power_current = if power_supported {
            self.read_power_led(op)
        } else {
            None
        };
        let mut rgb_drift = false;
        if state.control_enabled
            && let (Some(p), Some(cur)) = (&path, &rgb_current)
        {
            rgb_drift = match (
                self.channel_maxima(p),
                self.hw
                    .read_attr(&p.join("max_brightness"))
                    .ok()
                    .and_then(|s| parse_int(&s)),
            ) {
                (Ok(maxima), Some(max_b)) => !state.matches_snapshot(cur, maxima, max_b),
                _ => true,
            };
        }
        let power_drift = state.power_led_managed
            && power_current.is_some_and(|cur| cur != state.power_led_enabled);

        let error = {
            let mut inner = self.lock();
            if rgb_current.is_some() && (!state.control_enabled || !rgb_drift) {
                inner.ring_error.clear();
            }
            if power_current.is_some() && (!state.power_led_managed || !power_drift) {
                inner.power_error.clear();
            }
            inner.combined_error()
        };

        let effects: Vec<Value> = RGB_EFFECT_LABELS
            .iter()
            .map(|(id, label)| json!({"id": id, "label": label}))
            .collect();
        Ok(json!({
            "settings": state.settings_json(),
            "rgb": {
                "supported": path.is_some(),
                "reason": rgb_reason,
                "current": rgb_current.as_ref().map(RgbSnapshot::to_json),
                "effects": effects,
                "drift": rgb_drift,
            },
            "power_led": {
                "supported": power_supported,
                "reason": power_reason,
                "current": power_current,
                "managed": state.power_led_managed,
                "drift": power_drift,
                "bios": if power_supported { power_bios } else { String::new() },
                "beta": power_supported && power_layout.is_some_and(|l| l.beta),
            },
            "recovery_required": state.pending.is_some(),
            "error": error,
        }))
    }

    fn reconcile(&self, op: &Op, force: bool, force_ring: bool) -> Result<bool, Error> {
        let _held = op.controller()?;
        if !self.recover_pending(op)? {
            self.lock().pending_error =
                "An interrupted lighting change still requires recovery.".into();
            op.transition("reconcile", "recovery_pending")
                .warning()
                .with(Key::Pending, true)
                .with(Key::Reason, "recovery_pending")
                .log();
            return Ok(false);
        }
        let state = self.load_state(&op.env)?;
        let mut all_ok = true;
        let mut failure = "";
        let mut unreadable = String::new();

        if state.control_enabled {
            let (path, reason) = self.rgb_capability(&op.env.root);
            let Some(path) = path else {
                all_ok = false;
                failure = "ring_unavailable";
                self.lock().ring_error = if reason.is_empty() {
                    "The joystick-ring state could not be read.".into()
                } else {
                    reason
                };
                // continue to power_led below
                return self.finish_reconcile(op, &state, force, all_ok, failure, unreadable);
            };
            let current = self.read_rgb_snapshot(op, &path);
            if current.is_none() {
                unreadable = self.lock().last_unreadable.clone();
            }
            let drifted = match &current {
                None => true,
                Some(cur) => match (
                    self.channel_maxima(&path),
                    self.hw
                        .read_attr(&path.join("max_brightness"))
                        .ok()
                        .and_then(|s| parse_int(&s)),
                ) {
                    (Ok(maxima), Some(max_b)) => !state.matches_snapshot(cur, maxima, max_b),
                    _ => true,
                },
            };
            if force || force_ring || drifted {
                if self.apply_rgb_target(op, &state, force || force_ring) {
                    self.lock().ring_error.clear();
                } else {
                    all_ok = false;
                    failure = if current.is_none() {
                        "ring_unavailable"
                    } else {
                        "ring_write_unconfirmed"
                    };
                    self.lock().ring_error = if current.is_none() {
                        "The joystick-ring state could not be read.".into()
                    } else {
                        "The joystick-ring settings could not be applied.".into()
                    };
                }
            } else {
                self.lock().ring_error.clear();
            }
        } else {
            self.lock().ring_error.clear();
        }

        self.finish_reconcile(op, &state, force, all_ok, failure, unreadable)
    }

    fn finish_reconcile(
        &self,
        op: &Op,
        state: &RgbState,
        force: bool,
        mut all_ok: bool,
        mut failure: &'static str,
        unreadable: String,
    ) -> Result<bool, Error> {
        if state.power_led_managed {
            match self.read_power_led(op) {
                None => {
                    all_ok = false;
                    failure = "power_unavailable";
                    let (_, reason, _, _) = self.power_capability(op);
                    self.lock().power_error = if reason.is_empty() {
                        "Power-button state is unavailable.".into()
                    } else {
                        reason
                    };
                }
                Some(cur) if force || cur != state.power_led_enabled => {
                    if self.write_power_led(op, state.power_led_enabled) {
                        self.lock().power_error.clear();
                    } else {
                        all_ok = false;
                        failure = "power_write_unconfirmed";
                        self.lock().power_error =
                            "The power-button light could not be updated.".into();
                    }
                }
                Some(_) => {
                    self.lock().power_error.clear();
                }
            }
        } else {
            self.lock().power_error.clear();
        }
        let reason_str = if all_ok {
            "confirmed".to_owned()
        } else {
            let base = if failure.is_empty() {
                "hardware_unconfirmed"
            } else {
                failure
            };
            if unreadable.is_empty() {
                base.to_owned()
            } else {
                format!("{base} ({unreadable})")
            }
        };
        let ev = op
            .transition("reconcile", if all_ok { "confirmed" } else { failure })
            .with(Key::Reason, reason_str.as_str())
            .baseline();
        if all_ok {
            ev.log();
        } else {
            ev.warning().log();
        }
        Ok(all_ok)
    }

    fn locked_change(
        &self,
        op: &Op,
        change: impl FnOnce(&Self, &Op) -> Result<(bool, String), Error>,
    ) -> Result<Value, Error> {
        let (success, error) = {
            let _held = op.controller()?;
            if !self.recover_pending(op)? {
                (false, "Automatic recovery must finish first.".into())
            } else {
                change(self, op)?
            }
        };
        let status = self.status(op)?;
        if success {
            Ok(ok(Some(status)))
        } else {
            Ok(fail(error, Some(status)))
        }
    }

    fn set_control_enabled(&self, op: &Op, enabled: bool) -> Result<(bool, String), Error> {
        let state = self.load_state(&op.env)?;
        if state.control_enabled == enabled {
            return Ok((true, String::new()));
        }
        let (path, reason) = self.rgb_capability(&op.env.root);
        let Some(path) = path else {
            return Ok((
                false,
                if reason.is_empty() {
                    "The joystick-ring state could not be read.".into()
                } else {
                    reason
                },
            ));
        };
        let mut candidate = state.clone();
        if enabled {
            let Some(before) = self.read_rgb_snapshot_recovering_profile(op, &path) else {
                return Ok((
                    false,
                    if reason.is_empty() {
                        "The joystick-ring state could not be read.".into()
                    } else {
                        reason
                    },
                ));
            };
            if !candidate.configured {
                candidate.seed_from_snapshot(&before);
            }
            candidate.original_rgb = Some(before.clone());
            candidate.control_enabled = true;
            let (ok, err) = self.transaction(op, &state, &candidate, Some(before), None, || {
                self.apply_rgb_target(op, &candidate, true)
            });
            if ok {
                self.lock().ring_error.clear();
            }
            Ok((ok, err))
        } else {
            let Some(original) = candidate.original_rgb.clone() else {
                return Ok((
                    false,
                    "The original joystick-ring state is unavailable.".into(),
                ));
            };
            let before = self.read_rgb_snapshot(op, &path);
            candidate.control_enabled = false;
            candidate.original_rgb = None;
            let (ok, err) = self.transaction(op, &state, &candidate, before, None, || {
                self.apply_rgb_snapshot(op, &path, &original, true)
            });
            if ok {
                self.lock().ring_error.clear();
            }
            Ok((ok, err))
        }
    }

    fn set_rgb_field(
        &self,
        op: &Op,
        update: impl FnOnce(&mut RgbState),
    ) -> Result<(bool, String), Error> {
        let state = self.load_state(&op.env)?;
        if !state.control_enabled {
            return Ok((false, "Enable RGB control first.".into()));
        }
        let (path, reason) = self.rgb_capability(&op.env.root);
        let before = path
            .as_ref()
            .and_then(|p| self.read_rgb_snapshot_recovering_profile(op, p));
        let (Some(_path), Some(before)) = (path, before) else {
            return Ok((
                false,
                if reason.is_empty() {
                    "The joystick-ring state could not be read.".into()
                } else {
                    reason
                },
            ));
        };
        let mut candidate = state.clone();
        update(&mut candidate);
        candidate = RgbState::sanitize(&candidate.to_json(), false);
        let (ok, err) = self.transaction(op, &state, &candidate, Some(before), None, || {
            self.apply_rgb_target(op, &candidate, false)
        });
        if ok {
            self.lock().ring_error.clear();
        }
        Ok((ok, err))
    }

    fn set_power_led(&self, op: &Op, enabled: bool) -> Result<(bool, String), Error> {
        let (supported, reason, _, _) = self.power_capability(op);
        let before = if supported {
            self.read_power_led(op)
        } else {
            None
        };
        let Some(before) = before else {
            return Ok((
                false,
                if reason.is_empty() {
                    "The power-button state could not be read.".into()
                } else {
                    reason
                },
            ));
        };
        let state = self.load_state(&op.env)?;
        let mut candidate = state.clone();
        if !candidate.power_led_managed {
            candidate.power_led_original_enabled = Some(before);
        }
        candidate.power_led_managed = true;
        candidate.power_led_enabled = enabled;
        let (ok, err) = self.transaction(op, &state, &candidate, None, Some(before), || {
            self.write_power_led(op, enabled)
        });
        if ok {
            self.lock().power_error.clear();
        }
        Ok((ok, err))
    }

    fn restore_original(&self, op: &Op) -> Result<(bool, String), Error> {
        let state = self.load_state(&op.env)?;
        let mut before_rgb: Option<RgbSnapshot> = None;
        let mut before_power: Option<bool> = None;
        let mut rgb_restore: Option<(PathBuf, RgbSnapshot)> = None;
        let mut power_restore: Option<bool> = None;
        let mut candidate = state.clone();

        if state.control_enabled {
            let (path, reason) = self.rgb_capability(&op.env.root);
            let Some(path) = path else {
                return Ok((
                    false,
                    if reason.is_empty() {
                        "The joystick-ring state could not be restored.".into()
                    } else {
                        reason
                    },
                ));
            };
            let Some(original) = state.original_rgb.clone() else {
                return Ok((
                    false,
                    "The joystick-ring state could not be restored.".into(),
                ));
            };
            // Reading the current state is optional here: restoring a saved original must
            // still work even if the driver's profile is currently unreadable.
            before_rgb = self.read_rgb_snapshot(op, &path);
            rgb_restore = Some((path, original));
            candidate.control_enabled = false;
            candidate.original_rgb = None;
        }
        if state.power_led_managed {
            let cur = self.read_power_led(op);
            let orig = state.power_led_original_enabled;
            let (Some(cur), Some(orig)) = (cur, orig) else {
                return Ok((
                    false,
                    "The power-button state could not be restored.".into(),
                ));
            };
            before_power = Some(cur);
            power_restore = Some(orig);
            candidate.power_led_managed = false;
            candidate.power_led_original_enabled = None;
            candidate.power_led_enabled = orig;
        }
        if rgb_restore.is_none() && power_restore.is_none() {
            let mut inner = self.lock();
            inner.ring_error.clear();
            inner.power_error.clear();
            return Ok((true, String::new()));
        }
        let (ok, err) = self.transaction(op, &state, &candidate, before_rgb, before_power, || {
            let mut results = Vec::new();
            if let Some((ref path, ref orig)) = rgb_restore {
                results.push(self.apply_rgb_snapshot(op, path, orig, true));
            }
            if let Some(orig_power) = power_restore {
                results.push(self.write_power_led(op, orig_power));
            }
            results.into_iter().all(|r| r)
        });
        if ok {
            let mut inner = self.lock();
            inner.ring_error.clear();
            inner.power_error.clear();
        }
        Ok((ok, err))
    }

    fn uninstall_restore(&self, op: &Op) -> Result<bool, Error> {
        let _held = op.controller()?;
        if !self.recover_pending(op)? {
            return Ok(false);
        }
        let state = self.load_state(&op.env)?;
        let mut ok = true;
        if state.control_enabled
            && let Some(original) = &state.original_rgb
        {
            let (path, _) = self.rgb_capability(&op.env.root);
            ok = path
                .as_ref()
                .is_some_and(|p| self.apply_rgb_snapshot(op, p, original, true))
                && ok;
        }
        if state.power_led_managed
            && let Some(orig_power) = state.power_led_original_enabled
        {
            ok = self.write_power_led(op, orig_power) && ok;
        }
        Ok(ok)
    }
}

async fn reapply(op: &Op, worker: &Worker) -> Result<bool, Error> {
    {
        let mut inner = worker.lock();
        inner.settle_until = Some(Instant::now() + STARTUP_SETTLE);
        inner.settle_force = true;
    }
    let deadline = Instant::now() + REAPPLY_WAIT;
    loop {
        let w = worker.clone();
        let needs_rgb = op
            .blocking(move |op| Ok(w.load_state(&op.env)?.control_enabled))
            .await?;
        let w = worker.clone();
        let success = op.blocking(move |op| w.reconcile(op, true, false)).await?;
        if success || !needs_rgb || Instant::now() >= deadline {
            return Ok(success);
        }
        op.sleep(REAPPLY_STEP).await?;
    }
}

async fn drift_loop(op: Op, worker: Worker) -> Result<(), Error> {
    let mut last_check = Instant::now();
    let mut retry_pending = false;
    let mut retry_delay = RESUME_CHECK;
    let mut resume = ResumeWatch::new(&op.env.clock);
    loop {
        op.wait_stop(RESUME_CHECK).await?;
        if op.env.shared.paused() {
            continue;
        }
        if resume.resumed() {
            let ok = match reapply(&op, &worker).await {
                Ok(ok) => ok,
                Err(exc) if exc.name() == STOPPED => return Err(exc),
                Err(exc) => {
                    if exc.name() != PAUSED {
                        op.event("resume_reapply")
                            .warning()
                            .error(&exc)
                            .repeat()
                            .log();
                    }
                    false
                }
            };
            retry_pending = !ok;
            retry_delay = RESUME_CHECK;
            last_check = Instant::now();
            continue;
        }
        let now = Instant::now();
        let (settling, wake_end) = {
            let mut inner = worker.lock();
            let settling = inner.settle_until.is_some_and(|until| now < until);
            let wake_end = !settling && inner.settle_force;
            if wake_end {
                inner.settle_force = false;
            }
            (settling, wake_end)
        };
        let interval = if retry_pending {
            retry_delay
        } else {
            DRIFT_INTERVAL
        };
        if settling || wake_end || now.saturating_duration_since(last_check) >= interval {
            let w = worker.clone();
            let confirmed = match op
                .blocking(move |op| w.reconcile(op, false, wake_end))
                .await
            {
                Ok(c) => c,
                Err(exc) if exc.name() == crate::core::work::STOPPED => return Err(exc),
                Err(exc) if exc.name() == PAUSED => {
                    // Refused before anything was written: made up for at the first check after the pause.
                    retry_pending = true;
                    worker.lock().settle_force |= wake_end;
                    continue;
                }
                Err(exc) => {
                    op.event("drift_verification_failed")
                        .warning()
                        .error(&exc)
                        .repeat()
                        .log();
                    false
                }
            };
            retry_pending = !confirmed;
            if confirmed || settling {
                retry_delay = RESUME_CHECK;
            } else {
                retry_delay = (retry_delay * 2).min(DRIFT_INTERVAL);
            }
            last_check = now;
        }
    }
}

async fn refuse(op: &Op, worker: Worker, msg: &str) -> Result<Value, Error> {
    let status = op.blocking(move |op| worker.status(op)).await?;
    Ok(fail(msg, Some(status)))
}

impl Module for Rgb {
    fn applicable<'a>(&'a self, env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        let console = device.console;
        let root = env.root.clone();
        Box::pin(async move {
            match console {
                None => Ok(false),
                Some(Console::Go2) => Ok(true),
                Some(Console::Go1 | Console::GoS) => {
                    dk::blocking(move || {
                        Ok(rgb_interface(&root).is_some_and(|i| {
                            std::fs::symlink_metadata(root.path(i.led_rel)).is_ok()
                        }))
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
            if let Err(exc) = op.blocking(move |op| w.ensure_settings_file(&op.env)).await {
                op.event("startup_failed").failure().error(&exc).log();
                return Err(exc);
            }
            worker.lock().settle_until = Some(Instant::now() + STARTUP_SETTLE);
            let w = worker.clone();
            let _ = op.blocking(move |op| w.reconcile(op, false, true)).await?;
            if self.monitor.borrow().is_none() {
                let w = worker.clone();
                *self.monitor.borrow_mut() = Some(op.monitor(move |op| drift_loop(op, w)));
            }
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        let worker = self.worker();
        Box::pin(async move {
            match rpc {
                "rgb_get_status" => op.blocking(move |op| worker.status(op)).await,
                "rgb_set_control_enabled" => {
                    let Some(Value::Bool(enabled)) = args.first() else {
                        return refuse(&op, worker, "enabled must be a boolean").await;
                    };
                    let enabled = *enabled;
                    op.blocking(move |op| {
                        worker.locked_change(op, move |w, op| w.set_control_enabled(op, enabled))
                    })
                    .await
                }
                "rgb_set_rings_enabled" => {
                    let Some(Value::Bool(enabled)) = args.first() else {
                        return refuse(&op, worker, "enabled must be a boolean").await;
                    };
                    let enabled = *enabled;
                    op.blocking(move |op| {
                        worker.locked_change(op, move |w, op| {
                            w.set_rgb_field(op, |s| {
                                s.rings_enabled = enabled;
                                if enabled {
                                    s.lit();
                                }
                            })
                        })
                    })
                    .await
                }
                "rgb_set_effect" => {
                    let Some(effect) = args
                        .first()
                        .and_then(Value::as_str)
                        .map(str::to_ascii_lowercase)
                        .filter(|e| RGB_EFFECTS.contains(&e.as_str()))
                    else {
                        return refuse(&op, worker, "unsupported lighting effect").await;
                    };
                    op.blocking(move |op| {
                        worker.locked_change(op, move |w, op| {
                            w.set_rgb_field(op, |s| {
                                s.effect = effect;
                                s.lit();
                            })
                        })
                    })
                    .await
                }
                "rgb_set_color" => {
                    let hue = args.first().and_then(|v| match v {
                        Value::Number(n) => n.as_i64(),
                        _ => None,
                    });
                    let sat = args.get(1).and_then(|v| match v {
                        Value::Number(n) => n.as_i64(),
                        _ => None,
                    });
                    let (Some(hue), Some(sat)) = (hue, sat) else {
                        return refuse(&op, worker, "color values must be integers").await;
                    };
                    if !(0..=359).contains(&hue) || !(0..=100).contains(&sat) {
                        return refuse(&op, worker, "color value is outside the supported range")
                            .await;
                    }
                    op.blocking(move |op| {
                        worker.locked_change(op, move |w, op| {
                            w.set_rgb_field(op, |s| {
                                s.hue = hue;
                                s.saturation = sat;
                                s.lit();
                            })
                        })
                    })
                    .await
                }
                "rgb_set_brightness" => {
                    let brightness = args.first().and_then(|v| match v {
                        Value::Number(n) => n.as_i64(),
                        _ => None,
                    });
                    let Some(brightness) = brightness.filter(|b| (0..=100).contains(b)) else {
                        return refuse(&op, worker, "brightness must be from 0 to 100").await;
                    };
                    op.blocking(move |op| {
                        worker.locked_change(op, move |w, op| {
                            w.set_rgb_field(op, |s| s.brightness = brightness)
                        })
                    })
                    .await
                }
                "rgb_set_speed" => {
                    let speed = args.first().and_then(|v| match v {
                        Value::Number(n) => n.as_i64(),
                        _ => None,
                    });
                    let Some(speed) = speed.filter(|s| (0..=100).contains(s)) else {
                        return refuse(&op, worker, "speed must be from 0 to 100").await;
                    };
                    op.blocking(move |op| {
                        worker.locked_change(op, move |w, op| {
                            w.set_rgb_field(op, |s| s.speed = speed)
                        })
                    })
                    .await
                }
                "rgb_set_power_led" => {
                    let Some(Value::Bool(enabled)) = args.first() else {
                        return refuse(&op, worker, "enabled must be a boolean").await;
                    };
                    let enabled = *enabled;
                    op.blocking(move |op| {
                        worker.locked_change(op, move |w, op| w.set_power_led(op, enabled))
                    })
                    .await
                }
                "rgb_restore_original" => {
                    op.blocking(move |op| worker.locked_change(op, |w, op| w.restore_original(op)))
                        .await
                }
                _ => Err(Error::refusal(format!("Unknown RGB call: {rpc}"))),
            }
        })
    }

    fn unload(&self, _op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            let handle = self.monitor.borrow_mut().take();
            if let Some(handle) = handle {
                handle.stop().await;
            }
            Ok(())
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            self.unload(op.clone()).await?;
            let restored = op
                .blocking(move |op| worker.uninstall_restore(op))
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
            let answer = op
                .blocking(move |op| worker.locked_change(op, |w, op| w.restore_original(op)))
                .await?;
            require_ok(&answer)
        })
    }

    fn resume(&self, op: Op) -> Fut<'_, Map<String, Value>> {
        let worker = self.worker();
        Box::pin(async move {
            op.blocking(move |op| {
                let s = worker.load_state(&op.env)?;
                let mut out = Map::new();
                out.insert("control_enabled".into(), json!(s.control_enabled));
                out.insert("power_led_managed".into(), json!(s.power_led_managed));
                out.insert("power_led_enabled".into(), json!(s.power_led_enabled));
                Ok(out)
            })
            .await
        })
    }

    fn restore(&self, op: Op, resume: Map<String, Value>) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            if resume.get("control_enabled") == Some(&Value::Bool(true)) {
                let w = worker.clone();
                let answer = op
                    .blocking(move |op| {
                        w.locked_change(op, |w, op| w.set_control_enabled(op, true))
                    })
                    .await?;
                require_ok(&answer)?;
            }
            if resume.get("power_led_managed") == Some(&Value::Bool(true))
                && let Some(Value::Bool(enabled)) = resume.get("power_led_enabled")
            {
                let enabled = *enabled;
                let w = worker.clone();
                let answer = op
                    .blocking(move |op| {
                        w.locked_change(op, move |w, op| w.set_power_led(op, enabled))
                    })
                    .await?;
                require_ok(&answer)?;
            }
            Ok(())
        })
    }

    fn controller_event(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.settle_until = Some(Instant::now() + STARTUP_SETTLE);
        inner.settle_force = true;
    }
}

#[cfg(test)]
mod tests;
