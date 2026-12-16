// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Finite, read-only diagnostics log reader for the Desktop app and Device Report.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::diag::{Key, safe_text};

pub(crate) const MAX_EVENTS: usize = 1000;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_RECORD_BYTES: usize = 8192;
const MAX_RESPONSE_BYTES: usize = 400 * 1024;
const LEVELS: [&str; 5] = ["debug", "info", "warning", "error", "critical"];

fn is_safe_name(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

/// Validate an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.fff](Z|+00:00|-00:00)`), returning
/// `(unix_epoch_secs, normalized_z_string)`.
pub(crate) fn parse_utc_timestamp(stamp: &str) -> Option<(i64, String)> {
    if stamp.len() < 20 || stamp.len() > 48 || !stamp.is_ascii() {
        return None;
    }
    let body = stamp
        .strip_suffix('Z')
        .or_else(|| stamp.strip_suffix("+00:00"))
        .or_else(|| stamp.strip_suffix("-00:00"))?;
    let (main, frac) = match body.split_once('.') {
        Some((m, f)) => {
            if f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (m, Some(f))
        }
        None => (body, None),
    };
    if main.len() != 19 {
        return None;
    }
    let b = main.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year: i64 = main[0..4].parse().ok()?;
    let month: u32 = main[5..7].parse().ok()?;
    let day: u32 = main[8..10].parse().ok()?;
    let hour: u32 = main[11..13].parse().ok()?;
    let min: u32 = main[14..16].parse().ok()?;
    let sec: u32 = main[17..19].parse().ok()?;
    if !(2000..=2100).contains(&year)
        || !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || min > 59
        || sec > 60
    {
        return None;
    }
    let days = days_from_civil(year, i64::from(month), i64::from(day));
    let epoch = days * 86_400 + i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec);
    let normalized = match frac {
        Some(f) => format!("{main}.{f}Z"),
        None => format!("{main}Z"),
    };
    Some((epoch, normalized))
}

fn sanitize_context(ctx: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in ctx {
        if !Key::NAMES.contains(&k.as_str()) {
            continue;
        }
        match v {
            Value::Null | Value::Bool(_) => {
                out.insert(k.clone(), v.clone());
            }
            Value::Number(n) => {
                if n.as_f64().is_none_or(f64::is_finite) {
                    out.insert(k.clone(), v.clone());
                }
            }
            Value::String(s) => {
                out.insert(k.clone(), Value::String(safe_text(s, 256)));
            }
            _ => {}
        }
    }
    out
}

fn sanitize_error(err: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(s) = err.get("type").and_then(Value::as_str) {
        out.insert("type".into(), Value::String(safe_text(s, 128)));
    }
    if let Some(n) = err.get("errno").and_then(Value::as_i64) {
        out.insert("errno".into(), json!(n));
    }
    if let Some(s) = err.get("message").and_then(Value::as_str) {
        out.insert("message".into(), Value::String(safe_text(s, 512)));
    }
    for key in ["frames", "causes"] {
        if let Some(arr) = err.get(key).and_then(Value::as_array) {
            let clean: Vec<Value> = arr
                .iter()
                .filter_map(Value::as_str)
                .take(16)
                .map(|s| Value::String(safe_text(s, 256)))
                .collect();
            if !clean.is_empty() {
                out.insert(key.into(), Value::Array(clean));
            }
        }
    }
    out
}

pub(crate) fn normalize_event(raw: &Value, source: &str) -> Option<Value> {
    if !matches!(source, "backend" | "fan" | "wifi" | "firmware") {
        return None;
    }
    let obj = raw.as_object()?;
    let stamp_raw = obj.get("time").and_then(Value::as_str)?;
    let (_, stamp) = parse_utc_timestamp(stamp_raw)?;
    let level = obj.get("level").and_then(Value::as_str)?;
    let component = obj.get("component").and_then(Value::as_str)?;
    let action = obj.get("event").and_then(Value::as_str)?;
    if !LEVELS.contains(&level) || !is_safe_name(component) || !is_safe_name(action) {
        return None;
    }
    let mut out = Map::new();
    out.insert("time".into(), json!(stamp));
    out.insert("level".into(), json!(level));
    out.insert("component".into(), json!(component));
    out.insert("event".into(), json!(action));
    out.insert("source".into(), json!(source));

    for k in ["pid", "suppressed"] {
        if let Some(n) = obj.get(k).and_then(Value::as_i64)
            && n >= 0
        {
            out.insert(k.into(), json!(n));
        }
    }
    for k in ["session", "operation_id"] {
        if let Some(s) = obj.get(k).and_then(Value::as_str)
            && is_safe_name(s)
        {
            out.insert(k.into(), json!(s));
        }
    }
    if obj.get("truncated") == Some(&Value::Bool(true)) {
        out.insert("truncated".into(), json!(true));
    }
    if let Some(ctx) = obj.get("context").and_then(Value::as_object) {
        let clean = sanitize_context(ctx);
        if !clean.is_empty() {
            out.insert("context".into(), Value::Object(clean));
        }
    }
    if let Some(err) = obj.get("error").and_then(Value::as_object) {
        let clean = sanitize_error(err);
        if !clean.is_empty() {
            out.insert("error".into(), Value::Object(clean));
        }
    }
    Some(Value::Object(out))
}

