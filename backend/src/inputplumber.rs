// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! InputPlumber D-Bus access (`busctl`) shared by remap and controller, cheap process-exit hints,
//! and recovery of a lost or hidden controller (`watch`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::{Error, Value};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::core::device::{Device, updater_running};
use crate::core::uevent::Uevent;
use crate::core::{Core, ResumeWatch, Root};
use crate::diag::{Key, shown};

pub const SERVICE: &str = "org.shadowblip.InputPlumber";
pub const INTERFACE: &str = "org.shadowblip.Input.CompositeDevice";
const TARGET: &str = "org.shadowblip.Input.Target";
const BUSCTL: &str = "/usr/bin/busctl";
const SYSTEMCTL: &str = "/usr/bin/systemctl";
const UDEVADM: &str = "/usr/bin/udevadm";
const UNIT: &str = "inputplumber.service";
const FWUPD: &str = "org.freedesktop.fwupd";

const SETTLE: Duration = Duration::from_secs(12);
/// udev sets a new node's rights after the kernel's event.
const PAD_SETTLE: Duration = Duration::from_secs(1);
const CONFIRM: Duration = Duration::from_secs(5);
const RESUME_POLL: Duration = Duration::from_secs(30);
const RESTART_SPACING: Duration = Duration::from_secs(600);
const RESTARTS_PER_RUN: usize = 3;
const HELD_RETRY: Duration = Duration::from_secs(60);
const HELD_RETRIES: u32 = 30;

const USER_OFF: [&str; 3] = ["disabled", "masked", "masked-runtime"];
// FwupdStatus values that mean a device is being touched (2.0.x enum).
const FWUPD_DEVICE_WORK: [&str; 8] = ["4", "5", "6", "9", "10", "11", "12", "14"];

const UHID: &str = "/devices/virtual/misc/uhid/";
/// USB devices of Valve and Sony, as InputPlumber makes them; a Bluetooth pad there has the bus 0005.
const VIRTUAL_PADS: [&str; 2] = ["0003:28DE:", "0003:054C:"];
/// Where a virtual pad without hidraw is, and Steam's own.
const UINPUT: &str = "/devices/virtual/input/input";

static RESTARTS_REQUESTED: AtomicUsize = AtomicUsize::new(0);

/// Number of InputPlumber restarts requested since this backend started (for device report).
pub fn restart_count() -> usize {
    RESTARTS_REQUESTED.load(Ordering::Relaxed)
}

pub fn ip_err(message: impl Into<String>) -> Error {
    Error::new("InputPlumberError", message).into_refusal()
}

pub fn is_composite_device_path(path: &str) -> bool {
    path.strip_prefix("/org/shadowblip/InputPlumber/CompositeDevice")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

pub fn is_dbus_owner(owner: &str) -> bool {
    owner
        .strip_prefix(':')
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(a, b)| {
            !a.is_empty()
                && !b.is_empty()
                && a.bytes().all(|c| c.is_ascii_digit())
                && b.bytes().all(|c| c.is_ascii_digit())
        })
}

