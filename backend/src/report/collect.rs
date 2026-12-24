// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The text of the device report (blocking). Only the fields named here are read, then the whole text passes
//! [`scrub`]. Nothing is written to hardware and no controller is opened; reads that run an ACPI/WMI method hold the
//! firmware lock one at a time like every other reader. Each section fails on its own ("unavailable: ..."), programs
//! get fixed arguments and a time limit, and no section starts after the report's.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use dk::{Error, Value};
use regex_lite::Regex;

use super::program::{self, Finished};
use super::{ec, logs};
use crate::core::root::read_text;
use crate::core::work::Shared;
use crate::core::{Root, Stop};
use crate::diag::quoted;
use crate::rgb::aml::read_dsdt_path;
use crate::tdp::ryzenadj;

/// How long one program may take.
pub(super) const COMMAND_LIMIT: Duration = Duration::from_secs(4);
/// RyzenAdj's: TDP's restore waits for its lock, and a stop has a few seconds in all.
pub(super) const RYZENADJ_LIMIT: Duration = Duration::from_secs(1);
const RYZENADJ_FOLDER: &str = "/var/lib/legiongo2companion-tdp";
/// Per listed folder: the report stays readable.
const MAX_ENTRIES: usize = 64;
/// Lenovo's are 83-116 KiB.
const DSDT_LIMIT: usize = 512 << 10;
const BUSCTL: &str = "/usr/bin/busctl";
const INPUTPLUMBER: &str = "org.shadowblip.InputPlumber";
const FWUPD: &str = "org.freedesktop.fwupd";
pub(super) const PRIVACY_NOTE: &str =
    "Read-only report. No serial numbers, MAC addresses, network names or user names.";
const DMI_FIELDS: [&str; 10] = [
    "sys_vendor",
    "product_name",
    "product_family",
    "product_version",
    "board_vendor",
    "board_name",
    "bios_vendor",
    "bios_version",
    "bios_date",
    "ec_firmware_release",
];
const OS_FIELDS: [&str; 4] = ["NAME", "VERSION_ID", "BUILD_ID", "VARIANT_ID"];
const ATTRIBUTE_FIELDS: [&str; 7] = [
    "type",
    "current_value",
    "default_value",
    "min_value",
    "max_value",
    "scalar_increment",
    "possible_values",
];
const BATTERY_FIELDS: [&str; 7] = [
    "charge_types",
    "charge_behaviour",
    "charge_control_end_threshold",
    "capacity",
    "status",
    "manufacturer",
    "model_name",
];
const USB_VENDORS: [&str; 3] = ["17ef", "1a86", "28de"];
const HID_VENDORS: [&str; 2] = ["17EF", "1A86"];
/// What the kernel puts into every HID device's folder; the rest is its driver's.
const HID_GENERIC: [&str; 14] = [
    "driver",
    "subsystem",
    "power",
    "uevent",
    "report_descriptor",
    "modalias",
    "country",
    "input",
    "hidraw",
    "leds",
    "firmware_node",
    "consumers",
    "suppliers",
    "waiting_for_supplier",
];
/// Names of the kernel's that never carry an identifier: a HID device's battery is named after its HID_UNIQ, often a
/// serial number.
const SUPPLY_NAME: &str = r"^(?:BAT\d*|AC\d*|ACAD|ADP\d*|ucsi-source-psy-[A-Za-z0-9:._-]+)$";
const HWMON_NAME: &str = r"^(?:acpitz|k10temp|amdgpu|nvme|spd5118|lenovo_wmi_\w+|mt79\d\d_phy\d+|iwlwifi_\d+|BAT\d*|AC\d*|ACAD|ADP\d*|ucsi_source_psy_\w+)$";
/// The BIOS and EC Fan Control was tested on before it had its self-test.
const FAN_TESTED: [&str; 2] = ["RRCN16WW", "1.16"];
const FAN_DRIVERS: [&str; 2] = ["gpd_fan", "legion_laptop"];

/// The lines of a section; an error becomes its one "unavailable" line.
pub(super) type Lines = Result<Vec<String>, Error>;

/// What the plugin knows, read before the collection.
pub(super) struct Facts {
    pub version: String,
    /// `Device::status`.
    pub device: Value,
    /// `Core::modules`.
    pub modules: Value,
    /// `None`: not watched on this console.
    pub restarts: Option<usize>,
    /// The state of `get_caps`, or why there is none.
    pub caps: Result<Value, String>,
    /// The state of `fan_get_state`, or why there is none.
    pub fan: Result<Value, String>,
    pub user: String,
    /// Decky's folder.
    pub decky_home: Option<PathBuf>,
}

impl Facts {
    /// Whether the Fan module may be using the EC. Only a module that does not apply, is off or says it does not
    /// support this console does not; one that failed, still starts or did not answer counts as on.
    pub fn fan_is_on(&self) -> bool {
        let module = &self.modules["fan"];
        let supported = !matches!(&self.fan, Ok(state) if state["supported"] == false);
        module["applicable"] != false && module["enabled"] != false && supported
    }
}

/// The system's programs and memory; tests replace them.
pub(super) trait Tools: Send + Sync {
    fn run(&self, argv: &[&str], lang: &str, limit: Duration) -> Result<Finished, Error> {
        program::run(argv, lang, limit, [4 << 20, 1 << 20])
    }
    fn ryzenadj_verified(&self) -> bool {
        ryzenadj::verified(Path::new(RYZENADJ_FOLDER), ryzenadj::BINARY_SHA256)
    }
    fn ryzenadj_lock(&self) -> Option<MutexGuard<'static, ()>> {
        ryzenadj::if_free()
    }
    fn memory(&self, dev_mem: &Path, base: u64, length: usize) -> Result<Vec<u8>, Error> {
        Ok(legion_sys::read_mmio(dev_mem, base, length)?)
    }
}

