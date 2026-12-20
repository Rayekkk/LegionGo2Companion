// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Choosing a band policy, the checks before it, the one-time reconnection and the status.

use std::time::Duration;

use dk::json;

use super::fake::{FIVE, HOME, LOW, OTHER, Profile, Rig, SIX, Seen, World};

const OFF: &str = "off";
const PREFER: &str = "five_six_no_24";
const STRICT: &str = "five_six_only";
const SIX_ONLY: &str = "six_ghz_only";
const OFFICE: &str = "aa:bb:cc:00:00:99";

#[test]
fn prefer_writes_the_file_restarts_iwd_once_and_comes_back_on_a_high_band() {
    let rig = Rig::iwd();
    let answer = rig.set(PREFER);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["message"], "Band policy applied and verified.");
    assert_eq!(answer["reconnected"], true);
    assert_eq!(rig.conf().unwrap(), "[Rank]\nBandModifier2_4GHz=0.01\n");
    assert_eq!(rig.ran("try-restart iwd"), 1);
    assert_eq!(rig.ran("con down"), 0);
    assert_eq!(rig.ran("con up"), 0, "iwd connects by itself");
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
    rig.assert_closed();
    let state = rig.net().load_settings().unwrap()["band_policy_state"].clone();
    assert_eq!(state["mode"], PREFER);
    assert_eq!(state["owns_iwd"], true);
    assert_eq!(state["connection_uuid"], HOME);

    let answer = rig.set(OFF);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(rig.conf(), None, "the file Companion made is gone");
    assert_eq!(rig.world().running_modifier, "");
    assert_eq!(rig.policy(), OFF);
    rig.assert_closed();
}

#[test]
fn the_guard_is_tried_and_its_timer_set_before_anything_changes() {
    let rig = Rig::iwd();
    rig.set(PREFER);
    let world = rig.world();
    let at = |text: &str| world.log.iter().position(|(_, line)| line.contains(text));
    let (probe, timer) = (at("--probe").unwrap(), at("--on-active=180s").unwrap());
    assert!(probe < timer && timer < at("try-restart").unwrap());
    let (_, line) = &world.log[timer];
    assert!(line.ends_with(
        " /usr/bin/env /var/lib/legiongo2companion-wifi/wifi-guard wifi-guard \
         --rollback-band-policy /var/lib/legiongo2companion-wifi/band-policy-transaction.json"
    ));
}

#[test]
fn without_a_guard_nothing_changes() {
    for step in ["--probe", "--on-active"] {
        let rig = Rig::iwd();
        rig.world().fails.push((step, "Permission denied"));
        let answer = rig.set(PREFER);
        assert_eq!(answer["error"], "rollback_watchdog_failed");
        assert_eq!(answer["detail"], "Permission denied");
        let logged = rig.env.diag.find("rollback_not_armed").unwrap();
        let stage = if step == "--probe" { "probe" } else { "timer" };
        assert_eq!(logged["context"]["stage"], stage);
        assert!(logged.get("error").is_none(), "{logged}");
        assert_eq!((rig.conf(), rig.policy()), (None, json!(OFF)));
        assert_eq!(rig.ran("try-restart"), 0);
        assert_eq!(rig.world().on(), Some((HOME, 2412)), "{step}");
        rig.assert_closed();
    }
}

#[test]
fn iwd_gets_eight_seconds_after_its_restart_and_attempts_are_three_apart() {
    let rig = Rig::iwd();
    {
        let mut world = rig.world();
        world.autoconnects = None;
        world.vanishes = Duration::from_secs(3);
        world.before.push((
            "con up",
            Box::new(|world| world.joining = Duration::from_secs(99)),
        ));
    }
    rig.set(PREFER);
    let restart = rig.at("try-restart iwd")[0];
    let ups = rig.at("con up");
    assert!(ups[0] - restart >= Duration::from_secs(8), "{ups:?}");
    assert!(
        ups.windows(2)
            .all(|two| two[1] - two[0] >= Duration::from_secs(3))
    );

    // a connection that comes late by itself is taken
    let rig = Rig::iwd();
    {
        let mut world = rig.world();
        world.autoconnects = Some(Duration::from_secs(21));
        world.home().refused_by_nm = true;
        world.fails.push(("net.connman.iwd.Network Connect", "no"));
    }
    assert_eq!(rig.set(PREFER)["success"], true);
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
}

#[test]
fn a_profile_networkmanager_refuses_is_joined_by_iwd_itself() {
    let rig = Rig::iwd();
    rig.world().home().refused_by_nm = true;
    rig.world().autoconnects = None;
    let answer = rig.set(PREFER);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(rig.ran("net.connman.iwd.Network Connect"), 1);
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
}

