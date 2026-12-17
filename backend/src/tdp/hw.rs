// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! WMI firmware attributes, platform-profile bounce, AC power, RAPL and RyzenAdj access.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::Duration;

use dk::Error;

use super::cpu::{CpuIo, RealCpuIo};
use super::presets::{
    HARD_MIN_MW, RYZENADJ_UNSUPPORTED_CPU, WMI_ATTRS, WmiCaps, parse_ryzenadj_output,
};
use crate::core::root::Root;
use crate::core::work::Op;
use crate::diag::{Key, shown};
use crate::inputplumber::run_cmd;

pub(crate) const BIN_DIR: &str = "/var/lib/legiongo2companion-tdp";
pub(crate) const BIN_PATH: &str = "/var/lib/legiongo2companion-tdp/ryzenadj";
pub(crate) const RYZENADJ_BINARY_SHA256: &str =
    "18a61170efec95d2366355b9dd5c75a961a9e8008d42e3471f4f414a6faec471";

/// TDP 3: a RAPL energy sample older than this (e.g. panel closed for minutes) is dropped
/// rather than divided over a stale interval that may have wrapped multiple times.
pub(crate) const RAPL_MAX_AGE: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub(crate) struct ApplyResult {
    pub success: bool,
    pub stderr: String,
    pub returncode: i32,
}

impl ApplyResult {
    pub(crate) fn ok() -> Self {
        Self {
            success: true,
            stderr: String::new(),
            returncode: 0,
        }
    }

    pub(crate) fn fail(msg: impl Into<String>) -> Self {
        Self {
            success: false,
            stderr: msg.into(),
            returncode: -1,
        }
    }
}

pub(crate) trait TdpHw: Send + Sync {
    fn cpu_io(&self) -> &dyn CpuIo;
    fn wmi_caps(&self, op: &Op) -> Option<WmiCaps>;
    fn wmi_read_current(&self, op: &Op) -> Option<(i64, i64, i64)>;
    fn profile_exists(&self, root: &Root) -> bool;
    fn profile_read(&self, op: &Op) -> Option<String>;
    fn profile_choices(&self, root: &Root) -> Vec<String>;
    fn profile_write(&self, op: &Op, value: &str) -> bool;
    fn apply_wmi(&self, op: &Op, spl_w: i64, sppt_w: i64, fppt_w: i64) -> ApplyResult;
    fn read_ac_online(&self, op: &Op) -> bool;
    fn rapl_energy(&self, root: &Root) -> Option<(u64, Option<u64>)>;
    fn ryzenadj_verified(&self) -> bool;
    fn ryzenadj_info(&self, op: &Op) -> BTreeMap<String, f64>;
    fn ryzenadj_apply(&self, op: &Op, spl_mw: i64, sppt_mw: i64, fppt_mw: i64) -> ApplyResult;
    fn ryzenadj_max_performance(&self, op: &Op) -> ApplyResult;
    fn ensure_ryzenadj(&self, download: bool) -> Result<bool, Error>;
}

pub(crate) struct RaplTracker {
    last: Option<(u64, Duration)>,
}

impl RaplTracker {
    pub(crate) fn new() -> Self {
        Self { last: None }
    }

    pub(crate) fn reset(&mut self) {
        self.last = None;
    }

    /// Average package draw in watts since the previous sample, dropping stale samples (TDP 3).
    pub(crate) fn sample(
        &mut self,
        energy_uj: u64,
        max_range_uj: Option<u64>,
        now: Duration,
    ) -> Option<f64> {
        let prev = self.last.replace((energy_uj, now))?;
        let dt = now.checked_sub(prev.1)?;
        if dt.is_zero() || dt > RAPL_MAX_AGE {
            return None;
        }
        let delta_e: u64 = if energy_uj >= prev.0 {
            energy_uj - prev.0
        } else {
            let max_range = max_range_uj?;
            max_range.checked_sub(prev.0)?.checked_add(energy_uj)?
        };
        Some(delta_e as f64 / dt.as_secs_f64() / 1_000_000.0)
    }
}