/// The real ones.
pub(super) struct System;
impl Tools for System {}

pub(super) struct Context {
    pub root: Root,
    pub shared: Arc<Shared>,
    pub log_dir: PathBuf,
    pub facts: Facts,
    pub deadline: Instant,
    pub stop: Stop,
    pub tools: Arc<dyn Tools>,
    /// The live DSDT, read once for the EC's section and the table itself.
    pub dsdt: OnceLock<Result<Vec<u8>, Error>>,
}

const ETIMEDOUT: i32 = 110;

/// Why something could not be read, in a few words.
pub(super) fn reason(error: &Error) -> String {
    match error.errno() {
        Some(dk::ENOENT) => return "not present".into(),
        Some(ETIMEDOUT) => return "timed out".into(),
        _ => {}
    }
    let text = error.shown();
    let text = split_lines(&text).first().copied().unwrap_or_default();
    let text: String = text.chars().take(80).collect();
    let named = !(error.name().is_empty() || text == error.name());
    match error.is_refusal() || text.is_empty() || !named {
        true if text.is_empty() => error.name().to_owned(),
        true => text,
        false => format!("{}: {text}", error.name()),
    }
}

fn unavailable(error: &Error) -> String {
    format!("unavailable: {}", reason(error))
}

/// A constant pattern.
fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a constant")
}

impl Context {
    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Why nothing more may begin.
    fn over(&self) -> Result<(), Error> {
        if self.stop.requested() {
            return Err(Error::refusal("Companion is stopping"));
        }
        match self.left().is_zero() {
            true => Err(Error::refusal("report time limit reached")),
            false => Ok(()),
        }
    }

    /// A small text value.
    fn value(&self, path: &Path, limit: u64) -> String {
        shown_value(read_text(path, limit))
    }

    /// A value whose read runs an ACPI/WMI method.
    fn firmware(&self, path: &Path, limit: u64) -> String {
        let held = self.shared.firmware(self.left());
        shown_value(held.and_then(|_held| read_text(path, limit)))
    }

    /// The start of a system text file (`/etc/os-release` is a link into `/usr/lib`).
    fn file(&self, path: &str, limit: u64) -> Result<String, Error> {
        start_of(&self.root.path(path), limit)
    }

    fn entries(&self, path: &str) -> Vec<(String, PathBuf)> {
        let mut entries = list(&self.root.path(path));
        entries.truncate(MAX_ENTRIES);
        entries
    }

    pub fn dsdt(&self) -> Result<&[u8], Error> {
        let read = || {
            let path = self.root.path("sys/firmware/acpi/tables/DSDT");
            let data = read_dsdt_path(&path, DSDT_LIMIT)?;
            if data.len() > DSDT_LIMIT {
                let most = DSDT_LIMIT >> 10;
                return Err(Error::refusal(format!("larger than {most} KiB")));
            }
            let length = u32::try_from(data.len()).unwrap_or_default().to_le_bytes();
            if !data.starts_with(b"DSDT") || data.get(4..8) != Some(&length[..]) {
                return Err(Error::refusal("not a complete DSDT"));
            }
            Ok(data)
        };
        let data = self.dsdt.get_or_init(read).as_deref();
        data.map_err(Clone::clone)
    }

    pub fn memory(&self, base: u64, length: usize) -> Result<Vec<u8>, Error> {
        self.tools.memory(&self.root.path("dev/mem"), base, length)
    }

    /// What a system program prints, within its own and the report's time limit.
    fn command(&self, argv: &[&str]) -> Result<String, Error> {
        self.over()?;
        let name = argv[0].rsplit('/').next().unwrap_or_default();
        if !self.root.path(argv[0]).is_file() {
            return Err(Error::refusal(format!("{name} is not installed")));
        }
        let limit = COMMAND_LIMIT.min(self.left());
        let done = self.tools.run(argv, "C.UTF-8", limit)?;
        match done.code {
            Some(0) => Ok(String::from_utf8_lossy(&done.stdout).into_owned()),
            _ if done.late => Err(Error::refusal("timed out")),
            Some(code) => Err(Error::refusal(format!("{name} exited with {code}"))),
            None => Err(Error::refusal(format!("{name} was ended"))),
        }
    }

    /// The data of a question to the system bus that never starts a service.
    fn busctl(&self, args: &[&str]) -> Result<Value, Error> {
        let argv = [BUSCTL, "--system", "--auto-start=no", "--json=short"];
        let reply = self.command(&[&argv, args].concat())?;
        let reply: Option<Value> = serde_json::from_str(&reply).ok();
        let data = reply.and_then(|mut reply| Some(reply.get_mut("data")?.take()));
        data.ok_or_else(|| Error::refusal("busctl gave no valid answer"))
    }
}

fn shown_value(value: Result<String, Error>) -> String {
    match value {
        Ok(text) if text.is_empty() => "(empty)".into(),
        Ok(text) => text,
        Err(e) => unavailable(&e),
    }
}

fn start_of(path: &Path, limit: u64) -> Result<String, Error> {
    use std::io::Read;
    let mut data = vec![];
    let file = std::fs::File::open(path)?;
    file.take(limit).read_to_end(&mut data)?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

/// The files of a folder by name, without hidden ones.
fn list(folder: &Path) -> Vec<(String, PathBuf)> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let entries = entries.map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        (name, entry.path())
    });
    let mut entries: Vec<_> = entries.filter(|(name, _)| !name.starts_with('.')).collect();
    entries.sort();
    entries
}

/// Separated by commas, or "none".
fn joined<T: AsRef<str>>(items: &[T]) -> String {
    let items: Vec<&str> = items.iter().map(AsRef::as_ref).collect();
    match items.is_empty() {
        true => "none".into(),
        false => items.join(", "),
    }
}

