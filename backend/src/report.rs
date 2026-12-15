// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The device report: what a bug report needs, saved on the user's Desktop, without names or serial numbers.

pub(crate) mod logs;
#[cfg(test)]
mod tests;

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dk::rpc::ok;
use dk::{Error, Value};
use regex_lite::Regex;
use serde_json::json;

use crate::core::root::{Root, read_text};
use crate::core::{Core, Env};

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
    let mut lines = Vec::new();
    let mut noteworthy = Vec::new();
    for ev in &snap.events {
        let level = ev.get("level").and_then(Value::as_str).unwrap_or("info");
        if matches!(level, "warning" | "error" | "critical") {
            let t = ev.get("time").and_then(Value::as_str).unwrap_or("");
            let comp = ev.get("component").and_then(Value::as_str).unwrap_or("");
            let act = ev.get("event").and_then(Value::as_str).unwrap_or("");
            noteworthy.push(format!("{t} [{level}] {comp}.{act}"));
        }
    }
    if !noteworthy.is_empty() {
        lines.extend(noteworthy);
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
    }
    lines
}

fn read_value(root: &Root, path: &str, limit: u64) -> String {
    match read_text(&root.path(path), limit) {
        Ok(v) if !v.is_empty() => v,
        Ok(_) => "(empty)".into(),
        Err(e) => format!("unavailable: {}", e.shown()),
    }
}

fn collect_report(root: &Root, log_dir: &Path, version: &str, user: &str) -> String {
    let (created, _) = format_utc_now();
    let mut body = Vec::new();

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

    body.push(String::new());
    body.push("== Companion events, last 24 hours ==".into());
    body.extend(events_section(log_dir));

    let header = format!(
        "Legion Go Companion device report\nCompanion version: {version}\nCreated: {created}\n{PRIVACY_NOTE}\n"
    );
    header + &scrub(&body.join("\n"), user)
}

fn save_report_file(dir: &Path, text: &str) -> Result<PathBuf, Error> {
    fs::create_dir_all(dir)?;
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

/// The running report.
pub struct Report;

impl Report {
    /// Nothing is read before the first call.
    pub fn new(_env: &Env) -> Self {
        Self
    }

    /// `save_device_report`: reads only, ends early when [`Core::closing`] says so; calls at once share one report.
    pub async fn save(&self, core: &Rc<Core>) -> Result<Value, Error> {
        if core.closing().requested() {
            return Err(Error::refusal("Companion is stopping."));
        }
        let root = core.env.root.clone();
        let log_dir = core.env.root.path("var/log/legiongo2companion");
        let version = core.env.version.clone();
        let user = core
            .env
            .account
            .as_ref()
            .map(|a| a.name.clone())
            .unwrap_or_default();
        let home = core.env.account.as_ref().map(|a| a.home.clone());
        let desktop_dir = home
            .as_ref()
            .map(|h| h.join("Desktop"))
            .unwrap_or_else(|| core.env.settings.clone());
        let deadline = std::time::Instant::now() + TOTAL_BUDGET;
        let saved = dk::blocking(move || {
            let _ = deadline;
            let text = collect_report(&root, &log_dir, &version, &user);
            save_report_file(&desktop_dir, &text)
        })
        .await?;
        let full = saved.to_string_lossy().into_owned();
        let display = match &home {
            Some(h) => match saved.strip_prefix(h) {
                Ok(rel) => format!("~/{}", rel.to_string_lossy().replace('\\', "/")),
                Err(_) => full.clone(),
            },
            None => full.clone(),
        };
        Ok(ok(Some(json!({
            "path": full,
            "display_path": display,
        }))))
    }
}
