// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Pure Wi-Fi output parsers (iw, nmcli, iwd D-Bus) and `[Rank]` INI snapshot/editor.

use std::collections::BTreeMap;

use dk::Error;
use serde_json::{Value, json};

pub(crate) const BAND_POLICY_OFF: &str = "off";
pub(crate) const BAND_POLICY_SIX_ONLY: &str = "six_ghz_only";
pub(crate) const BAND_POLICY_HIGH_ONLY: &str = "five_six_no_24";
pub(crate) const BAND_POLICY_STRICT_HIGH: &str = "five_six_only";

pub(crate) const BAND_PREFERENCE_2_4_MODIFIER: &str = "0.01";
pub(crate) const BAND_STRICT_2_4_MODIFIER: &str = "0.0";

pub(crate) const NM_BAND_CHANGED_OUTSIDE: &str =
    "The profile band was changed outside Legion Go 2 Companion.";
pub(crate) const IWD_BAND_CHANGED_OUTSIDE: &str =
    "The iwd band setting was changed outside Legion Go 2 Companion.";

pub(crate) const IWD_MAIN_CONF: &str = "/etc/iwd/main.conf";
pub(crate) const WIFI_BACKEND_CONF: &str = "/etc/NetworkManager/conf.d/99-valve-wifi-backend.conf";
pub(crate) const NM_DEFAULT_CONF: &str = "/usr/lib/NetworkManager/conf.d/10-steamos-defaults.conf";
pub(crate) const BAZZITE_IWD_CONF: &str = "/etc/NetworkManager/conf.d/iwd.conf";

pub(crate) const BAND_POLICY_RUNTIME_DIR: &str = "/run/wifi-optimizer-go2";
pub(crate) const BAND_POLICY_STATE_DIR: &str = "/var/lib/legiongo2companion-wifi";
pub(crate) const BAND_POLICY_JOURNAL_FILE: &str =
    "/var/lib/legiongo2companion-wifi/band-policy-transaction.json";
/// The copy of this program the rollback timer starts: Decky deletes the plugin's folder at every update.
pub(crate) const WIFI_GUARD_FILE: &str = "/var/lib/legiongo2companion-wifi/wifi-guard";
pub(crate) const BAND_POLICY_LOCK_FILE: &str = "/run/wifi-optimizer-go2/band-policy.lock";
pub(crate) const BAND_POLICY_ROLLBACK_UNIT_PREFIX: &str = "wifi-optimizer-go2-band-rollback";

pub(crate) const BAND_POLICY_ROLLBACK_SECONDS: u64 = 180;
pub(crate) const MANUAL_RECONNECT_ROLLBACK_SECONDS: u64 = 60;

pub(crate) const MAX_SAVED_PROFILES: usize = 1024;
pub(crate) const PROFILE_QUERY_BATCH: usize = 32;

pub(crate) fn is_band_policy(mode: &str) -> bool {
    matches!(
        mode,
        BAND_POLICY_OFF | BAND_POLICY_SIX_ONLY | BAND_POLICY_HIGH_ONLY | BAND_POLICY_STRICT_HIGH
    )
}

pub(crate) fn is_iwd_policy(mode: &str) -> bool {
    matches!(mode, BAND_POLICY_HIGH_ONLY | BAND_POLICY_STRICT_HIGH)
}

pub(crate) fn is_valid_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub(crate) fn is_valid_bssid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 17 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if i % 3 == 2 {
            if b != b':' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub(crate) fn is_valid_iface(s: &str) -> bool {
    (1..=15).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub(crate) fn parse_version(value: &str) -> Option<(u32, u32, u32)> {
    let bytes = value.as_bytes();
    let start = bytes.iter().position(|b| b.is_ascii_digit())?;
    let tail = &value[start..];
    let end = tail
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(tail.len());
    let mut parts = tail[..end].split('.');
    let maj: u32 = parts.next()?.parse().ok()?;
    let min: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let pat: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Some((maj, min, pat))
}

pub(crate) fn nmcli_unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A network name as `iw` (`\xNN`) or `nmcli` (a backslash before `:` and itself, or `\NNN` octal) writes it, so that
/// it compares with the plain one iwd gives.
pub(crate) fn decode_escaped_ssid(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'x'
                && i + 3 < bytes.len()
                && let Ok(hex) = std::str::from_utf8(&bytes[i + 2..i + 4])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 4;
                continue;
            }
            if i + 3 < bytes.len()
                && bytes[i + 1..i + 4]
                    .iter()
                    .all(|b| (b'0'..=b'7').contains(b))
                && let Ok(oct) = std::str::from_utf8(&bytes[i + 1..i + 4])
                && let Ok(val) = u8::from_str_radix(oct, 8)
            {
                out.push(val);
                i += 4;
                continue;
            }
            // Plain nmcli backslash escape (e.g. `\:` or `\\`).
            out.push(bytes[i + 1]);
            i += 2;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    if !(1..=32).contains(&out.len()) {
        return None;
    }
    String::from_utf8(out).ok()
}

pub(crate) fn nmcli_fields(value: &str) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            fields.last_mut().unwrap().push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == ':' {
            fields.push(String::new());
        } else {
            fields.last_mut().unwrap().push(ch);
        }
    }
    if escaped { Vec::new() } else { fields }
}

