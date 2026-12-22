// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! CPU Boost and Energy Performance Preference (EPP) sysfs discovery and transactional writes.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::io::Io;
use super::presets::{
    EPP_MAX, EPP_MIN, UNSUPPORTED_MODEL, canonical_epp_str, epp_named_numeric, is_epp_decimal,
};
use crate::core::root::Root;
use crate::diag::{Diag, Key, quoted, shown};

/// An error's text without the path and "(os error 5)".
fn reason(error: io::Error) -> String {
    shown(&dk::Error::from(error))
}

/// A CPU that is offline keeps its policy folder, whose files answer EBUSY, ENODEV or ENOENT: such a policy is left out,
/// so the others stay controllable.
fn is_offline_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::NotFound {
        return true;
    }
    #[cfg(unix)]
    {
        matches!(
            err.raw_os_error(),
            Some(libc_ebusy) if libc_ebusy == nix::errno::Errno::EBUSY as i32
                || libc_ebusy == nix::errno::Errno::ENODEV as i32
                || libc_ebusy == nix::errno::Errno::ENOENT as i32
        )
    }
    #[cfg(not(unix))]
    {
        // On Windows tests, ErrorKind::ResourceBusy or raw errno 16 (Linux EBUSY) / 19 (ENODEV).
        err.kind() == io::ErrorKind::ResourceBusy || matches!(err.raw_os_error(), Some(16 | 19))
    }
}

fn dir_index(path: &Path) -> u32 {
    let mut leaf = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if leaf == "cpufreq" {
        leaf = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("");
    }
    let rest = leaf
        .strip_prefix("policy")
        .or_else(|| leaf.strip_prefix("cpu"));
    rest.and_then(|r| r.parse::<u32>().ok()).unwrap_or(u32::MAX)
}

fn dedupe_control_dirs(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort_by(|a, b| (dir_index(a), a).cmp(&(dir_index(b), b)));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in paths {
        let key = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if seen.insert(key) {
            out.push(p);
        }
    }
    out
}

pub(crate) fn cpufreq_control_dirs(root: &Root) -> Vec<PathBuf> {
    let cpu_root = root.path("sys/devices/system/cpu");
    let cpufreq = cpu_root.join("cpufreq");
    let mut policies = Vec::new();
    if let Ok(entries) = fs::read_dir(&cpufreq) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else { continue };
            if s.strip_prefix("policy")
                .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
                && entry.path().is_dir()
            {
                policies.push(entry.path());
            }
        }
    }
    if !policies.is_empty() {
        return dedupe_control_dirs(policies);
    }
    let mut cpus = Vec::new();
    if let Ok(entries) = fs::read_dir(&cpu_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else { continue };
            if s.strip_prefix("cpu")
                .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
            {
                let sub = entry.path().join("cpufreq");
                if sub.is_dir() {
                    cpus.push(sub);
                }
            }
        }
    }
    dedupe_control_dirs(cpus)
}

/// `leaf` in every CPUFreq policy: (paths, error); all or none.
fn policy_files(root: &Root, io: &dyn Io, leaf: &str, label: &str) -> (Vec<PathBuf>, String) {
    let mut paths = cpufreq_control_dirs(root);
    paths.iter_mut().for_each(|path| path.push(leaf));
    let present = paths.iter().filter(|path| io.exists(path)).count();
    if present == 0 {
        return (vec![], String::new());
    }
    if present < paths.len() {
        let error = format!("{label} is missing from one or more CPU policies");
        return (vec![], error);
    }
    (paths, String::new())
}

fn boost_targets(root: &Root, io: &dyn Io, supported_model: bool) -> (Vec<PathBuf>, String) {
    if !supported_model {
        return (Vec::new(), UNSUPPORTED_MODEL.to_owned());
    }
    let cpu_root = root.path("sys/devices/system/cpu");
    let generic = cpu_root.join("cpufreq/boost");
    if io.exists(&generic) {
        return (vec![generic], String::new());
    }
    let amd_global = cpu_root.join("amd_pstate/cpb_boost");
    if io.exists(&amd_global) {
        return (vec![amd_global], String::new());
    }
    policy_files(root, io, "boost", "CPU Boost")
}

