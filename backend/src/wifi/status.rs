// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The saved policy, whether the system still has what it wrote, and the status for the panel.

use std::time::Duration;

use dk::{Error, Map, Value, json};

use super::family_for_console;
use super::hw::Net;
use super::is_supported_family;
use super::parse::{
    BAND_POLICY_HIGH_ONLY, BAND_POLICY_OFF, BAND_POLICY_SIX_ONLY, BAND_POLICY_STRICT_HIGH,
    IWD_BAND_CHANGED_OUTSIDE, IwdSnapshot, NM_BAND_CHANGED_OUTSIDE, is_iwd_policy,
    iw_channel_label, iw_link_fields, iw_link_ssid, parse_mhz,
};
use super::transaction::{
    BAND, Object, applied_iwd, flag, object, recovery_issues, retryable, set, text, unix_now,
};
use crate::core::store::Store;
use crate::diag::shown;

impl Net {
    fn store(&self) -> Result<Store, Error> {
        let mut memory = self.memory();
        let opened = memory.store.take().filter(|store| store.lost().is_none());
        let store =
            opened.unwrap_or_else(|| Store::open(&self.diag, &self.settings, "wifi_settings"));
        memory.store = Some(store.clone());
        match store.lost() {
            Some(reason) => Err(Error::refusal(format!(
                "WiFi settings recovery failed; the original network ownership cannot be determined. \
                 Existing network settings were left untouched. {reason}"
            ))),
            None => Ok(store),
        }
    }

    /// The module's settings with the defaults in place of what is missing; nothing else is in them.
    pub(super) fn load_settings(&self) -> Result<Object, Error> {
        let saved = self.store()?.all()?;
        let mut settings = Object::new();
        set(
            &mut settings,
            json!({
                "driver": "unknown",
                "device_family": "unknown",
                "device_label": "Unknown Device",
                "band_policy": BAND_POLICY_OFF,
                "band_policy_state": {},
                "last_applied": 0,
            }),
        );
        for (key, value) in &mut settings {
            let found = saved
                .get(key)
                .filter(|found| std::mem::discriminant(*found) == std::mem::discriminant(&*value));
            if let Some(found) = found {
                *value = found.clone();
            }
        }
        Ok(settings)
    }

    /// Save these fields of the policy; the others stay as they are now.
    pub(super) fn save_settings(&self, fields: &Object) -> Result<(), Error> {
        let store = self.store()?;
        for (key, value) in fields {
            store.set(key, value.clone())?;
        }
        store.set("last_applied", unix_now().as_secs())?;
        store.commit()
    }

    /// At the start: this console, its Wi-Fi card, and no field of an older version. A card that does not answer yet
    /// does not replace the one known.
    pub(super) fn save_device(&self) -> Result<Object, Error> {
        let mut settings = self.load_settings()?;
        let driver = self.live_driver(self.wifi_interface().as_deref());
        let (family, label) = family_for_console(self.memory().console);
        if driver != "unknown" {
            settings.insert("driver".into(), json!(driver));
        }
        set(
            &mut settings,
            json!({"device_family": family, "device_label": label}),
        );
        let store = self.store()?;
        if store.all()? != settings {
            store.replace(settings.clone())?;
        }
        Ok(settings)
    }

    /// The card answered only after the start: from now on it is known.
    pub(super) fn refresh_driver(&self, settings: &mut Object, iface: Option<&str>) {
        let driver = self.live_driver(iface);
        if driver == "unknown" || text(settings, "driver") == driver {
            return;
        }
        settings.insert("driver".into(), json!(driver));
        let saved = self.store().and_then(|store| {
            store.set("driver", driver)?;
            store.commit()
        });
        if let Err(error) = saved {
            self.event("driver_not_saved")
                .warning()
                .error(&error)
                .repeat()
                .log();
        }
    }