#[test]
fn a_policy_that_does_not_hold_is_undone_and_the_network_comes_back() {
    let rig = Rig::iwd();
    rig.scratch
        .write("etc/iwd/main.conf", "[General]\r\nCountry=PL\r\n");
    // seen when asked, gone when iwd connects
    rig.world().before.push((
        "try-restart",
        Box::new(|world| {
            world.ap(FIVE).seen = Seen::Never;
            world.ap(SIX).seen = Seen::Never;
        }),
    ));
    let answer = rig.set(STRICT);
    assert_eq!(answer["error"], "band_policy_apply_failed");
    assert_eq!(answer["rolled_back"], true, "{answer}");
    assert_eq!(answer["band_policy"], OFF);
    assert_eq!(rig.conf().unwrap().trim_end(), "[General]\r\nCountry=PL");
    assert_eq!(rig.world().running_modifier, "");
    assert_eq!(rig.world().on(), Some((HOME, 2412)));
    assert_eq!(rig.policy(), OFF);
    rig.assert_closed();
}

#[test]
fn turning_a_policy_off_is_not_undone_when_the_network_stays_away() {
    let rig = Rig::iwd().with(STRICT);
    for bssid in [LOW, FIVE, SIX] {
        rig.world().ap(bssid).seen = Seen::Never;
    }
    let answer = rig.set(OFF);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(
        answer["message"],
        "Band policy cleared; WiFi has not reconnected yet."
    );
    assert_eq!((rig.conf(), rig.policy()), (None, json!(OFF)));
    rig.assert_closed();
}

#[test]
fn strict_can_be_turned_off_without_a_connection() {
    let rig = Rig::iwd().with(STRICT);
    rig.world().link = None;
    let answer = rig.set(OFF);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["reconnected"], false);
    assert_eq!(answer["message"], "Band policy applied and verified.");
    assert_eq!((rig.conf(), rig.ran("try-restart")), (None, 1));
}

#[test]
fn one_iwd_policy_replaces_another_in_one_step_and_keeps_the_original() {
    let rig = Rig::iwd();
    rig.scratch
        .write("etc/iwd/main.conf", "[Rank]\nBandModifier5GHz=2.0\n");
    let rig = rig.with(PREFER);
    assert_eq!(rig.set(STRICT)["success"], true);
    assert_eq!(rig.ran("try-restart iwd"), 1);
    let conf = rig.conf().unwrap();
    assert!(conf.contains("BandModifier2_4GHz=0.0\n"), "{conf}");
    assert_eq!(rig.set(OFF)["success"], true);
    assert_eq!(rig.conf().unwrap(), "[Rank]\nBandModifier5GHz=2.0\n");
}

#[test]
fn six_only_is_a_band_of_the_profile_on_wpa_supplicant() {
    let rig = Rig::wpa();
    let answer = rig.set(SIX_ONLY);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(rig.world().home().band, "6GHz");
    assert_eq!(rig.world().on(), Some((HOME, 5955)));
    assert_eq!(rig.conf(), None);
    // the user forgets the network: nothing is left to put back
    rig.world().profiles.clear();
    rig.world().link = None;
    let answer = rig.set(OFF);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(rig.policy(), OFF);
}

/// Turning it off is the way out where there is no 6 GHz any more.
#[test]
fn six_only_can_be_turned_off_without_its_network() {
    for elsewhere in [false, true] {
        let rig = Rig::wpa().with(SIX_ONLY);
        rig.world().profiles.push(Profile::new(OTHER, "Office"));
        rig.world().link = None;
        if elsewhere {
            rig.world().connect(OTHER, LOW);
        }
        let answer = rig.set(OFF);
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(rig.world().home().band, "");
        assert_eq!(rig.policy(), OFF);
        if elsewhere {
            assert_eq!(rig.world().on().unwrap().0, OTHER);
            assert_eq!(rig.ran("con down"), 0);
        }
    }
}

#[test]
fn six_only_searches_no_five_ghz_and_needs_networkmanager_1_58() {
    let rig = Rig::wpa();
    rig.world().ap(SIX).seen = Seen::Never;
    let answer = rig.set(SIX_ONLY);
    assert_eq!(answer["error"], "preflight_failed");
    assert_eq!(
        answer["message"],
        "No 6 GHz BSS for the active SSID is currently visible."
    );
    assert_eq!(rig.ran(" scan "), 2, "all channels, then 6 GHz");

    let rig = Rig::wpa();
    rig.world().nm_version = "1.56.2";
    for _ in 0..2 {
        let answer = rig.set(SIX_ONLY);
        assert_eq!(
            answer["message"],
            "NetworkManager 1.58 or newer is required for 6 GHz only."
        );
    }
    assert_eq!((rig.ran(" scan "), rig.ran("--version")), (0, 1));
}

