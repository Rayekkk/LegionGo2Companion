// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The device report: what a bug report needs, saved on the user's Desktop, without names or serial numbers.

pub(crate) mod logs;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dk::rpc::ok;
use dk::{Error, Value};
use regex_lite::Regex;
use serde_json::json;
use tokio::sync::broadcast;

use crate::core::root::{Root, read_text};
use crate::core::{Core, Env, Stop};

const PRIVACY_NOTE: &str =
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
const TOTAL_BUDGET: Duration = Duration::from_secs(15);

fn format_utc_now() -> (String, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Civil date from Unix days (Howard Hinnant algorithm).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    (
        format!("{y:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02} UTC"),
        format!("{y:04}{m:02}{d:02}-{hour:02}{min:02}{sec:02}"),
    )
}

/// Privacy pass over collected report text: removes MAC addresses, serial/uuid/asset/ssid lines,
/// home paths and the console user's name.
pub(crate) fn scrub(text: &str, user: &str) -> String {
    let mac_re = Regex::new(r"(?i)(?:[0-9a-f]{2}[:-]){5}[0-9a-f]{2}").unwrap();
    let priv_re = Regex::new(r"(?i)serial|uuid|asset|ssid").unwrap();
    let home_re = Regex::new(r"/home/[^/\s]+").unwrap();
    let mut out = Vec::new();
    for line in text.lines() {
        if priv_re.is_match(line) {
            out.push("<removed>".to_owned());
            continue;
        }
        let s = mac_re.replace_all(line, "<removed>");
        let s = home_re.replace_all(&s, "/home/<user>");
        let mut owned = s.into_owned();
        if !user.is_empty() {
            owned = replace_word(&owned, user, "<removed>");
        }
        out.push(owned);
    }
    out.join("\n") + "\n"
}