pub fn is_controller_hid(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.strip_prefix("0003:17EF:61E").is_some_and(|rest| {
        let Some((kind, tail)) = rest.split_at_checked(1) else {
            return false;
        };
        let Some(inst) = tail.strip_prefix('.') else {
            return false;
        };
        matches!(kind, "B" | "C" | "D" | "E")
            && !inst.is_empty()
            && inst.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

pub fn run_busctl(args: &[&str], timeout: Duration) -> Result<String, Error> {
    if !Path::new(BUSCTL).is_file() {
        return Err(ip_err("InputPlumber control interface is unavailable."));
    }
    let out = run_cmd(BUSCTL, args, timeout)
        .map_err(|exc| ip_err(format!("InputPlumber did not respond: {}", shown(&exc))))?;
    if out.code != 0 {
        let msg = if !out.stderr.trim().is_empty() {
            out.stderr.trim()
        } else {
            out.stdout.trim()
        };
        let cut: String = msg.chars().take(500).collect();
        return Err(ip_err(if cut.is_empty() {
            "InputPlumber rejected the request.".to_owned()
        } else {
            cut
        }));
    }
    Ok(out.stdout)
}

pub fn json_value(args: &[&str]) -> Result<Value, Error> {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push("--json=short");
    full.extend_from_slice(args);
    let raw = run_busctl(&full, Duration::from_secs(5))?;
    let payload: Value = serde_json::from_str(&raw)
        .map_err(|_| ip_err("InputPlumber returned an invalid D-Bus response."))?;
    payload
        .get("data")
        .cloned()
        .ok_or_else(|| ip_err("InputPlumber returned an invalid D-Bus response."))
}

/// The virtual pad of a CompositeDevice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pad {
    /// There is none, as while it is being replaced.
    None,
    /// InputPlumber still lists it, but its object is gone: every later change of the virtual devices fails until
    /// InputPlumber restarts (ShadowBlip/InputPlumber #859).
    Dead,
    /// `deck-uhid`, `ds5-edge`...
    Kind(String),
}

impl Pad {
    pub fn is(&self, kind: &str) -> bool {
        matches!(self, Pad::Kind(now) if now == kind)
    }
}

/// `get` reads a property by path, interface and name. An answer that does not come is an error, never a dead pad.
pub fn read_pad(
    get: impl Fn(&str, &str, &str) -> Result<Value, Error>,
    device: &str,
) -> Result<Pad, Error> {
    let invalid = || ip_err("InputPlumber returned an invalid list of virtual devices.");
    let targets = get(device, INTERFACE, "TargetDevices")?;
    let targets = targets.as_array().ok_or_else(invalid)?;
    let mut paths = targets.iter().filter_map(Value::as_str);
    let Some(path) = paths.find(|path| path.contains("/target/gamepad")) else {
        return Ok(Pad::None);
    };
    match get(path, TARGET, "DeviceType") {
        Ok(kind) => Ok(Pad::Kind(kind.as_str().ok_or_else(invalid)?.to_owned())),
        Err(error)
            if ["Unknown object", "Unknown interface"]
                .iter()
                .any(|gone| error.message().contains(gone)) =>
        {
            Ok(Pad::Dead)
        }
        Err(error) => Err(error),
    }
}

pub(crate) struct CmdOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

const MAX_CMD_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn drain_pipe<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let Some(mut reader) = pipe else {
            return String::new();
        };
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            if out.len() < MAX_CMD_OUTPUT_BYTES {
                let keep = n.min(MAX_CMD_OUTPUT_BYTES - out.len());
                out.extend_from_slice(&buf[..keep]);
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    })
}

pub(crate) fn run_cmd(bin: &str, args: &[&str], timeout: Duration) -> Result<CmdOut, Error> {
    let mut child = std::process::Command::new(bin)
        .args(args)
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("LD_PRELOAD")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let out_reader = drain_pipe(child.stdout.take());
    let err_reader = drain_pipe(child.stderr.take());
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(status) => {
                let stdout = out_reader.join().unwrap_or_default();
                let stderr = err_reader.join().unwrap_or_default();
                return Ok(CmdOut {
                    code: status.code().unwrap_or(-1),
                    stdout,
                    stderr,
                });
            }
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(Error::new(dk::process::TIMED_OUT, "command timed out"));
            }
            None => std::thread::sleep(Duration::from_millis(15)),
        }
    }
}

/// Read `(state, starttime)` from `<root>/proc/<pid>/stat`, or `("missing", 0)` if missing.
pub fn read_process(root: &Root, pid: u32) -> Option<(String, i64)> {
    let proc_dir = root.path("proc");
    let stat_path = proc_dir.join(pid.to_string()).join("stat");
    let raw = match std::fs::read_to_string(&stat_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return proc_dir.is_dir().then(|| ("missing".to_owned(), 0));
        }
        Err(_) => return None,
    };
    if raw.len() > 4096 || !raw.starts_with(&format!("{pid} (")) || !raw.is_ascii() {
        return None;
    }
    let after = &raw[raw.rfind(')')? + 1..];
    let fields: Vec<&str> = after.split_whitespace().collect();
    if fields.len() < 20 {
        return None;
    }
    let state = fields[0];
    if !matches!(
        state,
        "R" | "S" | "D" | "Z" | "T" | "t" | "X" | "x" | "K" | "W" | "P" | "I"
    ) {
        return None;
    }
    let started = fields[19].parse::<i64>().ok()?;
    (started >= 0).then(|| (state.to_owned(), started))
}