#[test]
fn strict_finds_an_access_point_only_a_scan_of_its_dfs_channel_shows() {
    let rig = Rig::iwd();
    {
        let mut world = rig.world();
        world.ap(SIX).seen = Seen::Never;
        let five = world.ap(FIVE);
        (five.frequency, five.seen) = (5280, Seen::Alone);
    }
    let found = rig.net().capabilities(true, false).unwrap();
    assert_eq!(found["five_six_only_available"], true, "{found:?}");
    assert_eq!(rig.ran("scan freq 5260 ssid Home"), 1);
    assert_eq!(rig.ran("scan freq 5280 ssid Home"), 1);

    // what was just seen lasts a minute for Prefer, but Only 5/6 GHz wants to see it itself
    rig.world().ap(FIVE).seen = Seen::Never;
    let found = rig.net().capabilities(true, false).unwrap();
    assert_eq!(found["five_six_no_24_available"], true);
    assert_eq!(found["five_six_only_available"], false);
    assert_eq!(
        found["reason_five_six_only"],
        "No fresh 5 or 6 GHz scan result for the active SSID was verified."
    );
    rig.env.clock.advance(Duration::from_secs(61));
    let found = rig.net().capabilities(true, false).unwrap();
    assert_eq!(found["five_six_no_24_available"], false);
    assert_eq!(found["five_six_only_try_available"], true);
}

#[test]
fn a_refusal_names_the_first_reason_and_changes_nothing() {
    type Make = fn(&Rig);
    let cases: [(Make, &str); 12] = [
        (|rig| rig.world().link = None, "Connect to WiFi first."),
        (
            |rig| rig.world().home().bssid = LOW.into(),
            "Clear the fixed BSSID before changing band policy.",
        ),
        (
            |rig| {
                let long = "[Rank]\nBandModifier2_4GHz=1\n[Rank]\n";
                rig.scratch.write("etc/iwd/main.conf", long);
            },
            "The iwd config contains duplicate [Rank] sections or band keys.",
        ),
        (
            |rig| std::fs::remove_file(rig.env.root.path("usr/bin/systemd-run")).unwrap(),
            "The automatic rollback watchdog is unavailable.",
        ),
        (
            |rig| rig.world().fails.push(("iw list", "")),
            "No usable 5 or 6 GHz channels are exposed by the radio.",
        ),
        (
            |rig| {
                let no_five = "[Rank]\nBandModifier5GHz=0\n";
                rig.scratch.write("etc/iwd/main.conf", no_five);
            },
            "BandModifier5GHz",
        ),
        (
            |rig| rig.world().home().band = "a".into(),
            "The active profile already has an external band setting.",
        ),
        (
            |rig| {
                let foreign = "[Rank]\nBandModifier2_4GHz=0.5\n";
                rig.scratch.write("etc/iwd/main.conf", foreign);
            },
            "An external iwd band policy is already configured.",
        ),
        (
            |rig| rig.world().profiles.push(Profile::new(OTHER, "Home")),
            "Multiple saved WiFi profiles share this SSID's iwd PSK/SAE network.",
        ),
        (
            |rig| {
                for bssid in [FIVE, SIX] {
                    rig.world().ap(bssid).seen = Seen::Never;
                }
            },
            "No 5 or 6 GHz BSS for the active SSID is currently visible.",
        ),
        (
            |rig| rig.world().driver = "iwlwifi",
            "High-band preference is enabled only on a Legion Go with the MediaTek MT7922 driver.",
        ),
        (
            |rig| rig.world().iwd_running = false,
            "The iwd service is not active.",
        ),
    ];
    for (make, reason) in cases {
        let rig = Rig::iwd();
        make(&rig);
        let before = rig.conf();
        let answer = rig.set(STRICT);
        assert_eq!(answer["success"], false);
        let message = answer["message"].as_str().unwrap();
        assert!(message.contains(reason), "{message} / {reason}");
        assert_eq!((rig.conf(), rig.ran("systemd-run")), (before, 0));
        assert_eq!(rig.policy(), OFF);
    }
}

/// The value could not be written back, so nothing may replace it.
#[test]
fn a_band_value_that_could_not_be_put_back_is_never_replaced() {
    let text = "[Rank]\nBandModifier2_4GHz=1\rBandModifier5GHz=2\n";
    for mode in [PREFER, STRICT] {
        let rig = Rig::iwd();
        rig.scratch.write("etc/iwd/main.conf", text);
        let answer = rig.set(mode);
        assert_eq!(answer["error"], "preflight_failed", "{answer}");
        assert_eq!(rig.conf().as_deref(), Some(text));
        assert_eq!((rig.ran("systemd-run"), rig.ran("try-restart")), (0, 0));
        assert_eq!(rig.policy(), OFF);
        rig.assert_closed();
    }
}