fn replace_word(text: &str, word: &str, replacement: &str) -> String {
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find(word) {
        let before_ok = idx == 0 || !is_word(rest.as_bytes()[idx - 1]);
        let end = idx + word.len();
        let after_ok = end == rest.len() || !is_word(rest.as_bytes()[end]);
        out.push_str(&rest[..idx]);
        if before_ok && after_ok {
            out.push_str(replacement);
        } else {
            out.push_str(word);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// REP 1: never claim "no warnings or errors" when the diagnostics log could not be read.
pub(crate) fn events_section(log_dir: &Path) -> Vec<String> {
    let snap = logs::read_events(log_dir, logs::MAX_EVENTS);
    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let cutoff = now_epoch - 86_400;
    let mut lines = Vec::new();
    let mut noteworthy = Vec::new();
    for ev in &snap.events {
        let level = ev.get("level").and_then(Value::as_str).unwrap_or("info");
        if matches!(level, "warning" | "error" | "critical") {
            let t = ev.get("time").and_then(Value::as_str).unwrap_or("");
            let Some((epoch, _)) = logs::parse_utc_timestamp(t) else {
                continue;
            };
            if epoch < cutoff {
                continue;
            }
            let comp = ev.get("component").and_then(Value::as_str).unwrap_or("");
            let act = ev.get("event").and_then(Value::as_str).unwrap_or("");
            noteworthy.push(format!("{t} [{level}] {comp}.{act}"));
        }
    }
    if !noteworthy.is_empty() {
        lines.extend(noteworthy);
        if snap.truncated {
            lines.push("truncated: older events omitted".to_owned());
        }
        if !snap.warnings.is_empty() {
            lines.push(format!("log read warnings: {}", snap.warnings.join(", ")));
        }
    } else if !snap.warnings.is_empty() || snap.sources.is_empty() {
        let reason = if snap.warnings.is_empty() {
            "no log sources available".to_owned()
        } else {
            snap.warnings.join(", ")
        };
        lines.push(format!("unavailable: log could not be read ({reason})"));
    } else {
        lines.push("no warnings or errors".to_owned());
        if snap.truncated {
            lines.push("truncated: older events omitted".to_owned());
        }
    }
    lines
}

fn is_known_system_supply(name: &str) -> bool {
    name.starts_with("BAT")
        || name.starts_with("AC")
        || name.starts_with("ADP")
        || name.starts_with("ACAD")
        || name.starts_with("ucsi-source-psy-")
        || name.starts_with("usb")
}

fn is_known_hwmon_name(name: &str) -> bool {
    matches!(
        name,
        "amdgpu" | "k10temp" | "zenpower" | "acpitz" | "nvme" | "spd5118" | "cros_ec" | "thinkpad"
    ) || name.starts_with("mt7921")
        || name.starts_with("iwlwifi")
        || name.starts_with("BAT")
        || name.starts_with("AC")
        || name.starts_with("lenovo")
        || name.starts_with("legion")
        || name.starts_with("asus")
}

fn read_value(root: &Root, path: &str, limit: u64) -> String {
    match read_text(&root.path(path), limit) {
        Ok(v) if !v.is_empty() => v,
        Ok(_) => "(empty)".into(),
        Err(e) => format!("unavailable: {}", e.shown()),
    }
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

fn collect_report(
    root: &Root,
    log_dir: &Path,
    version: &str,
    user: &str,
    deadline: Instant,
    closing: Option<&Stop>,
) -> String {
    let (created, _) = format_utc_now();
    let mut body = Vec::new();
    let expired = || Instant::now() >= deadline || closing.is_some_and(Stop::requested);

    body.push(String::new());
    body.push("== DMI ==".into());
    for field in DMI_FIELDS {
        body.push(format!(
            "{field}: {}",
            read_value(root, &format!("sys/class/dmi/id/{field}"), 128)
        ));
    }

    body.push(String::new());
    body.push("== System ==".into());
    match fs::read_to_string(root.path("etc/os-release")) {
        Ok(text) => {
            for key in OS_FIELDS {
                let val = text
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once('=')?;
                        (k.trim() == key).then(|| v.trim().trim_matches('"').to_owned())
                    })
                    .unwrap_or_else(|| "not set".into());
                body.push(format!("{key}: {val}"));
            }
        }
        Err(e) => body.push(format!("os-release: unavailable: {e}")),
    }

    if !expired() {
        body.push(String::new());
        body.push("== Firmware attributes ==".into());
        let fw_base = root.path("sys/class/firmware-attributes");
        let mut found = false;
        for entry in sorted_entries(&fw_base) {
            let name = entry.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !name.starts_with("lenovo-wmi-") {
                continue;
            }
            for attr in sorted_entries(&entry.join("attributes")) {
                let aname = attr.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if aname.is_empty() {
                    continue;
                }
                found = true;
                let cur = read_text(&attr.join("current_value"), 64).unwrap_or_else(|_| "?".into());
                let lo = read_text(&attr.join("min_value"), 64).unwrap_or_else(|_| "?".into());
                let hi = read_text(&attr.join("max_value"), 64).unwrap_or_else(|_| "?".into());
                body.push(format!("{name}/{aname}: {cur} (min={lo}, max={hi})"));
            }
        }
        if !found {
            body.push("none".into());
        }
    }

    if !expired() {
        body.push(String::new());
        body.push("== Battery and power ==".into());
        let ps_base = root.path("sys/class/power_supply");
        let mut found = false;
        let mut peripheral_idx = 0usize;
        for entry in sorted_entries(&ps_base) {
            let name = entry.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            found = true;
            let scope = read_text(&entry.join("scope"), 32).unwrap_or_default();
            let display_name = if scope == "Device" || !is_known_system_supply(name) {
                peripheral_idx += 1;
                format!("peripheral{peripheral_idx}")
            } else {
                name.to_owned()
            };
            let mut parts = Vec::new();
            for field in ["type", "status", "online", "capacity", "charge_types"] {
                if let Ok(val) = read_text(&entry.join(field), 128)
                    && !val.is_empty()
                {
                    parts.push(format!("{field}={val}"));
                }
            }
            body.push(format!("{display_name}: {}", parts.join(", ")));
        }
        if !found {
            body.push("none".into());
        }
    }

    if !expired() {
        body.push(String::new());
        body.push("== Platform profile ==".into());
        let pp_base = root.path("sys/class/platform-profile");
        let mut found = false;
        for entry in sorted_entries(&pp_base) {
            let name = entry.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            found = true;
            let prof = read_text(&entry.join("profile"), 64).unwrap_or_else(|_| "?".into());
            let choices = read_text(&entry.join("choices"), 256).unwrap_or_else(|_| "?".into());
            body.push(format!("{name}: profile={prof}, choices={choices}"));
        }
        if !found {
            body.push("none".into());
        }
    }

    if !expired() {
        body.push(String::new());
        body.push("== Controllers and input ==".into());
        let leds_base = root.path("sys/class/leds");
        let mut found = false;
        for entry in sorted_entries(&leds_base) {
            let name = entry.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.starts_with("go:") || name.starts_with("go_s:") {
                found = true;
                body.push(format!("led: {name}"));
            }
        }
        if !found {
            body.push("none".into());
        }
    }

    if !expired() {
        body.push(String::new());
        body.push("== Fan sensors ==".into());
        let hw_base = root.path("sys/class/hwmon");
        let mut found = false;
        for entry in sorted_entries(&hw_base) {
            let hname = read_text(&entry.join("name"), 64).unwrap_or_default();
            if hname.is_empty() {
                continue;
            }
            let mut vals = Vec::new();
            for leaf in ["fan1_input", "fan2_input", "temp1_input", "pwm1"] {
                if let Ok(v) = read_text(&entry.join(leaf), 64)
                    && !v.is_empty()
                {
                    vals.push(format!("{leaf}={v}"));
                }
            }
            if !vals.is_empty() {
                found = true;
                let safe_name = if is_known_hwmon_name(&hname) {
                    hname.as_str()
                } else {
                    "<removed>"
                };
                body.push(format!("{safe_name}: {}", vals.join(", ")));
            }
        }
        if !found {
            body.push("none".into());
        }
    }

    if !expired() {
        body.push(String::new());
        body.push("== Display ==".into());
        let drm_base = root.path("sys/class/drm");
        let mut found = false;
        for entry in sorted_entries(&drm_base) {
            let name = entry.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if let Ok(status) = read_text(&entry.join("status"), 64)
                && !status.is_empty()
            {
                found = true;
                body.push(format!("{name}: status={status}"));
            }
        }
        if !found {
            body.push("none".into());
        }
    }

    if !expired() {
        body.push(String::new());
        body.push("== Network ==".into());
        let net_base = root.path("sys/class/net");
        let mut found = false;
        for entry in sorted_entries(&net_base) {
            let name = entry.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.is_empty() || name == "lo" {
                continue;
            }
            found = true;
            let op = read_text(&entry.join("operstate"), 64).unwrap_or_else(|_| "?".into());
            body.push(format!("{name}: operstate={op}"));
        }
        if !found {
            body.push("none".into());
        }
    }

    if !expired() {
        body.push(String::new());
        body.push("== Companion events, last 24 hours ==".into());
        body.extend(events_section(log_dir));
    } else {
        body.push(String::new());
        body.push("(stopped: time budget reached)".into());
    }

    let header = format!(
        "Legion Go Companion device report\nCompanion version: {version}\nCreated: {created}\n{PRIVACY_NOTE}\n"
    );
    header + &scrub(&body.join("\n"), user)
}

#[cfg(unix)]
pub(crate) fn save_report_file(
    dir: &Path,
    text: &str,
    owner: Option<(u32, u32)>,
) -> Result<PathBuf, Error> {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::{Mode, SFlag, fstat};
    use nix::unistd::{Gid, Uid, UnlinkatFlags, fchown, geteuid, unlinkat};
    use std::io::Write;

    let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let dir_fd = match open(dir, dir_flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => {
            fs::create_dir_all(dir)?;
            let fd = open(dir, dir_flags, Mode::empty()).map_err(|e| {
                if matches!(e, Errno::ELOOP | Errno::ENOTDIR) {
                    Error::refusal("Refusing to write report to an unsafe path.")
                } else {
                    Error::os(Some(e as i32), &format!("open failed: {e}"))
                }
            })?;
            if let Some((uid, gid)) = owner
                && geteuid().is_root()
            {
                fchown(&fd, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))
                    .map_err(|e| Error::os(Some(e as i32), &format!("fchown failed: {e}")))?;
            }
            fd
        }
        Err(Errno::ELOOP | Errno::ENOTDIR) => {
            return Err(Error::refusal(
                "Refusing to write report to an unsafe path.",
            ));
        }
        Err(e) => return Err(Error::os(Some(e as i32), &format!("open failed: {e}"))),
    };

    let st =
        fstat(&dir_fd).map_err(|e| Error::os(Some(e as i32), &format!("fstat failed: {e}")))?;
    if !SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFDIR) {
        return Err(Error::refusal(
            "Refusing to write report to an unsafe path.",
        ));
    }
    if let Some((uid, _)) = owner
        && geteuid().is_root()
        && st.st_uid != uid
        && st.st_uid != 0
    {
        return Err(Error::refusal(
            "Refusing to write report to an unsafe path.",
        ));
    }

    let (_, stamp) = format_utc_now();
    let stem = format!("LegionGoCompanion-device-report-{stamp}");
    for attempt in 1..=10 {
        let name = if attempt == 1 {
            format!("{stem}.txt")
        } else {
            format!("{stem}-{attempt}.txt")
        };
        match openat(
            &dir_fd,
            name.as_str(),
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o644),
        ) {
            Ok(fd) => {
                let mut f = fs::File::from(fd);
                let write_res = f
                    .write_all(text.as_bytes())
                    .and_then(|()| f.sync_all())
                    .map_err(Error::from)
                    .and_then(|()| {
                        if let Some((uid, gid)) = owner
                            && geteuid().is_root()
                        {
                            fchown(&f, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))
                                .map_err(|e| {
                                    Error::os(Some(e as i32), &format!("fchown failed: {e}"))
                                })?;
                        }
                        Ok(())
                    });
                drop(f);
                if let Err(e) = write_res {
                    let _ = unlinkat(&dir_fd, name.as_str(), UnlinkatFlags::NoRemoveDir);
                    return Err(e);
                }
                return Ok(dir.join(name));
            }
            Err(Errno::EEXIST) if attempt < 10 => continue,
            Err(e) => return Err(Error::os(Some(e as i32), &format!("openat failed: {e}"))),
        }
    }
    Err(Error::new(
        "RuntimeError",
        "Could not allocate report filename.",
    ))
}