pub(crate) fn normalize_bssid(value: &str) -> String {
    nmcli_unescape(value).trim().to_ascii_lowercase()
}

pub(crate) fn parse_mhz(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    let num = trimmed
        .strip_suffix("MHz")
        .or_else(|| trimmed.strip_suffix("mhz"))
        .unwrap_or(trimmed)
        .trim();
    if !num.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let f: f64 = num.parse().ok()?;
    if f.is_finite() && (0.0..=100_000.0).contains(&f) {
        Some(f as u32)
    } else {
        None
    }
}

pub(crate) fn parse_signal(value: &str) -> f64 {
    value.trim().parse::<f64>().unwrap_or(-999.0)
}

pub(crate) fn iw_link_fields(link_out: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    for raw in link_out.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("signal:") {
            fields.insert("signal_dbm".into(), rest.trim().to_owned());
        } else if let Some((_, rest)) = line.split_once("tx bitrate:") {
            fields.insert("tx_bitrate".into(), rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("freq:") {
            fields.insert("frequency".into(), rest.trim().to_owned());
        }
    }
    fields
}

pub(crate) fn iw_link_bssid(link_out: &str) -> String {
    for line in link_out.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Connected to ")
            .or_else(|| trimmed.strip_prefix("connected to "))
        {
            let token = rest.split_whitespace().next().unwrap_or("");
            let lower = token.to_ascii_lowercase();
            if is_valid_bssid(&lower) {
                return lower;
            }
        }
    }
    String::new()
}

pub(crate) fn iw_link_ssid(link_out: &str) -> Option<String> {
    for raw in link_out.lines() {
        let trimmed = raw.trim_start_matches([' ', '\t']);
        if let Some(rest) = trimmed.strip_prefix("SSID:") {
            let stripped = rest.strip_prefix(' ').unwrap_or(rest);
            return decode_escaped_ssid(stripped);
        }
    }
    None
}

