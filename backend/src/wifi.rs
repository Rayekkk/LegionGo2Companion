// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Wi-Fi band policy and independent rollback guard (`wifi-guard`).

mod hw;
mod parse;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dk::Error;
use dk::rpc::{fail, ok};
use serde_json::{Map, Value, json};

use crate::core::clock::ResumeWatch;
use crate::core::device::{Console, Device};
use crate::core::root::Root;
use crate::core::store::Store;
use crate::core::work::{Monitor, Op};
use crate::core::{Env, Fut, Module};
use crate::diag::{Key, shown};
use hw::{RealHw, WifiHw, journal_path_for};
use parse::{
    BAND_POLICY_HIGH_ONLY, BAND_POLICY_JOURNAL_FILE, BAND_POLICY_OFF, BAND_POLICY_ROLLBACK_SECONDS,
    BAND_POLICY_ROLLBACK_UNIT_PREFIX, BAND_POLICY_SIX_ONLY, BAND_POLICY_STRICT_HIGH,
    BAND_PREFERENCE_2_4_MODIFIER, BAND_STRICT_2_4_MODIFIER, BAZZITE_IWD_CONF, BssCandidate,
    IWD_BAND_CHANGED_OUTSIDE, IwdSnapshot, MANUAL_RECONNECT_ROLLBACK_SECONDS, MAX_SAVED_PROFILES,
    NM_BAND_CHANGED_OUTSIDE, NM_DEFAULT_CONF, PROFILE_QUERY_BATCH, WIFI_BACKEND_CONF,
    decode_escaped_ssid, is_band_policy, is_iwd_policy, is_valid_bssid, is_valid_iface,
    is_valid_uuid, iw_channel_label, iw_link_bssid, iw_link_fields, iw_link_ssid, iw_scan_bss,
    nmcli_fields, normalize_bssid, parse_mhz, parse_signal, parse_version,
};

const HIGH_BAND_MONITOR_INTERVAL: Duration = Duration::from_secs(5);
const HIGH_BAND_IDLE_INTERVAL: Duration = Duration::from_secs(45);
const JOURNAL_PHASES: [&str; 7] = [
    "pending",
    "applying",
    "verified",
    "committed",
    "rolling_back",
    "rolled_back",
    "rollback_failed",
];

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn family_for_console(console: Option<Console>) -> (&'static str, &'static str) {
    match console {
        Some(Console::Go1) => ("legion_go", "Legion Go"),
        Some(Console::GoS) => ("legion_go_s", "Legion Go S"),
        Some(Console::Go2) => ("legion_go_2", "Legion Go 2"),
        None => ("unknown", "Unknown Device"),
    }
}

fn is_supported_family(family: &str) -> bool {
    matches!(family, "legion_go" | "legion_go_s" | "legion_go_2")
}

fn refusal(error: &str, message: impl Into<String>, extra: Map<String, Value>) -> Value {
    let mut m = extra;
    m.insert("success".into(), json!(false));
    m.insert("error".into(), json!(error));
    m.insert("message".into(), json!(message.into()));
    Value::Object(m)
}