#[cfg(not(unix))]
pub(crate) fn save_report_file(
    dir: &Path,
    text: &str,
    _owner: Option<(u32, u32)>,
) -> Result<PathBuf, Error> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(Error::refusal(
                    "Refusing to write report to an unsafe path.",
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
        }
        Err(e) => return Err(Error::from(e)),
    }
    let (_, stamp) = format_utc_now();
    let stem = format!("LegionGoCompanion-device-report-{stamp}");
    for attempt in 1..=10 {
        let name = if attempt == 1 {
            format!("{stem}.txt")
        } else {
            format!("{stem}-{attempt}.txt")
        };
        let path = dir.join(&name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                use std::io::Write;
                if let Err(e) = f.write_all(text.as_bytes()).and_then(|()| f.sync_all()) {
                    let _ = fs::remove_file(&path);
                    return Err(Error::from(e));
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 10 => continue,
            Err(e) => return Err(Error::from(e)),
        }
    }
    Err(Error::new(
        "RuntimeError",
        "Could not allocate report filename.",
    ))
}

type InflightTx = broadcast::Sender<Result<(String, String), String>>;

struct ClearInflight<'a>(&'a RefCell<Option<InflightTx>>);

impl Drop for ClearInflight<'_> {
    fn drop(&mut self) {
        let _ = self.0.borrow_mut().take();
    }
}

