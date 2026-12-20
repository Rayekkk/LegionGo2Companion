// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What the panel is told about the saved policy and the link.

use dk::{Value, json};

use super::super::hw::Net;
use super::fake::{HOME, LOW, Rig};

const PREFER: &str = "five_six_no_24";
const STRICT: &str = "five_six_only";
const SIX_ONLY: &str = "six_ghz_only";

fn live(rig: &Rig) -> Value {
    rig.net().status().unwrap()["live"].clone()
}

#[test]
fn a_connected_link_is_shown_with_its_values() {
    let rig = Rig::iwd();
    let status = rig.net().status().unwrap();
    assert_eq!(status["connected"], true);
    assert_eq!(status["live"]["connection_state"], "connected");
    assert_eq!(status["live"]["ssid"], "Home");
    assert_eq!(status["live"]["channel"], "36 (80 MHz)");
    assert_eq!(status["drift"], json!({}));

    // iw answers, but the radio has no link
    let none = ("iw dev wlan0 link", "Not connected.\n".into());
    rig.world().says.push(none);
    let status = rig.net().status().unwrap();
    assert_eq!(status["connected"], false);
    assert_eq!(status["live"]["connection_state"], "unknown");
}

#[test]
fn a_policy_rests_only_on_the_other_backend() {
    let rests = |rig: &Rig| {
        let live = live(rig);
        let inactive = live["saved_policy_inactive"] == true;
        (inactive, live["band_policy"].clone())
    };
    assert_eq!(rests(&Rig::wpa()), (false, json!("off")));
    for (rig, policy, other) in [
        (Rig::iwd(), PREFER, "wpa_supplicant"),
        (Rig::wpa(), SIX_ONLY, "iwd"),
    ] {
        let rig = rig.with(policy);
        assert_eq!(rests(&rig), (false, json!(policy)));
        rig.world().backend = other;
        assert_eq!(rests(&rig), (true, json!("off")), "{policy}");
    }
}

#[test]
fn only_5_6_on_a_low_link_is_shown_as_wrong_and_nothing_else_is() {
    let shown = |rig: Rig| {
        rig.world().connect(HOME, LOW);
        let status = rig.net().status().unwrap();
        let error = status["live"]["band_policy_error"].clone();
        (status["drift"].clone(), error)
    };
    let low = "Only 5/6 GHz is selected, but the live WiFi link uses 2.4 GHz.";
    let drift = json!({"band_policy": true});
    assert_eq!(shown(Rig::iwd().with(STRICT)), (drift, json!(low)));
    assert_eq!(shown(Rig::iwd().with(PREFER)), (json!({}), Value::Null));
    assert_eq!(shown(Rig::wpa()), (json!({}), Value::Null));
}

#[test]
fn a_band_changed_outside_is_told_from_one_put_back() {
    let rig = Rig::wpa().with(SIX_ONLY);
    let now = live(&rig);
    assert_eq!(now["band_policy_error"], Value::Null);
    assert_eq!(now["band_policy_restore_available"], true);
    let changed = "The profile band was changed outside Legion Go 2 Companion.";
    for (band, restorable) in [("", true), ("a", false)] {
        rig.world().home().band = band.into();
        let now = live(&rig);
        assert_eq!(now["band_policy_error"], changed, "{band:?}");
        let offered = &now["band_policy_restore_available"];
        assert_eq!(*offered, restorable, "{band:?}");
    }
}

#[test]
fn a_restore_is_offered_only_when_there_is_something_to_restore() {
    let rig = Rig::iwd();
    let offered = || live(&rig)["band_policy_restore_available"] == true;
    assert!(!offered(), "no policy, no journal");
    let written = json!({"iwd": {"planned": true}});
    for (phase, mutations, expected) in [
        ("rollback_failed", &written, true),
        ("rollback_failed", &json!({}), false),
        ("pending", &written, false),
    ] {
        rig.save_journal(json!({
            "schema": 1, "phase": phase, "mutations": mutations,
            "settings_before": {"band_policy": "off"},
        }));
        assert_eq!(offered(), expected, "{phase} {mutations}");
    }
}

/// Every part has to hold: the monitor drops connections.
#[test]
fn the_monitor_serves_only_a_preference_of_this_module() {
    let rig = Rig::iwd().with(PREFER);
    let settings = rig.net().load_settings().unwrap();
    assert!(Net::prefers_high_bands(&settings));
    for (key, value) in [
        ("device_family", json!("unknown")),
        ("band_policy", json!("off")),
    ] {
        let mut other = settings.clone();
        other[key] = value;
        assert!(!Net::prefers_high_bands(&other), "{key}");
    }
    for (key, value) in [("mode", json!(STRICT)), ("owns_iwd", json!(false))] {
        let mut other = settings.clone();
        other["band_policy_state"][key] = value;
        assert!(!Net::prefers_high_bands(&other), "{key}");
    }
}

#[test]
fn a_look_for_a_better_band_is_shown_only_on_iwd_and_while_it_lasts() {
    for (backend, looking, shown) in [
        ("iwd", true, true),
        ("iwd", false, false),
        ("wpa_supplicant", true, false),
    ] {
        let rig = Rig::new(backend);
        rig.net().memory().discovering = looking;
        let pending = live(&rig)["high_band_discovery_pending"].clone();
        assert_eq!(pending, shown, "{backend} {looking}");
    }
}

#[test]
fn a_card_that_does_not_answer_is_still_the_known_one() {
    let rig = Rig::iwd();
    rig.world().driver = "unknown";
    let shown = rig.net().status().unwrap()["settings"]["driver"].clone();
    let saved = rig.net().load_settings().unwrap()["driver"].clone();
    assert_eq!((shown, saved), (json!("mt7921e"), json!("mt7921e")));
}