#[test]
fn a_disabled_second_profile_of_the_network_does_not_stand_in_the_way() {
    let rig = Rig::iwd();
    let mut second = Profile::new(OTHER, "Home");
    second.name = "unknown to iwd".into();
    rig.world().profiles.push(second);
    // one that connects by itself does
    let conflict = rig.net().iwd_profile_conflict(HOME, true);
    assert!(conflict.starts_with("Multiple saved WiFi profiles"));
    assert_eq!(rig.set(PREFER)["error"], "ambiguous_iwd_profiles");
    rig.world().profiles[1].autoconnect = false;
    assert_eq!(rig.set(PREFER)["success"], true);
    // without an iwd restart the two stay mixed up in NetworkManager
    rig.world().connect(HOME, LOW);
    assert_eq!(rig.high()["error"], "ambiguous_iwd_profiles");
}

#[test]
fn forty_saved_networks_and_names_that_are_not_ascii_work() {
    let rig = Rig::iwd();
    {
        let mut world = rig.world();
        for i in 0..40 {
            let uuid = format!("33333333-3333-3333-3333-{i:012}");
            world
                .profiles
                .push(Profile::new(&uuid, &format!("Net {i}")));
        }
        let home = world.home();
        (home.name, home.ssid) = ("Sieć 5G ".into(), "Sie\\304\\207 5G ".into());
        for bssid in [LOW, FIVE, SIX] {
            world.ap(bssid).name = "Sieć 5G ".into();
        }
    }
    let answer = rig.set(STRICT);
    assert_eq!(answer["success"], true, "{answer}");
}

#[test]
fn wrong_arguments_run_no_command() {
    let rig = Rig::iwd();
    rig.world().log.clear();
    let net = rig.net();
    for (mode, unverified, error) in [
        (json!("fastest"), json!(false), "invalid_band_policy"),
        (json!(null), json!(false), "invalid_band_policy"),
        (json!(STRICT), json!("yes"), "invalid_scan_override"),
        (json!(PREFER), json!(true), "invalid_scan_override"),
    ] {
        let answer = net.set_band_policy(&mode, &unverified).unwrap();
        assert_eq!(answer["error"], error);
    }
    for band in [json!("low"), json!(6)] {
        let answer = net.rescan_and_reconnect(&band).unwrap();
        assert_eq!(answer["error"], "invalid_target_band");
    }
    assert_eq!(rig.world().log.len(), 0);
}

#[test]
fn only_5_6_can_be_tried_without_a_scan_result() {
    let rig = Rig::iwd();
    rig.world().ap(FIVE).seen = Seen::Never;
    rig.world().ap(SIX).seen = Seen::Never;
    rig.world().before.push((
        "try-restart",
        Box::new(|world| world.ap(FIVE).seen = Seen::Always),
    ));
    let answer = rig.net().set_band_policy(&json!(STRICT), &json!(true));
    let answer = answer.unwrap();
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(rig.ran(" scan "), 0);
}

#[test]
fn automatic_puts_a_value_changed_outside_back() {
    let rig = Rig::iwd().with(PREFER);
    let outside = "[Rank]\nBandModifier2_4GHz=0.7\n";
    rig.scratch.write("etc/iwd/main.conf", outside);
    let answer = rig.set(STRICT);
    assert_eq!(answer["error"], "ownership_conflict");
    assert_eq!(rig.conf().unwrap(), outside);
    let answer = rig.set(OFF);
    assert_eq!(answer["success"], true, "{answer}");
    let message = answer["message"].as_str().unwrap();
    assert!(message.ends_with(
        " A band setting changed outside Companion was put back to its original value."
    ));
    assert_eq!(rig.conf(), None);

    // what was recorded cannot be read: nothing is guessed
    let rig = Rig::wpa().with(SIX_ONLY);
    let failing = ("802-11-wireless.band con show", "Error: timeout");
    rig.world().fails.push(failing);
    assert_eq!(rig.set(OFF)["error"], "ownership_conflict");
    assert_eq!(rig.world().home().band, "6GHz");
}

#[test]
fn an_unknown_saved_policy_is_forgotten_only_when_it_owns_nothing() {
    let rig = Rig::iwd();
    let net = rig.net();
    let mut saved = net.load_settings().unwrap();
    saved.insert("band_policy".into(), json!("sixty_ghz"));
    net.save_settings(&saved).unwrap();
    assert_eq!(rig.set(PREFER)["error"], "invalid_saved_band_policy");
    let answer = rig.set(OFF);
    assert_eq!(answer["success"], true);
    assert_eq!(rig.policy(), OFF);

    saved.insert("band_policy_state".into(), json!({"owns_iwd": true}));
    net.save_settings(&saved).unwrap();
    assert_eq!(rig.set(OFF)["error"], "invalid_saved_band_policy");
}