pub(crate) struct RealHw {
    cpu: RealCpuIo,
    ryzenadj_lock: &'static Mutex<()>,
}

/// One RyzenAdj at a time in the whole process: each sends requests to the SMU.
static RYZENADJ: Mutex<()> = Mutex::new(());

/// RyzenAdj's lock when it is free, for the device report: that never delays TDP.
pub(crate) fn ryzenadj_if_free() -> Option<MutexGuard<'static, ()>> {
    match RYZENADJ.try_lock() {
        Ok(held) => Some(held),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl RealHw {
    pub(crate) fn new() -> Self {
        Self {
            cpu: RealCpuIo,
            ryzenadj_lock: &RYZENADJ,
        }
    }
}

fn read_small(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

fn wmi_root(root: &Root) -> Option<PathBuf> {
    let base = root.path("sys/class/firmware-attributes");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&base)
        .ok()?
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("lenovo-wmi-other-"))
        })
        .map(|e| e.path().join("attributes"))
        .collect();
    dirs.sort();
    dirs.into_iter().find(|d| d.join(WMI_ATTRS[0].1).is_dir())
}

fn wmi_read_attr(op: &Op, attr: &str, leaf: &str) -> Option<i64> {
    let dir = wmi_root(&op.env.root)?;
    let _held = op.firmware().ok()?;
    read_small(&dir.join(attr).join(leaf))?.parse::<i64>().ok()
}

fn profile_path(root: &Root) -> Option<PathBuf> {
    let base = root.path("sys/class/platform-profile");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&base)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    dirs.sort();
    for dir in dirs {
        let choices = read_small(&dir.join("choices")).unwrap_or_default();
        if choices.split_whitespace().any(|c| c == "custom") {
            return Some(dir.join("profile"));
        }
    }
    None
}

fn write_ppt(op: &Op, spl_w: i64, sppt_w: i64, fppt_w: i64, retried: bool) {
    let Some(dir) = wmi_root(&op.env.root) else {
        return;
    };
    for ((_, attr), val) in WMI_ATTRS.iter().zip([spl_w, sppt_w, fppt_w]) {
        let res: Result<(), Error> = (|| {
            let _held = op.firmware()?;
            fs::write(dir.join(attr).join("current_value"), val.to_string())?;
            Ok(())
        })();
        if let Err(exc) = res {
            let mut ev = op
                .env
                .diag
                .event("tdp", "attribute_write")
                .error(&exc)
                .with(Key::Attribute, *attr)
                .with(Key::Outcome, if retried { "retried" } else { "failed" })
                .repeat();
            if !retried {
                ev = ev.warning();
            }
            ev.log();
        }
    }
}

fn root_only(path: &Path, is_dir: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let kind_ok = if is_dir {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if !kind_ok || meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == nix::unistd::geteuid().as_raw() && (meta.mode() & 0o022) == 0
    }
    #[cfg(not(unix))]
    true
}

impl TdpHw for RealHw {
    fn cpu_io(&self) -> &dyn CpuIo {
        &self.cpu
    }

    fn wmi_caps(&self, op: &Op) -> Option<WmiCaps> {
        let mut ranges = [(0i64, 0i64); 3];
        for (i, (_, attr)) in WMI_ATTRS.iter().enumerate() {
            let lo = wmi_read_attr(op, attr, "min_value")?;
            let hi = wmi_read_attr(op, attr, "max_value")?;
            if !(0 <= lo && lo <= hi && (HARD_MIN_MW / 1000..=100).contains(&hi)) {
                return None;
            }
            ranges[i] = (lo.max(HARD_MIN_MW / 1000), hi);
        }
        Some(WmiCaps {
            spl: ranges[0],
            sppt: ranges[1],
            fppt: ranges[2],
        })
    }

