// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What NetworkManager, the radio and iwd say now, and bringing a saved network back.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::time::Duration;

use dk::{Error, Map, Value};

use super::family_for_console;
use super::hw::{CmdResult, Net};
use super::parse::{
    BAZZITE_IWD_CONF, MAX_SAVED_PROFILES, NM_DEFAULT_CONF, PROFILE_QUERY_BATCH, WIFI_BACKEND_CONF,
    decode_escaped_ssid, is_valid_iface, is_valid_uuid, iw_link_bssid, iw_link_fields, parse_mhz,
    parse_version,
};

const NMCLI: &str = "/usr/bin/nmcli";
/// How often a wait looks again.
const LOOK: Duration = Duration::from_millis(250);
/// After an iwd restart a DFS access point can appear only seconds after the card: iwd's own connecting comes first.
const AUTOCONNECT: Duration = Duration::from_secs(8);
/// A quick failure does not mean iwd has seen the access point: asking again at once would race its scan.
const BETWEEN_TRIES: Duration = Duration::from_secs(3);
/// Any link will do.
pub(super) const ANY_BAND: Range<u32> = 0..u32::MAX;

/// Whether this is an object of iwd's own, safe to pass on.
pub(super) fn is_iwd_path(path: &str) -> bool {
    path.strip_prefix("/net/connman/iwd/").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
    })
}

/// A property of an object iwd listed.
pub(super) fn iwd_property<'a>(object: &'a Value, interface: &str, name: &str) -> &'a Value {
    &object[interface][name]["data"]
}

/// The one iwd station on `iface`.
pub(super) fn iwd_station<'a>(objects: &'a Map<String, Value>, iface: &str) -> Option<&'a str> {
    let mut stations = objects.iter().filter(|(path, object)| {
        iwd_property(object, "net.connman.iwd.Device", "Name").as_str() == Some(iface)
            && object.get("net.connman.iwd.Station").is_some()
            && is_iwd_path(path)
    });
    let (path, _) = stations.next()?;
    stations.next().is_none().then_some(path.as_str())
}

/// The one network `ssid` in reach of `station` that iwd has a password for.
fn iwd_known_network<'a>(
    objects: &'a Map<String, Value>,
    station: &str,
    ssid: &str,
) -> Option<&'a str> {
    const NETWORK: &str = "net.connman.iwd.Network";
    let mut networks = objects.iter().filter(|(path, object)| {
        iwd_property(object, NETWORK, "Name").as_str() == Some(ssid)
            && iwd_property(object, NETWORK, "Device").as_str() == Some(station)
            && iwd_property(object, NETWORK, "KnownNetwork")
                .as_str()
                .is_some_and(|known| !matches!(known, "" | "/"))
            && is_iwd_path(path)
    });
    let (path, _) = networks.next()?;
    networks.next().is_none().then_some(path.as_str())
}

fn failed(text: impl Into<String>) -> Error {
    Error::refusal(text)
}

impl Net {
    pub(super) fn wifi_interface(&self) -> Option<String> {
        let listed = self.run(&[NMCLI, "-t", "-f", "DEVICE,TYPE", "dev", "status"], 5);
        if !listed.success {
            return None;
        }
        let mut devices = listed.stdout.lines().filter_map(|l| l.rsplit_once(':'));
        let (device, _) = devices.find(|(name, kind)| *kind == "wifi" && is_valid_iface(name))?;
        Some(device.to_owned())
    }

    /// The card's driver now; "unknown" while there is no card.
    pub(super) fn live_driver(&self, iface: Option<&str>) -> String {
        match iface {
            Some(iface) => self.runner.driver(&self.root, iface),
            None => "unknown".into(),
        }
    }

    /// Band changes are for a Legion Go with the MediaTek MT7922.
    pub(super) fn target_supported(&self, iface: Option<&str>) -> bool {
        let (family, _) = family_for_console(self.memory().console);
        super::is_supported_family(family) && self.live_driver(iface) == "mt7921e"
    }