pub(crate) fn iw_channel_label(info_out: &str) -> Option<String> {
    let mut label = None;
    for raw in info_out.lines() {
        let line = raw.trim();
        if !line.starts_with("channel") {
            continue;
        }
        let parts: Vec<&str> = line.split(',').collect();
        let tokens: Vec<&str> = parts[0].split_whitespace().collect();
        let chan_num = tokens.get(1).copied().unwrap_or("");
        let mut width = "";
        for part in &parts[1..] {
            if let Some(rest) = part.trim().strip_prefix("width:") {
                width = rest.trim();
            }
        }
        label = Some(if !chan_num.is_empty() && !width.is_empty() {
            format!("{chan_num} ({width})")
        } else if !chan_num.is_empty() {
            chan_num.to_owned()
        } else {
            line.to_owned()
        });
    }
    label
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BssCandidate {
    pub bssid: String,
    pub frequency: Option<u32>,
    pub signal_dbm: f64,
}

pub(crate) fn iw_scan_bss(stdout: &str, ssid: &str) -> Vec<BssCandidate> {
    let mut found = Vec::new();
    let mut bssid = String::new();
    let mut frequency: Option<u32> = None;
    let mut signal = String::new();
    for raw in stdout.lines() {
        let line = raw.trim_start();
        if let Some(rest) = line.strip_prefix("BSS ") {
            let tok = rest
                .split(|c: char| c == '(' || c.is_whitespace())
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            bssid = if is_valid_bssid(&tok) {
                tok
            } else {
                String::new()
            };
            frequency = None;
            signal.clear();
        } else if let Some(rest) = line.strip_prefix("freq:") {
            frequency = parse_mhz(rest);
        } else if let Some(rest) = line.strip_prefix("signal:") {
            signal = rest.split_whitespace().next().unwrap_or("").to_owned();
        } else if let Some(rest) = line.strip_prefix("SSID:") {
            let vis = rest.strip_prefix(' ').unwrap_or(rest);
            if decode_escaped_ssid(vis).as_deref() == Some(ssid) {
                found.push(BssCandidate {
                    bssid: bssid.clone(),
                    frequency,
                    signal_dbm: parse_signal(&signal),
                });
            }
        }
    }
    found
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct IwdSnapshot {
    pub file_exists: bool,
    pub empty_file_content: Option<String>,
    pub rank_section_present: bool,
    pub rank_section_count: usize,
    pub ambiguous: bool,
    pub unsafe_symlink: bool,
    pub modifier_present: bool,
    pub modifier_count: usize,
    pub modifier_value: String,
    pub five_modifier_present: bool,
    pub five_modifier_count: usize,
    pub five_modifier_value: String,
    pub six_modifier_present: bool,
    pub six_modifier_count: usize,
    pub six_modifier_value: String,
}

impl IwdSnapshot {
    pub(crate) fn to_json(&self) -> Value {
        let mut obj = json!({
            "file_exists": self.file_exists,
            "empty_file_content": self.empty_file_content,
            "rank_section_present": self.rank_section_present,
            "rank_section_count": self.rank_section_count,
            "ambiguous": self.ambiguous,
            "modifier_present": self.modifier_present,
            "modifier_count": self.modifier_count,
            "modifier_value": self.modifier_value,
            "five_modifier_present": self.five_modifier_present,
            "five_modifier_count": self.five_modifier_count,
            "five_modifier_value": self.five_modifier_value,
            "six_modifier_present": self.six_modifier_present,
            "six_modifier_count": self.six_modifier_count,
            "six_modifier_value": self.six_modifier_value,
        });
        if self.unsafe_symlink
            && let Some(m) = obj.as_object_mut()
        {
            m.insert("unsafe_symlink".into(), json!(true));
        }
        obj
    }

    pub(crate) fn from_json(v: &Value) -> Self {
        let Some(m) = v.as_object() else {
            return Self::default();
        };
        Self {
            file_exists: m
                .get("file_exists")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            empty_file_content: m
                .get("empty_file_content")
                .and_then(Value::as_str)
                .map(str::to_owned),
            rank_section_present: m
                .get("rank_section_present")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            rank_section_count: m
                .get("rank_section_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            ambiguous: m.get("ambiguous").and_then(Value::as_bool).unwrap_or(false),
            unsafe_symlink: m
                .get("unsafe_symlink")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            modifier_present: m
                .get("modifier_present")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            modifier_count: m.get("modifier_count").and_then(Value::as_u64).unwrap_or(0) as usize,
            modifier_value: m
                .get("modifier_value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            five_modifier_present: m
                .get("five_modifier_present")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            five_modifier_count: m
                .get("five_modifier_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            five_modifier_value: m
                .get("five_modifier_value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            six_modifier_present: m
                .get("six_modifier_present")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            six_modifier_count: m
                .get("six_modifier_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            six_modifier_value: m
                .get("six_modifier_value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        }
    }

    pub(crate) fn matches(&self, other: &Self) -> bool {
        !self.ambiguous
            && !other.ambiguous
            && self.modifier_present == other.modifier_present
            && self.modifier_value == other.modifier_value
    }

    pub(crate) fn band_modifier_error(&self, band: &str) -> Option<String> {
        let (key, count, present, raw) = if band == "five" {
            (
                "BandModifier5GHz",
                self.five_modifier_count,
                self.five_modifier_present,
                self.five_modifier_value.as_str(),
            )
        } else {
            (
                "BandModifier6GHz",
                self.six_modifier_count,
                self.six_modifier_present,
                self.six_modifier_value.as_str(),
            )
        };
        if count > 1 {
            return Some(format!("The iwd config contains duplicate {key} keys."));
        }
        if !present {
            return None;
        }
        match raw.trim().parse::<f64>() {
            Ok(v) if v.is_finite() && v > 0.0 => None,
            Ok(_) => Some(format!(
                "{key} must remain above zero before high-band preference can be enabled."
            )),
            Err(_) => Some(format!("The iwd {key} value is not numeric.")),
        }
    }
}

fn split_lines_keepends(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            out.push(s[start..=i].to_owned());
            start = i + 1;
        }
    }
    if start < bytes.len() {
        out.push(s[start..].to_owned());
    }
    out
}

fn section_header_name(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix('[')?;
    let end = rest.find(']')?;
    let after = rest[end + 1..].trim();
    if after.is_empty() || after.starts_with('#') || after.starts_with(';') {
        Some(rest[..end].trim())
    } else {
        None
    }
}

fn rank_sections(lines: &[String]) -> Vec<(usize, usize)> {
    let headers: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| section_header_name(l).map(|n| (i, n)))
        .collect();
    let mut out = Vec::new();
    for (idx, &(start, name)) in headers.iter().enumerate() {
        let end = headers.get(idx + 1).map_or(lines.len(), |&(next, _)| next);
        if name == "Rank" {
            out.push((start, end));
        }
    }
    out
}

// deliberate: no random test of its own, `iwd_rank_snapshot_from_str` feeds it every line of a random file
fn parse_ini_kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix(key)?;
    let after_key = rest.trim_start();
    let val_part = after_key.strip_prefix('=')?;
    let no_comment = val_part.split(['#', ';']).next().unwrap_or("").trim();
    Some(no_comment)
}

fn has_control(value: &str) -> bool {
    value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

pub(crate) fn iwd_rank_snapshot_from_str(
    text: &str,
    exists: bool,
    unsafe_file: bool,
) -> IwdSnapshot {
    let lines = split_lines_keepends(text);
    let ranks = rank_sections(&lines);
    let mut snap = IwdSnapshot {
        file_exists: exists,
        empty_file_content: (exists && !unsafe_file && text.trim().is_empty())
            .then(|| text.to_owned()),
        rank_section_present: !ranks.is_empty(),
        rank_section_count: ranks.len(),
        unsafe_symlink: unsafe_file,
        ..IwdSnapshot::default()
    };
    for (start, end) in ranks {
        for line in &lines[start + 1..end] {
            if let Some(v) = parse_ini_kv(line, "BandModifier2_4GHz") {
                snap.modifier_count += 1;
                if snap.modifier_count == 1 {
                    snap.modifier_present = true;
                    snap.modifier_value = v.to_owned();
                }
            } else if let Some(v) = parse_ini_kv(line, "BandModifier5GHz") {
                snap.five_modifier_count += 1;
                if snap.five_modifier_count == 1 {
                    snap.five_modifier_present = true;
                    snap.five_modifier_value = v.to_owned();
                }
            } else if let Some(v) = parse_ini_kv(line, "BandModifier6GHz") {
                snap.six_modifier_count += 1;
                if snap.six_modifier_count == 1 {
                    snap.six_modifier_present = true;
                    snap.six_modifier_value = v.to_owned();
                }
            }
        }
    }
    // a value that could not be written back must not be replaced either
    snap.ambiguous = unsafe_file
        || snap.rank_section_count > 1
        || snap.modifier_count > 1
        || has_control(&snap.modifier_value);
    snap
}

/// Pure `[Rank] BandModifier2_4GHz` editor returning the updated file content (None = delete file).
pub(crate) fn edit_iwd_rank_modifier(
    original: &str,
    file_existed: bool,
    value: Option<&str>,
    cleanup_created_rank: bool,
) -> Result<Option<String>, Error> {
    if let Some(v) = value
        && has_control(v)
    {
        return Err(Error::refusal(
            "Refusing an iwd band modifier value with control characters",
        ));
    }
    let snap = iwd_rank_snapshot_from_str(original, file_existed, false);
    if snap.ambiguous {
        return Err(Error::refusal(
            "Duplicate [Rank] sections or BandModifier2_4GHz keys in iwd config",
        ));
    }
    let newline = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines = split_lines_keepends(original);
    let ranks = rank_sections(&lines);
    let (mut rank_start, mut rank_end) = ranks
        .first()
        .map(|&(s, e)| (Some(s), e))
        .unwrap_or((None, lines.len()));
    let key_index = rank_start.and_then(|s| {
        (s + 1..rank_end).find(|&i| parse_ini_kv(&lines[i], "BandModifier2_4GHz").is_some())
    });

    if let Some(idx) = key_index {
        match value {
            None => {
                lines.remove(idx);
                rank_end -= 1;
            }
            Some(v) => {
                let indent: String = lines[idx]
                    .chars()
                    .take_while(|c| c.is_whitespace())
                    .collect();
                let eol = if lines[idx].ends_with("\r\n") {
                    "\r\n"
                } else if lines[idx].ends_with('\n') {
                    "\n"
                } else {
                    newline
                };
                lines[idx] = format!("{indent}BandModifier2_4GHz={v}{eol}");
            }
        }
    } else if let Some(v) = value {
        match rank_start {
            None => {
                if let Some(last) = lines.last_mut()
                    && !last.ends_with('\n')
                {
                    last.push_str(newline);
                }
                if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    lines.push(newline.to_owned());
                }
                lines.push(format!("[Rank]{newline}"));
                lines.push(format!("BandModifier2_4GHz={v}{newline}"));
                rank_start = Some(lines.len() - 2);
                rank_end = lines.len();
            }
            Some(_) => {
                if let Some(prev) = lines.get_mut(rank_end.saturating_sub(1))
                    && !prev.ends_with('\n')
                {
                    prev.push_str(newline);
                }
                lines.insert(rank_end, format!("BandModifier2_4GHz={v}{newline}"));
            }
        }
    }

    if value.is_none()
        && cleanup_created_rank
        && let Some(s) = rank_start
        && lines[s + 1..rank_end].iter().all(|l| l.trim().is_empty())
    {
        lines.drain(s..rank_end);
    }

    let updated = lines.concat();
    if !file_existed && updated.trim().is_empty() {
        return Ok(None);
    }
    // an empty file stays; one that became empty goes
    if updated.trim().is_empty() && updated != original {
        return Ok(None);
    }
    Ok(Some(updated))
}