    fn wmi_read_current(&self, op: &Op) -> Option<(i64, i64, i64)> {
        let spl = wmi_read_attr(op, WMI_ATTRS[0].1, "current_value")?;
        let sppt = wmi_read_attr(op, WMI_ATTRS[1].1, "current_value")?;
        let fppt = wmi_read_attr(op, WMI_ATTRS[2].1, "current_value")?;
        Some((spl, sppt, fppt))
    }

    fn profile_exists(&self, root: &Root) -> bool {
        profile_path(root).is_some()
    }

    fn profile_read(&self, op: &Op) -> Option<String> {
        let path = profile_path(&op.env.root)?;
        let _held = op.firmware().ok()?;
        read_small(&path)
    }

    fn profile_choices(&self, root: &Root) -> Vec<String> {
        let Some(path) = profile_path(root) else {
            return Vec::new();
        };
        let Some(parent) = path.parent() else {
            return Vec::new();
        };
        read_small(&parent.join("choices"))
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    fn profile_write(&self, op: &Op, value: &str) -> bool {
        let Some(path) = profile_path(&op.env.root) else {
            return false;
        };
        let res: Result<(), Error> = (|| {
            let _held = op.firmware()?;
            fs::write(&path, value)?;
            Ok(())
        })();
        if let Err(exc) = res {
            op.env
                .diag
                .event("tdp", "attribute_write")
                .warning()
                .error(&exc)
                .with(Key::Attribute, "platform_profile")
                .with(Key::Outcome, "failed")
                .repeat()
                .log();
            return false;
        }
        true
    }

    fn apply_wmi(&self, op: &Op, spl_w: i64, sppt_w: i64, fppt_w: i64) -> ApplyResult {
        if !self.profile_exists(&op.env.root) {
            return ApplyResult::fail("no custom platform profile");
        }
        if self.profile_read(op).as_deref() == Some("custom") {
            write_ppt(op, spl_w, sppt_w, fppt_w, true);
            if self.wmi_read_current(op) == Some((spl_w, sppt_w, fppt_w)) {
                return ApplyResult::ok();
            }
        }
        let choices = self.profile_choices(&op.env.root);
        let bounce = ["low-power", "balanced", "performance"]
            .iter()
            .find(|c| choices.iter().any(|x| x == **c))
            .copied()
            .or_else(|| {
                choices
                    .iter()
                    .find(|c| c.as_str() != "custom")
                    .map(String::as_str)
            })
            .unwrap_or("low-power");
        let _ = self.profile_write(op, bounce);
        if !self.profile_write(op, "custom") {
            return ApplyResult::fail("cannot select custom profile");
        }
        write_ppt(op, spl_w, sppt_w, fppt_w, false);
        let actual = self.wmi_read_current(op);
        if actual != Some((spl_w, sppt_w, fppt_w)) {
            let mut parts = Vec::new();
            let got = actual
                .map(|(a, b, c)| [Some(a), Some(b), Some(c)])
                .unwrap_or([None, None, None]);
            for (((_, attr), want), g) in WMI_ATTRS.iter().zip([spl_w, sppt_w, fppt_w]).zip(got) {
                if g != Some(want) {
                    parts.push(format!("{attr}={g:?} want {want}"));
                }
            }
            return ApplyResult::fail(parts.join("; "));
        }
        ApplyResult::ok()
    }

    fn read_ac_online(&self, op: &Op) -> bool {
        let base = op.env.root.path("sys/class/power_supply");
        let mut mains_seen = false;
        if let Ok(entries) = fs::read_dir(&base) {
            for entry in entries.flatten() {
                let p = entry.path();
                if read_small(&p.join("type")).as_deref() != Some("Mains") {
                    continue;
                }
                mains_seen = true;
                let online = {
                    let _held = op.firmware().ok();
                    read_small(&p.join("online"))
                };
                if online.as_deref() == Some("1") {
                    return true;
                }
            }
        }
        if mains_seen {
            return false;
        }
        let status = {
            let _held = op.firmware().ok();
            read_small(&base.join("BAT0/status"))
        };
        !matches!(
            status.as_deref(),
            None | Some("") | Some("Discharging") | Some("Unknown")
        )
    }

    fn rapl_energy(&self, root: &Root) -> Option<(u64, Option<u64>)> {
        let base = root.path("sys/class/powercap");
        let mut dirs: Vec<PathBuf> = fs::read_dir(&base)
            .ok()?
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("intel-rapl:"))
            })
            .map(|e| e.path())
            .collect();
        dirs.sort();
        for d in dirs {
            if read_small(&d.join("name")).is_some_and(|n| n.starts_with("package")) {
                let energy = read_small(&d.join("energy_uj"))?.parse::<u64>().ok()?;
                let max_range =
                    read_small(&d.join("max_energy_range_uj")).and_then(|s| s.parse::<u64>().ok());
                return Some((energy, max_range));
            }
        }
        None
    }

    fn ryzenadj_verified(&self) -> bool {
        let dir = Path::new(BIN_DIR);
        let bin = Path::new(BIN_PATH);
        if !root_only(dir, true) || !root_only(bin, false) {
            return false;
        }
        fs::read(bin)
            .ok()
            .is_some_and(|data| dk::fs::sha256(&data) == RYZENADJ_BINARY_SHA256)
    }

    fn ryzenadj_info(&self, _op: &Op) -> BTreeMap<String, f64> {
        let _guard = self.ryzenadj_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.ryzenadj_verified() {
            return BTreeMap::new();
        }
        match run_cmd(BIN_PATH, &["--info"], Duration::from_secs(3)) {
            Ok(out) if out.code == 0 => parse_ryzenadj_output(&out.stdout),
            _ => BTreeMap::new(),
        }
    }

    fn ryzenadj_apply(&self, _op: &Op, spl_mw: i64, sppt_mw: i64, fppt_mw: i64) -> ApplyResult {
        let _guard = self.ryzenadj_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.ryzenadj_verified() {
            return ApplyResult::fail("verified ryzenadj is unavailable");
        }
        let a1 = format!("--stapm-limit={spl_mw}");
        let a2 = format!("--slow-limit={sppt_mw}");
        let a3 = format!("--fast-limit={fppt_mw}");
        match run_cmd(BIN_PATH, &[&a1, &a2, &a3], Duration::from_secs(5)) {
            Ok(out) => ApplyResult {
                success: out.code == 0,
                stderr: out.stderr,
                returncode: out.code,
            },
            Err(exc) => ApplyResult::fail(shown(&exc)),
        }
    }

    fn ryzenadj_max_performance(&self, _op: &Op) -> ApplyResult {
        let _guard = self.ryzenadj_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.ryzenadj_verified() {
            return ApplyResult::fail("verified ryzenadj is unavailable");
        }
        match run_cmd(BIN_PATH, &["--max-performance"], Duration::from_secs(5)) {
            Ok(out) => ApplyResult {
                success: out.code == 0,
                stderr: out.stderr,
                returncode: out.code,
            },
            Err(exc) => ApplyResult::fail(shown(&exc)),
        }
    }

    fn ensure_ryzenadj(&self, download: bool) -> Result<bool, Error> {
        if !self.ryzenadj_verified() {
            if !download {
                return Ok(false);
            }
            // shortcut: online RyzenAdj tarball download is deferred to the console integration pass;
            // pre-installed verified binaries at /var/lib/legiongo2companion-tdp/ryzenadj work directly.
            return Err(Error::new(
                "RuntimeError",
                "Verified RyzenAdj is unavailable",
            ));
        }
        let out = run_cmd(BIN_PATH, &["--info"], Duration::from_secs(3))?;
        let unsupported = out.code > 0
            && !out.stdout.contains("CPU Family")
            && parse_ryzenadj_output(&out.stdout).is_empty();
        if unsupported {
            return Err(Error::new("RuntimeError", RYZENADJ_UNSUPPORTED_CPU));
        }
        Ok(true)
    }
}
