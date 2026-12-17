// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! A finite, read-only snapshot of the event log (the backend's files and the detached processes' journal) for the
//! Desktop app and the device report. Nobody chooses the program, the file or the filter it uses.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Error as IoError, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::program::{self, Finished};
use crate::diag::{FILES, Key, LOG_DIR, MAX_BYTES, MAX_RECORD, safe_text};

pub(crate) const MAX_EVENTS: usize = 1000;
const MAX_RESPONSE_BYTES: usize = 400 * 1024;
const JOURNAL_LINE: usize = 16384;
const JOURNAL_BYTES: [usize; 2] = [6 << 20, 16 << 10];
const JOURNAL_LIMIT: Duration = Duration::from_secs(3);
/// Who writes to the journal, as `legiongo2companion-<name>`.
const SOURCES: [&str; 4] = ["backend", "fan", "firmware", "wifi"];
const LEVELS: [&str; 5] = ["debug", "info", "warning", "error", "critical"];

fn is_name(text: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    (1..=80).contains(&text.len()) && text.bytes().all(plain)
}

/// `2026-12-15T10:11:12.123+00:00`: seconds since 1970 as the log writes them, so that text order is time order.
pub(crate) fn stamp(seconds: i64, millis: u32) -> String {
    let seconds = dk::time::iso(seconds);
    format!("{}.{millis:03}+00:00", seconds.trim_end_matches('Z'))
}

/// A time with its offset (`…T10:11:12[.123](Z|+01:00)`) in UTC as [`stamp`] writes it.
fn to_utc(text: &str) -> Option<String> {
    if text.len() > 48 || !text.is_ascii() || text.len() < 20 {
        return None;
    }
    let (time, rest) = text.split_at(19);
    let seconds = dk::time::parse_iso(&format!("{time}Z"))?;
    let zone = rest.find(['Z', '+', '-'])?;
    let (fraction, zone) = rest.split_at(zone);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let millis = match fraction.strip_prefix('.') {
        Some(f) if digits(f) => format!("{f:0<3}")[..3].parse().ok()?,
        None if fraction.is_empty() => 0,
        _ => return None,
    };
    let offset = match zone.split_at(1) {
        ("Z", "") => 0,
        (sign, zone) => {
            let (h, m) = zone.split_once(':')?;
            let part = |s: &str, most: i64| -> Option<i64> {
                let n = (s.len() == 2 && digits(s)).then(|| s.parse().ok())??;
                (n <= most).then_some(n)
            };
            let offset = part(h, 23)? * 3600 + part(m, 59)? * 60;
            if sign == "-" { -offset } else { offset }
        }
    };
    let seconds = seconds - offset;
    // the years a record can have; others have no four digits
    (0..253_402_300_800)
        .contains(&seconds)
        .then(|| stamp(seconds, millis))
}

/// Class, errno, code locations and the bounded text of an error.
fn error_of(value: &Map<String, Value>) -> Map<String, Value> {
    fn kind(value: &Value) -> Map<String, Value> {
        let mut out = Map::new();
        if let Some(name) = value["type"].as_str().filter(|t| is_name(t)) {
            out.insert("type".into(), json!(name));
        }
        if let Some(errno) = value["errno"].as_i64() {
            out.insert("errno".into(), json!(errno));
        }
        out
    }
    let list = |key: &str| value.get(key).and_then(Value::as_array).cloned();
    let mut out = kind(&Value::Object(value.clone()));
    if let Some(message) = value.get("message").and_then(Value::as_str) {
        out.insert("message".into(), json!(safe_text(message, 160)));
    }
    let frames = list("frames").unwrap_or_default();
    let frames = frames[frames.len().saturating_sub(8)..].iter();
    let frames = frames.filter_map(|frame| {
        let (file, function) = (frame["file"].as_str()?, frame["function"].as_str()?);
        let line = frame["line"].as_i64().filter(|line| *line > 0)?;
        (is_name(file) && is_name(function))
            .then(|| json!({"file": file, "function": function, "line": line}))
    });
    let causes = list("causes").unwrap_or_default();
    let causes = causes.iter().take(3).map(kind);
    let causes = causes.filter(|cause| cause.contains_key("type"));
    for (key, items) in [
        ("frames", frames.collect::<Vec<Value>>()),
        ("causes", causes.map(Value::Object).collect()),
    ] {
        if !items.is_empty() {
            out.insert(key.into(), Value::Array(items));
        }
    }
    out
}

