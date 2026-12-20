// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Which program runs the Wi-Fi, which saved profiles stand in the way, and bringing a connection back in time.

use std::time::Duration;

use super::super::transaction::ACTIVATION;
use super::fake::{HOME, OTHER, Profile, Rig, World};

const UNSURE: &str = "Saved WiFi profiles could not be verified before restarting iwd.";
const LINK: &str = "iw dev wlan0 link";
const STATE: &str = "GENERAL.STATE,GENERAL.CON-UUID";

#[test]
fn without_a_setting_the_one_running_program_is_the_backend() {
    for backend in ["iwd", "wpa_supplicant"] {
        let rig = Rig::new(backend);
        rig.world().fails.push(("--print-config", "broken"));
        assert_eq!(rig.net().current_backend(), Some(backend));
        // both, then none
        rig.world().says.push(("is-active", "active".into()));
        assert_eq!(rig.net().current_backend(), None);
        rig.world().fails.push(("is-active", "inactive"));
        assert_eq!(rig.net().current_backend(), None);
    }
}

/// A profile as nmcli shows it.
fn record(uuid: &str, name: &str) -> String {
    format!(
        "connection.uuid:{uuid}\nconnection.type:802-11-wireless\nconnection.autoconnect:yes\n\
         802-11-wireless.ssid:{name}\n802-11-wireless.hidden:no\n\
         802-11-wireless-security.key-mgmt:wpa-psk\n"
    )
}

/// What cannot be read whole may hide a second password for the same network.
#[test]
fn profiles_that_do_not_add_up_are_not_trusted() {
    let rig = Rig::iwd();
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    let (home, office) = (record(HOME, "Home"), record(OTHER, "Office"));
    let conflict = |shown: &str| {
        rig.world().says = vec![("con show uuid", shown.to_owned())];
        rig.net().iwd_profile_conflict(HOME, true)
    };
    assert_eq!(conflict(&format!("{home}\n{office}")), "");
    let stranger = record("33333333-3333-3333-3333-333333333333", "Office");
    let spoiled = |from: &str, to: &str| format!("{home}\n{}", office.replace(from, to));
    for wrong in [
        home.clone(),
        format!("{home}\n{stranger}"),
        format!("{home}\n{home}\n{office}"),
        spoiled("type:802-11-wireless", "type:vpn"),
        spoiled("autoconnect:yes", "autoconnect:maybe"),
        spoiled("hidden:no", "hidden:maybe"),
        format!("{home}\n{office}802-11-wireless.mode:ap\n"),
        format!("{home}\n{office}802-11-wireless.hidden:no\n"),
    ] {
        assert_eq!(conflict(&wrong), UNSURE, "{wrong}");
    }
    for nameless in ["", "--"] {
        let shown = format!("{}\n{office}", record(HOME, nameless));
        assert_eq!(conflict(&shown), UNSURE, "{nameless:?}");
    }
}

#[test]
fn saved_networks_are_checked_up_to_a_limit() {
    let rig = Rig::iwd();
    for i in 1..1024 {
        let uuid = format!("33333333-3333-3333-3333-{i:012}");
        let more = Profile::new(&uuid, &format!("Net {i}"));
        rig.world().profiles.push(more);
    }
    assert_eq!(rig.net().iwd_profile_conflict(HOME, true), "");
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    assert_eq!(rig.net().iwd_profile_conflict(HOME, true), UNSURE);
}

/// Reconnect; the result and how long it took.
fn reconnect(rig: &Rig, cycle: bool) -> (Result<(), String>, Duration) {
    let began = rig.env.clock.now();
    let result = rig.net().reconnect(HOME, cycle, ACTIVATION, None, false);
    let result = result.map_err(|error| error.message().to_owned());
    (result, rig.env.clock.now() - began)
}

#[test]
fn a_connection_that_cannot_be_dropped_is_said_at_once() {
    let rig = Rig::wpa();
    rig.world().fails.push(("con down", "not allowed"));
    let (result, took) = reconnect(&rig, true);
    assert_eq!(result, Err("not allowed".into()));
    assert_eq!(took, Duration::ZERO);
}

#[test]
fn a_card_that_stays_away_is_given_up_at_the_limit() {
    let rig = Rig::iwd();
    rig.world().vanishes = Duration::from_secs(99);
    rig.world().autoconnects = None;
    rig.world().restart_iwd();
    let (result, took) = reconnect(&rig, false);
    let late = "WiFi device did not become ready before timeout.";
    assert_eq!(result, Err(late.into()));
    assert_eq!(took, Duration::from_secs(25));
}

#[test]
fn a_card_that_is_connecting_is_left_to_it() {
    let rig = Rig::wpa();
    rig.world().link = None;
    let connecting = ("-g GENERAL.STATE device", "50 (connecting)".into());
    rig.world().says.push(connecting);
    assert!(reconnect(&rig, false).0.is_err());
    assert_eq!(rig.ran("con up"), 0);
}

