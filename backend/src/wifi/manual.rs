// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The one-time reconnection to 5 or 6 GHz the user asks for: the profile is tied to one access point that was just
//! seen, for as long as it takes to connect to it.

use std::ops::Range;
use std::time::Duration;

use dk::{Error, Value, json};

use super::hw::Net;
use super::link::ANY_BAND;
use super::parse::{BAND_POLICY_HIGH_ONLY, BAND_POLICY_OFF, BssCandidate, normalize_bssid};
use super::refusal;
use super::scan::{HIGH_BANDS, SIX_GHZ};
use super::transaction::{ACTIVATION, BAND, BSSID, MANUAL, Object, object, set, text};
use crate::diag::{Key, shown};

/// What was found before the profile is touched.
struct Target {
    iface: String,
    uuid: String,
    band: Range<u32>,
    access_point: BssCandidate,
    frequency_before: Option<u32>,
}

fn refused(error: &str, message: &str, fields: Value) -> Result<Value, Error> {
    let mut extra = Object::new();
    set(&mut extra, fields);
    Ok(refusal(error, message, extra))
}

impl Net {
    /// `wifi_rescan_and_reconnect`, with the lock held.
    pub(super) fn rescan_and_reconnect(&self, target_band: &Value) -> Result<Value, Error> {
        let answer = self.reconnect_to_high_band(target_band)?;
        if answer.get("success") != Some(&json!(true)) && answer.get("rolled_back").is_none() {
            self.check()?; // a read cut short by a stop looks like a refusal
        }
        Ok(answer)
    }

    fn reconnect_to_high_band(&self, target_band: &Value) -> Result<Value, Error> {
        let six = match target_band.as_str() {
            Some("high") => false,
            Some("six") => true,
            _ => {
                return refused(
                    "invalid_target_band",
                    "Choose 5/6 GHz or 6 GHz for this connection attempt.",
                    json!({}),
                );
            }
        };
        let band = if six { SIX_GHZ } else { HIGH_BANDS };
        if self.recover().is_err() {
            return refused(
                "network_recovery_required",
                "A previous network operation still needs recovery.",
                json!({"recovery_state_preserved": true}),
            );
        }
        let settings = self.load_settings()?;
        let backend = self.current_backend().unwrap_or_default();
        let mode = text(&settings, "band_policy");
        if !matches!(
            (mode, backend),
            (BAND_POLICY_HIGH_ONLY, "iwd") | (BAND_POLICY_OFF, "wpa_supplicant")
        ) {
            return refused(
                "preference_disabled",
                "Use the iwd preference or Automatic WiFi with wpa_supplicant before reconnecting.",
                json!({}),
            );
        }
        if six && backend != "wpa_supplicant" {
            return refused(
                "preference_disabled",
                "Use Automatic WiFi with wpa_supplicant before reconnecting to 6 GHz.",
                json!({}),
            );
        }
        let ownership = self.ownership_error(&settings, false);
        if !ownership.is_empty() {
            let preserved = json!({"recovery_state_preserved": true});
            return refused("ownership_conflict", ownership, preserved);
        }
        let iface = self.wifi_interface();
        if !self.target_supported(iface.as_deref()) {
            return refused(
                "unsupported_device",
                "Manual high-band reconnect is enabled only on a Legion Go with the MediaTek MT7922 driver.",
                json!({}),
            );
        }
        if !self.service_active(backend) {
            return refused(
                "backend_inactive",
                "The selected WiFi backend is not active.",
                json!({}),
            );
        }
        let uuid = self.connected_uuid(iface.as_deref());
        let Some((iface, uuid)) = iface.zip(uuid) else {
            return refused("no_wifi", "Connect to WiFi first, then retry.", json!({}));
        };
        let before = self.link_frequency(Some(&iface));
        let unchanged = |found: bool, message: &str| {
            Ok(json!({
                "success": true,
                "reconnected": false,
                "better_band_found": found,
                "frequency_before": before,
                "frequency": before,
                "message": message,
            }))
        };
        if before.is_some_and(|frequency| band.contains(&frequency)) {
            return unchanged(true, "WiFi is already connected on the requested band.");
        }
        if backend == "iwd" {
            let conflict = self.iwd_profile_conflict(&uuid, false);
            if !conflict.is_empty() {
                return refused("ambiguous_iwd_profiles", &conflict, json!({}));
            }
        }
        match self.nmcli_get(&uuid, BSSID) {
            Ok(bssid) if bssid.is_empty() => {}
            Ok(_) => {
                return refused(
                    "external_bssid_configuration",
                    "The WiFi profile already has a fixed BSSID. Companion did not replace that setting.",
                    json!({}),
                );
            }
            Err(reason) => {
                return refused(
                    "profile_read_failed",
                    "The saved WiFi profile could not be read.",
                    json!({"detail": reason}),
                );
            }
        }
        let free = |field: &str| self.nmcli_get(&uuid, field).is_ok_and(|v| v.is_empty());
        if !free(BAND) {
            return refused(
                "external_band_configuration",
                "Clear the saved profile band restriction before a one-time reconnect.",
                json!({}),
            );
        }
        let Some(found) = self.high_band_candidates(&iface, &uuid, band.start) else {
            return refused(
                "scan_failed",
                "The WiFi scan did not complete; the connection was not changed.",
                json!({"reconnected": false, "frequency_before": before}),
            );
        };
        let Some(access_point) = found.into_iter().next() else {
            return unchanged(
                false,
                "No access point on the requested band was found for this network.",
            );
        };
        if self.connected_uuid(Some(&iface)).as_ref() != Some(&uuid) {
            return refused(
                "connection_changed",
                "The active WiFi connection changed while scanning.",
                json!({}),
            );
        }
        if !free(BSSID) || !free(BAND) {
            return refused(
                "profile_changed",
                "The WiFi profile changed while scanning; its settings were preserved.",
                json!({}),
            );
        }
        self.check()?;
        let target = Target {
            iface,
            uuid,
            band,
            access_point,
            frequency_before: before,
        };
        self.connect_to(&settings, &target)
    }

