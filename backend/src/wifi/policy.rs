// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Changing the band policy: every check first, then one journaled change that is verified or undone.
//!
//! "Only 6 GHz" is a band in the NetworkManager profile (wpa_supplicant only). "Prefer" and "Only 5/6 GHz" are iwd's
//! ranking of 2.4 GHz in `/etc/iwd/main.conf`, which takes an iwd restart.

use std::time::Duration;

use dk::{Error, Value, json};

use super::hw::Net;
use super::parse::{
    BAND_POLICY_HIGH_ONLY, BAND_POLICY_OFF, BAND_POLICY_SIX_ONLY, BAND_POLICY_STRICT_HIGH,
    BAND_PREFERENCE_2_4_MODIFIER, BAND_STRICT_2_4_MODIFIER, IWD_BAND_CHANGED_OUTSIDE, IwdSnapshot,
    NM_BAND_CHANGED_OUTSIDE, is_band_policy, is_iwd_policy,
};
use super::refusal;
use super::scan::{HIGH_BANDS, SIX_GHZ};
use super::transaction::{
    ACTIVATION, BAND, OWED, Object, applied_iwd, flag, object, set, text, unix_now,
};
use crate::core::work::STOPPED;
use crate::diag::{Key, shown};

/// The longest wait for the link to settle on the requested band.
const VERIFY: Duration = Duration::from_secs(24);

/// A transition that passed every check.
struct Change<'a> {
    mode: &'a str,
    current: &'a str,
    backend: &'a str,
    settings: &'a Object,
    active: Option<String>,
    /// The profile the policy is for; empty when only iwd's file matters.
    profile: String,
    band_now: String,
    iwd_now: IwdSnapshot,
    targets: Targets,
    /// The policy was iwd's and SteamOS is on wpa_supplicant: only the file is put back.
    resting_iwd: bool,
    /// A value changed outside is put back to the original.
    replaced_outside: bool,
}

/// What the profile's band and iwd's modifier are without a policy (as recorded before it) and with the new one, so
/// that policies replace each other instead of piling up.
pub(super) struct Targets {
    pub neutral_band: String,
    pub neutral_iwd: IwdSnapshot,
    pub band: String,
    pub iwd: IwdSnapshot,
}

pub(super) fn targets(
    current: &str,
    mode: &str,
    state: &Object,
    band_now: &str,
    iwd_now: &IwdSnapshot,
) -> Targets {
    let original = object(state, "original");
    let neutral_band = match current == BAND_POLICY_SIX_ONLY {
        true => text(&original, "nm_band").to_owned(),
        false => band_now.to_owned(),
    };
    let neutral_iwd = match is_iwd_policy(current) {
        true => IwdSnapshot::from_json(original.get("iwd").unwrap_or(&Value::Null)),
        false => iwd_now.clone(),
    };
    let strict = mode == BAND_POLICY_STRICT_HIGH;
    Targets {
        band: match mode == BAND_POLICY_SIX_ONLY {
            true => "6GHz".to_owned(),
            false => neutral_band.clone(),
        },
        iwd: match is_iwd_policy(mode) {
            true => IwdSnapshot {
                file_exists: true,
                rank_section_present: true,
                modifier_present: true,
                modifier_value: match strict {
                    true => BAND_STRICT_2_4_MODIFIER.to_owned(),
                    false => BAND_PREFERENCE_2_4_MODIFIER.to_owned(),
                },
                ..IwdSnapshot::default()
            },
            false => neutral_iwd.clone(),
        },
        neutral_band,
        neutral_iwd,
    }
}

/// The first reason that holds, or none.
fn first(reasons: &[(bool, &str)]) -> String {
    let found = reasons.iter().find(|(blocked, _)| *blocked);
    found.map(|(_, reason)| *reason).unwrap_or_default().into()
}