#[derive(Default)]
struct WatchState {
    revision: u64,
    token: Option<(String, u32, i64)>,
}

/// Cheap process-exit hint for InputPlumber: D-Bus/device ownership still authorizes every repair.
#[derive(Clone, Default)]
pub struct ProcessWatch(Arc<Mutex<WatchState>>);

impl ProcessWatch {
    pub fn clear(&self) {
        let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
        st.revision += 1;
        st.token = None;
    }

    pub fn capture(
        &self,
        root: &Root,
        query: impl Fn(&[&str]) -> Result<Value, Error>,
        owner: Option<&str>,
    ) {
        let revision = {
            let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ref cur_owner, _, _)) = st.token
                && owner.is_none_or(|o| o == cur_owner)
            {
                return;
            }
            st.revision += 1;
            st.token = None;
            st.revision
        };
        let mut token = None;
        if root.path("proc").is_dir() {
            let resolved_owner: Option<String> = match owner {
                Some(o) => Some(o.to_owned()),
                None => query(&[
                    "call",
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "GetNameOwner",
                    "s",
                    SERVICE,
                ])
                .ok()
                .and_then(|v| {
                    let arr = v.as_array()?;
                    (arr.len() == 1)
                        .then(|| arr[0].as_str().map(ToOwned::to_owned))
                        .flatten()
                }),
            };
            if let Some(ref own) = resolved_owner
                && is_dbus_owner(own)
                && let Ok(v) = query(&[
                    "call",
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "GetConnectionUnixProcessID",
                    "s",
                    own,
                ])
                && let Some(arr) = v.as_array()
                && arr.len() == 1
                && let Some(pid) = arr[0]
                    .as_u64()
                    .filter(|&p| p > 0 && p <= u64::from(u32::MAX))
                && let Some((state, started)) = read_process(root, pid as u32)
                && !matches!(state.as_str(), "missing" | "Z" | "X" | "x")
            {
                token = Some((own.clone(), pid as u32, started));
            }
        }
        let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if st.revision == revision {
            st.token = token;
        }
    }

    pub fn consume_exit(&self, root: &Root) -> bool {
        let (token, revision) = {
            let st = self.0.lock().unwrap_or_else(|e| e.into_inner());
            (st.token.clone(), st.revision)
        };
        let Some(ref tok) = token else {
            return false;
        };
        let Some((state, started)) = read_process(root, tok.1) else {
            return false;
        };
        if !matches!(state.as_str(), "missing" | "Z" | "X" | "x") && started == tok.2 {
            return false;
        }
        let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if st.revision != revision || st.token.as_ref() != Some(tok) {
            return false;
        }
        st.revision += 1;
        st.token = None;
        true
    }
}

/// Pure decision: `Some(unit_file_state)` when controller is present, InputPlumber is active/enabled,
/// and no `CompositeDeviceN` exists in `busctl tree` or its virtual pad is `dead`; else `None`.
pub fn parse_lost_controller(
    kernel_ctrl: bool,
    systemctl_ok: bool,
    systemctl_out: &str,
    busctl_tree: Option<&str>,
    dead: bool,
) -> Option<Option<String>> {
    if !kernel_ctrl || !systemctl_ok {
        return None;
    }
    let state: HashMap<&str, &str> = systemctl_out
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    let unit_file = state.get("UnitFileState").copied().unwrap_or("");
    if state.get("LoadState").copied() != Some("loaded")
        || state.get("ActiveState").copied() != Some("active")
        || USER_OFF.contains(&unit_file)
    {
        return None;
    }
    let tree = busctl_tree?;
    if !dead && tree.lines().any(|l| is_composite_device_path(l.trim())) {
        return None;
    }
    Some((!unit_file.is_empty()).then(|| unit_file.to_owned()))
}