// deliberate: no random test of its own, `capture_cpu_boost` reads it from files with random text
fn parse_boost_token(value: &str) -> Option<bool> {
    match value {
        "1" | "enabled" => Some(true),
        "0" | "disabled" => Some(false),
        _ => None,
    }
}

fn boost_write_token(original: &str, enabled: bool) -> &'static str {
    if matches!(original, "enabled" | "disabled") {
        if enabled { "enabled" } else { "disabled" }
    } else if enabled {
        "1"
    } else {
        "0"
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct BoostCapture {
    pub available: bool,
    pub can_set: bool,
    pub enabled: Option<bool>,
    pub error: String,
    pub targets: Vec<PathBuf>,
    pub originals: BTreeMap<PathBuf, String>,
}

pub(crate) fn capture_cpu_boost(root: &Root, io: &dyn Io, supported_model: bool) -> BoostCapture {
    let (targets, discovery_error) = boost_targets(root, io, supported_model);
    let mut res = BoostCapture {
        available: false,
        can_set: false,
        enabled: None,
        error: discovery_error,
        targets: Vec::new(),
        originals: BTreeMap::new(),
    };
    if targets.is_empty() {
        return res;
    }
    let mut originals = BTreeMap::new();
    let mut online_targets = Vec::new();
    let mut states = Vec::new();
    for path in targets {
        match io.read_text(&path) {
            Ok(raw) => {
                let Some(state) = parse_boost_token(&raw) else {
                    res.error = format!(
                        "CPU Boost state unavailable: unexpected CPU Boost value {}",
                        quoted(&raw)
                    );
                    return res;
                };
                originals.insert(path.clone(), raw);
                online_targets.push(path);
                states.push(state);
            }
            Err(err) if is_offline_error(&err) => continue,
            Err(err) => {
                res.error = format!("CPU Boost state unavailable: {}", reason(err));
                return res;
            }
        }
    }
    if online_targets.is_empty() {
        res.error = "CPU Boost state unavailable: no online CPU policies".to_owned();
        return res;
    }
    res.available = true;
    res.can_set = true;
    res.targets = online_targets;
    res.originals = originals;
    if states.iter().all(|s| *s == states[0]) {
        res.enabled = Some(states[0]);
    } else {
        res.error = "CPU Boost state is inconsistent across policies".to_owned();
    }
    res
}

fn preference_tokens(root: &Root, io: &dyn Io, path: &Path) -> Result<Vec<String>, String> {
    let sibling = path
        .parent()
        .map(|p| p.join("energy_performance_available_preferences"))
        .unwrap_or_default();
    let global_path =
        root.path("sys/devices/system/cpu/cpufreq/energy_performance_available_preferences");
    let source = if io.exists(&sibling) {
        sibling
    } else {
        global_path
    };
    if !io.exists(&source) {
        return Err("energy_performance_available_preferences".to_owned());
    }
    let raw = io.read_text(&source).map_err(reason)?;
    if raw.is_empty() {
        return Err("empty EPP preference list".to_owned());
    }
    let mut out = Vec::new();
    for token in raw.split_whitespace() {
        if token != "custom" && canonical_epp_str(token).is_none() {
            return Err(format!("invalid EPP preference {}", quoted(token)));
        }
        if token != "custom" && is_epp_decimal(token) {
            return Err(format!("invalid EPP preference {}", quoted(token)));
        }
        if !out.iter().any(|x| x == token) {
            out.push(token.to_owned());
        }
    }
    Ok(out)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EppCapture {
    pub available: bool,
    pub can_set: bool,
    pub value: Option<String>,
    pub profiles: Vec<String>,
    pub numeric_supported: bool,
    pub numeric_value: Option<i64>,
    pub error: String,
    pub targets: Vec<PathBuf>,
    pub originals: BTreeMap<PathBuf, String>,
}

pub(crate) fn capture_epp(root: &Root, io: &dyn Io, supported_model: bool) -> EppCapture {
    let (targets, discovery_error) = if !supported_model {
        (Vec::new(), UNSUPPORTED_MODEL.to_owned())
    } else {
        policy_files(root, io, "energy_performance_preference", "EPP")
    };
    let mut res = EppCapture {
        available: false,
        can_set: false,
        value: None,
        profiles: Vec::new(),
        numeric_supported: false,
        numeric_value: None,
        error: discovery_error,
        targets: Vec::new(),
        originals: BTreeMap::new(),
    };
    if targets.is_empty() {
        return res;
    }
    let mut originals = BTreeMap::new();
    let mut online_targets = Vec::new();
    let mut pref_lists: Vec<Vec<String>> = Vec::new();
    for path in targets {
        match io.read_text(&path) {
            Ok(raw) => {
                let Some(current) = canonical_epp_str(&raw) else {
                    res.error = "EPP state unavailable: unexpected EPP value".to_owned();
                    return res;
                };
                match preference_tokens(root, io, &path) {
                    Ok(tokens) => {
                        originals.insert(path.clone(), current);
                        online_targets.push(path);
                        pref_lists.push(tokens);
                    }
                    Err(err) => {
                        res.error = format!("EPP state unavailable: {err}");
                        return res;
                    }
                }
            }
            Err(err) if is_offline_error(&err) => continue,
            Err(err) => {
                res.error = format!("EPP state unavailable: {}", reason(err));
                return res;
            }
        }
    }
    if online_targets.is_empty() {
        res.error = "EPP state unavailable: no online CPU policies".to_owned();
        return res;
    }
    let mut common: HashSet<String> = pref_lists[0].iter().cloned().collect();
    for list in &pref_lists[1..] {
        let set: HashSet<&str> = list.iter().map(String::as_str).collect();
        common.retain(|k| set.contains(k.as_str()));
    }
    let numeric_supported = common.contains("custom");
    let profiles: Vec<String> = pref_lists[0]
        .iter()
        .filter(|item| *item != "custom" && common.contains(*item))
        .cloned()
        .collect();
    if profiles.is_empty() && !numeric_supported {
        res.error = "no EPP preference is supported by every CPU policy".to_owned();
        return res;
    }
    let values: Vec<&String> = originals.values().collect();
    let mut value = values
        .iter()
        .all(|v| *v == values[0])
        .then(|| values[0].clone());
    let nums: Vec<Option<i64>> = values
        .iter()
        .map(|v| {
            if is_epp_decimal(v) {
                v.parse::<i64>().ok()
            } else {
                epp_named_numeric(v)
            }
        })
        .collect();
    let numeric_value = if let Some(first) = nums[0]
        && nums.iter().all(|n| *n == Some(first))
    {
        if value.is_none() {
            value = Some(first.to_string());
        }
        Some(first)
    } else {
        None
    };

    res.available = true;
    res.can_set = true;
    res.targets = online_targets;
    res.originals = originals;
    res.profiles = profiles;
    res.numeric_supported = numeric_supported;
    res.value = value.clone();
    res.numeric_value = numeric_value;
    if value.is_none() {
        res.error = "EPP state is inconsistent across CPU policies".to_owned();
    }
    res
}

pub(crate) fn validated_epp_request(capture: &EppCapture, value: &str) -> Option<String> {
    let canonical = canonical_epp_str(value)?;
    if is_epp_decimal(&canonical) {
        capture.numeric_supported.then_some(canonical)
    } else {
        capture
            .profiles
            .iter()
            .any(|p| p == &canonical)
            .then_some(canonical)
    }
}

pub(crate) fn compatible_saved_epp(capture: &EppCapture, value: &str) -> Option<String> {
    if let Some(v) = validated_epp_request(capture, value) {
        return Some(v);
    }
    let canonical = canonical_epp_str(value)?;
    if !is_epp_decimal(&canonical) {
        return None;
    }
    let target: i64 = canonical.parse().ok()?;
    capture
        .profiles
        .iter()
        .filter_map(|name| epp_named_numeric(name).map(|v| (name, (v - target).abs())))
        .min_by_key(|(_, dist)| *dist)
        .map(|(name, _)| name.clone())
}

fn short_name(root: &Root, path: &Path) -> String {
    let cpu_root = root.path("sys/devices/system/cpu");
    path.strip_prefix(&cpu_root)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            path.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
}

pub(crate) struct WriteOutcome {
    pub success: bool,
    pub error: String,
    pub restored: bool,
    /// Whether any file was written: one that has the value already is left alone.
    pub wrote: bool,
}

#[expect(
    clippy::too_many_arguments,
    reason = "one transaction for the CPU Boost and the EPP"
)]
fn transactional_write<EqFn, ResFn>(
    root: &Root,
    io: &dyn Io,
    diag: &Diag,
    originals: &BTreeMap<PathBuf, String>,
    mut requested: BTreeMap<PathBuf, String>,
    equivalent: EqFn,
    resolve_readback: ResFn,
    label: &str,
) -> WriteOutcome
where
    EqFn: Fn(&str, &str) -> Result<bool, String>,
    ResFn: Fn(&str, &str) -> Result<String, String>,
{
    // amd-pstate also refuses a write with EBUSY on a CPU that runs: there the file can still be read
    let is_offline = |path: &Path| io.read_text(path).is_err_and(|err| is_offline_error(&err));
    let mut wrote = false;
    let mut changed: Vec<PathBuf> = Vec::new();
    let mut active_paths: Vec<PathBuf> = Vec::new();
    let write_res: Result<(), String> = (|| {
        let keys: Vec<PathBuf> = requested.keys().cloned().collect();
        for path in keys {
            let wanted = requested[&path].clone();
            if equivalent(&originals[&path], &wanted)? {
                active_paths.push(path);
                continue;
            }
            changed.push(path.clone());
            match io.write_text(&path, &wanted) {
                Ok(()) => wrote = true,
                Err(err) if is_offline_error(&err) && is_offline(&path) => {
                    changed.pop();
                    continue;
                }
                Err(err) => return Err(reason(err)),
            }
            let actual = match io.read_text(&path) {
                Ok(v) => v,
                Err(err) if is_offline_error(&err) => {
                    changed.pop();
                    continue;
                }
                Err(err) => return Err(reason(err)),
            };
            let resolved = resolve_readback(&wanted, &actual)?;
            requested.insert(path.clone(), resolved.clone());
            if !equivalent(&actual, &resolved)? {
                return Err(format!("{} readback mismatch", short_name(root, &path)));
            }
            active_paths.push(path);
        }
        for path in &active_paths {
            let actual = match io.read_text(path) {
                Ok(v) => v,
                Err(err) if is_offline_error(&err) => continue,
                Err(err) => return Err(reason(err)),
            };
            if !equivalent(&actual, &requested[path])? {
                return Err(format!(
                    "{} final readback mismatch",
                    short_name(root, path)
                ));
            }
        }
        Ok(())
    })();

    match write_res {
        Ok(()) => WriteOutcome {
            success: true,
            error: String::new(),
            restored: true,
            wrote,
        },
        Err(exc) => {
            let mut external = Vec::new();
            let mut failures = Vec::new();
            for path in changed.into_iter().rev() {
                let name = short_name(root, &path);
                match io.read_text(&path) {
                    Err(err) if is_offline_error(&err) => continue,
                    Err(err) => failures.push(format!("{name} rollback failed: {}", reason(err))),
                    Ok(cur) => match equivalent(&cur, &originals[&path]) {
                        Ok(true) => continue,
                        Ok(false) => match equivalent(&cur, &requested[&path]) {
                            Ok(false) => {
                                let msg = format!("{name} changed externally");
                                if requested[&path] == "default" {
                                    failures.push(msg);
                                } else {
                                    external.push(msg);
                                }
                            }
                            Ok(true) => {
                                if let Err(err) = io.write_text(&path, &originals[&path]) {
                                    if !(is_offline_error(&err) && is_offline(&path)) {
                                        failures.push(format!(
                                            "{name} rollback failed: {}",
                                            reason(err)
                                        ));
                                    }
                                    continue;
                                }
                                match io.read_text(&path) {
                                    Ok(restored)
                                        if equivalent(&restored, &originals[&path]) == Ok(true) => {
                                    }
                                    Ok(_) => {
                                        failures.push(format!("{name} rollback readback mismatch"))
                                    }
                                    Err(err) if is_offline_error(&err) => {}
                                    Err(err) => failures
                                        .push(format!("{name} rollback failed: {}", reason(err))),
                                }
                            }
                            Err(err) => failures.push(format!("{name} rollback failed: {err}")),
                        },
                        Err(err) => failures.push(format!("{name} rollback failed: {err}")),
                    },
                }
            }
            let restored = failures.is_empty();
            let mut rollback = external;
            rollback.extend(failures);
            let suffix = if rollback.is_empty() {
                "; previous state restored".to_owned()
            } else {
                format!("; rollback incomplete: {}", rollback.join("; "))
            };
            diag.event("tdp", "cpu_power_write_failed")
                .warning()
                .error(&dk::Error::other(exc.clone()))
                .with(Key::Restored, restored)
                .log();
            WriteOutcome {
                success: false,
                error: format!("{label} write failed: {exc}{suffix}"),
                restored,
                wrote,
            }
        }
    }
}