    pub(super) fn service_active(&self, name: &str) -> bool {
        self.run(&["/usr/bin/systemctl", "is-active", name], 3)
            .stdout
            == "active"
    }

    /// Which program NetworkManager uses for Wi-Fi: "iwd", "wpa_supplicant" or unknown.
    pub(super) fn current_backend(&self) -> Option<&'static str> {
        let known = |value: &str| match value.trim() {
            "iwd" => Some("iwd"),
            "wpa_supplicant" => Some("wpa_supplicant"),
            _ => None,
        };
        let effective = self.run(&["/usr/bin/NetworkManager", "--print-config"], 3);
        if effective.success {
            let mut section = "";
            for line in effective.stdout.lines().map(str::trim) {
                if line.starts_with('[') {
                    section = line;
                } else if section == "[device]"
                    && let Some(value) = line.strip_prefix("wifi.backend=")
                {
                    return known(value);
                }
            }
        } else {
            for path in [BAZZITE_IWD_CONF, WIFI_BACKEND_CONF, NM_DEFAULT_CONF] {
                let text = std::fs::read_to_string(self.root.path(path)).unwrap_or_default();
                let mut lines = text.lines().filter_map(|l| l.trim().split_once('='));
                let found =
                    lines.find_map(|(key, v)| known(v).filter(|_| key.starts_with("wifi.backend")));
                if found.is_some() {
                    return found;
                }
            }
        }
        // without a setting, two running programs leave it open
        match (
            self.service_active("iwd"),
            self.service_active("wpa_supplicant"),
        ) {
            (true, false) => Some("iwd"),
            (false, true) => Some("wpa_supplicant"),
            _ => None,
        }
    }

    /// NetworkManager knows a profile's 6 GHz band from 1.58 on. Remembered once it was read.
    pub(super) fn nm_supports_six_ghz(&self) -> bool {
        if let Some(known) = self.memory().six_ghz_supported {
            return known;
        }
        let version = parse_version(&self.run(&[NMCLI, "--version"], 3).stdout);
        let supported = version.map(|v| v >= (1, 58, 0));
        self.memory().six_ghz_supported = supported;
        supported.unwrap_or(false)
    }

    /// A field of a saved profile; `Err` with nmcli's text when it cannot be read.
    pub(super) fn nmcli_get(&self, uuid: &str, key: &str) -> Result<String, String> {
        let read = self.run(&[NMCLI, "-g", key, "con", "show", "uuid", uuid], 4);
        match (read.success, read.stdout.as_str()) {
            (false, _) => Err(read.stderr),
            (true, "--") => Ok(String::new()),
            (true, _) => Ok(read.stdout),
        }
    }

    pub(super) fn nmcli_modify(&self, uuid: &str, key: &str, value: &str) -> CmdResult {
        self.run(&[NMCLI, "con", "mod", "uuid", uuid, key, value], 8)
    }

    /// The card's state ("connected", "connecting", "disconnected", "unknown") and the profile on it.
    pub(super) fn connection_state(&self, iface: Option<&str>) -> (&'static str, String) {
        const UNKNOWN: (&str, String) = ("unknown", String::new());
        let Some(iface) = iface else {
            return UNKNOWN;
        };
        let fields = "GENERAL.STATE,GENERAL.CON-UUID";
        let cmd = [NMCLI, "-g", fields, "device", "show", iface];
        // as it is: a disconnected card's second line is empty
        let shown = self.run_raw(&cmd, Duration::from_secs(2));
        let lines: Vec<&str> = shown.stdout.lines().map(str::trim).collect();
        let (true, [state, uuid]) = (shown.success, lines.as_slice()) else {
            return UNKNOWN;
        };
        let Some(code) = state.split_whitespace().next().and_then(|s| s.parse().ok()) else {
            return UNKNOWN;
        };
        let uuid = match is_valid_uuid(uuid) {
            true => (*uuid).to_owned(),
            false => String::new(),
        };
        let name = match code {
            100 if !uuid.is_empty() => "connected",
            40..=90 => "connecting",
            _ => "disconnected",
        };
        (name, uuid)
    }

    /// The profile on the card, also while it is still connecting.
    pub(super) fn active_uuid(&self, iface: Option<&str>) -> Option<String> {
        let found = iface.map(str::to_owned).or_else(|| self.wifi_interface());
        let (_, uuid) = self.connection_state(found.as_deref());
        Some(uuid).filter(|uuid| !uuid.is_empty())
    }

    /// The profile the card is connected with.
    pub(super) fn connected_uuid(&self, iface: Option<&str>) -> Option<String> {
        let found = iface.map(str::to_owned).or_else(|| self.wifi_interface());
        let (state, uuid) = self.connection_state(found.as_deref());
        (state == "connected").then_some(uuid)
    }

    pub(super) fn profile_is_active(&self, uuid: &str, iface: Option<&str>) -> bool {
        !uuid.is_empty() && self.connected_uuid(iface).as_deref() == Some(uuid)
    }

    /// Whether a network works: connected, with a radio link.
    pub(super) fn online(&self) -> bool {
        self.connected_uuid(None).is_some() && self.link_frequency(None).is_some()
    }

    fn iw_link(&self, iface: Option<&str>) -> String {
        let Some(iface) = iface.map(str::to_owned).or_else(|| self.wifi_interface()) else {
            return String::new();
        };
        self.run(&["/usr/bin/iw", "dev", &iface, "link"], 3).stdout
    }

    pub(super) fn link_frequency(&self, iface: Option<&str>) -> Option<u32> {
        let fields = iw_link_fields(&self.iw_link(iface));
        fields.get("frequency").and_then(|f| parse_mhz(f))
    }

    pub(super) fn link_bssid(&self, iface: Option<&str>) -> String {
        iw_link_bssid(&self.iw_link(iface))
    }

    /// The exact name of a saved network.
    pub(super) fn profile_ssid(&self, uuid: &str) -> Option<String> {
        // the fields around it keep spaces at its ends from being trimmed
        let fields = "connection.uuid,802-11-wireless.ssid,802-11-wireless.hidden";
        let read = self.run(&[NMCLI, "-g", fields, "con", "show", "uuid", uuid], 3);
        // a name may hold any other line separator of Unicode: only LF ends a field
        let lines: Vec<&str> = read.stdout.split('\n').collect();
        let (true, [found, ssid, "yes" | "no"]) = (read.success, lines.as_slice()) else {
            return None;
        };
        let ssid = decode_escaped_ssid(ssid)?;
        (*found == uuid && !ssid.contains(['\r', '\n'])).then_some(ssid)
    }

    /// Whether the user has forgotten this network.
    pub(super) fn nm_profile_gone(&self, uuid: &str) -> bool {
        let listed = self.run(&[NMCLI, "-t", "-f", "UUID", "con", "show"], 5);
        !uuid.is_empty()
            && listed.success
            && !listed.stdout.split_whitespace().any(|found| found == uuid)
    }

    /// Why restarting iwd or cycling `uuid` on it is not safe; empty when it is. iwd keeps one network per name and
    /// security, while NetworkManager may hold several profiles with different passwords for it. Only an iwd restart
    /// rebuilds NetworkManager's link between the two, so only then may disabled duplicates be allowed, and only when
    /// `uuid` is the one that matches. Profiles are read 32 at a time, however many are saved.
    pub(super) fn iwd_profile_conflict(
        &self,
        uuid: &str,
        allow_disabled_duplicates: bool,
    ) -> String {
        let unavailable =
            "Saved WiFi profiles could not be verified before restarting iwd.".to_owned();
        let listed = self.run(
            &["/usr/bin/nmcli", "-t", "-f", "UUID,TYPE", "con", "show"],
            4,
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
            let meta = self.run(&args, 6);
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

    pub(super) fn iwd_objects(&self, seconds: u64) -> Option<Map<String, Value>> {
        let res = self.run(
            &[
                "/usr/bin/busctl",
                "--json=short",
                "call",
                "net.connman.iwd",
                "/",
                "org.freedesktop.DBus.ObjectManager",
                "GetManagedObjects",
            ],
            seconds,
        );
        if !res.success {
            return None;
        }
        let parsed: Value = serde_json::from_str(&res.stdout).ok()?;
        parsed.get("data")?.get(0)?.as_object().cloned()
    }

    fn iwd_known_network_prefs(&self, ssid: &str) -> Option<(bool, bool)> {
        let objects = self.iwd_objects(4)?;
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
            // NetworkManager takes a network without this property as not hidden
            let hidden = match known.get("Hidden") {
                Some(hidden) => hidden.get("data").and_then(Value::as_bool)?,
                None => false,
            };
            matches.push((auto, hidden));
        }
        (matches.len() == 1).then(|| matches[0])
    }

    /// Ask iwd itself to join the profile's network. NetworkManager can refuse every activation of a profile on iwd
    /// (measured with an SAE profile on a WPA2/WPA3 network: "prepare -> failed", no reason) while iwd still joins it,
    /// and then takes that link over. Without this a rollback could not bring Wi-Fi back there.
    fn iwd_connect(&self, uuid: &str, iface: &str, limit: Duration) -> bool {
        let (Some(ssid), Some(objects)) = (self.profile_ssid(uuid), self.iwd_objects(2)) else {
            return false;
        };
        let network = iwd_station(&objects, iface)
            .and_then(|station| iwd_known_network(&objects, station, &ssid));
        let Some(network) = network else {
            return false;
        };
        let seconds = limit.as_secs().max(1);
        let timeout = format!("--timeout={seconds}");
        let joined = self.run(
            &[
                "/usr/bin/busctl",
                &timeout,
                "call",
                "net.connman.iwd",
                network,
                "net.connman.iwd.Network",
                "Connect",
            ],
            seconds + 2,
        );
        joined.success
    }

    /// The number of NetworkManager's state of the card.
    fn device_state(&self, iface: &str) -> Option<u32> {
        let cmd = [NMCLI, "-g", "GENERAL.STATE", "device", "show", iface];
        let shown = self.run(&cmd, 3);
        let code = shown.stdout.split_whitespace().next()?.parse().ok();
        code.filter(|_| shown.success)
    }

    /// Wait until `uuid` is connected and has a radio link, asking NetworkManager, and iwd when that refuses, if it
    /// does not come by itself. With `cycle` it is dropped first; without, an iwd restart has just dropped it.
    /// `activation` is the longest one attempt may take, `bound` the card it has to be. With `yields` another
    /// network that works will do, and is not dropped. `Err` holds why it did not.
    pub(super) fn reconnect(
        &self,
        uuid: &str,
        cycle: bool,
        activation: Duration,
        bound: Option<&str>,
        yields: bool,
    ) -> Result<(), Error> {
        let net = match cycle {
            true => self.finishing(),
            false => self.clone(),
        };
        let active = || net.profile_is_active(uuid, bound);
        let linked = || net.link_frequency(bound).is_some();
        if (!cycle && active() && linked()) || (yields && net.online()) {
            return Ok(());
        }
        let on_iwd = net.current_backend() == Some("iwd");
        if on_iwd {
            let conflict = net.iwd_profile_conflict(uuid, !cycle);
            if !conflict.is_empty() {
                return Err(failed(conflict));
            }
        }
        if cycle {
            let down = net.run(&[NMCLI, "con", "down", "uuid", uuid], 8);
            // it also fails for a profile that is not active, which is what it was to bring about
            if !down.success && active() {
                return Err(failed(down.stderr));
            }
        }
        let now = || net.clock.now();
        let started = now();
        let limit = activation.clamp(Duration::from_secs(15), Duration::from_secs(25));
        let deadline = started + limit;
        let mut next_try = match cycle {
            true => started,
            false => started + AUTOCONNECT,
        };
        let mut was_down = !cycle;
        let mut asked_iwd = false;
        let mut last: Option<CmdResult> = None;
        while now() < deadline {
            if active() {
                if was_down && linked() {
                    return Ok(());
                }
                net.wait(LOOK)?;
                continue;
            }
            if yields && net.online() {
                return Ok(());
            }
            was_down = true;
            // right after an iwd restart there is no card: an activation then would be tried on the loopback
            let iface = match now() >= next_try {
                true => bound.map(str::to_owned).or_else(|| net.wifi_interface()),
                false => None,
            };
            if let Some(iface) = iface {
                // disconnected, or connected elsewhere; anything between is an activation under way
                let ready = matches!(net.device_state(&iface), Some(30 | 100));
                // its error may come before iwd has connected by itself: keep time to see that
                let left = deadline.saturating_sub(now() + Duration::from_secs(3));
                if ready && !left.is_zero() {
                    let up = [NMCLI, "con", "up", "uuid", uuid, "ifname", &iface];
                    let up = net.run_raw(&up, activation.min(left));
                    next_try = now() + BETWEEN_TRIES;
                    if up.success && active() && net.link_frequency(Some(&iface)).is_some() {
                        return Ok(());
                    }
                    let refused = !up.success;
                    last = Some(up);
                    let left = deadline.saturating_sub(now() + Duration::from_secs(1));
                    // iwd would ignore a chosen access point; a rollback clears that choice first and may ask iwd
                    if on_iwd
                        && !asked_iwd
                        && refused
                        && !active()
                        && left >= Duration::from_secs(3)
                        && !net
                            .nmcli_get(uuid, "802-11-wireless.bssid")
                            .is_ok_and(|bssid| !bssid.is_empty())
                    {
                        asked_iwd = true;
                        if net.iwd_connect(uuid, &iface, left) {
                            // NetworkManager needs a moment to take the link over
                            next_try = now() + Duration::from_secs(5);
                        }
                    }
                }
            }
            net.wait(LOOK)?;
        }
        if active() && linked() {
            return Ok(());
        }
        Err(failed(match last {
            None => "WiFi device did not become ready before timeout.".to_owned(),
            Some(up) if up.success => {
                "The requested WiFi profile did not obtain a radio link before timeout.".to_owned()
            }
            Some(up) if up.stderr.is_empty() => "WiFi reconnect failed".to_owned(),
            Some(up) => up.stderr,
        }))
    }

    /// The frequency `uuid` is connected at once it is in `accepted`, else the last one seen before `limit`.
    pub(super) fn wait_for_frequency(
        &self,
        uuid: &str,
        limit: Duration,
        accepted: &Range<u32>,
        step: Duration,
    ) -> Result<Option<u32>, Error> {
        let deadline = self.clock.now() + limit;
        let mut last = None;
        while self.clock.now() < deadline {
            if self.profile_is_active(uuid, None) {
                last = self.link_frequency(None);
                if last.is_some_and(|frequency| accepted.contains(&frequency)) {
                    break;
                }
            }
            self.wait(step.min(deadline.saturating_sub(self.clock.now())))?;
        }
        Ok(last)
    }

    /// Reload iwd's configuration. Only a running iwd that NetworkManager uses: one that is off is never started.
    pub(super) fn restart_iwd(&self) -> Result<(), Error> {
        if self.current_backend() != Some("iwd") {
            return Err(failed("The WiFi backend changed; iwd was not restarted."));
        }
        if !self.service_active("iwd") {
            return Err(failed("iwd is inactive; Companion did not start it."));
        }
        let restarted = self.run(&["/usr/bin/systemctl", "try-restart", "iwd"], 15);
        if !restarted.success {
            return Err(failed(match restarted.stderr.is_empty() {
                true => "iwd restart failed".to_owned(),
                false => restarted.stderr,
            }));
        }
        if self.current_backend() != Some("iwd") {
            return Err(failed("The WiFi backend changed during iwd reload."));
        }
        if !self.service_active("iwd") {
            return Err(failed("iwd stopped during reload."));
        }
        Ok(())
    }
}