/// Pure decision: true while fwupd daemon is touching a device or its status cannot be ruled out.
pub fn parse_fwupd_busy(status_out: Option<&str>, name_has_owner_out: Option<&str>) -> bool {
    if let Some(raw) = status_out {
        let fields: Vec<&str> = raw.split_whitespace().collect();
        let valid_u32 = fields.len() == 2
            && fields[0] == "u"
            && !fields[1].is_empty()
            && fields[1].bytes().all(|b| b.is_ascii_digit());
        return !valid_u32 || FWUPD_DEVICE_WORK.contains(&fields[1]);
    }
    match name_has_owner_out {
        Some(raw) => raw.split_whitespace().collect::<Vec<_>>() != ["b", "false"],
        None => true,
    }
}

pub fn fwupd_busy() -> bool {
    let status = run_busctl(
        &[
            "--auto-start=no",
            "--system",
            "get-property",
            FWUPD,
            "/",
            FWUPD,
            "Status",
        ],
        Duration::from_secs(2),
    )
    .ok();
    if status.is_some() {
        return parse_fwupd_busy(status.as_deref(), None);
    }
    let owned = run_busctl(
        &[
            "--auto-start=no",
            "--system",
            "call",
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            "s",
            FWUPD,
        ],
        Duration::from_secs(2),
    )
    .ok();
    parse_fwupd_busy(None, owned.as_deref())
}

// ---------------------------------------------------------------------------
// LostControllerRecovery
// ---------------------------------------------------------------------------

const RULES: &str = "run/udev/rules.d";

/// InputPlumber's virtual pad that Steam cannot open. InputPlumber before 0.84 hides a physical pad by its node's number
/// and leaves the rules behind, so they hide the virtual pad that gets the number later (ShadowBlip/InputPlumber #732).
#[derive(Debug, PartialEq, Eq)]
struct HiddenPad {
    /// `0003:28DE:12FB.001E`: the kernel gives each device a new one.
    device: String,
    /// `/dev/hidraw4`
    node: String,
    rules: Vec<PathBuf>,
}

fn is_virtual_pad(device: &str) -> bool {
    VIRTUAL_PADS.iter().any(|pad| device.starts_with(pad))
}

fn is_hidraw(name: &str) -> bool {
    let number = name.strip_prefix("hidraw").unwrap_or_default();
    !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
}

/// The virtual pads and their nodes: `0003:28DE:12FB.001E` and `hidraw4`.
fn virtual_nodes(root: &Root) -> Vec<(String, String)> {
    let names = |folder: &str| -> Vec<String> {
        let entries = std::fs::read_dir(root.path(folder)).into_iter().flatten();
        entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect()
    };
    let mut found = Vec::new();
    for device in names(&format!("sys{UHID}")) {
        if !is_virtual_pad(&device) {
            continue;
        }
        for name in names(&format!("sys{UHID}{device}/hidraw")) {
            if is_hidraw(&name) {
                found.push((device.clone(), name));
            }
        }
    }
    found
}

fn hidden_pads(root: &Root) -> Vec<HiddenPad> {
    let mut found = Vec::new();
    for (device, name) in virtual_nodes(root) {
        let node = format!("/dev/{name}");
        let rules: Vec<PathBuf> = [("50", "early"), ("96", "late")]
            .map(|(order, when)| {
                root.path(&format!(
                    "{RULES}/{order}-inputplumber-hide-{name}-{when}.rules"
                ))
            })
            .into_iter()
            .filter(|rule| rule.is_file())
            .collect();
        if !rules.is_empty() && node_mode(&root.path(&node)) == Some(0) {
            found.push(HiddenPad {
                device,
                node,
                rules,
            });
        }
    }
    found
}