/// A record of a file or the journal with the known fields only, or `None` when it is none of ours.
pub(crate) fn normalize_event(raw: &Value, source: &str) -> Option<Value> {
    let raw = raw.as_object().filter(|_| SOURCES.contains(&source))?;
    let text = |key: &str| raw.get(key).and_then(Value::as_str);
    let time = to_utc(text("time")?)?;
    let level = text("level").filter(|level| LEVELS.contains(level))?;
    let component = text("component").filter(|name| is_name(name))?;
    let event = text("event").filter(|name| is_name(name))?;
    let mut out = json!({"time": time, "level": level, "component": component, "event": event, "source": source});
    for key in ["pid", "suppressed"] {
        if let Some(n) = raw.get(key).and_then(Value::as_i64).filter(|n| *n >= 0) {
            out[key] = json!(n);
        }
    }
    for key in ["session", "operation_id"] {
        if let Some(name) = text(key).filter(|name| is_name(name)) {
            out[key] = json!(name);
        }
    }
    if raw.get("truncated") == Some(&json!(true)) {
        out["truncated"] = json!(true);
    }
    if let Some(Value::Object(context)) = raw.get("context") {
        let known = context
            .iter()
            .filter(|(key, _)| Key::NAMES.contains(&key.as_str()));
        let clean = known.filter_map(|(key, value)| {
            let value = match value {
                Value::String(text) => json!(safe_text(text, 256)),
                Value::Number(n) if !(n.is_i64() || n.is_f64()) => return None,
                Value::Array(_) | Value::Object(_) => return None,
                other => other.clone(),
            };
            Some((key.clone(), value))
        });
        out["context"] = Value::Object(clean.collect());
    }
    if let Some(Value::Object(error)) = raw.get("error") {
        let error = error_of(error);
        if !error.is_empty() {
            out["error"] = Value::Object(error);
        }
    }
    Some(out)
}

/// What could be read, the oldest event first.
#[derive(Clone, Debug, Default)]
pub(crate) struct LogSnapshot {
    pub events: Vec<Value>,
    pub warnings: BTreeSet<&'static str>,
    pub sources: BTreeSet<&'static str>,
    pub truncated: bool,
}

impl LogSnapshot {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "events": self.events,
            "available_sources": self.sources,
            "warnings": self.warnings,
            "truncated": self.truncated,
        })
    }

    fn add(&mut self, raw: &Value, source: &'static str, keep: &dyn Fn(&Value) -> bool) {
        match normalize_event(raw, source) {
            Some(event) if keep(&event) => self.events.push(event),
            Some(_) => {}
            None => _ = self.warnings.insert("malformed_records"),
        }
    }

    /// The JSON values of whole lines of at most `most` bytes.
    fn lines(&mut self, mut data: &[u8], most: usize) -> Vec<Value> {
        if !data.is_empty() && !data.ends_with(b"\n") {
            self.warnings.insert("partial_records");
            data = &data[..data.iter().rposition(|b| *b == b'\n').unwrap_or(0)];
        }
        let lines = data.split(|b| *b == b'\n' || *b == b'\r');
        let lines = lines.filter(|line| !line.trim_ascii().is_empty());
        let values = lines.map(|line| match line.len() <= most {
            true => serde_json::from_slice(line).ok(),
            false => None,
        });
        let values: Vec<Option<Value>> = values.collect();
        if values.contains(&None) {
            self.warnings.insert("malformed_records");
        }
        values.into_iter().flatten().collect()
    }

    fn files(&mut self, folder: &Path, keep: &dyn Fn(&Value) -> bool) {
        let files = match open_folder(folder) {
            Ok(folder) => FILES.iter().rev().map(move |name| tail(&folder, name)),
            Err(e) => {
                self.warnings.insert(match e.kind() {
                    ErrorKind::NotFound => "backend_missing",
                    _ => "backend_unsafe",
                });
                return;
            }
        };
        for file in files {
            match file {
                Ok((data, cut)) => {
                    self.sources.insert("backend");
                    self.truncated |= cut;
                    for value in self.lines(&data, MAX_RECORD) {
                        self.add(&value, "backend", keep);
                    }
                }
                // a rotation can move a file while the others are read
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_) => _ = self.warnings.insert("backend_unsafe"),
            }
        }
        if self.sources.is_empty() {
            self.warnings.insert("backend_missing");
        }
    }

    /// What journalctl answered.
    pub(super) fn journal(
        &mut self,
        answer: Result<Finished, dk::Error>,
        keep: &dyn Fn(&Value) -> bool,
    ) {
        let Ok(answer) = answer else {
            self.warnings.insert("journal_unavailable");
            return;
        };
        self.truncated |= answer.flooded;
        let problem = match &answer {
            Finished { flooded: true, .. } => Some("journal_output_limit"),
            Finished { late: true, .. } => Some("journal_timeout"),
            Finished { code: Some(0), .. } if answer.stderr.is_empty() => None,
            Finished { code: Some(0), .. } => Some("journal_partial"),
            _ => Some("journal_unavailable"),
        };
        self.warnings.extend(problem);
        if answer.code == Some(0) {
            self.sources.extend(SOURCES);
        }
        for entry in self.lines(&answer.stdout, JOURNAL_LINE) {
            if !entry.is_object() {
                self.warnings.insert("malformed_records");
                continue;
            }
            let identifier = entry["SYSLOG_IDENTIFIER"].as_str().unwrap_or_default();
            let name = identifier.strip_prefix("legiongo2companion-");
            let source = SOURCES.into_iter().find(|source| Some(*source) == name);
            // anybody may write to the journal under our name, but only root as root
            let (Some(source), Some("0"), Some(message)) =
                (source, entry["_UID"].as_str(), entry["MESSAGE"].as_str())
            else {
                continue;
            };
            match serde_json::from_str(message) {
                Ok(value) if message.len() <= MAX_RECORD => self.add(&value, source, keep),
                _ => _ = self.warnings.insert("malformed_records"),
            }
        }
    }
}