impl Net {
    /// Which policies this console, network and place allow now, each with the reason when it does not.
    pub(super) fn capabilities(&self, rescan: bool, six_only: bool) -> Result<Object, Error> {
        let iface = self.wifi_interface();
        let uuid = iface.as_deref().and_then(|i| self.active_uuid(Some(i)));
        let link = iface.as_deref().zip(uuid.as_deref());
        let backend = self.current_backend().unwrap_or_default();
        let supported = self.target_supported(iface.as_deref());
        let iwd_installed = self.run(&["/usr/lib/iwd/iwd", "--version"], 3).success
            || self.is_file("/usr/lib/systemd/system/iwd.service");
        let (five, six) = self.enabled_high_channels();
        let visible = self.visible_bands(link, rescan && supported, (&five, &six), !six_only);
        let field = |name: &str| {
            let key = format!("802-11-wireless.{name}");
            let read = uuid.as_deref().map(|uuid| self.nmcli_get(uuid, &key));
            read.and_then(Result::ok).unwrap_or_default()
        };
        let (band, channel, bssid) = (field("band"), field("channel"), field("bssid"));

        let settings = self.load_settings()?;
        let current = text(&settings, "band_policy");
        let applied = applied_iwd(&object(&settings, "band_policy_state"));
        let iwd = self.iwd_snapshot();
        let five_error = iwd.band_modifier_error("five").unwrap_or_default();
        let six_error = iwd.band_modifier_error("six").unwrap_or_default();
        let off = current == BAND_POLICY_OFF;
        let external_band = "The active profile already has an external band setting.";
        let external_iwd = "An external iwd band policy is already configured.";
        let or = |reason: String, next: &dyn Fn() -> String| match reason.is_empty() {
            true => next(),
            false => reason,
        };

        let common = first(&[
            (link.is_none(), "Connect to WiFi first."),
            (
                !supported,
                "Band changes are enabled only on a Legion Go with the MediaTek MT7922 (mt7921e) driver.",
            ),
            (
                !bssid.is_empty(),
                "Clear the fixed BSSID before changing band policy.",
            ),
            (
                !matches!(channel.as_str(), "" | "0"),
                "Clear the fixed WiFi channel before changing band policy.",
            ),
            (
                iwd.unsafe_symlink,
                "Refusing a symlinked /etc/iwd/main.conf.",
            ),
            (
                iwd.ambiguous,
                "The iwd config contains duplicate [Rank] sections or band keys.",
            ),
            (
                !self.is_file("/usr/bin/systemd-run"),
                "The automatic rollback watchdog is unavailable.",
            ),
        ]);
        let only_six = or(common.clone(), &|| {
            first(&[
                (
                    backend == "iwd",
                    "iwd does not enforce NetworkManager's per-profile band setting. Use the iwd 5/6 GHz \
                     policy instead.",
                ),
                (
                    backend != "wpa_supplicant",
                    "The WiFi backend cannot enforce a per-profile band setting.",
                ),
                (
                    !self.nm_supports_six_ghz(),
                    "NetworkManager 1.58 or newer is required for 6 GHz only.",
                ),
                (
                    six.is_empty(),
                    "No usable 6 GHz channels are exposed by the radio and regdomain.",
                ),
                (!six_error.is_empty(), &six_error),
                (
                    !band.is_empty() && (off || is_iwd_policy(current)),
                    external_band,
                ),
                (off && iwd.modifier_present, external_iwd),
                (
                    visible.six_ghz == 0,
                    "No 6 GHz BSS for the active SSID is currently visible.",
                ),
            ])
        });
        let high_hard = or(common, &|| {
            first(&[
                (
                    backend != "iwd",
                    "The 5/6 GHz policy requires the iwd WiFi backend.",
                ),
                (!iwd_installed, "iwd is not installed."),
                (
                    !self.service_active("iwd"),
                    "The iwd service is not active.",
                ),
                (
                    five.is_empty() && six.is_empty(),
                    "No usable 5 or 6 GHz channels are exposed by the radio.",
                ),
                (!five_error.is_empty(), &five_error),
                (!six_error.is_empty(), &six_error),
                (off && !band.is_empty(), external_band),
                (
                    (off && iwd.modifier_present)
                        || (current == BAND_POLICY_SIX_ONLY && !iwd.matches(&applied)),
                    external_iwd,
                ),
            ])
        });
        let high_hard = or(high_hard, &|| {
            let conflict = uuid.as_deref().map(|u| self.iwd_profile_conflict(u, true));
            conflict.unwrap_or_default()
        });
        let high = or(high_hard.clone(), &|| {
            first(&[(
                visible.five_ghz + visible.six_ghz == 0,
                "No 5 or 6 GHz BSS for the active SSID is currently visible.",
            )])
        });
        // without 2.4 GHz to fall back on, an access point remembered from before is not enough
        let strict = or(high.clone(), &|| {
            first(&[(
                !visible.fresh_high,
                "No fresh 5 or 6 GHz scan result for the active SSID was verified.",
            )])
        });
        let mut answer = Object::new();
        set(
            &mut answer,
            json!({
                "success": true,
                "six_ghz_only_available": only_six.is_empty(),
                "five_six_no_24_available": high.is_empty(),
                "five_six_only_available": strict.is_empty(),
                "five_six_only_try_available": high_hard.is_empty(),
                "reason_six_ghz_only": only_six,
                "reason_five_six_no_24": high,
                "reason_five_six_only": strict,
                "reason_five_six_only_try": high_hard,
            }),
        );
        Ok(answer)
    }