fn driver(device: &Path) -> String {
    let link = std::fs::read_link(device.join("driver")).ok();
    let name = link.and_then(|link| Some(link.file_name()?.to_string_lossy().into_owned()));
    name.unwrap_or_else(|| "none".into())
}

/// Plain ASCII of at most `limit` characters.
fn printable(text: &str, limit: usize) -> String {
    let plain = |c: char| match (' '..='~').contains(&c) {
        true => c,
        false => '?',
    };
    text.chars().map(plain).take(limit).collect()
}

/// Splits the text at every line break the report may see: `\n`, `\r\n`, `\r`, vertical tab, form feed, the
/// ASCII separators, NEL and the Unicode line/paragraph separators; the line ends are left out.
fn split_lines(text: &str) -> Vec<&str> {
    let mut lines = vec![];
    let (mut start, mut chars) = (0, text.char_indices().peekable());
    while let Some((at, c)) = chars.next() {
        if matches!(
            c,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        ) {
            lines.push(&text[start..at]);
            start = at + c.len_utf8();
            if c == '\r' && chars.peek().is_some_and(|&(_, n)| n == '\n') {
                chars.next();
                start += 1;
            }
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// The report's text for a value: a string as it is, anything else as this report has always written it
/// (`None`, `True`, `{'spl': 35}`).
pub(super) fn shown(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => repr(other),
    }
}

fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) if n.is_f64() => float_text(n.as_f64().unwrap_or_default()),
        Value::Number(n) => n.to_string(),
        Value::String(s) => quoted(s),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", quoted(k), repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// A float as the report writes it: the shortest digits that read back the same, plain notation between
/// 1e-4 and 1e16.
fn float_text(f: f64) -> String {
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').expect("{:e} has an exponent");
    let exp: i32 = exp.parse().expect("an integer exponent");
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(m) => ("-", m),
        None => ("", mantissa),
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    if !(-4..16).contains(&exp) {
        let (first, rest) = digits.split_at(1);
        let dot = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        let esign = if exp < 0 { '-' } else { '+' };
        return format!("{sign}{first}{dot}e{esign}{:02}", exp.abs());
    }
    if exp < 0 {
        return format!("{sign}0.{}{digits}", "0".repeat((-exp - 1) as usize));
    }
    let point = exp as usize + 1;
    if digits.len() <= point {
        return format!("{sign}{digits}{}.0", "0".repeat(point - digits.len()));
    }
    format!("{sign}{}.{}", &digits[..point], &digits[point..])
}

/// Whitespace the report trims off a device name: Unicode whitespace and the four ASCII information separators.
fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\x1c'..='\x1f')
}

fn or_none(mut lines: Vec<String>, none: &str) -> Vec<String> {
    if lines.is_empty() {
        lines.push(none.into());
    }
    lines
}

fn dmi(context: &Context) -> Lines {
    let folder = context.root.path("sys/class/dmi/id");
    let line = |name: &str| format!("{name}: {}", context.value(&folder.join(name), 128));
    Ok(DMI_FIELDS.map(line).into())
}

fn system(context: &Context) -> Lines {
    let mut lines = vec![];
    match context.file("etc/os-release", 8192) {
        Ok(text) => {
            let pairs = text.lines().filter_map(|line| line.split_once('='));
            let release: BTreeMap<&str, &str> = pairs
                .map(|(key, value)| (key.trim(), value.trim().trim_matches('"')))
                .collect();
            let value = |key| release.get(key).copied().unwrap_or("not set");
            lines.extend(OS_FIELDS.map(|key| format!("{key}: {}", value(key))));
        }
        Err(e) => lines.push(format!("os-release: {}", unavailable(&e))),
    }
    let kernel = context.root.path("proc/sys/kernel/osrelease");
    lines.push(format!("kernel: {}", context.value(&kernel, 256)));
    let version = context.busctl(&[
        "get-property",
        INPUTPLUMBER,
        "/org/shadowblip/InputPlumber/Manager",
        "org.shadowblip.InputManager",
        "Version",
    ]);
    let version = version.map(|v| shown(&v)).or_else(|_| {
        // it does not run, or is a version without the property
        let package = context.command(&["/usr/bin/pacman", "-Q", "inputplumber"])?;
        let version = package.split_whitespace().next_back().unwrap_or_default();
        Ok(format!("{version} (installed package)"))
    });
    let version = version.unwrap_or_else(|e: Error| unavailable(&e));
    lines.push(format!("InputPlumber: {version}"));
    let fwupd = match context.busctl(&["get-property", FWUPD, "/", FWUPD, "DaemonVersion"]) {
        Ok(version) => shown(&version),
        Err(e) => format!("{} (fwupd may not be running)", unavailable(&e)),
    };
    lines.push(format!("fwupd: {fwupd}"));
    let cpu = context.file("proc/cpuinfo", 65536).map(|text| {
        let line = text.lines().find(|line| line.starts_with("model name"));
        let name = line.and_then(|line| line.split_once(':'));
        let name = name.map_or("not reported", |(_, name)| name.trim());
        name.to_owned()
    });
    let cpu = cpu.unwrap_or_else(|e| unavailable(&e));
    lines.push(format!("CPU: {cpu}"));
    Ok(lines)
}

/// `key=value` of these fields.
fn fields(of: &Value, keys: &[&str]) -> String {
    let field = |key: &&str| format!("{key}={}", shown(&of[*key]));
    keys.iter().map(field).collect::<Vec<_>>().join(" ")
}