#[test]
fn on_wpa_supplicant_a_resting_preference_is_cleared_without_touching_the_connection() {
    let rig = Rig::iwd().with(PREFER);
    rig.world().backend = "wpa_supplicant";
    let status = rig.net().status().unwrap();
    assert_eq!(status["live"]["saved_policy_inactive"], true);
    assert_eq!(status["live"]["band_policy"], OFF);
    assert_eq!(status["live"]["band_policy_restore_available"], true);
    let answer = rig.set(OFF);
    assert_eq!(
        answer["message"],
        "Saved iwd preference cleared; the WPA connection was not changed."
    );
    assert_eq!(rig.conf(), None);
    assert_eq!(
        (rig.ran("try-restart"), rig.ran("con ")),
        (0, rig.ran("con show"))
    );
    let answer = rig.set(PREFER);
    assert_eq!(answer["error"], "unsupported_backend");
}

#[test]
fn a_system_rollback_of_the_file_is_set_again_by_choosing_the_policy_again() {
    let rig = Rig::iwd().with(PREFER);
    std::fs::remove_file(rig.env.root.path("etc/iwd/main.conf")).unwrap();
    let status = rig.net().status().unwrap();
    assert_eq!(status["drift"]["band_policy"], true);
    assert_eq!(status["live"]["band_policy_restore_available"], true);
    assert_eq!(rig.set(PREFER)["success"], true);
    assert!(rig.conf().is_some());
    let answer = rig.set(PREFER);
    assert_eq!(answer["message"], "Band policy is already active.");
    assert_eq!(rig.ran("try-restart"), 1);
}

#[test]
fn the_status_shows_what_is_wrong_without_a_connection_too() {
    let rig = Rig::iwd().with(STRICT);
    std::fs::write(rig.env.root.path("etc/iwd/main.conf"), "[Rank]\n").unwrap();
    rig.world().link = None;
    let status = rig.net().status().unwrap();
    assert_eq!(status["connected"], false);
    assert_eq!(status["live"]["connection_state"], "disconnected");
    assert_eq!(status["drift"]["band_policy"], true);

    // NetworkManager says connected while the radio has no link
    let rig = Rig::iwd();
    rig.world().fails.push(("iw dev wlan0 link", "gone"));
    let status = rig.net().status().unwrap();
    assert_eq!(status["connected"], false);
    assert_eq!(status["live"]["connection_state"], "unknown");
}

#[test]
fn a_status_does_not_bring_back_an_older_policy() {
    let rig = Rig::iwd();
    rig.world().driver = "unknown";
    rig.net().save_device().unwrap();
    assert_eq!(
        rig.net().load_settings().unwrap()["driver"],
        "mt7921e",
        "a card that does not answer yet is not a new one"
    );
    let net = rig.net();
    let mut old = net.load_settings().unwrap();
    old.insert("driver".into(), json!("unknown"));
    rig.world().driver = "mt7921e";
    rig.set(PREFER);
    net.refresh_driver(&mut old, Some("wlan0"));
    assert_eq!(old["driver"], "mt7921e");
    assert_eq!(rig.policy(), PREFER);
}

#[test]
fn lost_settings_are_an_error_not_a_first_start() {
    let rig = Rig::iwd().with(PREFER);
    for name in ["wifi_settings.json", "wifi_settings.json.last-good"] {
        rig.scratch.write(&format!("settings/{name}"), "{broken");
    }
    rig.world().log.clear();
    let error = rig.net().status().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Existing network settings were left untouched.")
    );
    assert_eq!(rig.world().log.len(), 0);
    assert!(rig.conf().is_some());
}

#[test]
fn a_change_that_is_stopped_before_it_began_changes_nothing() {
    let rig = Rig::iwd();
    let stop = rig.stop.clone();
    rig.world()
        .before
        .push((" scan ", Box::new(move |_| stop.request())));
    let error = rig.net().set_band_policy(&json!(STRICT), &json!(false));
    assert_eq!(error.unwrap_err().name(), crate::core::work::STOPPED);
    assert_eq!((rig.conf(), rig.ran("systemd-run")), (None, 0));
}

#[test]
fn a_stop_after_the_change_was_saved_does_not_hide_it() {
    let rig = Rig::iwd();
    let stop = rig.stop.clone();
    let stops = Box::new(move |_: &mut World| stop.request());
    rig.world().before.push(("systemctl stop", stops));
    assert_eq!(rig.set(PREFER)["success"], true);
    assert_eq!(rig.policy(), PREFER);
}

#[test]
fn one_usable_high_band_is_enough_for_only_5_6() {
    for (channel, gone) in [(5180, SIX), (5955, FIVE)] {
        let rig = Rig::iwd();
        rig.world().ap(gone).seen = Seen::Never;
        let channels = format!("\t\t* {channel} MHz [1] (20.0 dBm)\n");
        rig.world().says.push(("iw list", channels));
        let answer = rig.set(STRICT);
        assert_eq!(answer["success"], true, "{channel}: {answer}");
    }
}