    /// The check a policy needs before it may begin; `Err` is the refusal.
    fn allowed(&self, mode: &str, unverified: bool) -> Result<Option<(String, Object)>, Error> {
        let (answer, variant) = match mode {
            BAND_POLICY_SIX_ONLY => (self.capabilities(true, true)?, "six_ghz_only"),
            // a scan can miss a DFS or 6 GHz access point iwd could connect to: the user may ask to try anyway, past
            // this one check only
            _ => (
                self.capabilities(!unverified, false)?,
                match unverified {
                    true => "five_six_only_try",
                    false => "five_six_only",
                },
            ),
        };
        if flag(&answer, &format!("{variant}_available")) {
            return Ok(None);
        }
        let reason = text(&answer, &format!("reason_{variant}"));
        Ok(Some((reason.to_owned(), answer)))
    }

    /// `wifi_set_band_policy`, with the lock held.
    pub(super) fn set_band_policy(&self, mode: &Value, unverified: &Value) -> Result<Value, Error> {
        let early = |error: &str, message: &str, fields: Value| {
            let mut extra = Object::new();
            set(&mut extra, fields);
            Ok(refusal(error, message, extra))
        };
        let Some(mode) = mode.as_str().filter(|mode| is_band_policy(mode)) else {
            return early(
                "invalid_band_policy",
                "Band policy must be off, six_ghz_only, five_six_no_24, or five_six_only.",
                json!({"band_policy": BAND_POLICY_OFF, "rolled_back": false}),
            );
        };
        let unverified = match unverified {
            Value::Bool(false) => false,
            Value::Bool(true) if mode == BAND_POLICY_STRICT_HIGH => true,
            _ => {
                return early(
                    "invalid_scan_override",
                    "Unverified scan attempts apply only to Only 5/6 GHz.",
                    json!({"band_policy": BAND_POLICY_OFF, "rolled_back": false}),
                );
            }
        };
        if self.current_backend().is_none() {
            self.check()?;
            return early(
                "unsupported_backend",
                "The active WiFi backend could not be verified; no changes were made.",
                json!({}),
            );
        }
        // the band setting itself may be what keeps a dropped network away
        if let Err(conflicts) = self.recover()
            && !(mode == BAND_POLICY_OFF && self.only_owed())
        {
            let policy = self.load_settings()?["band_policy"].clone();
            return early(
                "band_policy_recovery_required",
                "A previous band-policy rollback needs manual recovery; no new network changes were made.",
                json!({"band_policy": policy, "rolled_back": false, "rollback_conflicts": conflicts,
                    "recovery_state_preserved": true}),
            );
        }
        let Some(backend) = self.current_backend() else {
            self.check()?;
            return early(
                "unsupported_backend",
                "The WiFi backend changed during recovery; retry after it is ready.",
                json!({}),
            );
        };
        let settings = self.load_settings()?;
        let answer = self.decide(mode, unverified, backend, &settings)?;
        // what was asked during a stop may have been refused only because a read was cut short
        if answer.get("success") != Some(&json!(true)) && answer.get("rollback_conflicts").is_none()
        {
            self.check()?;
        }
        Ok(answer)
    }