/// The BIOS and EC versions Fan Control remembers as tested; only root's own file counts.
fn fan_tested(root: &Root) -> Vec<String> {
    let path = root.path("var/lib/legiongo2companion-fan/fan_firmware.json");
    #[cfg(unix)]
    let ours = std::fs::symlink_metadata(&path).is_ok_and(|info| {
        std::os::unix::fs::MetadataExt::uid(&info) == nix::unistd::geteuid().as_raw()
    });
    #[cfg(not(unix))]
    let ours = true;
    let data = ours.then(|| dk::fs::read_bytes(&path, 8192, Some(true)).ok());
    let data = data.flatten().unwrap_or_default();
    let saved: Value = serde_json::from_slice(&data).unwrap_or_default();
    let pairs = saved["validated"].as_array().into_iter().flatten();
    let pairs = pairs.filter_map(|pair| serde_json::from_value::<[String; 2]>(pair.clone()).ok());
    let pairs: BTreeSet<_> = pairs.chain([FAN_TESTED.map(str::to_owned)]).collect();
    pairs.iter().map(|pair| pair.join("/")).collect()
}

fn companion(context: &Context) -> Lines {
    let facts = &context.facts;
    let device = fields(
        &facts.device,
        &[
            "console",
            "model",
            "firmware",
            "power_led",
            "controller_driver",
        ],
    );
    let mut lines = vec![format!("legion_device: {device}")];
    for (name, entry) in facts.modules.as_object().into_iter().flatten() {
        let state = fields(entry, &["applicable", "enabled", "ready"]);
        let mut line = format!("module {name}: {state}");
        for flag in ["pending", "starting", "maintenance"] {
            if entry[flag].as_bool() == Some(true) {
                line += &format!(" {flag}");
            }
        }
        let error = entry["error"].as_str().unwrap_or_default();
        let error: String = error.replace('\n', " ").chars().take(100).collect();
        if !error.is_empty() {
            line += " error=";
            line += match name.as_str() {
                "wifi" => "(text left out: it can name a network)",
                _ => &error,
            };
        }
        lines.push(line);
    }
    let restarts = facts.restarts.map(|count| count.to_string());
    lines.push(format!(
        "InputPlumber restarts for a lost controller (this Companion start): {}",
        restarts.as_deref().unwrap_or("not watched on this console")
    ));
    match &facts.caps {
        Ok(caps) => {
            let keys = ["tdp_available", "wmi", "extras", "min", "std", "max"];
            lines.push(format!("TDP: {}", fields(caps, &keys)));
            if caps["tdp_error"].as_str().is_some_and(|s| !s.is_empty()) {
                lines.push(format!("TDP error: {}", shown(&caps["tdp_error"])));
            }
        }
        Err(why) => lines.push(format!("TDP: unavailable: {why}")),
    }
    match &facts.fan {
        Ok(fan) => {
            let state = fields(fan, &["supported", "beta"]);
            let on = shown(&fan["settings"]["enabled"]);
            let mut line = format!("Fan: {state} control_on={on}");
            if fan["error"].as_str().is_some_and(|s| !s.is_empty()) {
                let error: String = shown(&fan["error"]).chars().take(100).collect();
                line += &format!(" error={error}");
            }
            lines.push(line);
        }
        Err(why) => lines.push(format!("Fan: unavailable: {why}")),
    }
    lines.push(format!(
        "Fan self-tested BIOS/EC pairs: {}",
        joined(&fan_tested(&context.root))
    ));
    Ok(lines)
}

fn firmware_attributes(context: &Context) -> Lines {
    let mut attributes = vec![];
    for (device, folder) in list(&context.root.path("sys/class/firmware-attributes")) {
        if device.starts_with("lenovo-wmi-other-") {
            let found = list(&folder.join("attributes")).into_iter();
            attributes.extend(found.map(|(name, path)| (format!("{device}/{name}"), path)));
        }
    }
    attributes.truncate(MAX_ENTRIES);
    let mut lines = vec![];
    for (name, path) in attributes.iter().filter(|(_, path)| path.is_dir()) {
        if let Err(e) = context.over() {
            lines.push(unavailable(&e));
            break;
        }
        let known = ATTRIBUTE_FIELDS.iter().map(|leaf| (leaf, path.join(leaf)));
        let known = known.filter(|(_, path)| path.exists());
        let values = known.map(|(leaf, path)| format!("{leaf}={}", context.firmware(&path, 1024)));
        let values = or_none(values.collect(), "no values").join("; ");
        lines.push(format!("{name}: {values}"));
    }
    lines = or_none(lines, "none");
    for name in ["platform_profile", "platform_profile_choices"] {
        let path = context.root.path("sys/firmware/acpi").join(name);
        lines.push(format!("{name}: {}", context.firmware(&path, 512)));
    }
    Ok(lines)
}

pub(super) fn power(context: &Context) -> Lines {
    let known = regex(SUPPLY_NAME);
    let mut lines = vec![];
    let supplies = context.entries("sys/class/power_supply");
    for (number, (name, path)) in supplies.iter().enumerate() {
        let kind = context.value(&path.join("type"), 512);
        if !known.is_match(name) && context.value(&path.join("scope"), 16) == "Device" {
            lines.push(format!("peripheral{number} type={kind}"));
            continue;
        }
        let mut line = format!("{name}: type={kind}");
        if kind == "Mains" {
            let online = context.firmware(&path.join("online"), 512);
            line += &format!(" online={online}");
        }
        if name.starts_with("BAT") {
            for field in BATTERY_FIELDS {
                let path = path.join(field);
                if path.exists() {
                    line += &format!(" {field}={}", context.firmware(&path, 512));
                }
            }
        }
        lines.push(line);
    }
    Ok(or_none(lines, "none"))
}