    /// Why the saved policy's values are not (all) the ones in place now; empty when they are. `allow_restored`: the
    /// values from before it are fine too, as after a system rollback or with the profile forgotten.
    pub(super) fn ownership_error(&self, settings: &Object, allow_restored: bool) -> &'static str {
        let mode = text(settings, "band_policy");
        if mode == BAND_POLICY_OFF {
            return "";
        }
        let state = object(settings, "band_policy_state");
        if text(&state, "mode") != mode {
            return "Band policy ownership data is incomplete.";
        }
        let original = object(&state, "original");
        if flag(&state, "owns_nm_band") {
            let uuid = text(&state, "connection_uuid");
            let now = self.nmcli_get(uuid, BAND);
            let restored = allow_restored
                && match &now {
                    Ok(now) => now == text(&original, "nm_band"),
                    Err(_) => self.nm_profile_gone(uuid),
                };
            match now {
                _ if restored => {}
                Err(_) => return "The managed WiFi profile cannot be read.",
                Ok(now) if now != text(&object(&state, "applied"), "nm_band") => {
                    return NM_BAND_CHANGED_OUTSIDE;
                }
                Ok(_) => {}
            }
        }
        if flag(&state, "owns_iwd") {
            let now = self.iwd_snapshot();
            let before = original
                .get("iwd")
                .filter(|iwd| iwd.get("modifier_present").is_some_and(Value::is_boolean))
                .map(IwdSnapshot::from_json);
            let restored = allow_restored && before.is_some_and(|before| now.matches(&before));
            if !restored && !now.matches(&applied_iwd(&state)) {
                return IWD_BAND_CHANGED_OUTSIDE;
            }
        }
        ""
    }

    /// Whether the monitor has a policy to serve: "Prefer", written by this module on a console it knows.
    pub(super) fn prefers_high_bands(settings: &Object) -> bool {
        let state = object(settings, "band_policy_state");
        is_supported_family(text(settings, "device_family"))
            && text(settings, "band_policy") == BAND_POLICY_HIGH_ONLY
            && text(&state, "mode") == BAND_POLICY_HIGH_ONLY
            && flag(&state, "owns_iwd")
    }

    pub(super) fn status(&self) -> Result<Value, Error> {
        let mut settings = self.load_settings()?;
        let iface = self.wifi_interface();
        self.refresh_driver(&mut settings, iface.as_deref());
        let (state, uuid) = self.connection_state(iface.as_deref());
        let mut live = Object::new();
        let mut drift = Object::new();
        set(
            &mut live,
            json!({"connection_state": state, "connection_uuid": uuid}),
        );

        let journal = self.load_journal();
        let issues = recovery_issues(journal.as_ref());
        if !issues.is_empty() {
            set(
                &mut live,
                json!({"recovery_required": true, "recovery_errors": issues}),
            );
            set(&mut drift, json!({"recovery": true}));
        }

        let backend = self.current_backend().unwrap_or_default();
        let policy = text(&settings, "band_policy").to_owned();
        let inactive = (is_iwd_policy(&policy) && backend != "iwd")
            || (policy == BAND_POLICY_SIX_ONLY && backend != "wpa_supplicant");
        let ownership = self.ownership_error(&settings, false);
        let restorable = match &journal {
            None => policy != BAND_POLICY_OFF,
            Some(journal) => text(journal, "phase") == "rollback_failed" && retryable(journal),
        };
        let restorable = restorable
            && !backend.is_empty()
            && is_supported_family(text(&settings, "device_family"))
            && text(&settings, "driver") == "mt7921e"
            && (ownership.is_empty() || self.ownership_error(&settings, true).is_empty());
        let pending = backend == "iwd" && self.memory().discovering;
        set(
            &mut live,
            json!({
                "wifi_backend": backend,
                "saved_policy_inactive": inactive,
                "band_policy": if inactive { BAND_POLICY_OFF } else { policy.as_str() },
                "six_ghz_only_supported": backend == "wpa_supplicant" && self.nm_supports_six_ghz(),
                "high_band_discovery_pending": pending,
                "band_policy_restore_available": restorable,
            }),
        );
        // also without a connection: "Only 5/6 GHz" may be why there is none, and it has to be possible to turn it off
        if !ownership.is_empty() {
            set(&mut drift, json!({"band_policy": true}));
            set(&mut live, json!({"band_policy_error": ownership}));
        }

        let mut connected = state == "connected";
        if let Some(iface) = iface.as_deref().filter(|_| connected) {
            connected = self.link_status(iface, &uuid, &mut live);
            if connected && backend == "iwd" && policy == BAND_POLICY_STRICT_HIGH {
                let frequency = parse_mhz(text(&live, "frequency"));
                if frequency.is_some_and(|f| (2400..2500).contains(&f)) {
                    set(&mut drift, json!({"band_policy": true}));
                    live.entry("band_policy_error").or_insert_with(|| {
                        json!("Only 5/6 GHz is selected, but the live WiFi link uses 2.4 GHz.")
                    });
                }
            }
        }
        Ok(
            json!({"success": true, "connected": connected, "settings": settings, "live": live,
            "drift": drift}),
        )
    }

    /// The radio link's own values; `false` when there is no link, whatever NetworkManager says during a switch.
    fn link_status(&self, iface: &str, uuid: &str, live: &mut Map<String, Value>) -> bool {
        let seconds = Duration::from_secs(2);
        let link = self.run_raw(&["/usr/bin/iw", "dev", iface, "link"], seconds);
        let fields = iw_link_fields(&link.stdout);
        let linked = link.success && fields.contains_key("frequency");
        if !linked || self.connected_uuid(Some(iface)).as_deref() != Some(uuid) {
            set(live, json!({"connection_state": "unknown"}));
            return false;
        }
        if let Some(ssid) = iw_link_ssid(&link.stdout) {
            set(live, json!({"ssid": ssid}));
        }
        for (key, value) in fields {
            live.insert(key, json!(value));
        }
        let info = self.run(&["/usr/bin/iw", "dev", iface, "info"], 2);
        if let Some(channel) = iw_channel_label(&info.stdout) {
            set(live, json!({"channel": channel}));
        }
        true
    }
}

/// The answer to what nobody expected, which the caller has logged.
pub(super) fn unexpected(error: &Error) -> Value {
    json!({"success": false, "error": "unexpected", "message": shown(error)})
}