    fn decide(
        &self,
        mode: &str,
        unverified: bool,
        backend: &str,
        settings: &Object,
    ) -> Result<Value, Error> {
        let current = text(settings, "band_policy");
        let state = object(settings, "band_policy_state");
        let refuse = |error: &str, message: &str| {
            let mut extra = Object::new();
            set(
                &mut extra,
                json!({"band_policy": current, "rolled_back": false}),
            );
            Ok(refusal(error, message, extra))
        };
        let with = |answer: Result<Value, Error>, key: &str, value: Value| {
            answer.map(|mut answer| {
                answer[key] = value;
                answer
            })
        };
        let off = mode == BAND_POLICY_OFF;
        if is_iwd_policy(mode) && backend != "iwd" {
            return refuse(
                "unsupported_backend",
                "High-band preference requires the iwd WiFi backend.",
            );
        }
        if mode == BAND_POLICY_SIX_ONLY && backend != "wpa_supplicant" {
            return refuse(
                "preflight_failed",
                "6 GHz only requires the native WPA WiFi backend.",
            );
        }
        if !is_band_policy(current) {
            if !off || flag(&state, "owns_iwd") || flag(&state, "owns_nm_band") {
                return refuse(
                    "invalid_saved_band_policy",
                    "Saved band policy is not recognized; no network changes were made.",
                );
            }
            // it recorded no change, so there is nothing to put back
            let mut fields = Object::new();
            set(
                &mut fields,
                json!({"band_policy": BAND_POLICY_OFF, "band_policy_state": {}}),
            );
            self.save_settings(&fields)?;
            let event = self.event("band_policy_forgotten");
            event.with(Key::Reason, "invalid_saved_band_policy").log();
            return Ok(
                json!({"success": true, "band_policy": BAND_POLICY_OFF, "reconnected": false,
                "rolled_back": false, "message": "The saved band policy was not recognized and changed nothing; \
                    WiFi is back on Automatic."}),
            );
        }

        let strict_error = self.ownership_error(settings, false);
        let error = match strict_error.is_empty() {
            true => "",
            false => self.ownership_error(settings, true),
        };
        if current == mode {
            let old_value = mode == BAND_POLICY_HIGH_ONLY
                && applied_iwd(&state).modifier_value != BAND_PREFERENCE_2_4_MODIFIER;
            let put_back_by_the_system = !strict_error.is_empty() && error.is_empty();
            if !old_value && !put_back_by_the_system {
                if !strict_error.is_empty() {
                    return refuse("ownership_conflict", strict_error);
                }
                return Ok(
                    json!({"success": true, "band_policy": current, "reconnected": false,
                    "rolled_back": false, "message": "Band policy is already active."}),
                );
            }
        }
        // "Automatic" means the original behaviour: it goes back also over a value changed outside, but not when what
        // was recorded cannot be read or trusted.
        let outside = [NM_BAND_CHANGED_OUTSIDE, IWD_BAND_CHANGED_OUTSIDE].contains(&error);
        let replaced_outside = off && outside;
        if !error.is_empty() && !replaced_outside {
            return refuse("ownership_conflict", error);
        }
        if replaced_outside {
            self.event("band_policy_outside_change_replaced").log();
        }
        // "Only 6 GHz" does not own iwd's file: a value set there since then is not ours to replace
        if current == BAND_POLICY_SIX_ONLY
            && is_iwd_policy(mode)
            && !self.iwd_snapshot().matches(&applied_iwd(&state))
        {
            return refuse(
                "transition_conflict",
                "The iwd band setting changed after 6 GHz only was enabled. Disable the current policy \
                 before replacing it.",
            );
        }

        if mode == BAND_POLICY_SIX_ONLY && !self.nm_supports_six_ghz() {
            return refuse(
                "preflight_failed",
                "NetworkManager 1.58 or newer is required for 6 GHz only.",
            );
        }
        if is_iwd_policy(mode) {
            if !self.target_supported(self.wifi_interface().as_deref()) {
                return refuse(
                    "unsupported_device",
                    "High-band preference is enabled only on a Legion Go with the MediaTek MT7922 driver.",
                );
            }
            if !self.service_active("iwd") {
                return refuse("iwd_inactive", "The iwd service is not active.");
            }
        }
        if matches!(mode, BAND_POLICY_SIX_ONLY | BAND_POLICY_STRICT_HIGH)
            && let Some((reason, capabilities)) = self.allowed(mode, unverified)?
        {
            let refused = refuse("preflight_failed", &reason);
            return with(refused, "capabilities", json!(capabilities));
        }

        let active = self.active_uuid(None);
        let resting_iwd = off && is_iwd_policy(current) && backend == "wpa_supplicant";
        let managed = text(&state, "connection_uuid");
        if !off && current == BAND_POLICY_SIX_ONLY {
            let elsewhere = active.as_deref() != Some(managed);
            if !managed.is_empty() && elsewhere {
                return refuse(
                    "managed_profile_not_active",
                    "Disable 6 GHz only on its managed profile before activating another policy.",
                );
            }
        }
        let profile = match off && current == BAND_POLICY_SIX_ONLY {
            true => managed.to_owned(),
            // iwd's modifier is for every network: removing it does not need the profile it was set with
            false if resting_iwd => String::new(),
            false => active.clone().unwrap_or_default(),
        };
        let only_iwd = (active.is_none() || resting_iwd)
            && mode != BAND_POLICY_SIX_ONLY
            && current != BAND_POLICY_SIX_ONLY;
        if profile.is_empty() && !only_iwd {
            return refuse("no_wifi", "No managed WiFi profile was found.");
        }
        let band_now = match only_iwd {
            true => String::new(),
            false => match self.nmcli_get(&profile, BAND) {
                Ok(band) => band,
                // forgotten by the user: nothing is left to put back
                Err(_)
                    if off && current == BAND_POLICY_SIX_ONLY && self.nm_profile_gone(&profile) =>
                {
                    text(&object(&state, "original"), "nm_band").to_owned()
                }
                Err(reason) => {
                    let refused =
                        refuse("profile_read_failed", "The WiFi profile could not be read.");
                    return with(refused, "detail", json!(reason));
                }
            },
        };

        let iwd_now = self.iwd_snapshot();
        if is_iwd_policy(mode) {
            let five = iwd_now.band_modifier_error("five");
            if let Some(reason) = five.or_else(|| iwd_now.band_modifier_error("six")) {
                return refuse("preflight_failed", &reason);
            }
        }
        let targets = targets(current, mode, &state, &band_now, &iwd_now);
        // such a file can be neither written nor checked: a change begun on it could only fail
        if iwd_now.ambiguous && (is_iwd_policy(mode) || is_iwd_policy(current)) {
            return refuse(
                "preflight_failed",
                "/etc/iwd/main.conf has duplicate [Rank] sections or BandModifier keys, or is not a regular \
                 file. Fix it, then try again; no network changes were made.",
            );
        }
        if !off && !targets.neutral_band.is_empty() {
            return refuse(
                "external_band_configuration",
                "The active profile has a band setting not owned by this plugin. Clear it before enabling \
                 the high-band preference.",
            );
        }
        // "Automatic" is never held back by this: at worst the network comes back by iwd's own connecting
        if !off
            && backend == "iwd"
            && let Some(uuid) = &active
            && !iwd_now.matches(&targets.iwd)
        {
            let conflict = self.iwd_profile_conflict(uuid, true);
            if !conflict.is_empty() {
                return refuse("ambiguous_iwd_profiles", &conflict);
            }
        }
        self.check()?;
        self.change(Change {
            mode,
            current,
            backend,
            settings,
            active,
            profile,
            band_now,
            iwd_now,
            targets,
            resting_iwd,
            replaced_outside,
        })
    }