pub(crate) fn apply_cpu_boost_hw(
    root: &Root,
    io: &dyn Io,
    diag: &Diag,
    supported_model: bool,
    enabled: bool,
) -> WriteOutcome {
    let cap = capture_cpu_boost(root, io, supported_model);
    if !cap.can_set {
        return WriteOutcome {
            success: false,
            error: if cap.error.is_empty() {
                "CPU Boost is unsupported".into()
            } else {
                cap.error
            },
            restored: true,
            wrote: false,
        };
    }
    let requested: BTreeMap<PathBuf, String> = cap
        .targets
        .iter()
        .map(|p| {
            (
                p.clone(),
                boost_write_token(&cap.originals[p], enabled).to_owned(),
            )
        })
        .collect();
    transactional_write(
        root,
        io,
        diag,
        &cap.originals,
        requested,
        |a, b| {
            let x = parse_boost_token(a).ok_or_else(|| "invalid CPU Boost readback".to_owned())?;
            let y = parse_boost_token(b).ok_or_else(|| "invalid CPU Boost readback".to_owned())?;
            Ok(x == y)
        },
        |w, _| Ok(w.to_owned()),
        "CPU Boost",
    )
}

pub(crate) fn apply_epp_hw(
    root: &Root,
    io: &dyn Io,
    diag: &Diag,
    supported_model: bool,
    value: &str,
) -> WriteOutcome {
    let cap = capture_epp(root, io, supported_model);
    if !cap.can_set {
        return WriteOutcome {
            success: false,
            error: if cap.error.is_empty() {
                "EPP is unsupported".into()
            } else {
                cap.error
            },
            restored: true,
            wrote: false,
        };
    }
    let Some(canonical) = compatible_saved_epp(&cap, value) else {
        return WriteOutcome {
            success: false,
            error: "invalid or unsupported EPP value".into(),
            restored: true,
            wrote: false,
        };
    };
    let requested: BTreeMap<PathBuf, String> = cap
        .targets
        .iter()
        .map(|p| (p.clone(), canonical.clone()))
        .collect();
    let cap_ref = &cap;
    transactional_write(
        root,
        io,
        diag,
        &cap.originals,
        requested,
        |a, b| {
            let x = canonical_epp_str(a).ok_or_else(|| "invalid EPP readback".to_owned())?;
            let y = canonical_epp_str(b).ok_or_else(|| "invalid EPP readback".to_owned())?;
            Ok(x == y)
        },
        move |wanted, actual| {
            if wanted != "default" {
                return Ok(wanted.to_owned());
            }
            validated_epp_request(cap_ref, actual)
                .ok_or_else(|| "invalid default EPP readback".to_owned())
        },
        "EPP",
    )
}

pub(crate) fn cpu_status_shape(
    boost: &BoostCapture,
    epp: &EppCapture,
    op_success: Option<bool>,
    op_error: &str,
) -> Value {
    let (success, error) = match op_success {
        Some(s) => (s, op_error.to_owned()),
        None => {
            let errs: Vec<&str> = [boost.error.as_str(), epp.error.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect();
            (errs.is_empty(), errs.join("; "))
        }
    };
    json!({
        "success": success,
        "available": boost.available || epp.available,
        "cpu_boost": {
            "available": boost.available,
            "enabled": boost.enabled,
            "error": boost.error,
        },
        "epp": {
            "available": epp.available,
            "value": epp.value,
            "profiles": epp.profiles,
            "numeric_supported": epp.numeric_supported,
            "numeric_value": epp.numeric_value,
            "error": epp.error,
            "min": EPP_MIN,
            "max": EPP_MAX,
        },
        "error": error,
    })
}