pub(super) fn ryzenadj(context: &Context) -> Lines {
    let tdp = &context.facts.modules["tdp"];
    if tdp["enabled"] != true || tdp["ready"] != true {
        // no request to the SMU while the user has TDP control off
        return Ok(vec!["skipped: TDP control is off".into()]);
    }
    if !context.tools.ryzenadj_verified() {
        return Ok(vec![
            "not installed or not verified (the report does not download it)".into(),
        ]);
    }
    context.over()?;
    let Some(_held) = context.tools.ryzenadj_lock() else {
        return Err(Error::refusal("busy"));
    };
    let limit = RYZENADJ_LIMIT.min(context.left().max(Duration::from_millis(200)));
    let binary = format!("{RYZENADJ_FOLDER}/ryzenadj");
    let done = context.tools.run(&[&binary, "--info"], "C", limit)?;
    let out = String::from_utf8_lossy(&done.stdout);
    if done.late {
        return Err(Error::refusal("timed out"));
    }
    if done.code != Some(0) && !out.contains("CPU Family") {
        let error = String::from_utf8_lossy(&done.stderr);
        let error: String = error.trim().chars().take(80).collect();
        let code = done.code.unwrap_or(-1);
        return Err(Error::refusal(match error.is_empty() {
            true => format!("ryzenadj exited with {code}"),
            false => error,
        }));
    }
    let row =
        regex(r"\|\s*((?:STAPM|PPT|THM|TDC|EDC)[A-Z0-9 _]*LIMIT[A-Z0-9 _]*?)\s*\|\s*([^|]*?)\s*\|");
    let family = out.lines().map(str::trim);
    let family = family.filter(|line| line.starts_with("CPU Family"));
    let mut lines: Vec<String> = family.map(str::to_owned).collect();
    let rows = out.lines().filter_map(|line| row.captures(line));
    lines.extend(rows.map(|row| format!("{}: {}", &row[1], &row[2])));
    Ok(or_none(lines, "no limit rows reported"))
}

fn controllers(context: &Context) -> Lines {
    let mut lines = vec![];
    for (_, device) in context.entries("sys/bus/usb/devices") {
        // an unplugged or unreadable device is left out
        let Ok(vendor) = read_text(&device.join("idVendor"), 8) else {
            continue;
        };
        let vendor = vendor.to_ascii_lowercase();
        if !USB_VENDORS.contains(&vendor.as_str()) {
            continue;
        }
        let interfaces = list(&device).into_iter();
        let interfaces = interfaces.filter(|(name, _)| name.contains(':'));
        let drivers: BTreeSet<String> = interfaces.map(|(_, path)| driver(&path)).collect();
        let drivers = or_none(drivers.into_iter().collect(), "none").join(",");
        lines.push(format!(
            "USB {vendor}:{} product={} bcdDevice={} drivers={drivers}",
            context.value(&device.join("idProduct"), 8),
            context.value(&device.join("product"), 128),
            context.value(&device.join("bcdDevice"), 8),
        ));
    }
    for (id, device) in context.entries("sys/bus/hid/devices") {
        let parts: Vec<&str> = id.split(':').collect();
        if parts.len() < 3 || !HID_VENDORS.contains(&parts[1].to_ascii_uppercase().as_str()) {
            continue;
        }
        // never HID_UNIQ or HID_PHYS: they can carry a serial number or a MAC address
        let name = match read_text(&device.join("uevent"), 4096) {
            Ok(uevent) => {
                let name = uevent.lines().find_map(|l| l.strip_prefix("HID_NAME="));
                name.unwrap_or("unknown").to_owned()
            }
            Err(e) => unavailable(&e),
        };
        let driver = driver(&device);
        lines.push(format!("HID {id} name={name} driver={driver}"));
        if driver.starts_with("hid-lenovo-go") {
            // names only: reading this driver's values sends a request to the controller
            for (name, path) in list(&device).into_iter().take(MAX_ENTRIES) {
                if HID_GENERIC.contains(&name.as_str()) || path.is_symlink() {
                    continue;
                }
                lines.push(match path.is_dir() {
                    true => {
                        let inside = list(&path).into_iter().take(MAX_ENTRIES);
                        let inside: Vec<String> = inside.map(|(name, _)| name).collect();
                        format!("  {name}/: {}", inside.join(" "))
                    }
                    false => format!("  {name}"),
                });
            }
        }
    }
    for (name, led) in context.entries("sys/class/leds") {
        lines.push(format!("LED {name}"));
        if name.contains(":rgb:") {
            for (name, path) in list(&led) {
                if name.ends_with("_index") || name.ends_with("_range") {
                    lines.push(format!("  {name}: {}", context.value(&path, 512)));
                }
            }
        }
    }
    for (name, device) in context.entries("sys/bus/iio/devices") {
        let kind = context.value(&device.join("name"), 128);
        lines.push(format!("IIO {name}: {kind}"));
    }
    let tree = context.command(&[
        BUSCTL,
        "--system",
        "--auto-start=no",
        "tree",
        INPUTPLUMBER,
        "--list",
        "--no-pager",
    ]);
    match tree {
        Ok(tree) => {
            let device = regex(r"^/org/shadowblip/InputPlumber/(CompositeDevice[0-9]+)$");
            let devices = tree.lines().filter_map(|line| device.captures(line.trim()));
            let devices: Vec<_> = devices.take(16).collect();
            for device in &devices {
                let name = context.busctl(&[
                    "get-property",
                    INPUTPLUMBER,
                    &device[0],
                    "org.shadowblip.Input.CompositeDevice",
                    "Name",
                ]);
                let name = name.map_or_else(|e| unavailable(&e), |name| shown(&name));
                lines.push(format!("InputPlumber {}: {name}", &device[1]));
                let targets = targets(context, &device[0]);
                let targets = targets.unwrap_or_else(|e| unavailable(&e));
                lines.push(format!("InputPlumber {} targets: {targets}", &device[1]));
            }
            if devices.is_empty() {
                lines.push("InputPlumber: no CompositeDevice".into());
            }
        }
        Err(e) => lines.push(format!("InputPlumber devices: {}", unavailable(&e))),
    }
    Ok(lines)
}