    /// Save the journal, set the guard, change, verify, save the policy. A failure is rolled back.
    fn change(&self, change: Change) -> Result<Value, Error> {
        let net = self.changing();
        let Change { mode, current, .. } = change;
        let state = object(change.settings, "band_policy_state");
        let was_active =
            !change.profile.is_empty() && change.active.as_ref() == Some(&change.profile);
        // an undone change may still owe a network: this one takes that over
        let left = net.load_journal().unwrap_or_default();
        let mut journal = net.new_journal(
            "",
            json!({
                "settings_before": {"band_policy": current, "band_policy_state": state},
                "mode_before": current,
                "mode_target": mode,
                "profile_before": {
                    "uuid": change.profile,
                    "band": change.band_now,
                    "was_active": was_active,
                },
                "active_uuid_before": change.active.as_deref().unwrap_or_default(),
                "backend_before": change.backend,
                "iwd_before": change.iwd_now.to_json(),
                OWED: text(&left, OWED),
            }),
        );
        let mut extra = Object::new();
        set(
            &mut extra,
            json!({"band_policy": current, "rolled_back": false}),
        );
        if let Some(refused) = net.arm(&mut journal, extra)? {
            return Ok(refused);
        }
        net.disarm(&left);
        let error = match net.apply(&change, &mut journal) {
            Ok(answer) => return Ok(answer),
            // the plugin stops: the next start, or else the guard, undoes it; here no time is left for that
            Err(error) if error.name() == STOPPED => return Err(error),
            Err(error) => error,
        };
        self.event("band_policy_failed")
            .failure()
            .with(Key::Stage, "apply")
            .error(&error)
            .log();
        let conflicts = net.roll_back(&mut journal, &shown(&error));
        let mut extra = Object::new();
        set(
            &mut extra,
            json!({
                "band_policy": current,
                "rolled_back": conflicts.is_empty(),
                "rollback_conflicts": conflicts,
            }),
        );
        Ok(refusal("band_policy_apply_failed", &shown(&error), extra))
    }