/// The rights of a device node.
fn node_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(std::fs::metadata(path).ok()?.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Every step is tried: without the last one the pad would stay hidden. The first error is returned.
fn show_pad(ops: &dyn RecoveryOps, pad: &HiddenPad) -> Result<(), Error> {
    let mut removed = Ok(());
    for rule in &pad.rules {
        removed = removed.and(std::fs::remove_file(rule));
    }
    let reloaded = ops.udevadm(&["control", "--reload"]);
    let added = ops.udevadm(&["trigger", "--settle", "--action=add", &pad.node]);
    removed.map_err(Error::from).and(reloaded).and(added)
}

/// The node that a rule of InputPlumber hides: `hidraw4`.
fn hidden_node(rule: &str) -> Option<&str> {
    let early = rule
        .strip_prefix("50-inputplumber-hide-")
        .and_then(|rest| rest.strip_suffix("-early.rules"));
    let late = || {
        rule.strip_prefix("96-inputplumber-hide-")
            .and_then(|rest| rest.strip_suffix("-late.rules"))
    };
    early.or_else(late).filter(|node| is_hidraw(node))
}

/// Removes the rules left behind for nodes that are gone, before a new virtual pad gets such a number: Steam opens it at
/// once and keeps the poorer evdev pad when [`show_pad`] comes later. The virtual pad that is there now gives its number
/// to the new one, so its rules go too. InputPlumber writes a rule only for a physical node that is there, so each node
/// is looked for right before its rule is removed. A failure is only logged.
pub fn remove_stale_rules(
    root: &Root,
    diag: &crate::diag::Diag,
    reload: impl FnOnce() -> Result<(), Error>,
) {
    let entries = std::fs::read_dir(root.path(RULES)).into_iter().flatten();
    let (mut count, mut removed) = (0, Ok(()));
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(node) = name.to_str().and_then(hidden_node) else {
            continue;
        };
        let gone = matches!(root.path(&format!("dev/{node}")).try_exists(), Ok(false));
        if gone || virtual_nodes(root).iter().any(|(_, name)| name == node) {
            count += 1;
            removed = removed.and(std::fs::remove_file(entry.path()));
        }
    }
    if count == 0 {
        return;
    }
    let event = diag
        .event("inputplumber", "stale_hide_rules")
        .with(Key::Count, count);
    match removed.map_err(Error::from).and(reload()) {
        Ok(()) => event.log(),
        Err(error) => event.warning().error(&error).log(),
    }
}

pub fn reload_udev() -> Result<(), Error> {
    RealOps.udevadm(&["control", "--reload"])
}

trait RecoveryOps: Send + Sync {
    fn lost_controller(&self, root: &Root) -> Option<Option<String>>;
    fn updating_or_fwupd_busy(&self, root: &Root) -> bool;
    fn restart_service(&self) -> Result<i32, Error>;
    fn udevadm(&self, args: &[&str]) -> Result<(), Error>;
}

struct RealOps;

impl RecoveryOps for RealOps {
    fn lost_controller(&self, root: &Root) -> Option<Option<String>> {
        let kernel_ctrl = Device::detect(root).controller_driver;
        if !kernel_ctrl {
            return None;
        }
        let sys = run_cmd(
            SYSTEMCTL,
            &[
                "show",
                "--property=LoadState,ActiveState,UnitFileState",
                UNIT,
            ],
            Duration::from_secs(3),
        )
        .ok()?;
        let tree = run_busctl(
            &["--auto-start=no", "tree", SERVICE, "--list", "--no-pager"],
            Duration::from_secs(3),
        )
        .ok();
        let get = |path: &str, interface: &str, name: &str| {
            let property = [SERVICE, path, interface, name];
            json_value(&[&["--auto-start=no", "get-property"], &property[..]].concat())
        };
        let mut devices = tree.iter().flat_map(|tree| tree.lines().map(str::trim));
        let dead = devices.any(|device| {
            is_composite_device_path(device) && read_pad(get, device).is_ok_and(|p| p == Pad::Dead)
        });
        parse_lost_controller(
            kernel_ctrl,
            sys.code == 0,
            &sys.stdout,
            tree.as_deref(),
            dead,
        )
    }