#[test]
fn a_band_the_user_set_stands_in_the_way_of_only_6() {
    let rig = Rig::wpa();
    rig.world().home().band = "a".into();
    let answer = rig.set(SIX_ONLY);
    let reason = "The active profile already has an external band setting.";
    assert_eq!(answer["message"], reason);
    assert_eq!(rig.world().home().band, "a");
}

/// A system update put the file back: that is nobody's other policy.
#[test]
fn a_lost_preference_can_be_replaced_by_only_5_6() {
    let rig = Rig::iwd().with(PREFER);
    std::fs::remove_file(rig.env.root.path("etc/iwd/main.conf")).unwrap();
    let answer = rig.set(STRICT);
    assert_eq!(answer["success"], true, "{answer}");
}

#[test]
fn a_policy_chosen_again_is_written_only_when_its_value_is_an_old_one() {
    let rig = Rig::iwd().with(STRICT);
    let answer = rig.set(STRICT);
    assert_eq!(answer["message"], "Band policy is already active.");
    assert_eq!(rig.ran("try-restart"), 0);

    let rig = Rig::iwd().with(PREFER);
    let mut saved = rig.net().load_settings().unwrap();
    saved["band_policy_state"]["applied"]["iwd_modifier_value"] = json!("0.1");
    rig.net().save_settings(&saved).unwrap();
    let old = "[Rank]\nBandModifier2_4GHz=0.1\n";
    rig.scratch.write("etc/iwd/main.conf", old);
    assert_eq!(rig.set(PREFER)["success"], true);
    assert_eq!(rig.conf().unwrap(), "[Rank]\nBandModifier2_4GHz=0.01\n");
    assert_eq!(rig.ran("try-restart"), 1);
}

#[test]
fn only_6_is_replaced_after_a_switch_to_iwd_unless_iwds_file_changed() {
    let rig = Rig::wpa().with(SIX_ONLY);
    rig.world().backend = "iwd";
    let foreign = "[Rank]\nBandModifier2_4GHz=0.5\n";
    rig.scratch.write("etc/iwd/main.conf", foreign);
    assert_eq!(rig.set(PREFER)["error"], "transition_conflict");
    assert_eq!(rig.conf().as_deref(), Some(foreign));
    assert_eq!(rig.world().home().band, "6GHz");

    std::fs::remove_file(rig.env.root.path("etc/iwd/main.conf")).unwrap();
    let answer = rig.set(PREFER);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(rig.world().home().band, "");
    assert_eq!(rig.policy(), PREFER);
}

/// For a forgotten profile nothing is left to put back; for one that cannot be read there is.
#[test]
fn a_profile_that_cannot_be_read_is_not_taken_for_a_forgotten_one() {
    const READ: &str = "802-11-wireless.band con show";
    let on_wpa = Rig::wpa().with(SIX_ONLY);
    // the check before it can still read it
    on_wpa.world().before.push((READ, Box::new(|_| {})));
    let fails = Box::new(|world: &mut World| world.fails.push((READ, "timeout")));
    on_wpa.world().before.push((READ, fails));
    let on_iwd = Rig::iwd().with(PREFER);
    on_iwd.world().fails.push((READ, "timeout"));
    for (rig, policy) in [(on_wpa, SIX_ONLY), (on_iwd, PREFER)] {
        let answer = rig.set(OFF);
        assert_eq!(answer["error"], "profile_read_failed", "{answer}");
        assert_eq!(answer["detail"], "timeout");
        assert_eq!((rig.policy(), rig.ran("systemd-run")), (json!(policy), 0));
    }
}

/// iwd holds one password for the name; which one is not to be guessed.
#[test]
fn prefer_is_refused_while_iwd_knows_the_network_twice() {
    let rig = Rig::iwd();
    let mut second = Profile::new(OTHER, "Home");
    second.autoconnect = false;
    rig.world().profiles.push(second);
    let answer = rig.set(PREFER);
    assert_eq!(answer["error"], "ambiguous_iwd_profiles", "{answer}");
    assert_eq!((rig.conf(), rig.ran("systemd-run")), (None, 0));
}

#[test]
fn undoing_a_change_made_offline_connects_nothing() {
    let rig = Rig::wpa().with(SIX_ONLY);
    rig.world().link = None;
    rig.killed_before("con mod", |net| {
        drop(net.set_band_policy(&json!(OFF), &json!(false)));
    });
    rig.restarts().unwrap();
    assert_eq!(rig.world().home().band, "6GHz");
    assert_eq!((rig.ran("con up"), rig.world().on()), (0, None));
}