    fn same_backend(&self, backend: &str, text: &str) -> Result<(), Error> {
        match self.current_backend() == Some(backend) {
            true => Ok(()),
            false => Err(Error::refusal(text)),
        }
    }

    fn apply(&self, change: &Change, journal: &mut Object) -> Result<Value, Error> {
        let Change {
            mode,
            current,
            backend,
            profile,
            targets,
            ..
        } = change;
        let off = *mode == BAND_POLICY_OFF;
        // From one iwd policy to another the file is written once: by way of the original, an interruption in between
        // could not be told from the end.
        let iwd = (is_iwd_policy(current) || is_iwd_policy(mode))
            && !change.iwd_now.matches(&targets.iwd);
        let band = (*current == BAND_POLICY_SIX_ONLY || *mode == BAND_POLICY_SIX_ONLY)
            && change.band_now != targets.band;
        if iwd {
            let goal = &targets.iwd;
            let expected = json!({
                "expected_present": goal.modifier_present,
                "expected_value": goal.modifier_value,
            });
            self.mutate(journal, "iwd", expected, || match goal.modifier_present {
                true => self.set_iwd_modifier(Some(&goal.modifier_value), false),
                false => self.restore_iwd_modifier(goal),
            })?;
            if !self.iwd_snapshot().matches(goal) {
                return Err(Error::refusal(
                    "iwd band-policy verification did not match the request",
                ));
            }
        }
        if band {
            let expected = json!({"expected": targets.band});
            self.mutate(journal, "nm_band", expected, || {
                self.set_profile_field(
                    profile,
                    BAND,
                    &targets.band,
                    "NetworkManager rejected the band setting",
                    "NetworkManager band verification did not match the request",
                )
            })?;
        }

        self.same_backend(backend, "The WiFi backend changed during the operation.")?;
        let restarted = iwd && *backend == "iwd";
        if restarted {
            self.restart_iwd()?;
            set(journal, json!({"iwd_restarted": true}));
            self.save_journal(journal)?;
        }
        self.same_backend(backend, "The WiFi backend changed before reconnection.")?;
        let uuid = match &change.active {
            Some(active) if restarted => active.as_str(),
            Some(active) if band && active == profile => profile.as_str(),
            _ => "",
        };
        // A policy that was turned off stays off also when the network does not come back at once: undoing it would
        // put the restriction back that may be the reason.
        let mut not_back = false;
        if !uuid.is_empty() {
            if self.active_uuid(None).is_some_and(|now| now != uuid) {
                return Err(Error::refusal(
                    "The active WiFi profile changed; the new connection was preserved.",
                ));
            }
            match self.reconnect(uuid, !restarted, ACTIVATION, None, false) {
                Err(error) if !off || error.name() == STOPPED => return Err(error),
                result => not_back = result.is_err(),
            }
        }
        let accepted = match *mode {
            BAND_POLICY_SIX_ONLY => SIX_GHZ,
            BAND_POLICY_STRICT_HIGH => HIGH_BANDS,
            _ => super::link::ANY_BAND, // "Prefer" keeps 2.4 GHz as a fallback
        };
        let verified = match off {
            true => uuid,
            false => profile.as_str(),
        };
        let frequency = if verified.is_empty() && *mode != BAND_POLICY_STRICT_HIGH || not_back {
            self.link_frequency(None)
        } else {
            let second = Duration::from_secs(1);
            let found = self.wait_for_frequency(verified, VERIFY, &accepted, second)?;
            if !found.is_some_and(|frequency| accepted.contains(&frequency)) {
                if !off {
                    return Err(Error::refusal(
                        "WiFi did not reconnect on the requested band before timeout.",
                    ));
                }
                not_back = true;
            }
            found
        };
        self.same_backend(
            backend,
            "The WiFi backend changed before verification completed.",
        )?;

        let state = match off {
            true => json!({}),
            false => json!({
                "schema": 1,
                "mode": mode,
                "connection_uuid": profile,
                "original": {"nm_band": targets.neutral_band, "iwd": targets.neutral_iwd.to_json()},
                "owns_nm_band": *mode == BAND_POLICY_SIX_ONLY,
                "owns_iwd": is_iwd_policy(mode),
                "applied": {
                    "nm_band": targets.band,
                    "iwd_modifier_present": targets.iwd.modifier_present,
                    "iwd_modifier_value": targets.iwd.modifier_value,
                },
                "activated_at": unix_now().as_secs(),
            }),
        };
        let mut settings = Object::new();
        set(
            &mut settings,
            json!({"band_policy": mode, "band_policy_state": state}),
        );
        self.commit(journal, frequency, Some(settings))?;
        let mut message = match (change.resting_iwd, not_back) {
            (true, _) => "Saved iwd preference cleared; the WPA connection was not changed.",
            (_, true) => "Band policy cleared; WiFi has not reconnected yet.",
            _ => "Band policy applied and verified.",
        }
        .to_owned();
        if change.replaced_outside {
            message +=
                " A band setting changed outside Companion was put back to its original value.";
        }
        Ok(json!({
            "success": true,
            "band_policy": mode,
            "reconnected": !uuid.is_empty() && !not_back,
            "rolled_back": false,
            "frequency": frequency,
            "message": message,
        }))
    }
}