/// The running report.
pub struct Report {
    inflight: RefCell<Option<InflightTx>>,
}

impl Report {
    /// Nothing is read before the first call.
    pub fn new(_env: &Env) -> Self {
        Self {
            inflight: RefCell::new(None),
        }
    }

    /// `save_device_report`: reads only, ends early when [`Core::closing`] says so; calls at once share one report.
    pub async fn save(&self, core: &Rc<Core>) -> Result<Value, Error> {
        if core.closing().requested() {
            return Err(Error::refusal("Companion is stopping."));
        }
        let existing = self.inflight.borrow().as_ref().map(|tx| tx.subscribe());
        if let Some(mut rx) = existing {
            return match rx.recv().await {
                Ok(Ok((full, display))) => Ok(ok(Some(json!({
                    "path": full,
                    "display_path": display,
                })))),
                Ok(Err(msg)) => Err(Error::refusal(msg)),
                Err(_) => Err(Error::refusal("Device report was cancelled.")),
            };
        }

        let Some(account) = core.env.account.as_ref() else {
            return Err(Error::refusal(
                "The console user is unknown, so the report cannot be saved.",
            ));
        };

        let (tx, _) = broadcast::channel(1);
        *self.inflight.borrow_mut() = Some(tx.clone());
        let _clear = ClearInflight(&self.inflight);

        let root = core.env.root.clone();
        let log_dir = core.env.root.path("var/log/legiongo2companion");
        let version = core.env.version.clone();
        let user = account.name.clone();
        let owner = Some((account.uid, account.gid));
        let home = account.home.clone();
        let desktop_dir = home.join("Desktop");
        let deadline = Instant::now() + TOTAL_BUDGET;
        let closing = core.closing().clone();
        let result = dk::blocking(move || {
            let text = collect_report(&root, &log_dir, &version, &user, deadline, Some(&closing));
            save_report_file(&desktop_dir, &text, owner)
        })
        .await;

        drop(_clear);
        match result {
            Ok(saved) => {
                let full = saved.to_string_lossy().into_owned();
                let display = match saved.strip_prefix(&home) {
                    Ok(rel) => format!("~/{}", rel.to_string_lossy().replace('\\', "/")),
                    Err(_) => full.clone(),
                };
                let _ = tx.send(Ok((full.clone(), display.clone())));
                Ok(ok(Some(json!({
                    "path": full,
                    "display_path": display,
                }))))
            }
            Err(exc) => {
                let _ = tx.send(Err(exc.shown().to_owned()));
                Err(exc)
            }
        }
    }
}