/// The kinds of virtual devices InputPlumber makes of it.
fn targets(context: &Context, device: &str) -> Result<String, Error> {
    let get = |path: &str, interface: &str, name: &str| {
        context.busctl(&["get-property", INPUTPLUMBER, path, interface, name])
    };
    let paths = get(
        device,
        "org.shadowblip.Input.CompositeDevice",
        "TargetDevices",
    )?;
    let paths = paths.as_array().into_iter().flatten().take(8);
    let mut kinds: Vec<String> = paths
        .filter_map(Value::as_str)
        .map(|path| {
            let kind = get(path, "org.shadowblip.Input.Target", "DeviceType");
            kind.map_or_else(|e| unavailable(&e), |kind| shown(&kind))
        })
        .collect();
    kinds.sort();
    Ok(joined(&kinds))
}

pub(super) fn fan_sensors(context: &Context) -> Lines {
    let (known, speed) = (regex(HWMON_NAME), regex(r"^fan[0-9]+_input$"));
    let mut lines = vec![];
    for (monitor, folder) in context.entries("sys/class/hwmon") {
        let mut name = context.value(&folder.join("name"), 64);
        if !(known.is_match(&name) || name.starts_with("unavailable")) {
            name = "<removed>".into();
        }
        let mut line = format!("{monitor} name={name}");
        let mut files = list(&folder);
        files.retain(|(name, _)| name.starts_with("fan") || name.starts_with("pwm"));
        if !files.is_empty() {
            let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
            line += &format!(" files={}", names.join(","));
        }
        for (name, path) in files.iter().filter(|(name, _)| speed.is_match(name)) {
            line += &format!(" {name}={}", context.firmware(path, 32));
        }
        lines.push(line);
    }
    Ok(or_none(lines, "none"))
}

/// Who claims the EC's index ports 0x4E-0x4F in `/proc/ioports`.
pub(super) fn ec_port_claims(ioports: &str) -> Vec<String> {
    let claim = |line: &str| {
        let (range, name) = line.trim().split_once(':')?;
        let name = name.trim();
        let (low, high) = range.trim().split_once('-')?;
        let hex = |text: &str| u64::from_str_radix(text.trim(), 16).ok();
        // a PCI bus's window is no driver that uses the port
        (hex(low)? <= 0x4F && hex(high)? >= 0x4E && !name.starts_with("PCI Bus "))
            .then(|| printable(name, 64))
    };
    ioports.lines().filter_map(claim).collect()
}

/// What keeps Fan Control from starting, by name: why it says "Another app controls the fan".
fn fan_users(context: &Context) -> Lines {
    let modules = context.file("proc/modules", 1 << 20)?;
    let modules = modules.lines().filter_map(|l| l.split_whitespace().next());
    let modules: BTreeSet<&str> = modules.filter(|m| FAN_DRIVERS.contains(m)).collect();
    let claims = ec_port_claims(&context.file("proc/ioports", 1 << 16)?);
    let mut lines = vec![
        format!(
            "conflicting fan drivers: {}",
            joined(&Vec::from_iter(modules))
        ),
        format!("EC ports 0x4E-0x4F claimed by: {}", joined(&claims)),
    ];
    let processes = crate::core::device::processes(&context.root);
    let numbered = processes.filter_map(|path| {
        let pid: u32 = path.file_name()?.to_str()?.parse().ok()?;
        Some((pid, path))
    });
    let mut holders = vec![];
    for (pid, process) in numbered.collect::<BTreeMap<_, _>>() {
        context.over()?;
        let port = |(_, file): (String, PathBuf)| {
            std::fs::read_link(file).is_ok_and(|target| target == Path::new("/dev/port"))
        };
        if !list(&process.join("fd")).into_iter().any(port) {
            continue;
        }
        // it can end while it is looked at
        let (Ok(name), Ok(args)) = (
            read_text(&process.join("comm"), 64),
            start_of(&process.join("cmdline"), 4096),
        ) else {
            continue;
        };
        let companion = ["fan-guardian", "fan-backup", "fan_guardian.py"];
        let ours = pid == std::process::id() || companion.iter().any(|arg| args.contains(arg));
        let ours = if ours { ", Companion Fan Control" } else { "" };
        holders.push(format!("{} (pid {pid}{ours})", printable(&name, 64)));
    }
    holders.truncate(MAX_ENTRIES);
    lines.push(format!("/dev/port open by: {}", joined(&holders)));
    Ok(lines)
}

/// The panel's manufacturer, product code and name; never its serial number (bytes 12-15 and the descriptor 0xFF).
pub(super) fn edid_identity(data: &[u8]) -> Result<String, Error> {
    if data.len() < 128 || !data.starts_with(b"\x00\xff\xff\xff\xff\xff\xff\x00") {
        return Err(Error::refusal("not a valid EDID"));
    }
    let word = u32::from(data[8]) << 8 | u32::from(data[9]);
    let letter = |shift: u32| char::from(64 + (word >> shift & 31) as u8);
    let maker = String::from_iter([10, 5, 0].map(letter));
    let product = u16::from_le_bytes([data[10], data[11]]);
    let mut name = String::new();
    for block in [54, 72, 90, 108].map(|at| &data[at..at + 18]) {
        if block.starts_with(b"\x00\x00\x00\xfc") {
            let text = block[5..].split(|b| *b == b'\n').next().unwrap_or_default();
            let text = text.iter().map(|b| match b.is_ascii() {
                true => char::from(*b),
                false => '\u{fffd}',
            });
            name = String::from_iter(text).trim_matches(is_space).to_owned();
        }
    }
    if name.is_empty() {
        name = "not reported".into();
    }
    Ok(format!(
        "manufacturer={maker} product=0x{product:04X} name={name}"
    ))
}