/// The network came back, but not on the band that was asked for.
#[test]
fn a_link_on_another_band_does_not_count() {
    for (rig, policy, step, lands) in [
        (Rig::wpa(), SIX_ONLY, "con up", FIVE),
        (Rig::iwd(), STRICT, "try-restart iwd", LOW),
    ] {
        let roams = Box::new(move |world: &mut World| world.roam(lands));
        let later = Box::new(move |world: &mut World| {
            world.before.push(("iw dev wlan0 link", roams));
        });
        rig.world().before.push((step, later));
        let answer = rig.set(policy);
        assert_eq!(answer["error"], "band_policy_apply_failed", "{answer}");
        assert_eq!(answer["rolled_back"], true, "{answer}");
        assert_eq!((rig.policy(), rig.conf()), (json!(OFF), None));
        assert_eq!(rig.world().home().band, "");
        assert_eq!(rig.world().on().unwrap().0, HOME);
    }
}

#[test]
fn prefer_does_not_replace_a_band_the_user_set() {
    let rig = Rig::iwd();
    rig.world().home().band = "a".into();
    let answer = rig.set(PREFER);
    assert_eq!(answer["error"], "external_band_configuration", "{answer}");
    assert_eq!((rig.conf(), rig.ran("systemd-run")), (None, 0));
    assert_eq!(rig.world().home().band, "a");
}

#[test]
fn only_6_can_be_replaced_by_only_5_6_after_a_switch_to_iwd() {
    let rig = Rig::wpa().with(SIX_ONLY);
    rig.world().backend = "iwd";
    let answer = rig.set(STRICT);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(rig.world().home().band, "");
    assert_eq!(rig.policy(), STRICT);
}

/// Its band is in one profile: replaced from another network, it would stay there for good.
#[test]
fn only_6_is_replaced_only_on_its_own_network() {
    let rig = Rig::wpa().with(SIX_ONLY);
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    rig.world().backend = "iwd";
    rig.world().connect(OTHER, OFFICE);
    let answer = rig.set(PREFER);
    assert_eq!(answer["error"], "managed_profile_not_active", "{answer}");
    assert_eq!((rig.policy(), rig.conf()), (json!(SIX_ONLY), None));

    // iwd's value is for every network
    let rig = Rig::iwd().with(STRICT);
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    rig.world().connect(OTHER, OFFICE);
    let answer = rig.set(PREFER);
    assert_eq!(answer["success"], true, "{answer}");
}

#[test]
fn prefer_is_turned_off_also_when_its_first_network_was_forgotten() {
    let rig = Rig::iwd().with(PREFER);
    rig.world().profiles = vec![Profile::new(OTHER, "Office")];
    rig.world().connect(OTHER, OFFICE);
    let answer = rig.set(OFF);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!((rig.conf(), rig.policy()), (None, json!(OFF)));
    assert_eq!(rig.world().on().unwrap().0, OTHER);
}

#[test]
fn the_connection_is_kept_when_the_backend_changes_before_it_is_dropped() {
    let rig = Rig::wpa();
    let switches = Box::new(|world: &mut World| world.backend = "iwd");
    rig.world().before.push(("con mod", switches));
    let answer = rig.set(SIX_ONLY);
    let reason = "The WiFi backend changed during the operation.";
    assert_eq!(answer["message"], reason, "{answer}");
    assert_eq!(answer["rolled_back"], true, "{answer}");
    assert_eq!(rig.ran("con down"), 0);
    assert_eq!(rig.world().home().band, "");
    assert_eq!(rig.world().on(), Some((HOME, 2412)));
}

#[test]
fn a_value_that_is_gone_already_costs_no_restart() {
    let rig = Rig::iwd().with(PREFER);
    std::fs::remove_file(rig.env.root.path("etc/iwd/main.conf")).unwrap();
    let answer = rig.set(OFF);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!((rig.ran("try-restart"), rig.ran("con down")), (0, 0));
    assert_eq!((rig.conf(), rig.policy()), (None, json!(OFF)));
}

// ---- the one-time reconnection ----

#[test]
fn the_strongest_high_access_point_is_chosen_for_one_connection_only() {
    let rig = Rig::wpa();
    let answer = rig.high();
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["selected_frequency"], 5180);
    assert_eq!(answer["frequency_before"], 2412);
    assert_eq!((rig.ran("con down"), rig.ran("con up")), (1, 1));
    assert_eq!(rig.ran("--on-active=60s"), 1);
    assert_eq!(rig.world().home().bssid, "", "the choice was cleared");
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
    assert_eq!(rig.ran(" scan "), 1, "the first scan was enough");
    rig.assert_closed();

    // already there: nothing to do
    let before = rig.ran("");
    let answer = rig.high();
    assert_eq!(answer["reconnected"], false);
    assert_eq!(rig.ran(" scan "), 1);
    assert!(rig.ran("") > before);
    let answer = rig.net().rescan_and_reconnect(&json!("six")).unwrap();
    assert_eq!(answer["frequency"], 5955, "{answer}");
}