#[derive(Clone, Debug)]
pub(crate) struct LogSnapshot {
    pub events: Vec<Value>,
    pub warnings: Vec<String>,
    pub sources: Vec<String>,
    pub truncated: bool,
}

impl LogSnapshot {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "events": self.events,
            "warnings": self.warnings,
            "available_sources": self.sources,
            "truncated": self.truncated,
        })
    }
}

#[cfg(unix)]
fn read_bounded_tail(path: &Path) -> std::io::Result<(Vec<u8>, bool)> {
    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::{Mode, SFlag, fstat};

    let fd = open(
        path,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
    let st = fstat(&fd).map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
    if !SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFREG)
        || st.st_uid != nix::unistd::geteuid().as_raw()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unsafe",
        ));
    }
    let mut file = fs::File::from(fd);
    let size = st.st_size.max(0) as u64;
    let trimmed = size > MAX_FILE_BYTES;
    if trimmed {
        file.seek(SeekFrom::End(-(MAX_FILE_BYTES as i64)))?;
    }
    let mut buf = Vec::new();
    file.take(MAX_FILE_BYTES).read_to_end(&mut buf)?;
    if trimmed && let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        buf.drain(..=pos);
    }
    Ok((buf, trimmed))
}

#[cfg(not(unix))]
fn read_bounded_tail(path: &Path) -> std::io::Result<(Vec<u8>, bool)> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unsafe",
        ));
    }
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let trimmed = size > MAX_FILE_BYTES;
    if trimmed {
        file.seek(SeekFrom::End(-(MAX_FILE_BYTES as i64)))?;
    }
    let mut buf = Vec::new();
    file.take(MAX_FILE_BYTES).read_to_end(&mut buf)?;
    if trimmed && let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        buf.drain(..=pos);
    }
    Ok((buf, trimmed))
}

fn source_from_syslog_ident(ident: &str) -> Option<&'static str> {
    match ident {
        "legiongo2companion-fan" => Some("fan"),
        "legiongo2companion-wifi" => Some("wifi"),
        "legiongo2companion-firmware" => Some("firmware"),
        "legiongo2companion-backend" => Some("backend"),
        _ => None,
    }
}

pub(crate) fn parse_journal_lines(
    text: &str,
    warnings: &mut BTreeSet<String>,
    sources: &mut BTreeSet<String>,
) -> Vec<Value> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_RECORD_BYTES * 2 {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        // Only trust root-owned journal records; prevents unprivileged log spoofing.
        if entry.get("_UID").and_then(Value::as_str) != Some("0") {
            continue;
        }
        let Some(ident) = entry.get("SYSLOG_IDENTIFIER").and_then(Value::as_str) else {
            continue;
        };
        let Some(mapped) = source_from_syslog_ident(ident) else {
            continue;
        };
        let Some(msg) = entry.get("MESSAGE").and_then(Value::as_str) else {
            continue;
        };
        if msg.len() > MAX_RECORD_BYTES {
            warnings.insert("malformed_records".to_owned());
            continue;
        }
        let Ok(inner) = serde_json::from_str::<Value>(msg) else {
            continue;
        };
        match normalize_event(&inner, mapped) {
            Some(norm) => {
                sources.insert(mapped.to_owned());
                out.push(norm);
            }
            None => {
                warnings.insert("malformed_records".to_owned());
            }
        }
    }
    out
}