fn display(context: &Context) -> Lines {
    let mut lines = vec![];
    for (connector, folder) in list(&context.root.path("sys/class/drm")) {
        let edid = folder.join("edid");
        if connector.starts_with("card") && connector.contains("-eDP-") && edid.exists() {
            let identity = read_dsdt_path(&edid, 1023).and_then(|data| edid_identity(&data));
            let identity = identity.unwrap_or_else(|e| unavailable(&e));
            lines.push(format!("{connector}: {identity}"));
        }
    }
    lines = or_none(lines, "eDP EDID: none");
    let folder = "usr/share/gamescope/scripts/00-gamescope/displays";
    let scripts = match std::fs::read_dir(context.root.path(folder)) {
        Ok(_) => {
            let scripts = context.entries(folder).into_iter().map(|(name, _)| name);
            joined(&scripts.collect::<Vec<_>>())
        }
        Err(e) => unavailable(&e.into()),
    };
    lines.push(format!("gamescope display scripts: {scripts}"));
    Ok(lines)
}

/// The bands with a channel that may be used, from `iw phy`. The channels themselves would name the country.
pub(super) fn wifi_bands(phy: &str) -> Vec<&'static str> {
    let frequency = regex(r"^\s*\*\s*([0-9]+)(?:\.[0-9]+)? MHz \[[0-9]+\](.*)$");
    let mut usable = [false; 3];
    let mut in_band = false;
    for line in phy.lines() {
        in_band |= line.trim_start().starts_with("Band ");
        let Some(found) = frequency.captures(line).filter(|_| in_band) else {
            continue;
        };
        if found[2].contains("disabled") {
            continue;
        }
        match found[1].parse().unwrap_or(u32::MAX) {
            0..3000 => usable[0] = true,
            3000..5925 => usable[1] = true,
            5925..=7125 => usable[2] = true,
            _ => {}
        }
    }
    let bands = ["2.4 GHz", "5 GHz", "6 GHz"].into_iter().zip(usable);
    bands.filter(|(_, on)| *on).map(|(band, _)| band).collect()
}

fn network(context: &Context) -> Lines {
    let mut lines = vec![];
    for (slot, device) in context.entries("sys/bus/pci/devices") {
        // an unreadable device is left out
        let read = |leaf: &str| read_text(&device.join(leaf), 16);
        let (Ok(class), Ok(vendor), Ok(product)) = (read("class"), read("vendor"), read("device"))
        else {
            continue;
        };
        if class.starts_with("0x02") {
            let id = |text: &str| text.trim_start_matches("0x").to_owned();
            let (vendor, product, driver) = (id(&vendor), id(&product), driver(&device));
            lines.push(format!("PCI {slot} {vendor}:{product} driver={driver}"));
        }
    }
    lines = or_none(lines, "PCI network controllers: none");
    let bands = match context.command(&["/usr/bin/iw", "phy"]) {
        Ok(phy) => {
            let bands = wifi_bands(&phy).into_iter().map(str::to_owned).collect();
            or_none(bands, "none usable").join(", ")
        }
        Err(e) => unavailable(&e),
    };
    lines.push(format!("Wi-Fi bands: {bands}"));
    Ok(lines)
}

fn fwupd(context: &Context) -> Lines {
    let reply = context.busctl(&["call", FWUPD, "/", FWUPD, "GetDevices"])?;
    let mut lines = vec![];
    for device in reply[0].as_array().into_iter().flatten() {
        let value = |key: &str| &device[key]["data"];
        let plugin = value("Plugin").as_str().unwrap_or_default();
        if !(plugin.starts_with("legion") || plugin.starts_with("lenovo")) {
            continue;
        }
        let flags = match value("Flags").as_u64() {
            Some(flags) => format!("{flags:#x}"),
            None => shown(value("Flags")),
        };
        let guids = match value("Guid").as_array() {
            Some(guids) => guids.iter().map(shown).collect::<Vec<_>>().join(","),
            None => shown(value("Guid")),
        };
        lines.push(format!(
            "{}: plugin={plugin} version={} bootloader={} flags={flags} guids={guids}",
            shown(value("Name")),
            shown(value("Version")),
            shown(value("VersionBootloader")),
        ));
    }
    Ok(or_none(lines, "no Legion or Lenovo devices"))
}

/// Installed Decky plugins by name, version and whether they are off: others can use the same hardware.
fn decky_plugins(context: &Context) -> Lines {
    let home = context.facts.decky_home.as_ref();
    let home = home.ok_or_else(|| Error::refusal("Decky's folder is unknown"))?;
    let load = |path: PathBuf, limit: u64| -> Result<Value, Error> {
        let text = start_of(&path, limit)?;
        serde_json::from_str(&text).map_err(|_| Error::refusal("not valid JSON"))
    };
    let loader = load(home.join("settings/loader.json"), 1 << 20);
    let disabled = loader.as_ref().map(|loader| &loader["disabled_plugins"]);
    let disabled = disabled.ok().and_then(Value::as_array);
    let mut lines = vec![];
    for (_, folder) in list(&home.join("plugins")).into_iter().take(MAX_ENTRIES) {
        let part = |file: &str, key: &str| {
            let mut json = load(folder.join(file), 65536).ok()?;
            Some(json.get_mut(key)?.take())
        };
        let Some(name) = part("plugin.json", "name") else {
            continue; // no plugin's folder
        };
        let version = part("package.json", "version");
        let version = version.map_or_else(|| "unknown".into(), |version| shown(&version));
        let off = disabled.is_some_and(|disabled| disabled.contains(&name));
        let (name, version) = (printable(&shown(&name), 64), printable(&version, 32));
        let off = if off { " (disabled)" } else { "" };
        lines.push(format!("{name} {version}{off}"));
    }
    lines = or_none(lines, "none");
    if let Err(e) = &loader {
        lines.push(format!("disabled plugins: {}", unavailable(e)));
    }
    Ok(lines)
}

