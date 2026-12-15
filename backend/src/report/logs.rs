// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Finite, read-only diagnostics log reader for the Desktop app and Device Report.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{Map, Value, json};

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

pub(crate) fn normalize_event(raw: &Value, source: &str) -> Option<Value> {
    if !matches!(source, "backend" | "fan" | "wifi" | "firmware") {
        return None;
    }
    let obj = raw.as_object()?;
    let stamp = obj.get("time").and_then(Value::as_str)?;
    if stamp.is_empty() || stamp.len() > 48 || !stamp.is_ascii() {
        return None;
    }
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
        out.insert("context".into(), Value::Object(ctx.clone()));
    }
    if let Some(err) = obj.get("error").and_then(Value::as_object) {
        out.insert("error".into(), Value::Object(err.clone()));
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

pub(crate) fn parse_journal_lines(
    text: &str,
    warnings: &mut BTreeSet<String>,
    sources: &mut BTreeSet<String>,
) -> Vec<Value> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_RECORD_BYTES {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let src = val
            .get("source")
            .and_then(Value::as_str)
            .or_else(|| val.get("component").and_then(Value::as_str))
            .unwrap_or("");
        let mapped = match src {
            "fan" | "wifi" | "firmware" => src,
            _ => continue,
        };
        match normalize_event(&val, mapped) {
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
            "--no-pager",
            "--output=cat",
            "--lines=300",
            "-t",
            "legiongo2companion-fan",
            "-t",
            "legiongo2companion-wifi",
            "-t",
            "legiongo2companion-firmware",
        ],
        std::time::Duration::from_secs(3),
    ) {
        Ok(out) if out.code == 0 => parse_journal_lines(&out.stdout, warnings, sources),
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