#[cfg(unix)]
fn read_worker_journal(
    log_dir: &Path,
    warnings: &mut BTreeSet<String>,
    sources: &mut BTreeSet<String>,
) -> Vec<Value> {
    // Only query host journalctl when reading the real system log directory.
    if log_dir != Path::new("/var/log/legiongo2companion") {
        return Vec::new();
    }
    match crate::inputplumber::run_cmd(
        "/usr/bin/journalctl",
        &[
            "--since",
            "7 days ago",
            "-n",
            "1000",
            "--output=json",
            "--no-pager",
            "--quiet",
            "-t",
            "legiongo2companion-fan",
            "-t",
            "legiongo2companion-wifi",
            "-t",
            "legiongo2companion-firmware",
            "-t",
            "legiongo2companion-backend",
            "_UID=0",
        ],
        std::time::Duration::from_secs(3),
    ) {
        Ok(out) if out.code == 0 => {
            for s in ["fan", "wifi", "firmware", "backend"] {
                sources.insert(s.to_owned());
            }
            parse_journal_lines(&out.stdout, warnings, sources)
        }
        _ => {
            warnings.insert("journal_unavailable".to_owned());
            Vec::new()
        }
    }
}

#[cfg(not(unix))]
fn read_worker_journal(
    _log_dir: &Path,
    _warnings: &mut BTreeSet<String>,
    _sources: &mut BTreeSet<String>,
) -> Vec<Value> {
    Vec::new()
}

pub(crate) fn read_events(log_dir: &Path, limit: usize) -> LogSnapshot {
    let limit = limit.clamp(1, MAX_EVENTS);
    let mut warnings = BTreeSet::new();
    let mut sources = BTreeSet::new();
    let mut truncated = false;
    let mut collected: Vec<Value> = Vec::new();

    match fs::symlink_metadata(log_dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {
            let mut accessible = false;
            for name in ["events.jsonl.2", "events.jsonl.1", "events.jsonl"] {
                let p = log_dir.join(name);
                match read_bounded_tail(&p) {
                    Ok((data, trimmed)) => {
                        accessible = true;
                        truncated |= trimmed;
                        let slice = if !data.is_empty() && !data.ends_with(b"\n") {
                            warnings.insert("partial_records".to_owned());
                            match data.iter().rposition(|&b| b == b'\n') {
                                Some(pos) => &data[..pos],
                                None => &[],
                            }
                        } else {
                            &data[..]
                        };
                        for raw_line in slice.split(|&b| b == b'\n') {
                            if raw_line.iter().all(|b| b.is_ascii_whitespace()) {
                                continue;
                            }
                            if raw_line.len() > MAX_RECORD_BYTES {
                                warnings.insert("malformed_records".to_owned());
                                continue;
                            }
                            match serde_json::from_slice::<Value>(raw_line) {
                                Ok(val) => match normalize_event(&val, "backend") {
                                    Some(norm) => collected.push(norm),
                                    None => {
                                        warnings.insert("malformed_records".to_owned());
                                    }
                                },
                                Err(_) => {
                                    warnings.insert("malformed_records".to_owned());
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => {
                        warnings.insert("backend_unsafe".to_owned());
                    }
                }
            }
            if accessible {
                sources.insert("backend".to_owned());
            } else {
                warnings.insert("backend_missing".to_owned());
            }
        }
        Ok(_) => {
            warnings.insert("backend_unsafe".to_owned());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warnings.insert("backend_missing".to_owned());
        }
        Err(_) => {
            warnings.insert("backend_unsafe".to_owned());
        }
    }

    let worker_events = read_worker_journal(log_dir, &mut warnings, &mut sources);
    if !worker_events.is_empty() {
        collected.extend(worker_events);
        collected.sort_by(|a, b| {
            let ta = a.get("time").and_then(Value::as_str).unwrap_or("");
            let tb = b.get("time").and_then(Value::as_str).unwrap_or("");
            ta.cmp(tb)
        });
    }

    if collected.len() > limit {
        let drop_n = collected.len() - limit;
        collected.drain(..drop_n);
        truncated = true;
    }

    // Enforce the 400 KiB response budget from the newest events backwards.
    let mut kept = Vec::new();
    let mut total_bytes = 0usize;
    for ev in collected.into_iter().rev() {
        let len = serde_json::to_string(&ev).map(|s| s.len() + 2).unwrap_or(0);
        if total_bytes + len > MAX_RESPONSE_BYTES {
            truncated = true;
            break;
        }
        total_bytes += len;
        kept.push(ev);
    }
    kept.reverse();

    LogSnapshot {
        events: kept,
        warnings: warnings.into_iter().collect(),
        sources: sources.into_iter().collect(),
        truncated,
    }
}