/// Warnings and errors by name and number; what they say stays in the log.
pub(super) fn events(context: &Context) -> Lines {
    let since = crate::diag::stamp(dk::time::now_secs() - 86400, 0);
    let wanted = |event: &Value| {
        let level = event["level"].as_str().unwrap_or_default();
        ["warning", "error", "critical"].contains(&level)
            && event["time"].as_str() >= Some(since.as_str())
    };
    let log = logs::collect(&context.log_dir, &wanted);
    let problems = joined(&Vec::from_iter(&log.warnings));
    if log.events.is_empty() && !log.sources.contains("backend") {
        return Err(Error::refusal(format!(
            "log could not be read ({problems})"
        )));
    }
    let mut counts = BTreeMap::<[String; 4], usize>::new();
    for event in &log.events {
        let text = |key: &str| event[key].as_str().unwrap_or_default().to_owned();
        let detail = |key: &str, most: usize| match event["context"][key].as_str() {
            Some(text) if !text.is_empty() => format!(" {}", printable(text, most)),
            _ => String::new(),
        };
        // which failure it was: the state a transition reached, or where in the code a crash was
        let detail = detail("status", 32) + &detail("place", 96);
        let key = [text("component"), text("event"), detail, text("level")];
        *counts.entry(key).or_default() += 1;
    }
    let line = |([component, event, detail, level], count): (&[String; 4], &usize)| {
        format!("{component}.{event}{detail} {level}: {count}")
    };
    let mut lines = or_none(counts.iter().map(line).collect(), "no warnings or errors");
    if !log.warnings.is_empty() {
        lines.push(format!("log read warnings: {problems}"));
    }
    if log.truncated {
        lines.push("the oldest part of the log was not read".into());
    }
    Ok(lines)
}

type Section = (&'static str, fn(&Context) -> Lines);

pub(super) const SECTIONS: [Section; 15] = [
    ("DMI", dmi),
    ("System", system),
    ("Companion", companion),
    ("Firmware attributes", firmware_attributes),
    ("Battery and power", power),
    ("RyzenAdj limits", ryzenadj),
    ("Controllers and input", controllers),
    ("Fan sensors", fan_sensors),
    ("Fan controller users", fan_users),
    ("EC memory (read-only)", ec::memory),
    ("Display", display),
    ("Network", network),
    ("fwupd devices", fwupd),
    ("Decky plugins", decky_plugins),
    ("Companion events, last 24 hours", events),
];
pub(super) const DSDT: Section = ("ACPI DSDT (firmware table, not filtered)", ec::dsdt);

/// Put `with` in the place of every piece whose length `find` says (0: none begins here), where no `word` character
/// is right before or after it.
fn replace(line: &str, with: &str, word: fn(u8) -> bool, find: impl Fn(&[u8]) -> usize) -> String {
    let bytes = line.as_bytes();
    let (mut out, mut from, mut at) = (String::new(), 0, 0);
    while at < bytes.len() {
        let length = find(&bytes[at..]);
        let inside = at > 0 && word(bytes[at - 1]);
        if length == 0 || inside || bytes.get(at + length).is_some_and(|b| word(*b)) {
            at += 1;
            continue;
        }
        out += &line[from..at];
        out += with;
        at += length;
        from = at;
    }
    out + &line[from..]
}

/// The length of the MAC address `text` begins with, or 0.
fn mac(text: &[u8]) -> usize {
    let fits = |(i, b): (usize, &u8)| match i % 3 {
        2 => matches!(b, b':' | b'-'),
        _ => b.is_ascii_hexdigit(),
    };
    match text.get(..17) {
        Some(mac) if mac.iter().enumerate().all(fits) => 17,
        _ => 0,
    }
}

/// The last pass over all that was collected: MAC addresses, lines that name a serial number, UUID, asset tag or
/// SSID, home folders and the user's name become `<removed>` or `/home/<user>`.
pub(super) fn scrub(text: &str, user: &str) -> String {
    let private = regex(r"(?i)serial|uuid|asset|ssid");
    let home = regex(r"/home/[^/\s]+");
    let name = |text: &[u8]| match text.starts_with(user.as_bytes()) {
        true => user.len(),
        false => 0,
    };
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut out = String::new();
    for line in split_lines(text) {
        if private.is_match(line) {
            out += "<removed>\n";
            continue;
        }
        let line = replace(line, "<removed>", |b| b.is_ascii_hexdigit(), mac);
        let line = home.replace_all(&line, "/home/<user>");
        out += &replace(&line, "<removed>", word, name);
        out.push('\n');
    }
    out
}

fn run_sections(context: &Context, sections: &[Section]) -> String {
    let mut lines = vec![];
    for (title, section) in sections {
        lines.extend([String::new(), format!("== {title} ==")]);
        match context.over().and_then(|()| section(context)) {
            Ok(found) => lines.extend(found),
            Err(e) => lines.push(unavailable(&e)),
        }
    }
    lines.join("\n")
}

/// The report's text.
pub(super) fn collect(context: &Context) -> String {
    let body = run_sections(context, &SECTIONS);
    let created = dk::time::now_iso().replace('T', " ").replace('Z', " UTC");
    format!(
        "Legion Go Companion device report\nCompanion version: {}\nCreated: {created}\n{PRIVACY_NOTE}\n{}{}\n",
        context.facts.version,
        scrub(&body, &context.facts.user),
        run_sections(context, &[DSDT])
    )
}