#[test]
fn attempts_that_fail_fast_are_kept_apart() {
    let rig = Rig::iwd();
    rig.world().autoconnects = None;
    rig.world().home().refused_by_nm = true; // after a second
    rig.world().fails.push(("Network Connect", "no"));
    rig.world().restart_iwd();
    assert!(reconnect(&rig, false).0.is_err());
    let ups = rig.at("con up");
    assert!(ups.len() > 2, "{ups:?}");
    let apart = Duration::from_secs(4);
    let all = ups.windows(2).all(|two| two[1] - two[0] >= apart);
    assert!(all, "{ups:?}");
    assert_eq!(rig.ran("Network Connect"), 1);
}

/// The guard's timer does not wait for it.
#[test]
fn asking_iwd_too_does_not_stretch_the_attempt() {
    let rig = Rig::iwd();
    rig.world().autoconnects = None;
    rig.world().home().refused_by_nm = true;
    rig.world().joining = Duration::from_secs(99);
    rig.world().restart_iwd();
    let (result, took) = reconnect(&rig, false);
    assert!(result.is_err());
    assert_eq!(rig.ran("Network Connect"), 1);
    assert!(took <= Duration::from_secs(27), "{took:?}");
}

#[test]
fn iwd_is_not_asked_on_wpa_supplicant() {
    let rig = Rig::wpa();
    rig.world().fails.push(("con up", "busy"));
    assert_eq!(reconnect(&rig, true).0, Err("busy".into()));
    assert!(rig.ran("con up") > 1);
    assert_eq!(rig.ran("busctl"), 0);
}

/// Connected for NetworkManager alone is not connected.
#[test]
fn a_profile_without_a_radio_link_has_not_come_back() {
    let rig = Rig::wpa();
    rig.world().fails.push((LINK, "no link"));
    assert!(reconnect(&rig, false).0.is_err());

    let rig = Rig::wpa();
    let gone = Box::new(|world: &mut World| world.fails.push((LINK, "no link")));
    rig.world().before.push(("con up", gone));
    let text = "The requested WiFi profile did not obtain a radio link before timeout.";
    assert_eq!(reconnect(&rig, true).0, Err(text.into()));
}

/// Connected for NetworkManager alone, or with a radio link to a network it is still joining.
#[test]
fn half_a_connection_is_not_online() {
    let rig = Rig::iwd();
    assert!(rig.net().online());
    rig.world().fails.push((LINK, "no link"));
    assert!(!rig.net().online());
    rig.world().fails.clear();
    let connecting = format!("50 (connecting)\n{HOME}\n");
    rig.world().says.push((STATE, connecting));
    assert!(!rig.net().online());
}

#[test]
fn a_network_that_works_is_not_held_up_by_its_second_profile() {
    let rig = Rig::iwd();
    rig.world().profiles.push(Profile::new(OTHER, "Home"));
    assert_eq!(reconnect(&rig, false), (Ok(()), Duration::ZERO));
    let other = rig.net().reconnect(OTHER, false, ACTIVATION, None, true);
    assert!(other.is_ok(), "another one that works will do");
    assert_eq!(rig.ran("con up"), 0);
}

/// NetworkManager answers before the old connection is gone.
#[test]
fn the_old_connection_is_not_taken_for_the_new_one() {
    let rig = Rig::wpa();
    {
        let mut world = rig.world();
        world.says.push(("con down", String::new()));
        world.before.push((STATE, Box::new(|_| {})));
        let gone = Box::new(|world: &mut World| world.link = None);
        world.before.push((STATE, gone));
    }
    assert_eq!(reconnect(&rig, true).0, Ok(()));
    assert_eq!(rig.ran("con up"), 1);
}

/// The guard's timer does not wait, and iwd may still connect by itself.
#[test]
fn an_activation_that_hangs_ends_before_the_limit() {
    let rig = Rig::iwd();
    rig.world().autoconnects = Some(Duration::from_secs(24));
    rig.world().joining = Duration::from_secs(99);
    rig.world().restart_iwd();
    let (result, took) = reconnect(&rig, false);
    assert_eq!(result, Ok(()));
    assert!(took <= Duration::from_secs(25), "{took:?}");
}

#[test]
fn networkmanager_gets_time_to_take_over_what_iwd_joined() {
    let rig = Rig::iwd();
    rig.world().home().refused_by_nm = true;
    rig.world().says.push(("Network Connect", String::new()));
    rig.world().autoconnects = Some(Duration::from_secs(12));
    rig.world().restart_iwd();
    assert_eq!(reconnect(&rig, false).0, Ok(()));
    assert_eq!(rig.ran("Network Connect"), 1);
    assert_eq!(rig.ran("con up"), 1, "not asked again meanwhile");
}

/// Also when it takes nearly all the time left, and with other saved networks in reach.
#[test]
fn iwd_joins_the_one_network_it_is_asked_for() {
    let rig = Rig::iwd();
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    rig.world().home().refused_by_nm = true;
    rig.world().autoconnects = None;
    rig.world().joining = Duration::from_secs(14);
    rig.world().restart_iwd();
    assert_eq!(reconnect(&rig, false).0, Ok(()));
    assert_eq!(rig.ran("Network Connect"), 1);
    assert_eq!(rig.world().on().map(|(uuid, _)| uuid), Some(HOME));
}

#[test]
fn a_failure_without_a_reason_is_still_told() {
    let rig = Rig::wpa();
    rig.world().fails.push(("con up", ""));
    assert_eq!(reconnect(&rig, true).0, Err("WiFi reconnect failed".into()));
}