#[test]
fn without_a_high_access_point_the_connection_stays() {
    let rig = Rig::wpa();
    rig.world().ap(FIVE).seen = Seen::Never;
    rig.world().ap(SIX).seen = Seen::Never;
    let answer = rig.high();
    assert_eq!(answer["success"], true);
    assert_eq!(answer["better_band_found"], false);
    assert_eq!(rig.ran("scan freq 5180 5260 5280 5955 ssid Home"), 1);
    assert_eq!(rig.ran("dev wifi list ifname wlan0 --rescan no"), 1);

    rig.world().fails.push((" scan ", "busy"));
    rig.world().fails.push(("dev wifi list", "busy"));
    assert_eq!(rig.high()["error"], "scan_failed");
    assert_eq!((rig.ran("con down"), rig.ran("systemd-run")), (0, 0));
}

#[test]
fn what_the_user_changed_during_the_scan_stays() {
    let rig = Rig::wpa();
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    rig.world()
        .before
        .push((" scan ", Box::new(|world| world.connect(OTHER, LOW))));
    assert_eq!(rig.high()["error"], "connection_changed");

    let rig = Rig::wpa();
    rig.world()
        .before
        .push((" scan ", Box::new(|world| world.home().band = "a".into())));
    assert_eq!(rig.high()["error"], "profile_changed");
    assert_eq!(rig.ran("con mod"), 0);
}

#[test]
fn a_failed_reconnection_clears_its_choice_and_returns_to_the_old_network() {
    let rig = Rig::iwd().with(PREFER);
    rig.world().connect(HOME, LOW);
    // iwd takes another access point than the one chosen
    rig.world().ap(FIVE).seen = Seen::Channels;
    rig.world().ap(SIX).seen = Seen::Channels;
    rig.world().before.push((
        "con down",
        Box::new(|world| world.ap(FIVE).seen = Seen::Never),
    ));
    let answer = rig.high();
    assert_eq!(answer["error"], "manual_reconnect_failed", "{answer}");
    assert_eq!(answer["rolled_back"], true, "{answer}");
    assert_eq!(answer["connection_recovered"], true);
    assert_eq!(rig.world().home().bssid, "");
    assert_eq!(rig.policy(), PREFER);
    rig.assert_closed();
}

#[test]
fn a_reconnection_that_ends_on_another_access_point_is_not_a_success() {
    let rig = Rig::wpa();
    let moves = Box::new(|world: &mut World| world.roam(SIX));
    rig.world().before.push(("con mod", Box::new(|_| {})));
    rig.world().before.push(("con mod", moves));
    let answer = rig.high();
    let reason = "The selected radio link changed while clearing the temporary selection";
    assert_eq!(answer["message"], reason, "{answer}");
    assert_eq!(answer["rolled_back"], true, "{answer}");
    assert_eq!(answer["connection_recovered"], true, "{answer}");
    assert_eq!(rig.world().home().bssid, "");
    rig.assert_closed();
}

#[test]
fn a_choice_the_user_made_meanwhile_is_not_cleared() {
    let rig = Rig::wpa();
    let outside = "aa:bb:cc:dd:ee:ff";
    rig.world().before.push((
        "con up",
        Box::new(move |world| {
            let pins = Box::new(move |world: &mut World| world.home().bssid = outside.into());
            world.before.push(("iw dev wlan0 link", pins));
        }),
    ));
    let answer = rig.high();
    assert_eq!(answer["rolled_back"], false, "{answer}");
    assert_eq!(
        answer["rollback_conflicts"],
        json!(["profile BSSID changed outside Legion Go 2 Companion"])
    );
    assert_eq!(rig.world().home().bssid, outside);
    assert!(rig.journal().is_some());
    assert_eq!(rig.world().timers.len(), 1, "the guard still looks at it");
}

#[test]
fn a_stop_during_the_reconnection_does_not_leave_the_console_offline() {
    let rig = Rig::wpa();
    let stop = rig.stop.clone();
    rig.world()
        .before
        .push(("con down", Box::new(move |_| stop.request())));
    let answer = rig.high();
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(rig.world().home().bssid, "");
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
}

#[test]
fn a_reconnection_needs_the_policy_it_belongs_to() {
    for (rig, band, error) in [
        (Rig::iwd(), "high", "preference_disabled"),
        (Rig::iwd().with(PREFER), "six", "preference_disabled"),
        (Rig::wpa().with(SIX_ONLY), "high", "preference_disabled"),
    ] {
        let answer = rig.net().rescan_and_reconnect(&json!(band)).unwrap();
        assert_eq!(answer["error"], error);
    }
    let rig = Rig::wpa();
    rig.world().driver = "iwlwifi";
    assert_eq!(rig.high()["error"], "unsupported_device");
    let rig = Rig::wpa();
    rig.world().home().bssid = LOW.into();
    assert_eq!(rig.high()["error"], "external_bssid_configuration");
    let rig = Rig::wpa();
    rig.world().link = None;
    assert_eq!(rig.high()["error"], "no_wifi");
}