/// The log folder, only if it is ours alone.
#[cfg(unix)]
fn open_folder(folder: &Path) -> Result<std::os::fd::OwnedFd, IoError> {
    use nix::fcntl::OFlag;
    let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let fd = nix::fcntl::open(folder, flags, nix::sys::stat::Mode::empty())?;
    let info = nix::sys::stat::fstat(&fd)?;
    private(&info).then_some(fd).ok_or_else(unsafe_file)
}

#[cfg(unix)]
fn private(info: &nix::sys::stat::FileStat) -> bool {
    info.st_uid == nix::unistd::geteuid().as_raw() && info.st_mode & 0o077 == 0
}

fn unsafe_file() -> IoError {
    IoError::new(ErrorKind::PermissionDenied, "unsafe")
}

/// The end of a log file, and whether its start was left out.
#[cfg(unix)]
fn tail(folder: &std::os::fd::OwnedFd, name: &str) -> Result<(Vec<u8>, bool), IoError> {
    use nix::fcntl::OFlag;
    use nix::sys::stat::{Mode, SFlag, fstat};
    let flags = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let fd = nix::fcntl::openat(folder, name, flags, Mode::empty())?;
    let info = fstat(&fd)?;
    let regular = info.st_mode & SFlag::S_IFMT.bits() == SFlag::S_IFREG.bits();
    if !regular || info.st_nlink != 1 || !private(&info) {
        return Err(unsafe_file());
    }
    read_tail(fd.into())
}

#[cfg(not(unix))]
fn open_folder(folder: &Path) -> Result<std::path::PathBuf, IoError> {
    let info = std::fs::symlink_metadata(folder)?;
    info.is_dir()
        .then(|| folder.to_owned())
        .ok_or_else(unsafe_file)
}

#[cfg(not(unix))]
fn tail(folder: &Path, name: &str) -> Result<(Vec<u8>, bool), IoError> {
    let path = folder.join(name);
    match std::fs::symlink_metadata(&path)?.is_file() {
        true => read_tail(File::open(path)?),
        false => Err(unsafe_file()),
    }
}

fn read_tail(mut file: File) -> Result<(Vec<u8>, bool), IoError> {
    let cut = file.metadata()?.len() > MAX_BYTES;
    if cut {
        file.seek(SeekFrom::End(-(MAX_BYTES as i64)))?;
    }
    let mut data = vec![];
    file.take(MAX_BYTES).read_to_end(&mut data)?;
    if cut {
        // it can begin inside a record
        let first = data.iter().position(|b| *b == b'\n');
        data.drain(..first.map_or(data.len(), |at| at + 1));
    }
    Ok((data, cut))
}

/// Every event that `keep` wants, the oldest first.
pub(super) fn collect(folder: &Path, keep: &dyn Fn(&Value) -> bool) -> LogSnapshot {
    let mut log = LogSnapshot::default();
    log.files(folder, keep);
    // the journal has the installed plugin's events: none of a test's folder
    if folder == Path::new("/").join(LOG_DIR) {
        let names = SOURCES.map(|name| format!("legiongo2companion-{name}"));
        let mut argv = vec!["/usr/bin/journalctl", "--since", "7 days ago", "-n", "1000"];
        argv.extend(["--output=json", "--no-pager", "--quiet"]);
        argv.extend(names.iter().flat_map(|name| ["-t", name]));
        argv.push("_UID=0");
        log.journal(program::run(&argv, "C", JOURNAL_LIMIT, JOURNAL_BYTES), keep);
    }
    log.events
        .sort_by(|a, b| a["time"].as_str().cmp(&b["time"].as_str()));
    log
}

/// The newest events for the Desktop app, at most 400 KiB of them.
pub(crate) fn read_events(folder: &Path) -> LogSnapshot {
    let mut log = collect(folder, &|_| true);
    let size = |value: &Value| dk::json::dumps(value, None).len();
    let mut left = MAX_RESPONSE_BYTES.saturating_sub(size(
        &LogSnapshot {
            events: vec![],
            ..log.clone()
        }
        .to_json(),
    ));
    let fits = |event: &&Value| {
        let size = size(event) + 2;
        let fits = size <= left;
        left = left.saturating_sub(size);
        fits
    };
    let newest = log.events.iter().rev().take(MAX_EVENTS).take_while(fits);
    let older = log.events.len() - newest.count();
    log.truncated |= older > 0;
    log.events.drain(..older);
    log
}