    fn updating_or_fwupd_busy(&self, root: &Root) -> bool {
        updater_running(root) || fwupd_busy()
    }

    fn restart_service(&self) -> Result<i32, Error> {
        Ok(run_cmd(
            SYSTEMCTL,
            &["--no-block", "try-restart", UNIT],
            Duration::from_secs(5),
        )?
        .code)
    }

    fn udevadm(&self, args: &[&str]) -> Result<(), Error> {
        match run_cmd(UDEVADM, args, Duration::from_secs(5))?.code {
            0 => Ok(()),
            code => Err(ip_err(format!("udevadm failed with code {code}."))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckOutcome {
    Done,
    Held,
    Restarted,
    Spaced(Instant),
}

struct Recovery {
    ops: Arc<dyn RecoveryOps>,
    restarts: Vec<Instant>,
    verify: bool,
    /// The virtual pads a repair was tried for: it causes an `add` event itself.
    shown: HashSet<String>,
}

impl Recovery {
    fn new(ops: Arc<dyn RecoveryOps>) -> Self {
        Self {
            ops,
            restarts: Vec::new(),
            verify: false,
            shown: HashSet::new(),
        }
    }

    /// Gives Steam the virtual pads back that InputPlumber's old rules hide, each device once.
    async fn show_hidden_pads(
        &mut self,
        root: &Root,
        diag: &crate::diag::Diag,
        blocked: &impl Fn() -> bool,
    ) {
        if blocked() {
            return;
        }
        let r = root.clone();
        let found = dk::blocking(move || Ok(hidden_pads(&r))).await;
        for pad in found.unwrap_or_default() {
            if blocked() || !self.shown.insert(pad.device.clone()) {
                continue;
            }
            let ops = self.ops.clone();
            let r = root.clone();
            let done = dk::blocking(move || {
                let done = show_pad(&*ops, &pad);
                let visible = node_mode(&r.path(&pad.node)).is_some_and(|mode| mode != 0);
                Ok((visible, done))
            });
            let (visible, done) = done.await.unwrap_or_else(|exc| (false, Err(exc)));
            let mut ev = diag
                .event("inputplumber", "hidden_virtual_pad_repair")
                .warning()
                .with(Key::Restored, visible);
            if let Err(exc) = done {
                ev = ev.error(&exc);
            }
            ev.log();
        }
    }

    async fn check(
        &mut self,
        root: &Root,
        diag: &crate::diag::Diag,
        blocked: &impl Fn() -> bool,
        trigger: &str,
    ) -> CheckOutcome {
        if blocked() {
            return CheckOutcome::Held;
        }
        let ops = self.ops.clone();
        let r = root.clone();
        let mut state = dk::blocking(move || Ok(ops.lost_controller(&r)))
            .await
            .ok()
            .flatten();
        if state.is_some() {
            tokio::time::sleep(CONFIRM).await;
            if blocked() {
                return CheckOutcome::Held;
            }
            let ops = self.ops.clone();
            let r = root.clone();
            state = dk::blocking(move || Ok(ops.lost_controller(&r)))
                .await
                .ok()
                .flatten();
        }
        let Some(unit_status) = state else {
            if self.verify {
                diag.event("inputplumber", "controller_recovered_after_restart")
                    .log();
            }
            self.verify = false;
            return CheckOutcome::Done;
        };
        if self.verify {
            let mut ev = diag
                .event("inputplumber", "restart_did_not_recover_controller")
                .warning()
                .repeat();
            if let Some(ref st) = unit_status {
                ev = ev.with(Key::Status, st.as_str());
            }
            ev.log();
            return CheckOutcome::Done;
        }
        let ops = self.ops.clone();
        let r = root.clone();
        let busy = dk::blocking(move || Ok(ops.updating_or_fwupd_busy(&r)))
            .await
            .unwrap_or(true);
        if busy || blocked() {
            return CheckOutcome::Held;
        }
        let now = Instant::now();
        if self.restarts.len() >= RESTARTS_PER_RUN {
            let mut ev = diag
                .event("inputplumber", "restart_limited")
                .warning()
                .with(Key::Reason, trigger)
                .with(Key::Count, self.restarts.len())
                .repeat();
            if let Some(ref st) = unit_status {
                ev = ev.with(Key::Status, st.as_str());
            }
            ev.log();
            return CheckOutcome::Done;
        }
        if let Some(&last) = self.restarts.last()
            && now.saturating_duration_since(last) < RESTART_SPACING
        {
            let mut ev = diag
                .event("inputplumber", "restart_limited")
                .warning()
                .with(Key::Reason, trigger)
                .with(Key::Count, self.restarts.len())
                .repeat();
            if let Some(ref st) = unit_status {
                ev = ev.with(Key::Status, st.as_str());
            }
            ev.log();
            // Schedule a follow-up check right when the spacing window ends.
            return CheckOutcome::Spaced(last + RESTART_SPACING);
        }
        self.restarts.push(now);
        RESTARTS_REQUESTED.fetch_add(1, Ordering::Relaxed);
        let mut ev = diag
            .event("inputplumber", "restart_for_lost_controller")
            .warning()
            .with(Key::Reason, trigger)
            .with(Key::Count, self.restarts.len());
        if let Some(ref st) = unit_status {
            ev = ev.with(Key::Status, st.as_str());
        }
        ev.log();
        let ops = self.ops.clone();
        match dk::blocking(move || ops.restart_service()).await {
            Ok(0) => {
                self.verify = true;
                return CheckOutcome::Restarted;
            }
            Ok(code) => diag
                .event("inputplumber", "restart_failed")
                .warning()
                .with(Key::Returncode, code)
                .log(),
            Err(exc) => diag
                .event("inputplumber", "restart_failed")
                .warning()
                .error(&exc)
                .log(),
        }
        CheckOutcome::Spaced(now + RESTART_SPACING) // nothing was restarted
    }
}

/// Runs from startup to the plugin's stop on a Legion Go: tells the core when a controller comes
/// or goes (`Core::controller_event`, `Core::virtual_pad`) and repairs an InputPlumber that lost or hid it.
pub async fn watch(core: Rc<Core>) {
    if core.env.root.path("") != Path::new("/") {
        // Test root: never open real kernel netlink or call host systemctl/busctl.
        return;
    }
    let wake = Arc::new(Notify::new());
    let pads = Arc::new(Notify::new());
    let gone = Arc::new(Notify::new());
    #[cfg(target_os = "linux")]
    tokio::task::spawn_local(listen(
        core.clone(),
        wake.clone(),
        pads.clone(),
        gone.clone(),
    ));
    recover(&core, Arc::new(RealOps), &wake, &pads, &gone).await;
}

/// Whether an event says that a controller came or went, or may have said it.
fn is_controller_event(event: &Uevent) -> bool {
    *event == Uevent::lost()
        || event.subsystem() == "hid"
            && event.path.rsplit('/').next().is_some_and(is_controller_hid)
}

fn is_virtual_node(event: &Uevent) -> bool {
    event.subsystem() == "hidraw" && event.path.strip_prefix(UHID).is_some_and(is_virtual_pad)
}

/// Whether InputPlumber's virtual pad got its node.
fn is_virtual_pad_event(event: &Uevent) -> bool {
    event.action == "add" && is_virtual_node(event)
}

/// Whether a virtual pad went, perhaps InputPlumber's: one of Steam's looks the same.
fn is_virtual_pad_gone(event: &Uevent) -> bool {
    let input = event.path.strip_prefix(UINPUT).is_some_and(|number| {
        event.subsystem() == "input" && number.bytes().all(|b| b.is_ascii_digit())
    });
    event.action == "remove" && (input || is_virtual_node(event))
}

/// Wakes [`recover`] on the kernel's events. Without them the start and every wake still trigger a check.
#[cfg(target_os = "linux")]
async fn listen(core: Rc<Core>, wake: Arc<Notify>, pads: Arc<Notify>, gone: Arc<Notify>) {
    let failed = |exc: Error| {
        core.env
            .diag
            .event("inputplumber", "hotplug_watch_unavailable")
            .warning()
            .error(&exc)
            .log();
    };
    let events = match crate::core::uevent::Uevents::open() {
        Ok(events) => events,
        Err(exc) => return failed(exc.into()),
    };
    let closing = core.closing();
    loop {
        let event = tokio::select! {
            _ = closing.wait() => return,
            event = events.next() => event,
        };
        match event {
            Ok(event) if is_controller_event(&event) => wake.notify_one(),
            Ok(event) if is_virtual_pad_event(&event) => pads.notify_one(),
            Ok(event) if is_virtual_pad_gone(&event) => gone.notify_one(),
            Ok(_) => {}
            Err(exc) => {
                wake.notify_one();
                return failed(exc.into());
            }
        }
    }
}

async fn recover(
    core: &Rc<Core>,
    ops: Arc<dyn RecoveryOps>,
    wake: &Notify,
    pads: &Notify,
    gone: &Notify,
) {
    let closing = core.closing();
    let blocked = || closing.requested() || core.shut() || core.controllers_open().is_err();
    let mut recovery = Recovery::new(ops);
    let mut resume = ResumeWatch::new(&core.env.clock);
    let mut trigger = "start";
    let mut due: Option<Instant> = Some(Instant::now() + SETTLE);
    let mut held: u32 = 0;
    // when to look at a new virtual pad; apart from `due`, which is for the physical ones
    let mut look: Option<Instant> = None;

    loop {
        let next = due.into_iter().chain(look).min();
        let wait = next.map_or(RESUME_POLL, |at| {
            at.saturating_duration_since(Instant::now())
                .min(RESUME_POLL)
        });
        let hid_event = tokio::select! {
            biased;
            _ = closing.wait() => return,
            _ = wake.notified() => true,
            _ = pads.notified() => {
                look = Some(Instant::now() + PAD_SETTLE);
                false
            }
            _ = gone.notified() => {
                if due.is_none() {
                    trigger = "pad";
                    due = Some(Instant::now() + SETTLE);
                }
                false
            }
            _ = tokio::time::sleep(wait) => false,
        };
        let woke = resume.resumed();
        if hid_event || woke {
            // A wake gives InputPlumber its time again, but the modules are still owed the event that waits.
            let owed = due.is_some() && held == 0 && matches!(trigger, "start" | "controller");
            if hid_event {
                trigger = "controller";
            } else if !owed {
                trigger = "resume";
            }
            due = Some(Instant::now() + SETTLE);
            held = 0;
            continue;
        }
        let now = Instant::now();
        let settled = due.is_some_and(|at| at <= now);
        let pad_settled = look.is_some_and(|at| at <= now);
        if pad_settled {
            look = None;
        }
        if settled || pad_settled {
            tokio::select! {
                biased;
                _ = closing.wait() => return,
                _ = recovery.show_hidden_pads(&core.env.root, &core.env.diag, &blocked) => {}
            }
            core.virtual_pad();
        }
        if !settled {
            continue;
        }
        due = None;
        if matches!(trigger, "start" | "controller") && held == 0 {
            core.controller_event().await;
        }
        let outcome = tokio::select! {
            biased;
            _ = closing.wait() => return,
            outcome = recovery.check(&core.env.root, &core.env.diag, &blocked, trigger) => outcome,
        };
        match outcome {
            CheckOutcome::Held if held < HELD_RETRIES => {
                held += 1;
                due = Some(Instant::now() + HELD_RETRY);
                continue;
            }
            CheckOutcome::Held => core
                .env
                .diag
                .event("inputplumber", "recovery_held_too_long")
                .warning()
                .with(Key::Reason, trigger)
                .log(),
            CheckOutcome::Restarted => {
                trigger = "verify";
                due = Some(Instant::now() + SETTLE);
            }
            CheckOutcome::Spaced(at) => {
                trigger = "spacing";
                due = Some(at);
            }
            CheckOutcome::Done => {}
        }
        held = 0;
    }
}

#[cfg(test)]
pub(crate) mod tests;