fn d2_answer(mut result: Value) -> Value {
    let success = result
        .as_object_mut()
        .and_then(|o| o.remove("success"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if success {
        ok(Some(result))
    } else {
        let parts: Vec<String> = ["message", "detail"]
            .into_iter()
            .filter_map(|k| result.get(k).and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let text = if parts.is_empty() {
            "The operation could not be verified.".to_owned()
        } else {
            parts.join(" — ")
        };
        fail(text, Some(result))
    }
}

fn wifi_err(msg: impl Into<String>) -> Error {
    Error::new("WifiError", msg)
}

type VisibleBandCache = (String, String, String, Duration, (u32, u32, u32));

struct Inner {
    store: Option<Store>,
    console: Option<Console>,
    nm_six_ghz_supported: Option<bool>,
    high_band_ready: bool,
    high_band_pending: bool,
    visible_cache: Option<VisibleBandCache>,
}

impl Inner {
    fn new() -> Self {
        Self {
            store: None,
            console: None,
            nm_six_ghz_supported: None,
            high_band_ready: false,
            high_band_pending: false,
            visible_cache: None,
        }
    }
}

#[derive(Clone)]
struct Worker {
    inner: Arc<Mutex<Inner>>,
    gate: Arc<Mutex<()>>,
    hw: Arc<dyn WifiHw>,
}

impl Worker {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open_store(&self, env: &Env) -> Result<Store, Error> {
        let mut g = self.lock();
        let reopen = g.store.as_ref().is_none_or(|s| s.lost().is_some());
        if reopen {
            g.store = Some(Store::open(&env.diag, &env.settings, "wifi_settings"));
        }
        let store = g.store.as_ref().unwrap().clone();
        if let Some(err) = store.lost() {
            return Err(wifi_err(format!(
                "WiFi settings recovery failed; the original network ownership cannot be determined. Existing network settings were left untouched. {err}"
            )));
        }
        Ok(store)
    }

    fn load_settings(&self, env: &Env) -> Result<Map<String, Value>, Error> {
        let store = self.open_store(env)?;
        let mut out = Map::new();
        let (family, label) = family_for_console(self.lock().console);
        out.insert(
            "driver".into(),
            store
                .get("driver")?
                .filter(|v| v.is_string())
                .unwrap_or_else(|| json!("unknown")),
        );
        out.insert(
            "device_family".into(),
            store
                .get("device_family")?
                .filter(|v| v.is_string())
                .unwrap_or_else(|| json!(family)),
        );
        out.insert(
            "device_label".into(),
            store
                .get("device_label")?
                .filter(|v| v.is_string())
                .unwrap_or_else(|| json!(label)),
        );
        out.insert(
            "band_policy".into(),
            store
                .get("band_policy")?
                .filter(|v| v.is_string())
                .unwrap_or_else(|| json!(BAND_POLICY_OFF)),
        );
        out.insert(
            "band_policy_state".into(),
            store
                .get("band_policy_state")?
                .filter(|v| v.is_object())
                .unwrap_or_else(|| json!({})),
        );
        out.insert(
            "last_applied".into(),
            store
                .get("last_applied")?
                .filter(|v| v.is_i64() || v.is_u64())
                .unwrap_or_else(|| json!(0)),
        );
        Ok(out)
    }

    fn save_settings_fields(&self, env: &Env, fields: &Map<String, Value>) -> Result<(), Error> {
        let store = self.open_store(env)?;
        for (k, v) in fields {
            store.set(k, v.clone())?;
        }
        store.set("last_applied", json!(unix_now()))?;
        store.commit()?;
        Ok(())
    }

    fn wifi_interface(&self) -> Option<String> {
        let res = self.hw.run_cmd(
            &["/usr/bin/nmcli", "-t", "-f", "DEVICE,TYPE", "dev", "status"],
            Duration::from_secs(5),
            false,
        );
        if !res.success {
            return None;
        }
        for line in res.stdout.lines() {
            if let Some((dev, kind)) = line.rsplit_once(':')
                && kind == "wifi"
                && is_valid_iface(dev)
            {
                return Some(dev.to_owned());
            }
        }
        None
    }

    /// WIFI 2: always probe the live driver when available instead of relying only on startup cache.
    fn live_driver(&self, root: &Root, iface: Option<&str>) -> String {
        let owned;
        let target = match iface {
            Some(i) => Some(i),
            None => {
                owned = self.wifi_interface();
                owned.as_deref()
            }
        };
        match target {
            Some(i) => self.hw.detect_driver(root, i),
            None => "unknown".into(),
        }
    }

    fn target_supported(&self, root: &Root, iface: Option<&str>) -> bool {
        let (family, _) = family_for_console(self.lock().console);
        is_supported_family(family) && self.live_driver(root, iface) == "mt7921e"
    }

    fn service_active(&self, name: &str) -> bool {
        self.hw
            .run_cmd(
                &["/usr/bin/systemctl", "is-active", name],
                Duration::from_secs(3),
                false,
            )
            .stdout
            .trim()
            == "active"
    }

    fn current_backend(&self, root: &Root) -> Option<String> {
        let eff = self.hw.run_cmd(
            &["/usr/bin/NetworkManager", "--print-config"],
            Duration::from_secs(3),
            false,
        );
        if eff.success {
            let mut section = "";
            for raw in eff.stdout.lines() {
                let line = raw.trim();
                if line.starts_with('[') {
                    section = line;
                } else if section == "[device]"
                    && let Some(val) = line.strip_prefix("wifi.backend=")
                {
                    let v = val.trim();
                    return matches!(v, "iwd" | "wpa_supplicant").then(|| v.to_owned());
                }
            }
        } else {
            for path in [BAZZITE_IWD_CONF, WIFI_BACKEND_CONF, NM_DEFAULT_CONF] {
                if let Ok(Some(text)) = self.hw.read_text(root, path) {
                    for line in text.lines() {
                        if let Some((k, v)) = line.trim().split_once('=')
                            && k.trim().starts_with("wifi.backend")
                            && matches!(v.trim(), "iwd" | "wpa_supplicant")
                        {
                            return Some(v.trim().to_owned());
                        }
                    }
                }
            }
        }
        let active: Vec<&str> = ["iwd", "wpa_supplicant"]
            .into_iter()
            .filter(|s| self.service_active(s))
            .collect();
        (active.len() == 1).then(|| active[0].to_owned())
    }

    fn nm_supports_six_ghz(&self) -> bool {
        if let Some(cached) = self.lock().nm_six_ghz_supported {
            return cached;
        }
        let res = self.hw.run_cmd(
            &["/usr/bin/nmcli", "--version"],
            Duration::from_secs(3),
            false,
        );
        let Some(ver) = parse_version(&res.stdout) else {
            return false;
        };
        let ok = ver >= (1, 58, 0);
        self.lock().nm_six_ghz_supported = Some(ok);
        ok
    }

    fn nmcli_get(&self, uuid: &str, key: &str) -> (String, bool, String) {
        let res = self.hw.run_cmd(
            &["/usr/bin/nmcli", "-g", key, "con", "show", "uuid", uuid],
            Duration::from_secs(4),
            false,
        );
        let mut val = res.stdout.trim().to_owned();
        if val == "--" {
            val.clear();
        }
        (val, res.success, res.stderr)
    }

    fn nmcli_modify(&self, uuid: &str, key: &str, value: &str) -> (bool, String) {
        let res = self.hw.run_cmd(
            &["/usr/bin/nmcli", "con", "mod", "uuid", uuid, key, value],
            Duration::from_secs(8),
            false,
        );
        (res.success, res.stderr)
    }

    fn connection_state(&self, iface: Option<&str>) -> (String, String) {
        let Some(iface) = iface else {
            return ("unknown".into(), String::new());
        };
        let res = self.hw.run_cmd(
            &[
                "/usr/bin/nmcli",
                "-g",
                "GENERAL.STATE,GENERAL.CON-UUID",
                "device",
                "show",
                iface,
            ],
            Duration::from_secs(2),
            true,
        );
        let lines: Vec<&str> = res.stdout.lines().collect();
        if !res.success || lines.len() != 2 {
            return ("unknown".into(), String::new());
        }
        let Some(code) = lines[0]
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            return ("unknown".into(), String::new());
        };
        let uuid = if is_valid_uuid(lines[1].trim()) {
            lines[1].trim().to_owned()
        } else {
            String::new()
        };
        let state = if code == 100 && !uuid.is_empty() {
            "connected"
        } else if (40..=90).contains(&code) {
            "connecting"
        } else {
            "disconnected"
        };
        (state.into(), uuid)
    }

    fn active_connection_uuid(
        &self,
        iface: Option<&str>,
        require_connected: bool,
    ) -> Option<String> {
        let owned;
        let iface = match iface {
            Some(i) => i,
            None => {
                owned = self.wifi_interface()?;
                &owned
            }
        };
        let (st, uuid) = self.connection_state(Some(iface));
        if require_connected && st != "connected" {
            return None;
        }
        (!uuid.is_empty()).then_some(uuid)
    }

    fn profile_is_active(&self, uuid: &str, iface: Option<&str>) -> bool {
        if uuid.is_empty() {
            return false;
        }
        self.active_connection_uuid(iface, true).as_deref() == Some(uuid)
    }

    fn link_frequency(&self, iface: Option<&str>) -> Option<u32> {
        let owned;
        let iface = match iface {
            Some(i) => i,
            None => {
                owned = self.wifi_interface()?;
                &owned
            }
        };
        let res = self.hw.run_cmd(
            &["/usr/bin/iw", "dev", iface, "link"],
            Duration::from_secs(3),
            false,
        );
        iw_link_fields(&res.stdout)
            .get("frequency")
            .and_then(|s| parse_mhz(s))
    }

    fn link_bssid(&self, iface: Option<&str>) -> String {
        let owned;
        let iface = match iface {
            Some(i) => i,
            None => {
                let Some(i) = self.wifi_interface() else {
                    return String::new();
                };
                owned = i;
                &owned
            }
        };
        let res = self.hw.run_cmd(
            &["/usr/bin/iw", "dev", iface, "link"],
            Duration::from_secs(3),
            false,
        );
        iw_link_bssid(&res.stdout)
    }

    fn profile_ssid(&self, uuid: &str) -> Option<String> {
        let res = self.hw.run_cmd(
            &[
                "/usr/bin/nmcli",
                "-g",
                "connection.uuid,802-11-wireless.ssid,802-11-wireless.hidden",
                "con",
                "show",
                "uuid",
                uuid,
            ],
            Duration::from_secs(3),
            false,
        );
        let fields: Vec<&str> = res.stdout.split('\n').collect();
        if !res.success
            || fields.len() != 3
            || fields[0] != uuid
            || !matches!(fields[2], "yes" | "no")
        {
            return None;
        }
        // WIFI 3: decode escaped UTF-8 / octal / hex sequences into exact UTF-8 SSID.
        let ssid = decode_escaped_ssid(fields[1])?;
        if ssid.contains('\r') || ssid.contains('\n') {
            return None;
        }
        Some(ssid)
    }

    fn nm_profile_gone(&self, uuid: &str) -> bool {
        if uuid.is_empty() {
            return false;
        }
        let res = self.hw.run_cmd(
            &["/usr/bin/nmcli", "-t", "-f", "UUID", "con", "show"],
            Duration::from_secs(5),
            false,
        );
        res.success && !res.stdout.split_whitespace().any(|u| u == uuid)
    }

    /// WIFI 5: batch `nmcli con show` in chunks of 32 up to 1024 saved profiles so >32 saved networks
    /// on iwd never falsely fail verification.
    fn iwd_profile_conflict(&self, uuid: &str, allow_disabled_duplicates: bool) -> String {
        let unavailable =
            "Saved WiFi profiles could not be verified before restarting iwd.".to_owned();
        let listed = self.hw.run_cmd(
            &["/usr/bin/nmcli", "-t", "-f", "UUID,TYPE", "con", "show"],
            Duration::from_secs(4),
            false,
        );
        if !listed.success {
            return unavailable;
        }
        let mut uuids = Vec::new();
        let mut seen = BTreeSet::new();
        for line in listed.stdout.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() != 2 {
                return unavailable;
            }
            if parts[1] == "802-11-wireless" {
                if !is_valid_uuid(parts[0]) || !seen.insert(parts[0].to_owned()) {
                    return unavailable;
                }
                uuids.push(parts[0].to_owned());
            }
        }
        if !seen.contains(uuid) || uuids.len() > MAX_SAVED_PROFILES {
            return unavailable;
        }

        let keys = [
            "connection.uuid",
            "connection.type",
            "connection.autoconnect",
            "802-11-wireless.ssid",
            "802-11-wireless.hidden",
            "802-11-wireless-security.key-mgmt",
        ];
        let fields_arg = keys.join(",");
        let mut profiles: BTreeMap<String, (String, String, bool, bool)> = BTreeMap::new();

        for chunk in uuids.chunks(PROFILE_QUERY_BATCH) {
            let mut args: Vec<&str> =
                vec!["/usr/bin/nmcli", "-t", "-f", &fields_arg, "con", "show"];
            for u in chunk {
                args.push("uuid");
                args.push(u.as_str());
            }
            let meta = self.hw.run_cmd(&args, Duration::from_secs(6), false);
            if !meta.success {
                return unavailable;
            }
            let mut records: Vec<BTreeMap<String, String>> = vec![BTreeMap::new()];
            for line in meta.stdout.split('\n') {
                if line.is_empty() {
                    if !records.last().unwrap().is_empty() {
                        records.push(BTreeMap::new());
                    }
                    continue;
                }
                let Some((k, v)) = line.split_once(':') else {
                    return unavailable;
                };
                if !keys.contains(&k) || records.last().unwrap().contains_key(k) {
                    return unavailable;
                }
                records
                    .last_mut()
                    .unwrap()
                    .insert(k.to_owned(), v.to_owned());
            }
            for rec in records {
                if rec.is_empty() {
                    continue;
                }
                let saved_uuid = rec.get("connection.uuid").cloned().unwrap_or_default();
                let kind = rec.get("connection.type").map(String::as_str).unwrap_or("");
                let auto = rec
                    .get("connection.autoconnect")
                    .map(String::as_str)
                    .unwrap_or("");
                let raw_ssid = rec
                    .get("802-11-wireless.ssid")
                    .map(String::as_str)
                    .unwrap_or("");
                let hidden = rec
                    .get("802-11-wireless.hidden")
                    .map(String::as_str)
                    .unwrap_or("");
                let sec = rec
                    .get("802-11-wireless-security.key-mgmt")
                    .cloned()
                    .unwrap_or_default();
                if !seen.contains(&saved_uuid)
                    || profiles.contains_key(&saved_uuid)
                    || kind != "802-11-wireless"
                    || !matches!(auto, "yes" | "no")
                    || !matches!(hidden, "yes" | "no")
                    || raw_ssid.contains('\r')
                {
                    return unavailable;
                }
                let ssid = decode_escaped_ssid(raw_ssid).unwrap_or_default();
                profiles.insert(saved_uuid, (ssid, sec, auto == "yes", hidden == "yes"));
            }
        }
        if profiles.len() != uuids.len() {
            return unavailable;
        }
        let Some((ssid, sec, auto, hidden)) = profiles.get(uuid) else {
            return unavailable;
        };
        if ssid.is_empty() || ssid == "--" {
            return unavailable;
        }
        if !matches!(sec.as_str(), "sae" | "wpa-psk") {
            return String::new();
        }
        let siblings: Vec<_> = profiles
            .iter()
            .filter(|(_, (s, k, _, _))| s == ssid && matches!(k.as_str(), "sae" | "wpa-psk"))
            .collect();
        if siblings.len() > 1 {
            if allow_disabled_duplicates
                && *auto
                && let Some(prefs) = self.iwd_known_network_prefs(ssid)
                && prefs == (true, *hidden)
            {
                let cands: Vec<&String> = siblings
                    .iter()
                    .filter(|(_, (_, _, a, h))| (*a, *h) == prefs)
                    .map(|(u, _)| *u)
                    .collect();
                if cands.len() == 1 && cands[0] == uuid {
                    return String::new();
                }
            }
            return "Multiple saved WiFi profiles share this SSID's iwd PSK/SAE network. Select one matching autoconnect profile before changing the band policy.".to_owned();
        }
        String::new()
    }

    fn iwd_objects(&self, timeout: Duration) -> Option<Map<String, Value>> {
        let res = self.hw.run_cmd(
            &[
                "/usr/bin/busctl",
                "--json=short",
                "call",
                "net.connman.iwd",
                "/",
                "org.freedesktop.DBus.ObjectManager",
                "GetManagedObjects",
            ],
            timeout,
            false,
        );
        if !res.success {
            return None;
        }
        let parsed: Value = serde_json::from_str(&res.stdout).ok()?;
        parsed.get("data")?.get(0)?.as_object().cloned()
    }

    fn iwd_known_network_prefs(&self, ssid: &str) -> Option<(bool, bool)> {
        let objects = self.iwd_objects(Duration::from_secs(4))?;
        let mut matches = Vec::new();
        for ifaces in objects.values() {
            let Some(known) = ifaces.get("net.connman.iwd.KnownNetwork") else {
                continue;
            };
            if known
                .get("Name")
                .and_then(|v| v.get("data"))
                .and_then(Value::as_str)
                != Some(ssid)
            {
                continue;
            }
            if known
                .get("Type")
                .and_then(|v| v.get("data"))
                .and_then(Value::as_str)
                != Some("psk")
            {
                continue;
            }
            let auto = known
                .get("AutoConnect")
                .and_then(|v| v.get("data"))
                .and_then(Value::as_bool)?;
            let hidden = known
                .get("Hidden")
                .and_then(|v| v.get("data"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            matches.push((auto, hidden));
        }
        (matches.len() == 1).then(|| matches[0])
    }

    fn ownership_error(
        &self,
        root: &Root,
        settings: &Map<String, Value>,
        allow_restored: bool,
    ) -> String {
        let mode = settings
            .get("band_policy")
            .and_then(Value::as_str)
            .unwrap_or(BAND_POLICY_OFF);
        if mode == BAND_POLICY_OFF {
            return String::new();
        }
        let Some(state) = settings.get("band_policy_state").and_then(Value::as_object) else {
            return "Band policy ownership data is incomplete.".into();
        };
        if state.get("mode").and_then(Value::as_str) != Some(mode) {
            return "Band policy ownership data is incomplete.".into();
        }
        let uuid = state
            .get("connection_uuid")
            .and_then(Value::as_str)
            .unwrap_or("");
        let applied = state.get("applied").and_then(Value::as_object);
        let original = state.get("original").and_then(Value::as_object);

        if state.get("owns_nm_band") == Some(&Value::Bool(true)) {
            let (cur_band, ok, _) = self.nmcli_get(uuid, "802-11-wireless.band");
            let orig_band = original
                .and_then(|o| o.get("nm_band"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let restored = allow_restored
                && if ok {
                    cur_band == orig_band
                } else {
                    self.nm_profile_gone(uuid)
                };
            if !restored && !ok {
                return "The managed WiFi profile cannot be read.".into();
            }
            let app_band = applied
                .and_then(|a| a.get("nm_band"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !restored && cur_band != app_band {
                return NM_BAND_CHANGED_OUTSIDE.into();
            }
        }
        if state.get("owns_iwd") == Some(&Value::Bool(true)) {
            let cur = self.hw.iwd_snapshot(root);
            let expected = IwdSnapshot {
                modifier_present: applied
                    .and_then(|a| a.get("iwd_modifier_present"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                modifier_value: applied
                    .and_then(|a| a.get("iwd_modifier_value"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                ..IwdSnapshot::default()
            };
            if !cur.matches(&expected) {
                let orig_snap = original
                    .and_then(|o| o.get("iwd"))
                    .map(IwdSnapshot::from_json);
                let restored = allow_restored && orig_snap.as_ref().is_some_and(|o| cur.matches(o));
                if !restored {
                    return IWD_BAND_CHANGED_OUTSIDE.into();
                }
            }
        }
        String::new()
    }

    fn load_journal(&self, root: &Root, path: &str) -> Option<Value> {
        match self.hw.read_text(root, path) {
            Ok(Some(text)) => match serde_json::from_str::<Value>(&text) {
                Ok(v) if v.is_object() => Some(v),
                _ => Some(json!({
                    "schema": 0,
                    "phase": "unreadable",
                    "rollback_conflicts": ["corrupt journal JSON"],
                })),
            },
            Ok(None) => None,
            Err(exc) => Some(json!({
                "schema": 0,
                "phase": "unreadable",
                "rollback_conflicts": [shown(&exc)],
            })),
        }
    }

    fn save_journal(&self, root: &Root, journal: &Value, path: &str) -> Result<(), Error> {
        let text =
            serde_json::to_string_pretty(journal).map_err(|e| wifi_err(e.to_string()))? + "\n";
        self.hw.write_text(root, path, &text, 0o600)
    }

    fn recovery_issues(&self, journal: Option<&Value>) -> Vec<String> {
        let Some(j) = journal else {
            return Vec::new();
        };
        let phase = j.get("phase").and_then(Value::as_str).unwrap_or("");
        if phase == "rollback_failed" {
            let conflicts: Vec<String> = j
                .get("rollback_conflicts")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let detail = conflicts.join("; ");
            return vec![if detail.is_empty() {
                "band policy rollback failed".into()
            } else {
                format!("band policy rollback failed: {detail}")
            }];
        }
        if !JOURNAL_PHASES.contains(&phase) {
            return vec![format!(
                "band policy journal has unknown phase: {}",
                if phase.is_empty() { "missing" } else { phase }
            )];
        }
        Vec::new()
    }

    fn cancel_rollback(&self, journal: &Value) {
        let unit = journal
            .get("rollback_unit")
            .and_then(Value::as_str)
            .unwrap_or("");
        if unit.is_empty() {
            return;
        }
        for suffix in ["timer", "service"] {
            let u = format!("{unit}.{suffix}");
            let _ = self.hw.run_cmd(
                &["/usr/bin/systemctl", "stop", &u],
                Duration::from_secs(4),
                false,
            );
        }
        let svc = format!("{unit}.service");
        let _ = self.hw.run_cmd(
            &["/usr/bin/systemctl", "reset-failed", &svc],
            Duration::from_secs(4),
            false,
        );
    }

    fn restart_selected_iwd(&self, root: &Root) -> (bool, String) {
        if self.current_backend(root).as_deref() != Some("iwd") {
            return (
                false,
                "The WiFi backend changed; iwd was not restarted.".into(),
            );
        }
        if !self.service_active("iwd") {
            return (false, "iwd is inactive; Companion did not start it.".into());
        }
        let res = self.hw.run_cmd(
            &["/usr/bin/systemctl", "try-restart", "iwd"],
            Duration::from_secs(15),
            false,
        );
        if !res.success {
            return (false, res.stderr);
        }
        if self.current_backend(root).as_deref() != Some("iwd") {
            return (false, "The WiFi backend changed during iwd reload.".into());
        }
        if !self.service_active("iwd") {
            return (false, "iwd stopped during reload.".into());
        }
        (true, String::new())
    }

    fn reconnect_profile(
        &self,
        root: &Root,
        uuid: &str,
        cycle: bool,
        bound_iface: Option<&str>,
    ) -> (bool, String) {
        if uuid.is_empty() {
            return (true, String::new());
        }
        if !cycle
            && self.profile_is_active(uuid, bound_iface)
            && self.link_frequency(bound_iface).is_some()
        {
            return (true, String::new());
        }
        if self.current_backend(root).as_deref() == Some("iwd") {
            let conflict = self.iwd_profile_conflict(uuid, !cycle);
            if !conflict.is_empty() {
                return (false, conflict);
            }
        }
        if cycle {
            let down = self.hw.run_cmd(
                &["/usr/bin/nmcli", "con", "down", "uuid", uuid],
                Duration::from_secs(8),
                false,
            );
            if !down.success && self.profile_is_active(uuid, bound_iface) {
                return (false, down.stderr);
            }
        }
        let mut last_err = String::new();
        let max_attempts = if !cycle { 4 } else { 2 };
        for attempt in 0..max_attempts {
            let owned_iface;
            let iface = match bound_iface {
                Some(i) => i,
                None => match self.wifi_interface() {
                    Some(i) => {
                        owned_iface = i;
                        &owned_iface
                    }
                    None => {
                        last_err = "WiFi device did not become ready before timeout.".into();
                        if attempt + 1 < max_attempts {
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                        return (false, last_err);
                    }
                },
            };
            let up = self.hw.run_cmd(
                &["/usr/bin/nmcli", "con", "up", "uuid", uuid, "ifname", iface],
                Duration::from_secs(15),
                false,
            );
            if up.success
                && self.profile_is_active(uuid, Some(iface))
                && self.link_frequency(Some(iface)).is_some()
            {
                return (true, String::new());
            }
            // Fallback: check if iwd autoconnected it.
            if self.profile_is_active(uuid, Some(iface))
                && self.link_frequency(Some(iface)).is_some()
            {
                return (true, String::new());
            }
            last_err = if up.stderr.is_empty() {
                "The requested WiFi profile did not obtain a radio link before timeout.".into()
            } else {
                up.stderr
            };
            if attempt + 1 < max_attempts {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        (false, last_err)
    }

    fn restore_transaction(
        &self,
        root: &Root,
        env: Option<&Env>,
        journal: &mut Value,
        reason: &str,
        jpath: &str,
    ) -> (bool, Vec<String>) {
        if let Some(obj) = journal.as_object_mut() {
            obj.insert("phase".into(), json!("rolling_back"));
            obj.insert("rollback_reason".into(), json!(reason));
        }
        let _ = self.save_journal(root, journal, jpath);

        let mut conflicts = Vec::new();
        let mutations = journal
            .get("mutations")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let backend = self.current_backend(root);

        let mut iwd_restarted = false;
        if let Some(iwd_m) = mutations.get("iwd").and_then(Value::as_object)
            && iwd_m.get("planned") == Some(&Value::Bool(true))
        {
            let cur = self.hw.iwd_snapshot(root);
            let exp = IwdSnapshot {
                modifier_present: iwd_m.get("expected_present") == Some(&Value::Bool(true)),
                modifier_value: iwd_m
                    .get("expected_value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                ..IwdSnapshot::default()
            };
            let before = journal
                .get("iwd_before")
                .map(IwdSnapshot::from_json)
                .unwrap_or_default();
            if cur.matches(&exp) {
                match self.hw.restore_iwd_modifier(root, &before) {
                    Ok(()) => {
                        if !self.hw.iwd_snapshot(root).matches(&before) {
                            conflicts.push("iwd restore could not be verified".into());
                        } else if backend.as_deref() == Some("iwd") {
                            let (ok, err) = self.restart_selected_iwd(root);
                            if !ok {
                                conflicts.push(format!("iwd restart failed: {err}"));
                            } else {
                                iwd_restarted = true;
                            }
                        }
                    }
                    Err(e) => conflicts.push(format!("iwd restore failed: {}", shown(&e))),
                }
            } else if !cur.matches(&before) {
                conflicts.push("iwd setting changed outside Legion Go 2 Companion".into());
            }
        }

        let profile = journal
            .get("profile_before")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let uuid = profile.get("uuid").and_then(Value::as_str).unwrap_or("");
        if !uuid.is_empty() {
            if let Some(nm_m) = mutations.get("nm_band").and_then(Value::as_object)
                && nm_m.get("planned") == Some(&Value::Bool(true))
            {
                let exp = nm_m.get("expected").and_then(Value::as_str).unwrap_or("");
                let before = profile.get("band").and_then(Value::as_str).unwrap_or("");
                let (cur, ok, _) = self.nmcli_get(uuid, "802-11-wireless.band");
                if !ok {
                    conflicts.push("could not read the saved WiFi profile band".into());
                } else if cur == exp {
                    let (mok, merr) = self.nmcli_modify(uuid, "802-11-wireless.band", before);
                    if !mok {
                        conflicts.push(format!("NetworkManager band restore failed: {merr}"));
                    }
                } else if cur != before {
                    conflicts.push("profile band changed outside Legion Go 2 Companion".into());
                }
            }
            if let Some(b_m) = mutations.get("nm_bssid").and_then(Value::as_object)
                && b_m.get("planned") == Some(&Value::Bool(true))
            {
                let exp =
                    normalize_bssid(b_m.get("expected").and_then(Value::as_str).unwrap_or(""));
                let before =
                    normalize_bssid(profile.get("bssid").and_then(Value::as_str).unwrap_or(""));
                let (cur, ok, _) = self.nmcli_get(uuid, "802-11-wireless.bssid");
                if !ok {
                    conflicts.push("could not read the saved WiFi profile BSSID".into());
                } else if normalize_bssid(&cur) == exp {
                    let (mok, merr) = self.nmcli_modify(uuid, "802-11-wireless.bssid", &before);
                    if !mok {
                        conflicts.push(format!("NetworkManager BSSID restore failed: {merr}"));
                    }
                } else if normalize_bssid(&cur) != before {
                    conflicts.push("profile BSSID changed outside Legion Go 2 Companion".into());
                }
            }
        }

        if conflicts.is_empty()
            && !uuid.is_empty()
            && profile.get("was_active") == Some(&Value::Bool(true))
        {
            let (rok, rerr) = self.reconnect_profile(root, uuid, !iwd_restarted, None);
            if !rok && !rerr.is_empty() {
                conflicts.push(format!("WiFi reconnect after rollback failed: {rerr}"));
            }
        }

        if conflicts.is_empty() {
            if let Some(e) = env
                && let Some(before_fields) =
                    journal.get("settings_before").and_then(Value::as_object)
            {
                let _ = self.save_settings_fields(e, before_fields);
            } else if env.is_none()
                && let Some(sf) = journal.get("settings_file").and_then(Value::as_str)
                && !sf.is_empty()
                && let Some(before_fields) =
                    journal.get("settings_before").and_then(Value::as_object)
                && let Ok(Some(raw)) = self.hw.read_text(root, sf)
                && let Ok(mut parsed) = serde_json::from_str::<Map<String, Value>>(&raw)
            {
                for (k, v) in before_fields {
                    parsed.insert(k.clone(), v.clone());
                }
                if let Ok(text) = serde_json::to_string_pretty(&Value::Object(parsed)) {
                    let _ = self.hw.write_text(root, sf, &text, 0o600);
                }
            }
            if let Some(obj) = journal.as_object_mut() {
                obj.insert("phase".into(), json!("rolled_back"));
                obj.insert("rolled_back_at".into(), json!(unix_now()));
            }
        } else if let Some(obj) = journal.as_object_mut() {
            obj.insert("phase".into(), json!("rollback_failed"));
            obj.insert("rollback_conflicts".into(), json!(conflicts));
            obj.insert("rolled_back_at".into(), json!(unix_now()));
        }
        let _ = self.save_journal(root, journal, jpath);
        (conflicts.is_empty(), conflicts)
    }

    fn recover_journal(&self, env: &Env) -> Result<bool, Error> {
        let jpath = journal_path_for(&env.root);
        let Some(mut journal) = self.load_journal(&env.root, &jpath) else {
            return Ok(true);
        };
        let phase = journal
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match phase.as_str() {
            "pending" | "applying" | "rolling_back" | "rollback_failed" => {
                let (ok, _) = self.restore_transaction(
                    &env.root,
                    Some(env),
                    &mut journal,
                    "interrupted operation",
                    &jpath,
                );
                if !ok {
                    return Ok(false);
                }
            }
            "verified" => {
                if let Some(after) = journal.get("settings_after").and_then(Value::as_object) {
                    self.save_settings_fields(env, after)?;
                }
            }
            "committed" | "rolled_back" => {}
            _ => return Ok(false),
        }
        self.cancel_rollback(&journal);
        let _ = self.hw.remove_file(&env.root, &jpath);
        Ok(true)
    }

    fn enabled_high_band_freqs(&self) -> (Vec<u32>, Vec<u32>) {
        let res = self
            .hw
            .run_cmd(&["/usr/bin/iw", "list"], Duration::from_secs(6), false);
        let mut freqs = BTreeSet::new();
        for line in res.stdout.lines() {
            if line.to_ascii_lowercase().contains("disabled") {
                continue;
            }
            if let Some(star) = line.find('*')
                && let Some(tok) = line[star + 1..].split_whitespace().next()
                && let Some(mhz) = parse_mhz(tok)
            {
                freqs.insert(mhz);
            }
        }
        (
            freqs
                .iter()
                .copied()
                .filter(|&f| (4900..5925).contains(&f))
                .collect(),
            freqs
                .iter()
                .copied()
                .filter(|&f| (5925..7125).contains(&f))
                .collect(),
        )
    }

    fn visible_bands(
        &self,
        env: &Env,
        iface: Option<&str>,
        uuid: Option<&str>,
        rescan: bool,
    ) -> (u32, u32, u32, bool) {
        let (Some(iface), Some(uuid)) = (iface, uuid) else {
            return (0, 0, 0, false);
        };
        let Some(ssid) = self.profile_ssid(uuid) else {
            return (0, 0, 0, false);
        };
        let mut two = 0u32;
        let mut five = 0u32;
        let mut six = 0u32;
        let mut fresh_high = false;

        if rescan {
            let scan = self.hw.run_cmd(
                &["/usr/bin/iw", "dev", iface, "scan", "ssid", &ssid],
                Duration::from_secs(15),
                true,
            );
            if scan.success {
                for bss in iw_scan_bss(&scan.stdout, &ssid) {
                    if let Some(f) = bss.frequency {
                        if (2400..2500).contains(&f) {
                            two += 1;
                        } else if (4900..5925).contains(&f) {
                            five += 1;
                            fresh_high = true;
                        } else if (5925..7125).contains(&f) {
                            six += 1;
                            fresh_high = true;
                        }
                    }
                }
            }
        }
        if five == 0 && six == 0 {
            let res = self.hw.run_cmd(
                &[
                    "/usr/bin/nmcli",
                    "-t",
                    "--escape",
                    "yes",
                    "-f",
                    "FREQ,SSID,SIGNAL",
                    "dev",
                    "wifi",
                    "list",
                    "ifname",
                    iface,
                    "--rescan",
                    if rescan { "yes" } else { "no" },
                ],
                Duration::from_secs(10),
                false,
            );
            if res.success {
                for line in res.stdout.lines() {
                    let fields = nmcli_fields(line);
                    if fields.len() == 3
                        && fields[1] == ssid
                        && let Some(f) = parse_mhz(&fields[0])
                    {
                        if (2400..2500).contains(&f) {
                            two += 1;
                        } else if (4900..5925).contains(&f) {
                            five += 1;
                            if rescan {
                                fresh_high = true;
                            }
                        } else if (5925..7125).contains(&f) {
                            six += 1;
                            if rescan {
                                fresh_high = true;
                            }
                        }
                    }
                }
            }
        }
        let now = env.clock.now();
        if five > 0 || six > 0 {
            self.lock().visible_cache = Some((
                iface.to_owned(),
                uuid.to_owned(),
                ssid,
                now,
                (two, five, six),
            ));
        } else if let Some((ci, cu, cs, at, (ct, cf, csx))) = &self.lock().visible_cache
            && ci == iface
            && cu == uuid
            && cs == &ssid
            && now.saturating_sub(*at) <= Duration::from_secs(60)
        {
            two = two.max(*ct);
            five = five.max(*cf);
            six = six.max(*csx);
        }
        (two, five, six, fresh_high)
    }

    fn get_status_sync(&self, env: &Env) -> Result<Value, Error> {
        let mut settings = self.load_settings(env)?;
        let iface = self.wifi_interface();
        // WIFI 2: refresh driver dynamically if live driver is known.
        let live_drv = self.live_driver(&env.root, iface.as_deref());
        if live_drv != "unknown"
            && settings.get("driver").and_then(Value::as_str) != Some(live_drv.as_str())
        {
            settings.insert("driver".into(), json!(live_drv));
            let _ = self.save_settings_fields(env, &settings);
        }
        let (conn_state, conn_uuid) = self.connection_state(iface.as_deref());
        let connected = conn_state == "connected";
        let mut live = Map::new();
        live.insert("connection_state".into(), json!(conn_state));
        live.insert("connection_uuid".into(), json!(conn_uuid));
        let mut drift = Map::new();

        let jpath = journal_path_for(&env.root);
        let journal = self.load_journal(&env.root, &jpath);
        let issues = self.recovery_issues(journal.as_ref());
        if !issues.is_empty() {
            live.insert("recovery_required".into(), json!(true));
            live.insert("recovery_errors".into(), json!(issues));
            drift.insert("recovery".into(), json!(true));
        }

        let backend = self.current_backend(&env.root).unwrap_or_default();
        let saved_policy = settings
            .get("band_policy")
            .and_then(Value::as_str)
            .unwrap_or(BAND_POLICY_OFF)
            .to_owned();
        let inactive = (is_iwd_policy(&saved_policy) && backend != "iwd")
            || (saved_policy == BAND_POLICY_SIX_ONLY && backend != "wpa_supplicant");
        live.insert("wifi_backend".into(), json!(backend));
        live.insert("saved_policy_inactive".into(), json!(inactive));
        live.insert(
            "band_policy".into(),
            json!(if inactive {
                BAND_POLICY_OFF
            } else {
                &saved_policy
            }),
        );
        live.insert(
            "six_ghz_only_supported".into(),
            json!(backend == "wpa_supplicant" && self.nm_supports_six_ghz()),
        );
        live.insert(
            "high_band_discovery_pending".into(),
            json!(backend == "iwd" && self.lock().high_band_pending),
        );

        let ownership_err = self.ownership_error(&env.root, &settings, false);
        let trans_err = if ownership_err.is_empty() {
            String::new()
        } else {
            self.ownership_error(&env.root, &settings, true)
        };
        let drv = settings
            .get("driver")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let fam = settings
            .get("device_family")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let journal_unreadable = journal.is_none()
            && self
                .hw
                .read_text(&env.root, &jpath)
                .map_or(true, |o| o.is_some());
        let restore_avail = matches!(backend.as_str(), "iwd" | "wpa_supplicant")
            && is_supported_family(fam)
            && drv == "mt7921e"
            && (saved_policy != BAND_POLICY_OFF || journal.is_some())
            && trans_err.is_empty()
            && !journal_unreadable;
        live.insert("band_policy_restore_available".into(), json!(restore_avail));

        if !ownership_err.is_empty() {
            drift.insert("band_policy".into(), json!(true));
            live.insert("band_policy_error".into(), json!(ownership_err));
        }

        let mut is_connected = connected;
        if connected && let Some(ref ifc) = iface {
            let link = self.hw.run_cmd(
                &["/usr/bin/iw", "dev", ifc, "link"],
                Duration::from_secs(2),
                false,
            );
            if let Some(ssid) = iw_link_ssid(&link.stdout) {
                live.insert("ssid".into(), json!(ssid));
            }
            for (k, v) in iw_link_fields(&link.stdout) {
                live.insert(k, json!(v));
            }
            if !link.success
                || !live.contains_key("frequency")
                || self.active_connection_uuid(Some(ifc), true).as_deref()
                    != Some(conn_uuid.as_str())
            {
                is_connected = false;
                live.insert("connection_state".into(), json!("unknown"));
                for f in ["ssid", "frequency", "signal_dbm", "tx_bitrate"] {
                    live.remove(f);
                }
            } else {
                if backend == "iwd"
                    && saved_policy == BAND_POLICY_STRICT_HIGH
                    && live
                        .get("frequency")
                        .and_then(Value::as_str)
                        .and_then(parse_mhz)
                        .is_some_and(|f| (2400..2500).contains(&f))
                {
                    drift.insert("band_policy".into(), json!(true));
                    live.entry("band_policy_error").or_insert_with(|| {
                        json!("Only 5/6 GHz is selected, but the live WiFi link uses 2.4 GHz.")
                    });
                }
                let info = self.hw.run_cmd(
                    &["/usr/bin/iw", "dev", ifc, "info"],
                    Duration::from_secs(2),
                    false,
                );
                if let Some(ch) = iw_channel_label(&info.stdout) {
                    live.insert("channel".into(), json!(ch));
                }
            }
        }

        Ok(json!({
            "success": true,
            "connected": is_connected,
            "settings": settings,
            "live": live,
            "drift": drift,
        }))
    }

    fn set_band_policy_sync(
        &self,
        env: &Env,
        mode: &str,
        allow_unverified_scan: bool,
    ) -> Result<Value, Error> {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let _flock = self.hw.acquire_lock(&env.root, false)?;

        if !is_band_policy(mode) {
            return Ok(refusal(
                "invalid_band_policy",
                "Band policy must be off, six_ghz_only, five_six_no_24, or five_six_only.",
                Map::new(),
            ));
        }
        if allow_unverified_scan && mode != BAND_POLICY_STRICT_HIGH {
            return Ok(refusal(
                "invalid_scan_override",
                "Unverified scan attempts apply only to Only 5/6 GHz.",
                Map::new(),
            ));
        }
        let Some(backend) = self.current_backend(&env.root) else {
            return Ok(refusal(
                "unsupported_backend",
                "The active WiFi backend could not be verified; no changes were made.",
                Map::new(),
            ));
        };
        if !self.recover_journal(env)? {
            return Ok(refusal(
                "band_policy_recovery_required",
                "A previous band-policy rollback needs manual recovery; no new network changes were made.",
                Map::new(),
            ));
        }
        let settings = self.load_settings(env)?;
        let current_mode = settings
            .get("band_policy")
            .and_then(Value::as_str)
            .unwrap_or(BAND_POLICY_OFF)
            .to_owned();
        let state = settings
            .get("band_policy_state")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        if is_iwd_policy(mode) && backend != "iwd" {
            return Ok(refusal(
                "unsupported_backend",
                "High-band preference requires the iwd WiFi backend.",
                Map::new(),
            ));
        }
        if mode == BAND_POLICY_SIX_ONLY && backend != "wpa_supplicant" {
            return Ok(refusal(
                "preflight_failed",
                "6 GHz only requires the native WPA WiFi backend.",
                Map::new(),
            ));
        }

        let own_err = self.ownership_error(&env.root, &settings, false);
        let trans_err = if own_err.is_empty() {
            String::new()
        } else {
            self.ownership_error(&env.root, &settings, true)
        };
        if current_mode == mode && own_err.is_empty() {
            return Ok(json!({
                "success": true,
                "band_policy": current_mode,
                "reconnected": false,
                "rolled_back": false,
                "message": "Band policy is already active.",
            }));
        }
        if !trans_err.is_empty()
            && !(mode == BAND_POLICY_OFF
                && matches!(
                    trans_err.as_str(),
                    NM_BAND_CHANGED_OUTSIDE | IWD_BAND_CHANGED_OUTSIDE
                ))
        {
            return Ok(refusal("ownership_conflict", trans_err, Map::new()));
        }

        let iface = self.wifi_interface();
        if mode != BAND_POLICY_OFF && !self.target_supported(&env.root, iface.as_deref()) {
            return Ok(refusal(
                "unsupported_device",
                "Band changes are enabled only on a Legion Go with the MediaTek MT7922 (mt7921e) driver.",
                Map::new(),
            ));
        }
        if mode != BAND_POLICY_OFF && !self.hw.watchdog_available(&env.root) {
            return Ok(refusal(
                "preflight_failed",
                "The automatic rollback watchdog is unavailable.",
                Map::new(),
            ));
        }
        let active_uuid = self.active_connection_uuid(iface.as_deref(), false);
        if mode == BAND_POLICY_SIX_ONLY {
            if !self.nm_supports_six_ghz() {
                return Ok(refusal(
                    "preflight_failed",
                    "NetworkManager 1.58 or newer is required for 6 GHz only.",
                    Map::new(),
                ));
            }
            let (_, six) = self.enabled_high_band_freqs();
            let (_, _, vis_six, _) =
                self.visible_bands(env, iface.as_deref(), active_uuid.as_deref(), true);
            if six.is_empty() || vis_six == 0 {
                return Ok(refusal(
                    "preflight_failed",
                    "No 6 GHz BSS for the active SSID is currently visible.",
                    Map::new(),
                ));
            }
        } else if is_iwd_policy(mode) {
            if !self.service_active("iwd") {
                return Ok(refusal(
                    "iwd_inactive",
                    "The iwd service is not active.",
                    Map::new(),
                ));
            }
            if mode == BAND_POLICY_STRICT_HIGH && !allow_unverified_scan {
                let (_, vis_five, vis_six, fresh) =
                    self.visible_bands(env, iface.as_deref(), active_uuid.as_deref(), true);
                if (vis_five == 0 && vis_six == 0) || !fresh {
                    return Ok(refusal(
                        "preflight_failed",
                        "No fresh 5 or 6 GHz scan result for the active SSID was verified.",
                        Map::new(),
                    ));
                }
            }
        }

        let inactive_iwd_cleanup =
            mode == BAND_POLICY_OFF && is_iwd_policy(&current_mode) && backend == "wpa_supplicant";
        let profile_uuid = if mode != BAND_POLICY_OFF {
            active_uuid.clone().unwrap_or_default()
        } else if current_mode == BAND_POLICY_SIX_ONLY {
            state
                .get("connection_uuid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        } else if inactive_iwd_cleanup {
            String::new()
        } else {
            active_uuid.clone().unwrap_or_default()
        };

        let iwd_before = self.hw.iwd_snapshot(&env.root);
        if iwd_before.ambiguous && (is_iwd_policy(mode) || is_iwd_policy(&current_mode)) {
            return Ok(refusal(
                "preflight_failed",
                "/etc/iwd/main.conf has duplicate [Rank] sections or BandModifier keys, or is not a regular file. Fix it, then try again; no network changes were made.",
                Map::new(),
            ));
        }
        if is_iwd_policy(mode) {
            if !is_iwd_policy(&current_mode) && iwd_before.modifier_present {
                return Ok(refusal(
                    "external_iwd_setting",
                    "An existing BandModifier2_4GHz setting in /etc/iwd/main.conf is managed outside Legion Go 2 Companion.",
                    Map::new(),
                ));
            }
            if let Some(err) = iwd_before
                .band_modifier_error("five")
                .or_else(|| iwd_before.band_modifier_error("six"))
            {
                return Ok(refusal("preflight_failed", err, Map::new()));
            }
            if let Some(ref u) = active_uuid {
                let conflict = self.iwd_profile_conflict(u, true);
                if !conflict.is_empty() {
                    return Ok(refusal("ambiguous_iwd_profiles", conflict, Map::new()));
                }
            }
        }
        if current_mode == BAND_POLICY_SIX_ONLY
            && mode != BAND_POLICY_SIX_ONLY
            && !profile_uuid.is_empty()
            && active_uuid.as_deref() != Some(profile_uuid.as_str())
            && !self.nm_profile_gone(&profile_uuid)
        {
            return Ok(refusal(
                "managed_profile_not_active",
                "Reconnect to the managed 6 GHz WiFi network before changing its band policy.",
                Map::new(),
            ));
        }

        let band_before = if !profile_uuid.is_empty()
            && (mode == BAND_POLICY_SIX_ONLY || current_mode == BAND_POLICY_SIX_ONLY)
        {
            let (b, ok, err) = self.nmcli_get(&profile_uuid, "802-11-wireless.band");
            if !ok && !(mode == BAND_POLICY_OFF && self.nm_profile_gone(&profile_uuid)) {
                return Ok(refusal(
                    "profile_read_failed",
                    format!("The WiFi profile could not be read: {err}"),
                    Map::new(),
                ));
            }
            if mode == BAND_POLICY_SIX_ONLY && current_mode != BAND_POLICY_SIX_ONLY {
                if !b.is_empty() {
                    return Ok(refusal(
                        "external_nm_band",
                        "This WiFi profile already has a custom band configured outside Legion Go 2 Companion.",
                        Map::new(),
                    ));
                }
                let (bssid, bok, _) = self.nmcli_get(&profile_uuid, "802-11-wireless.bssid");
                if bok && !bssid.is_empty() {
                    return Ok(refusal(
                        "external_nm_bssid",
                        "This WiFi profile already pins a specific BSSID outside Legion Go 2 Companion.",
                        Map::new(),
                    ));
                }
                let (chan, cok, _) = self.nmcli_get(&profile_uuid, "802-11-wireless.channel");
                if cok && !chan.is_empty() && chan != "0" {
                    return Ok(refusal(
                        "external_nm_channel",
                        "This WiFi profile already pins a specific channel outside Legion Go 2 Companion.",
                        Map::new(),
                    ));
                }
            }
            b
        } else {
            String::new()
        };

        let original = state.get("original").and_then(Value::as_object);
        let neutral_band = if current_mode == BAND_POLICY_SIX_ONLY {
            original
                .and_then(|o| o.get("nm_band"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        } else {
            band_before.clone()
        };
        let neutral_iwd = if is_iwd_policy(&current_mode) {
            original
                .and_then(|o| o.get("iwd"))
                .map(IwdSnapshot::from_json)
                .unwrap_or_default()
        } else {
            iwd_before.clone()
        };
        let final_band = if mode == BAND_POLICY_SIX_ONLY {
            "6GHz".to_owned()
        } else {
            neutral_band.clone()
        };
        let final_iwd = if is_iwd_policy(mode) {
            IwdSnapshot {
                file_exists: true,
                rank_section_present: true,
                modifier_present: true,
                modifier_value: if mode == BAND_POLICY_STRICT_HIGH {
                    BAND_STRICT_2_4_MODIFIER.into()
                } else {
                    BAND_PREFERENCE_2_4_MODIFIER.into()
                },
                ..IwdSnapshot::default()
            }
        } else {
            neutral_iwd.clone()
        };

        let jpath = journal_path_for(&env.root);
        let unit = format!(
            "{BAND_POLICY_ROLLBACK_UNIT_PREFIX}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis())
        );
        let settings_before = json!({
            "band_policy": current_mode,
            "band_policy_state": state,
        });
        let settings_file = env
            .settings
            .join("wifi_settings.json")
            .to_string_lossy()
            .into_owned();
        let mut journal = json!({
            "schema": 1,
            "operation_id": unit,
            "phase": "pending",
            "created_at": unix_now(),
            "rollback_unit": unit,
            "settings_file": settings_file,
            "settings_before": settings_before,
            "mode_before": current_mode,
            "mode_target": mode,
            "profile_before": {
                "uuid": profile_uuid,
                "band": band_before,
                "was_active": !profile_uuid.is_empty() && active_uuid.as_deref() == Some(profile_uuid.as_str()),
            },
            "active_uuid_before": active_uuid.clone().unwrap_or_default(),
            "backend_before": backend,
            "iwd_before": iwd_before.to_json(),
            "mutations": {},
        });
        self.save_journal(&env.root, &journal, &jpath)?;
        let sched =
            self.hw
                .schedule_rollback(&env.root, &unit, BAND_POLICY_ROLLBACK_SECONDS, &jpath);
        if !sched.success {
            let _ = self.hw.remove_file(&env.root, &jpath);
            return Ok(refusal(
                "rollback_watchdog_failed",
                "Automatic rollback could not be armed; no changes were made.",
                Map::new(),
            ));
        }

        let apply_res: Result<(bool, Option<u32>), Error> = (|| {
            let mut iwd_changed = false;
            let mut nm_changed = false;
            if !iwd_before.matches(&final_iwd) {
                journal["mutations"]["iwd"] = json!({
                    "planned": true,
                    "expected_present": final_iwd.modifier_present,
                    "expected_value": final_iwd.modifier_value,
                    "applied": false,
                });
                self.save_journal(&env.root, &journal, &jpath)?;
                if final_iwd.modifier_present {
                    self.hw
                        .set_iwd_modifier(&env.root, Some(&final_iwd.modifier_value), false)?;
                } else {
                    self.hw.restore_iwd_modifier(&env.root, &final_iwd)?;
                }
                if !self.hw.iwd_snapshot(&env.root).matches(&final_iwd) {
                    return Err(wifi_err(
                        "iwd band-policy verification did not match the request",
                    ));
                }
                journal["mutations"]["iwd"]["applied"] = json!(true);
                self.save_journal(&env.root, &journal, &jpath)?;
                iwd_changed = true;
            }
            if band_before != final_band && !profile_uuid.is_empty() {
                journal["mutations"]["nm_band"] = json!({
                    "planned": true,
                    "expected": final_band,
                    "applied": false,
                });
                self.save_journal(&env.root, &journal, &jpath)?;
                let (ok, err) =
                    self.nmcli_modify(&profile_uuid, "802-11-wireless.band", &final_band);
                if !ok {
                    return Err(wifi_err(if err.is_empty() {
                        "NetworkManager rejected the band setting".into()
                    } else {
                        err
                    }));
                }
                let (obs, ook, _) = self.nmcli_get(&profile_uuid, "802-11-wireless.band");
                if !ook || obs != final_band {
                    return Err(wifi_err(
                        "NetworkManager band verification did not match the request",
                    ));
                }
                journal["mutations"]["nm_band"]["applied"] = json!(true);
                self.save_journal(&env.root, &journal, &jpath)?;
                nm_changed = true;
            }
            let iwd_rt = iwd_changed && backend == "iwd";
            if iwd_rt {
                let (ok, err) = self.restart_selected_iwd(&env.root);
                if !ok {
                    return Err(wifi_err(err));
                }
            }
            let reconnect_uuid = if iwd_rt {
                active_uuid.clone().unwrap_or_default()
            } else if nm_changed {
                profile_uuid.clone()
            } else {
                String::new()
            };
            let mut reconnected = false;
            if !reconnect_uuid.is_empty() {
                let (ok, err) = self.reconnect_profile(&env.root, &reconnect_uuid, !iwd_rt, None);
                if !ok && mode != BAND_POLICY_OFF {
                    return Err(wifi_err(err));
                }
                reconnected = ok;
            }
            let mut freq = self.link_frequency(iface.as_deref());
            let want_band = |f: Option<u32>| match mode {
                BAND_POLICY_SIX_ONLY => f.is_some_and(|v| (5925..7125).contains(&v)),
                BAND_POLICY_STRICT_HIGH => f.is_some_and(|v| (4900..7125).contains(&v)),
                _ => true,
            };
            if !want_band(freq) {
                for _ in 0..4 {
                    std::thread::sleep(Duration::from_millis(50));
                    freq = self.link_frequency(iface.as_deref());
                    if want_band(freq) {
                        break;
                    }
                }
            }
            if !want_band(freq) {
                return Err(wifi_err(
                    "WiFi did not reconnect on the requested band before timeout.",
                ));
            }
            Ok((reconnected, freq))
        })();

        match apply_res {
            Ok((reconnected, freq)) => {
                let next_state = if mode == BAND_POLICY_OFF {
                    json!({})
                } else {
                    json!({
                        "schema": 1,
                        "mode": mode,
                        "connection_uuid": profile_uuid,
                        "original": {
                            "nm_band": neutral_band,
                            "iwd": neutral_iwd.to_json(),
                        },
                        "owns_nm_band": mode == BAND_POLICY_SIX_ONLY,
                        "owns_iwd": is_iwd_policy(mode),
                        "applied": {
                            "nm_band": final_band,
                            "iwd_modifier_present": final_iwd.modifier_present,
                            "iwd_modifier_value": final_iwd.modifier_value,
                        },
                        "activated_at": unix_now(),
                    })
                };
                let mut fields = Map::new();
                fields.insert("band_policy".into(), json!(mode));
                fields.insert("band_policy_state".into(), next_state);
                if let Some(obj) = journal.as_object_mut() {
                    obj.insert("phase".into(), json!("verified"));
                    obj.insert("settings_after".into(), Value::Object(fields.clone()));
                }
                let _ = self.save_journal(&env.root, &journal, &jpath);
                self.save_settings_fields(env, &fields)?;
                self.cancel_rollback(&journal);
                let _ = self.hw.remove_file(&env.root, &jpath);
                Ok(json!({
                    "success": true,
                    "band_policy": mode,
                    "reconnected": reconnected,
                    "rolled_back": false,
                    "frequency": freq,
                    "message": if inactive_iwd_cleanup {
                        "Saved iwd preference cleared; the WPA connection was not changed."
                    } else {
                        "Band policy applied and verified."
                    },
                }))
            }
            Err(exc) => {
                let msg = shown(&exc);
                let (rolled_back, conflicts) =
                    self.restore_transaction(&env.root, Some(env), &mut journal, &msg, &jpath);
                if rolled_back {
                    self.cancel_rollback(&journal);
                    let _ = self.hw.remove_file(&env.root, &jpath);
                }
                let mut extra = Map::new();
                extra.insert("band_policy".into(), json!(current_mode));
                extra.insert("rolled_back".into(), json!(rolled_back));
                extra.insert("rollback_conflicts".into(), json!(conflicts));
                Ok(refusal("band_policy_apply_failed", msg, extra))
            }
        }
    }

    fn rescan_and_reconnect_sync(&self, env: &Env, target_band: &str) -> Result<Value, Error> {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let _flock = self.hw.acquire_lock(&env.root, false)?;

        if !matches!(target_band, "high" | "six") {
            return Ok(refusal(
                "invalid_target_band",
                "Choose 5/6 GHz or 6 GHz for this connection attempt.",
                Map::new(),
            ));
        }
        if !self.recover_journal(env)? {
            return Ok(refusal(
                "network_recovery_required",
                "A previous network operation still needs recovery.",
                Map::new(),
            ));
        }
        let settings = self.load_settings(env)?;
        let backend = self.current_backend(&env.root).unwrap_or_default();
        let mode = settings
            .get("band_policy")
            .and_then(Value::as_str)
            .unwrap_or(BAND_POLICY_OFF);
        if target_band == "six" && backend != "wpa_supplicant" {
            return Ok(refusal(
                "six_ghz_unsupported",
                "6 GHz reconnect requires wpa_supplicant.",
                Map::new(),
            ));
        }
        if !((mode == BAND_POLICY_HIGH_ONLY && backend == "iwd")
            || (mode == BAND_POLICY_OFF && backend == "wpa_supplicant"))
        {
            return Ok(refusal(
                "preference_disabled",
                "Use the iwd preference or Automatic WiFi with wpa_supplicant before reconnecting.",
                Map::new(),
            ));
        }
        let iface = self.wifi_interface();
        let uuid = self.active_connection_uuid(iface.as_deref(), true);
        let (Some(iface), Some(uuid)) = (iface, uuid) else {
            return Ok(refusal(
                "no_wifi",
                "Connect to WiFi first, then retry.",
                Map::new(),
            ));
        };
        let (cur_bssid, bok, _) = self.nmcli_get(&uuid, "802-11-wireless.bssid");
        if bok && !cur_bssid.is_empty() {
            return Ok(refusal(
                "external_nm_bssid",
                "This WiFi profile pins a specific BSSID; clear it before automatic band reconnect.",
                Map::new(),
            ));
        }
        let (cur_band, band_ok, _) = self.nmcli_get(&uuid, "802-11-wireless.band");
        if band_ok && !cur_band.is_empty() {
            return Ok(refusal(
                "external_nm_band",
                "This WiFi profile has a custom band configured; clear it before automatic band reconnect.",
                Map::new(),
            ));
        }
        let min_freq = if target_band == "six" {
            5925u32
        } else {
            4900u32
        };
        let freq_before = self.link_frequency(Some(&iface));
        if freq_before.is_some_and(|f| (min_freq..7125).contains(&f)) {
            return Ok(json!({
                "success": true,
                "reconnected": false,
                "better_band_found": true,
                "frequency_before": freq_before,
                "frequency": freq_before,
                "message": "WiFi is already connected on the requested band.",
            }));
        }
        if backend == "iwd" {
            let conflict = self.iwd_profile_conflict(&uuid, false);
            if !conflict.is_empty() {
                return Ok(refusal("ambiguous_iwd_profiles", conflict, Map::new()));
            }
        }
        let Some(ssid) = self.profile_ssid(&uuid) else {
            return Ok(refusal(
                "scan_failed",
                "The WiFi scan did not complete; the connection was not changed.",
                Map::new(),
            ));
        };
        let scan = self.hw.run_cmd(
            &["/usr/bin/iw", "dev", &iface, "scan", "ssid", &ssid],
            Duration::from_secs(10),
            true,
        );
        let mut candidates: Vec<BssCandidate> = if scan.success {
            iw_scan_bss(&scan.stdout, &ssid)
                .into_iter()
                .filter(|c| {
                    is_valid_bssid(&c.bssid)
                        && c.frequency.is_some_and(|f| (min_freq..7125).contains(&f))
                })
                .collect()
        } else {
            Vec::new()
        };
        if candidates.is_empty() {
            return Ok(json!({
                "success": true,
                "reconnected": false,
                "better_band_found": false,
                "frequency_before": freq_before,
                "frequency": freq_before,
                "message": "No access point on the requested band was found for this network.",
            }));
        }
        candidates.sort_by(|a, b| {
            b.signal_dbm
                .partial_cmp(&a.signal_dbm)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let selected = &candidates[0];
        let jpath = journal_path_for(&env.root);
        let unit = format!(
            "{BAND_POLICY_ROLLBACK_UNIT_PREFIX}-manual-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis())
        );
        let settings_file = env
            .settings
            .join("wifi_settings.json")
            .to_string_lossy()
            .into_owned();
        let mut journal = json!({
            "schema": 1,
            "operation_id": unit,
            "operation": "manual_high_band_reconnect",
            "phase": "pending",
            "created_at": unix_now(),
            "rollback_unit": unit,
            "settings_file": settings_file,
            "settings_before": {"band_policy": mode, "band_policy_state": settings.get("band_policy_state").cloned().unwrap_or(json!({}))},
            "profile_before": {"uuid": uuid, "band": "", "bssid": "", "was_active": true},
            "mutations": {"nm_bssid": {"planned": true, "expected": selected.bssid, "applied": false}},
        });
        self.save_journal(&env.root, &journal, &jpath)?;
        let sched =
            self.hw
                .schedule_rollback(&env.root, &unit, MANUAL_RECONNECT_ROLLBACK_SECONDS, &jpath);
        if !sched.success {
            let _ = self.hw.remove_file(&env.root, &jpath);
            return Ok(refusal(
                "rollback_watchdog_failed",
                "Automatic rollback could not be armed; no changes were made.",
                Map::new(),
            ));
        }

        let res: Result<u32, Error> = (|| {
            let (ok, err) = self.nmcli_modify(&uuid, "802-11-wireless.bssid", &selected.bssid);
            if !ok {
                return Err(wifi_err(err));
            }
            journal["mutations"]["nm_bssid"]["applied"] = json!(true);
            self.save_journal(&env.root, &journal, &jpath)?;
            let (rok, rerr) = self.reconnect_profile(&env.root, &uuid, true, Some(&iface));
            if !rok {
                return Err(wifi_err(rerr));
            }
            let freq = self
                .link_frequency(Some(&iface))
                .filter(|&f| (min_freq..7125).contains(&f))
                .ok_or_else(|| {
                    wifi_err("The selected 5/6 GHz access point did not become the active link")
                })?;
            let (cok, cerr) = self.nmcli_modify(&uuid, "802-11-wireless.bssid", "");
            if !cok {
                return Err(wifi_err(cerr));
            }
            Ok(freq)
        })();

        match res {
            Ok(freq) => {
                self.cancel_rollback(&journal);
                let _ = self.hw.remove_file(&env.root, &jpath);
                Ok(json!({
                    "success": true,
                    "reconnected": true,
                    "better_band_found": true,
                    "attempts": 1,
                    "frequency_before": freq_before,
                    "frequency": freq,
                    "selected_frequency": selected.frequency,
                    "temporary_bssid_cleared": true,
                    "message": "Reconnected on 5/6 GHz; the temporary AP selection was cleared.",
                }))
            }
            Err(exc) => {
                let msg = shown(&exc);
                let (rb, conflicts) =
                    self.restore_transaction(&env.root, Some(env), &mut journal, &msg, &jpath);
                if rb {
                    self.cancel_rollback(&journal);
                    let _ = self.hw.remove_file(&env.root, &jpath);
                }
                let mut extra = Map::new();
                extra.insert("rolled_back".into(), json!(rb));
                extra.insert("rollback_conflicts".into(), json!(conflicts));
                Ok(refusal("manual_reconnect_failed", msg, extra))
            }
        }
    }

    fn high_band_discovery_enabled(&self, env: &Env) -> bool {
        let Ok(settings) = self.load_settings(env) else {
            return false;
        };
        let state = settings.get("band_policy_state").and_then(Value::as_object);
        let fam = settings
            .get("device_family")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let drv = settings
            .get("driver")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let live_drv = if drv == "unknown" {
            self.live_driver(&env.root, None)
        } else {
            drv.to_owned()
        };
        is_supported_family(fam)
            && live_drv == "mt7921e"
            && settings.get("band_policy").and_then(Value::as_str) == Some(BAND_POLICY_HIGH_ONLY)
            && state.and_then(|s| s.get("mode")).and_then(Value::as_str)
                == Some(BAND_POLICY_HIGH_ONLY)
            && state.and_then(|s| s.get("owns_iwd")) == Some(&Value::Bool(true))
    }
    /// Perform a single high-band discovery pass when stuck on 2.4 GHz (or after resume):
    /// scan for 5/6 GHz BSSs on the active SSID and trigger an iwd/NM reselect if one is visible.
    fn attempt_high_band_reselect(&self, env: &Env) -> bool {
        let Ok(_gate) = self.gate.try_lock() else {
            return false;
        };
        let Ok(_flock) = self.hw.acquire_lock(&env.root, true) else {
            return false;
        };
        let jpath = journal_path_for(&env.root);
        if self.load_journal(&env.root, &jpath).is_some() {
            return false;
        }
        let Some(iface) = self.wifi_interface() else {
            return false;
        };
        let Some(uuid) = self.active_connection_uuid(Some(&iface), true) else {
            return false;
        };
        if !self.iwd_profile_conflict(&uuid, false).is_empty() {
            return false;
        }
        let (cur_bssid, bok, _) = self.nmcli_get(&uuid, "802-11-wireless.bssid");
        if bok && !cur_bssid.is_empty() {
            return false;
        }
        let (cur_band, band_ok, _) = self.nmcli_get(&uuid, "802-11-wireless.band");
        if band_ok && !cur_band.is_empty() {
            return false;
        }
        let Some(ssid) = self.profile_ssid(&uuid) else {
            return false;
        };
        self.lock().high_band_pending = true;
        let ok = (|| {
            let _ = self.hw.run_cmd(
                &["/usr/bin/iw", "dev", &iface, "scan", "ssid", &ssid],
                Duration::from_secs(10),
                false,
            );
            let dump = self.hw.run_cmd(
                &["/usr/bin/iw", "dev", &iface, "scan", "dump"],
                Duration::from_secs(5),
                true,
            );
            if !dump.success {
                return false;
            }
            let has_high = iw_scan_bss(&dump.stdout, &ssid)
                .into_iter()
                .any(|b| b.frequency.is_some_and(|f| f >= 5000));
            if !has_high {
                return false;
            }
            let up = self.hw.run_cmd(
                &["/usr/bin/nmcli", "connection", "up", "uuid", &uuid],
                Duration::from_secs(15),
                false,
            );
            up.success
        })();
        self.lock().high_band_pending = false;
        ok
    }
}

async fn high_band_monitor(op: Op, worker: Worker) -> Result<(), Error> {
    let mut resume = ResumeWatch::new(&op.env.clock);
    let mut last_reselect: Option<Duration> = None;
    let mut attempts: u32 = 0;
    loop {
        let w = worker.clone();
        let enabled = op
            .blocking(move |op| Ok(w.high_band_discovery_enabled(&op.env)))
            .await
            .unwrap_or(false);
        if !enabled {
            return Ok(());
        }
        let woke = resume.resumed();
        if woke {
            attempts = 0;
        }
        let w = worker.clone();
        let backend = op
            .blocking(move |op| Ok(w.current_backend(&op.env.root)))
            .await
            .ok()
            .flatten();
        if backend.as_deref() != Some("iwd") {
            op.sleep(HIGH_BAND_MONITOR_INTERVAL).await?;
            continue;
        }
        let w = worker.clone();
        let freq = op
            .blocking(move |_| Ok(w.link_frequency(None)))
            .await
            .ok()
            .flatten();
        if freq.is_some_and(|f| f >= 5000) {
            attempts = 0;
        }
        let now = op.env.clock.now();
        let cooldown_ok =
            last_reselect.is_none_or(|t| now.saturating_sub(t) >= HIGH_BAND_IDLE_INTERVAL);
        if freq.is_some_and(|f| f < 5000) && attempts < 3 && (woke || cooldown_ok) {
            last_reselect = Some(now);
            attempts += 1;
            let w = worker.clone();
            let _ = op
                .blocking(move |op| Ok(w.attempt_high_band_reselect(&op.env)))
                .await;
        }
        let wait = if freq.is_some_and(|f| f >= 5000) {
            HIGH_BAND_IDLE_INTERVAL
        } else {
            HIGH_BAND_MONITOR_INTERVAL
        };
        op.sleep(wait).await?;
    }
}

/// Wi-Fi band policy module.
pub struct Wifi {
    inner: Arc<Mutex<Inner>>,
    gate: Arc<Mutex<()>>,
    hw: Arc<dyn WifiHw>,
    monitor: RefCell<Option<Monitor>>,
}

impl Wifi {
    /// Create the module.
    pub fn new(_env: &Env) -> Self {
        Self::with_hw(Arc::new(RealHw))
    }

    fn with_hw(hw: Arc<dyn WifiHw>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new())),
            gate: Arc::new(Mutex::new(())),
            hw,
            monitor: RefCell::new(None),
        }
    }

    fn worker(&self) -> Worker {
        Worker {
            inner: self.inner.clone(),
            gate: self.gate.clone(),
            hw: self.hw.clone(),
        }
    }

    fn ensure_monitor(&self, op: &Op) {
        if !self.worker().lock().high_band_ready {
            return;
        }
        if self.monitor.borrow().is_none() {
            let w = self.worker();
            let handle = op.monitor(move |op| high_band_monitor(op, w));
            *self.monitor.borrow_mut() = Some(handle);
        }
    }

    async fn stop_monitor(&self) {
        let m = self.monitor.borrow_mut().take();
        if let Some(handle) = m {
            handle.stop().await;
        }
        self.worker().lock().high_band_pending = false;
    }
}

impl Module for Wifi {
    fn applicable<'a>(&'a self, _env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        let w = self.worker();
        w.lock().console = device.console;
        Box::pin(async move { Ok(true) })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let w = worker.clone();
            let enable_mon = op
                .blocking(move |op| {
                    let _flock = w.hw.acquire_lock(&op.env.root, false)?;
                    if !w.recover_journal(&op.env)? {
                        return Err(wifi_err("Unresolved WiFi recovery state remains on disk."));
                    }
                    let mut settings = w.load_settings(&op.env)?;
                    let (family, label) = family_for_console(w.lock().console);
                    let driver = w.live_driver(&op.env.root, None);
                    settings.insert("driver".into(), json!(driver));
                    settings.insert("device_family".into(), json!(family));
                    settings.insert("device_label".into(), json!(label));
                    w.save_settings_fields(&op.env, &settings)?;
                    w.lock().high_band_ready = true;
                    Ok(w.high_band_discovery_enabled(&op.env))
                })
                .await?;
            if enable_mon {
                self.ensure_monitor(&op);
            }
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        let worker = self.worker();
        Box::pin(async move {
            match rpc {
                "wifi_get_status" => {
                    let res = op
                        .blocking(move |op| worker.get_status_sync(&op.env))
                        .await?;
                    Ok(d2_answer(res))
                }
                "wifi_set_band_policy" => {
                    let mode = args
                        .first()
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let allow = args.get(1).and_then(Value::as_bool).unwrap_or(false);
                    self.stop_monitor().await;
                    let w = worker.clone();
                    let res = op
                        .blocking(move |op| w.set_band_policy_sync(&op.env, &mode, allow))
                        .await;
                    // WIFI 4: always restart the monitor if Prefer (five_six_no_24) is still active,
                    // even after a failed/refused change or withdraw!
                    let w2 = worker.clone();
                    if op
                        .blocking(move |op| Ok(w2.high_band_discovery_enabled(&op.env)))
                        .await
                        .unwrap_or(false)
                    {
                        self.ensure_monitor(&op);
                    }
                    Ok(d2_answer(res?))
                }
                "wifi_rescan_and_reconnect" => {
                    let target = args
                        .first()
                        .and_then(Value::as_str)
                        .unwrap_or("high")
                        .to_owned();
                    let res = op
                        .blocking(move |op| worker.rescan_and_reconnect_sync(&op.env, &target))
                        .await?;
                    Ok(d2_answer(res))
                }
                _ => Err(Error::refusal(format!("Unknown wifi call: {rpc}"))),
            }
        })
    }

    fn unload(&self, _op: Op) -> Fut<'_, ()> {
        let w = self.worker();
        Box::pin(async move {
            w.lock().high_band_ready = false;
            self.stop_monitor().await;
            Ok(())
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            let reply = self
                .call(
                    op,
                    "wifi_set_band_policy",
                    vec![json!(BAND_POLICY_OFF), json!(false)],
                )
                .await?;
            crate::core::require_ok(&reply)
        })
    }

    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        self.uninstall(op)
    }

    fn resume(&self, op: Op) -> Fut<'_, Map<String, Value>> {
        let worker = self.worker();
        Box::pin(async move {
            let policy = op
                .blocking(move |op| {
                    let s = worker.load_settings(&op.env)?;
                    Ok(s.get("band_policy")
                        .and_then(Value::as_str)
                        .unwrap_or(BAND_POLICY_OFF)
                        .to_owned())
                })
                .await?;
            let mut out = Map::new();
            out.insert("band_policy".into(), json!(policy));
            Ok(out)
        })
    }

    /// WIFI 1: if restoring the saved band policy fails (e.g. backend changed while disabled),
    /// log a warning and leave policy on `off` instead of blocking the WiFi module from enabling.
    fn restore(&self, op: Op, resume: Map<String, Value>) -> Fut<'_, ()> {
        Box::pin(async move {
            if let Some(policy) = resume.get("band_policy").and_then(Value::as_str)
                && is_band_policy(policy)
                && policy != BAND_POLICY_OFF
            {
                let reply = self
                    .call(
                        op.clone(),
                        "wifi_set_band_policy",
                        vec![json!(policy), json!(false)],
                    )
                    .await;
                let failed = match &reply {
                    Ok(v) => v.get("ok") != Some(&Value::Bool(true)),
                    Err(_) => true,
                };
                if failed {
                    op.env
                        .diag
                        .event("wifi", "restore_policy_deferred")
                        .warning()
                        .with(Key::Reason, "policy_unavailable")
                        .log();
                }
            }
            Ok(())
        })
    }
}

fn is_trusted_guard_path(path: &Path) -> bool {
    if path != Path::new(BAND_POLICY_JOURNAL_FILE) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(pmeta) = std::fs::symlink_metadata(parent) else {
        return false;
    };
    if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if pmeta.uid() != 0 || (pmeta.mode() & 0o022) != 0 {
            return false;
        }
        if let Ok(fmeta) = std::fs::symlink_metadata(path)
            && (fmeta.file_type().is_symlink()
                || !fmeta.is_file()
                || fmeta.uid() != 0
                || (fmeta.mode() & 0o022) != 0)
        {
            return false;
        }
    }
    true
}

/// The process that undoes a band change when the plugin dies during it (`wifi-guard --rollback-band-policy <path>`).
pub fn guard(args: &[String]) -> i32 {
    if args.len() != 2 || args[0] != "--rollback-band-policy" {
        return 2;
    }
    let raw_path = Path::new(&args[1]);
    if raw_path != Path::new(BAND_POLICY_JOURNAL_FILE) {
        return 2;
    }
    if !raw_path.exists() {
        return 0;
    }
    if !is_trusted_guard_path(raw_path) {
        return 2;
    }
    let root = Root::system();
    let hw: Arc<dyn WifiHw> = Arc::new(RealHw);
    let worker = Worker {
        inner: Arc::new(Mutex::new(Inner::new())),
        gate: Arc::new(Mutex::new(())),
        hw: hw.clone(),
    };
    let Ok(_flock) = hw.acquire_lock(&root, false) else {
        return 1;
    };
    let Some(mut journal) = worker.load_journal(&root, BAND_POLICY_JOURNAL_FILE) else {
        return 0;
    };
    if journal.get("schema") != Some(&json!(1)) {
        return 2;
    }
    let phase = journal.get("phase").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        phase,
        "pending" | "applying" | "rolling_back" | "rollback_failed"
    ) {
        return 0;
    }
    let (ok, _) = worker.restore_transaction(
        &root,
        None,
        &mut journal,
        "automatic watchdog timeout",
        BAND_POLICY_JOURNAL_FILE,
    );
    if ok { 0 } else { 1 }
}