    fn connect_to(&self, settings: &Object, target: &Target) -> Result<Value, Error> {
        let net = self.changing();
        let mode = text(settings, "band_policy");
        let (uuid, bssid) = (&target.uuid, &target.access_point.bssid);
        let mut journal = net.new_journal(
            MANUAL,
            json!({
                "settings_before": {
                    "band_policy": mode,
                    "band_policy_state": object(settings, "band_policy_state"),
                },
                "mode_before": mode,
                "mode_target": mode,
                "profile_before": {"uuid": uuid, "band": "", "bssid": "", "was_active": true},
                "active_uuid_before": uuid,
                "iwd_before": self.iwd_snapshot().to_json(),
                "rollback_reconnect_required": true,
                "rollback_reconnect_uuid": uuid,
                "mutations": {
                    "nm_bssid": {"planned": true, "expected": bssid, "applied": false},
                },
            }),
        );
        if let Some(refused) = net.arm(&mut journal, Object::new())? {
            return Ok(refused);
        }
        // the profile is tied to one access point from here on: a stop does not leave it so
        let net = net.finishing();
        let error = match net.connect_once(&mut journal, target) {
            Ok(frequency) => {
                return Ok(json!({
                    "success": true,
                    "reconnected": true,
                    "better_band_found": true,
                    "attempts": 1,
                    "frequency_before": target.frequency_before,
                    "frequency": frequency,
                    "selected_frequency": target.access_point.frequency,
                    "temporary_bssid_cleared": true,
                    "message": "Reconnected on 5/6 GHz; the temporary AP selection was cleared.",
                }));
            }
            Err(error) => error,
        };
        self.event("manual_reconnect_failed")
            .failure()
            .with(Key::Stage, "apply")
            .error(&error)
            .log();
        let reason = shown(&error);
        let conflicts = net.roll_back(&mut journal, &reason);
        let detail = match conflicts.is_empty() {
            true => "The original WiFi profile was restored.".to_owned(),
            false => format!(
                "Automatic recovery requires attention: {}",
                conflicts.join("; ")
            ),
        };
        Ok(json!({
            "success": false,
            "error": "manual_reconnect_failed",
            "message": reason,
            "detail": detail,
            "rolled_back": conflicts.is_empty(),
            "rollback_conflicts": conflicts,
            "connection_recovered": net.profile_is_active(uuid, None),
            "frequency_before": target.frequency_before,
            "frequency": net.link_frequency(None),
            "attempts": 1,
        }))
    }

    fn connect_once(&self, journal: &mut Object, target: &Target) -> Result<u32, Error> {
        let Target { iface, uuid, .. } = target;
        let chosen = &target.access_point.bssid;
        self.mutate(journal, "nm_bssid", json!({"expected": chosen}), || {
            self.set_profile_field(
                uuid,
                BSSID,
                chosen,
                "NetworkManager rejected the temporary access-point selection",
                "The temporary access-point selection could not be verified",
            )
        })?;
        self.reconnect(uuid, true, ACTIVATION, Some(iface), false)?;
        let there = |frequency: Option<u32>| {
            let frequency = frequency.filter(|f| target.band.contains(f))?;
            let same = self.profile_is_active(uuid, Some(iface))
                && self.link_bssid(Some(iface)) == *chosen;
            same.then_some(frequency)
        };
        let (limit, step) = (Duration::from_secs(8), Duration::from_millis(250));
        if there(self.wait_for_frequency(uuid, limit, &ANY_BAND, step)?).is_none() {
            return Err(Error::refusal(
                "The selected 5/6 GHz access point did not become the active link",
            ));
        }

        // The choice is cleared while the link stays up: later connections may roam and fall back to 2.4 GHz.
        let pinned = self.nmcli_get(uuid, BSSID);
        if !pinned.is_ok_and(|now| normalize_bssid(&now) == *chosen) {
            return Err(Error::refusal(
                "The temporary selection was changed outside Companion",
            ));
        }
        self.set_profile_field(
            uuid,
            BSSID,
            "",
            "The temporary access-point selection could not be cleared",
            "The saved WiFi profile still contains the temporary BSSID",
        )?;
        let Some(frequency) = there(self.link_frequency(Some(iface))) else {
            return Err(Error::refusal(
                "The selected radio link changed while clearing the temporary selection",
            ));
        };
        self.commit(journal, Some(frequency), None)?;
        Ok(frequency)
    }
}
