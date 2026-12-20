// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What happens when a change is cut off: by the next start of the plugin, or by the guard when there is none.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dk::{Value, json};

use super::super::hw::Net;
use super::fake::{FIVE, HOME, LOW, OTHER, Profile, Rig, Seen, World};

const OFF: &str = "off";
const PREFER: &str = "five_six_no_24";
const STRICT: &str = "five_six_only";
const SIX_ONLY: &str = "six_ghz_only";
const OFFICE: &str = "aa:bb:cc:00:00:99";

fn choose(policy: &'static str) -> impl FnOnce(&Net) {
    move |net| drop(net.set_band_policy(&json!(policy), &json!(false)))
}

fn reconnect(net: &Net) {
    drop(net.rescan_and_reconnect(&json!("high")));
}

/// Every step at which the plugin can be killed, on the way to every policy.
const KILLS: [(&str, &str, &str); 9] = [
    ("iwd", PREFER, "try-restart iwd"),
    ("iwd", PREFER, "con show uuid"),
    ("iwd", PREFER, "systemctl stop"),
    ("iwd", STRICT, "try-restart iwd"),
    ("iwd", STRICT, "systemctl stop"),
    ("wpa_supplicant", SIX_ONLY, "con mod"),
    ("wpa_supplicant", SIX_ONLY, "con down"),
    ("wpa_supplicant", SIX_ONLY, "con up"),
    ("wpa_supplicant", SIX_ONLY, "systemctl stop"),
];

#[test]
fn a_killed_change_is_undone_by_the_guard_and_the_network_is_back() {
    for (backend, policy, step) in KILLS {
        let rig = Rig::new(backend);
        rig.killed_before(step, choose(policy));
        if rig.journal().is_none() {
            assert_eq!(
                rig.world().on().unwrap().0,
                HOME,
                "{policy} {step}: before it began"
            );
            continue;
        }
        let done = rig.journal().unwrap()["phase"] == "committed";
        assert_eq!(rig.timer(), 0, "{policy} {step}");
        assert_eq!(rig.world().on().unwrap().0, HOME, "{policy} {step}");
        match done {
            true => assert_eq!(rig.policy(), policy),
            false => {
                assert_eq!(rig.conf(), None, "{policy} {step}");
                assert_eq!(rig.world().home().band, "");
                assert_eq!(rig.world().running_modifier, "");
                assert_eq!(rig.policy(), OFF);
                assert_eq!(rig.journal().unwrap()["phase"], "rolled_back");
            }
        }
        // the next start clears what is left
        rig.restarts().unwrap();
        assert_eq!(rig.journal(), None);
        assert_eq!(rig.world().on().unwrap().0, HOME);
    }
}

/// The same time is in the names of the guard's units, which systemd takes only once.
#[test]
fn a_journal_says_when_its_change_began() {
    let hour = Duration::from_secs(3600); // the clock may be set meanwhile
    let earlier = (SystemTime::now() - hour).duration_since(UNIX_EPOCH);
    let rig = Rig::iwd();
    rig.killed_before("try-restart", choose(PREFER));
    let journal = rig.journal().unwrap();
    assert!(journal["created_at"].as_u64().unwrap() > earlier.unwrap().as_secs());
}

#[test]
fn a_killed_change_is_undone_by_the_next_start_too() {
    for (backend, policy, step) in KILLS {
        let rig = Rig::new(backend);
        rig.killed_before(step, choose(policy));
        rig.env.clock.advance(Duration::from_secs(30));
        rig.restarts().unwrap();
        rig.assert_closed();
        assert_eq!(rig.world().on().unwrap().0, HOME, "{policy} {step}");
        let kept = rig.policy() == policy;
        assert_eq!(kept, step == "systemctl stop", "{policy} {step}");
        assert_eq!(
            rig.world().running_modifier.is_empty(),
            !kept || policy == SIX_ONLY
        );
    }
}

#[test]
fn a_killed_reconnection_is_undone() {
    for step in ["con mod", "con down", "con up"] {
        let rig = Rig::wpa();
        rig.killed_before(step, reconnect);
        assert_eq!(rig.timer(), 0);
        assert_eq!(rig.world().home().bssid, "", "{step}");
        assert_eq!(rig.world().on().unwrap().0, HOME, "{step}");
    }
}

#[test]
fn a_working_network_is_never_dropped_by_a_recovery() {
    // NetworkManager connected the same network again by itself
    let rig = Rig::wpa();
    rig.killed_before("con up", reconnect);
    rig.world().connect(HOME, LOW);
    rig.world().log.clear();
    assert_eq!(rig.timer(), 0);
    assert_eq!((rig.ran("con down"), rig.ran("con up")), (0, 0));
    assert_eq!(rig.world().home().bssid, "");

    // the user took another network
    for (backend, policy, step) in [
        ("wpa_supplicant", SIX_ONLY, "con up"),
        ("iwd", PREFER, "systemctl is-active iwd"),
    ] {
        let rig = Rig::new(backend);
        rig.world().profiles.push(Profile::new(OTHER, "Office"));
        rig.world().autoconnects = None;
        if backend == "iwd" {
            rig.killed_before("try-restart iwd", choose(policy));
            rig.world().restart_iwd();
        } else {
            rig.killed_before(step, choose(policy));
        }
        rig.env.clock.advance(Duration::from_secs(20));
        rig.world().connect(OTHER, "aa:bb:cc:00:00:99");
        rig.world().log.clear();
        rig.timer();
        assert_eq!(rig.ran("con down"), 0, "{policy}");
        assert_eq!(rig.ran(&format!("con up uuid {HOME}")), 0, "{policy}");
        assert_eq!(
            rig.world().on().map(|(uuid, _)| uuid),
            Some(OTHER),
            "{policy}"
        );
    }
}

#[test]
fn the_file_restored_before_a_power_cut_still_restarts_iwd() {
    let rig = Rig::iwd();
    rig.killed_before("try-restart iwd", choose(PREFER));
    // iwd was restarted just before, and the first recovery dies after it restored the file
    rig.world().restart_iwd();
    assert_eq!(rig.world().running_modifier, "0.01");
    rig.env.clock.advance(Duration::from_secs(20));
    rig.killed_before("try-restart iwd", |net| drop(net.recover()));
    assert_eq!(rig.conf(), None, "the file is back");
    assert_eq!(rig.world().running_modifier, "0.01", "iwd does not know");
    rig.restarts().unwrap();
    assert_eq!(rig.world().running_modifier, "");
    assert_eq!(rig.world().on().unwrap().0, HOME);
    rig.assert_closed();
}

/// The journal says that iwd has to restart before its file changes, not after.
#[test]
fn the_restart_is_noted_before_the_file_is_touched() {
    let rig = Rig::iwd();
    rig.killed_before("try-restart iwd", choose(PREFER));
    let mut journal = rig.journal().unwrap();
    // this file cannot be restored, so nothing is saved after the attempt
    journal["iwd_before"]["empty_file_content"] = json!("not empty");
    rig.save_journal(Value::Object(journal));
    let config = "NetworkManager --print-config";
    rig.world().before.push((config, Box::new(|_| {})));
    rig.killed_before(config, |net| drop(net.recover()));
    let journal = rig.journal().unwrap();
    assert_eq!(journal["phase"], "rolling_back");
    assert_eq!(journal["rollback_iwd_restart_required"], true);
    assert_eq!(journal["rollback_iwd_restart_completed"], false);
    assert_eq!(journal["rollback_reconnect_uuid"], HOME);
}

#[test]
fn a_restart_still_due_is_dropped_after_a_switch_to_wpa_supplicant() {
    let rig = Rig::iwd();
    rig.killed_before("try-restart iwd", choose(PREFER));
    rig.killed_before("try-restart iwd", |net| drop(net.recover()));
    rig.world().backend = "wpa_supplicant";
    rig.world().link = None;
    rig.world().log.clear();
    assert_eq!(rig.timer(), 0);
    assert_eq!((rig.ran("try-restart"), rig.ran("con up")), (0, 0));
}

#[test]
fn a_policy_almost_turned_off_is_finished_without_another_restart() {
    let rig = Rig::iwd().with(PREFER);
    // iwd runs with its own settings again, and connects by itself
    rig.killed_before("UUID,TYPE con show", choose(OFF));
    assert_eq!(rig.journal().unwrap()["iwd_restarted"], true);
    rig.world().log.clear();
    assert_eq!(rig.timer(), 0);
    assert_eq!((rig.conf(), rig.policy()), (None, json!(OFF)));
    assert_eq!(
        (
            rig.ran("try-restart"),
            rig.ran("con down"),
            rig.ran("con up")
        ),
        (0, 0, 0)
    );
    assert_eq!(rig.world().on().unwrap().0, HOME);
}

#[test]
fn a_stop_after_the_connection_was_dropped_waits_until_it_is_back() {
    let rig = Rig::wpa();
    rig.world().ap(super::fake::LOW).signal = -90;
    let stop = rig.stop.clone();
    let stops = Box::new(move |_: &mut World| stop.request());
    rig.world().before.push(("con down", stops));
    // the first attempt fails at once, the second works
    let fails = Box::new(|world: &mut World| world.fails.push(("con up", "busy")));
    rig.world().before.push(("con up", fails));
    let works = Box::new(|world: &mut World| world.fails.clear());
    rig.world().before.push(("con up", works));
    choose(SIX_ONLY)(&rig.net());
    assert_eq!(rig.world().on(), Some((HOME, 5955)));
}

#[test]
fn after_a_switch_to_wpa_supplicant_only_the_file_is_restored() {
    let rig = Rig::iwd();
    rig.killed_before("try-restart iwd", choose(PREFER));
    rig.world().backend = "wpa_supplicant";
    rig.world().log.clear();
    assert_eq!(rig.timer(), 0);
    assert_eq!(rig.conf(), None);
    assert_eq!(
        (
            rig.ran("try-restart"),
            rig.ran("con up"),
            rig.ran("con down")
        ),
        (0, 0, 0)
    );
}

#[test]
fn a_rollback_that_meets_a_foreign_value_leaves_it_and_still_connects() {
    let rig = Rig::wpa();
    rig.killed_before("con up", choose(SIX_ONLY));
    rig.world().home().band = "a".into();
    assert_eq!(rig.timer(), 1);
    assert_eq!(rig.world().home().band, "a");
    assert_eq!(rig.world().on().unwrap().0, HOME);
    let journal = rig.journal().unwrap();
    assert_eq!(journal["phase"], "rollback_failed");
    let conflict = "profile band changed outside Legion Go 2 Companion";
    assert_eq!(journal["rollback_conflicts"], json!([conflict]));
    let status = rig.net().status().unwrap();
    let shown = format!("band policy rollback failed: {conflict}");
    assert_eq!(status["live"]["recovery_errors"], json!([shown]));
    let answer = rig.set(OFF);
    assert_eq!(answer["error"], "band_policy_recovery_required");
    assert_eq!(answer["recovery_state_preserved"], true);
    // the user clears it: the next try ends the operation
    rig.world().home().band = String::new();
    assert_eq!(rig.set(OFF)["success"], true);
    assert_eq!(rig.journal(), None);
}

#[test]
fn the_guard_tries_again_while_wifi_is_still_starting() {
    let rig = Rig::wpa();
    rig.killed_before("con up", choose(SIX_ONLY));
    rig.world().joining = Duration::from_secs(99);
    rig.world().before.push(("con up", Box::new(|_| {})));
    let soon = Box::new(|world: &mut World| world.joining = Duration::from_secs(1));
    rig.world().before.push(("con up", soon));
    assert_eq!(rig.timer(), 0);
    assert_eq!(rig.ran("con up"), 2);
    assert_eq!(rig.world().on().unwrap().0, HOME);

    let rig = Rig::wpa();
    rig.killed_before("con up", choose(SIX_ONLY));
    rig.world().joining = Duration::from_secs(99);
    assert_eq!(rig.timer(), 1);
    assert_eq!(rig.journal().unwrap()["phase"], "rollback_failed");
    rig.world().joining = Duration::from_secs(1);
    rig.restarts().unwrap();
    assert_eq!(rig.world().on().unwrap().0, HOME);
}

#[test]
fn when_the_plugin_is_gone_the_guard_ends_with_the_systems_own_settings() {
    // an update turns the policy off and is killed in the middle; the plugin does not come back
    let cases = [
        (PREFER, OFF, "try-restart iwd"),
        (PREFER, STRICT, "try-restart iwd"),
        (PREFER, OFF, "systemctl stop"),
        (
            STRICT,
            PREFER,
            "GENERAL.STATE,GENERAL.CON-UUID device show wlan0",
        ),
    ];
    for (before, after, step) in cases {
        let rig = Rig::iwd().with(before);
        rig.world().timers.clear();
        match step.starts_with("GENERAL") {
            true => {
                rig.killed_before("try-restart iwd", choose(after));
                rig.world().restart_iwd();
            }
            false => rig.killed_before(step, choose(after)),
        }
        std::fs::remove_dir_all(&rig.env.plugin).unwrap();
        assert_eq!(rig.timer(), 0, "{before} -> {after} at {step}");
        assert_eq!(rig.conf(), None, "{before} -> {after} at {step}");
        assert_eq!(
            rig.world().running_modifier,
            "",
            "{before} -> {after} at {step}"
        );
        assert_eq!(rig.policy(), OFF);
        assert_eq!(rig.world().on().unwrap().0, HOME);
        let done = step == "systemctl stop";
        assert_eq!(
            rig.journal().is_some(),
            done,
            "a finished change is left to a next start"
        );
    }
}

#[test]
fn turning_off_six_ghz_is_finished_by_the_guard_not_undone() {
    let rig = Rig::wpa().with(SIX_ONLY);
    rig.killed_before("con down", choose(OFF));
    assert_eq!(rig.timer(), 0);
    assert_eq!(rig.world().home().band, "");
    assert_eq!(rig.policy(), OFF);
    assert_eq!(rig.world().on().unwrap().0, HOME);

    // but the plugin's own next start undoes it, and then does what the user wants
    let rig = Rig::wpa().with(SIX_ONLY);
    rig.killed_before("con down", choose(OFF));
    rig.restarts().unwrap();
    assert_eq!(rig.world().home().band, "6GHz");
    assert_eq!(rig.policy(), SIX_ONLY);
}

#[test]
fn six_ghz_only_ends_with_a_plugin_that_is_gone() {
    let rig = Rig::wpa().with(SIX_ONLY);
    rig.killed_before("con mod", choose(OFF));
    assert_eq!(rig.world().home().band, "6GHz");
    std::fs::remove_dir_all(&rig.env.plugin).unwrap();
    assert_eq!(rig.timer(), 0);
    assert_eq!(rig.world().home().band, "");
    assert_eq!(rig.policy(), OFF);
    assert_eq!(rig.world().on().unwrap().0, HOME);
    assert_eq!(rig.journal(), None);
}

/// It does not say what to undo, so nothing is tried and the settings stay closed.
#[test]
fn a_failed_rollback_without_its_changes_is_left_to_the_user() {
    let rig = Rig::iwd();
    let settings = rig.env.settings.join("wifi_settings.json");
    rig.save_journal(json!({
        "schema": 1, "phase": "rollback_failed", "settings_file": settings.to_string_lossy(),
        "rollback_conflicts": ["a reason"],
    }));
    let journal = rig.journal();
    rig.world().log.clear();
    assert_eq!(rig.guard(&args()), 1);
    assert_eq!(rig.restarts(), Err(vec!["a reason".to_owned()]));
    assert_eq!(rig.world().log.len(), 0);
    assert_eq!(rig.journal(), journal);
}

#[test]
fn journals_of_2_5_0_are_finished_in_every_phase() {
    let settings = |rig: &Rig| {
        let file = rig.env.settings.join("wifi_settings.json");
        file.to_string_lossy().into_owned()
    };
    let journal = |rig: &Rig, phase: &str| {
        let before = json!({"band_policy": OFF, "band_policy_state": {}});
        let after =
            json!({"band_policy": PREFER, "band_policy_state": {"schema": 1, "mode": PREFER}});
        json!({
            "schema": 1, "operation_id": "1-1", "phase": phase, "created_at": 1,
            "settings_file": settings(rig), "settings_before": before, "settings_after": after,
            "mode_before": OFF, "mode_target": PREFER, "active_uuid_before": HOME, "backend_before": "iwd",
            "profile_before": {"uuid": HOME, "band": "", "was_active": true},
            "iwd_before": {"file_exists": false, "rank_section_present": false, "modifier_present": false,
                "modifier_value": ""},
            "mutations": {"iwd": {"planned": true, "applied": true, "expected_present": true,
                "expected_value": "0.01"}},
            "rollback_unit": "wifi-optimizer-go2-band-rollback-1-1",
        })
    };
    for (phase, policy, kept) in [
        ("pending", OFF, false),
        ("applying", OFF, false),
        ("rolling_back", OFF, false),
        ("rollback_failed", OFF, false),
        ("verified", PREFER, true),
        ("committed", OFF, true),
        ("rolled_back", OFF, true),
    ] {
        let rig = Rig::iwd();
        rig.scratch
            .write("etc/iwd/main.conf", "[Rank]\nBandModifier2_4GHz=0.01\n");
        rig.save_journal(journal(&rig, phase));
        rig.restarts().unwrap_or_else(|e| panic!("{phase}: {e:?}"));
        assert_eq!(rig.journal(), None, "{phase}");
        assert_eq!(rig.policy(), policy, "{phase}");
        assert_eq!(rig.conf().is_some(), kept, "{phase}");
        assert_eq!(rig.world().on().unwrap().0, HOME, "{phase}");
        // and by the guard, which keeps a verified change
        let rig = Rig::iwd();
        rig.scratch
            .write("etc/iwd/main.conf", "[Rank]\nBandModifier2_4GHz=0.01\n");
        rig.save_journal(journal(&rig, phase));
        assert_eq!(rig.guard(&args()), 0, "{phase}");
        assert_eq!(rig.conf().is_some(), kept, "{phase}");
    }
}

fn args() -> Vec<String> {
    let path = "/var/lib/legiongo2companion-wifi/band-policy-transaction.json";
    vec!["--rollback-band-policy".into(), path.into()]
}

#[test]
fn the_guard_touches_nothing_it_cannot_trust() {
    let rig = Rig::iwd();
    assert_eq!(rig.guard(&["--probe".into()]), 0);
    assert_eq!(rig.guard(&args()), 0, "nothing to do");
    assert_eq!(rig.guard(&[]), 2);
    let elsewhere = "/tmp/band-policy-transaction.json".into();
    assert_eq!(rig.guard(&["--rollback-band-policy".into(), elsewhere]), 2);
    let settings = rig.env.settings.join("wifi_settings.json");
    let settings = settings.to_string_lossy();
    let mutations = json!({"iwd": {"planned": true}});
    for journal in [
        json!({"schema": 2, "phase": "pending", "settings_file": settings}),
        json!({"schema": 1, "phase": "pending", "settings_file": "/etc/passwd"}),
        json!({"schema": 1, "phase": "pending", "mutations": mutations}),
    ] {
        rig.save_journal(journal);
        rig.world().log.clear();
        assert_eq!(rig.guard(&args()), 2);
        assert_eq!(rig.world().log.len(), 0);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        rig.save_journal(json!({"schema": 1, "phase": "pending", "settings_file": settings}));
        let path = rig.env.root.path(&args()[1]);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(rig.guard(&args()), 2);
        let guard = rig
            .env
            .root
            .path("/var/lib/legiongo2companion-wifi/wifi-guard");
        rig.net().install_guard().unwrap();
        let mode = std::fs::metadata(guard).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[test]
fn an_unreadable_or_unknown_journal_closes_the_settings_and_stays() {
    for (text, shown) in [
        ("{broken", "unreadable"),
        (r#"{"schema": 1, "phase": "dreaming"}"#, "dreaming"),
    ] {
        let rig = Rig::iwd();
        rig.save_journal(json!({"schema": 1, "phase": "pending"}));
        let path = rig.env.root.path(&args()[1]);
        std::fs::write(&path, text).unwrap();
        rig.world().log.clear();
        assert!(rig.restarts().is_err());
        let status = rig.net().status().unwrap();
        let errors = status["live"]["recovery_errors"].to_string();
        assert!(errors.contains(shown), "{errors}");
        assert_eq!(rig.set(PREFER)["error"], "band_policy_recovery_required");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(rig.ran("try-restart"), 0);
    }
}

#[test]
fn a_stop_while_iwd_comes_back_leaves_the_rest_to_the_journal() {
    let rig = Rig::iwd();
    let stop = rig.stop.clone();
    rig.world()
        .before
        .push(("try-restart", Box::new(move |_| stop.request())));
    let error = rig.net().set_band_policy(&json!(PREFER), &json!(false));
    assert_eq!(error.unwrap_err().name(), crate::core::work::STOPPED);
    let journal = rig.journal().unwrap();
    assert_eq!(journal["phase"], "pending");
    assert_eq!(journal["iwd_restarted"], true);
    assert_eq!(rig.world().timers.len(), 1);
    assert_eq!(rig.timer(), 0);
    assert_eq!((rig.conf(), rig.policy()), (None, json!(OFF)));
    assert_eq!(rig.world().on().unwrap().0, HOME);
}

#[test]
fn a_full_disk_does_not_keep_the_network_away() {
    let rig = Rig::wpa();
    rig.killed_before("con up", choose(SIX_ONLY));
    // neither the journal nor the settings can be written any more
    let journal = rig.env.root.path(&args()[1]);
    let mut found: dk::Map<String, Value> = rig.journal().unwrap();
    std::fs::remove_file(&journal).unwrap();
    std::fs::create_dir(&journal).unwrap();
    let conflicts = rig.net().finishing().restore(&mut found, "test");
    assert_eq!(conflicts, Vec::<String>::new());
    assert_eq!(rig.world().home().band, "");
    assert_eq!(rig.world().on().unwrap().0, HOME);
}

/// Otherwise the guard would later undo a change reported as done.
#[test]
fn a_change_that_cannot_be_recorded_is_undone_at_once() {
    let rig = Rig::wpa();
    let journal = rig.env.root.path(&args()[1]);
    let fills = Box::new(move |_: &mut World| {
        std::fs::remove_file(&journal).unwrap();
        std::fs::create_dir(&journal).unwrap();
    });
    rig.world().before.push(("con up", fills));
    let answer = rig.set(SIX_ONLY);
    assert_eq!(answer["success"], false, "{answer}");
    assert_eq!(rig.world().home().band, "");
    assert_eq!(rig.world().on().unwrap().0, HOME);
    assert_eq!(rig.policy(), OFF);
}

#[test]
fn the_network_comes_back_also_when_iwd_must_do_it() {
    let rig = Rig::iwd();
    {
        let mut world = rig.world();
        world.home().refused_by_nm = true;
        world.autoconnects = None;
    }
    rig.killed_before("con up", choose(PREFER));
    assert_eq!(rig.timer(), 0);
    assert_eq!(rig.ran("net.connman.iwd.Network Connect"), 1);
    assert_eq!(rig.world().on().unwrap().0, HOME);
}

#[test]
fn the_running_plugin_sees_what_the_guard_saved() {
    let rig = Rig::iwd().with(PREFER);
    rig.world().fails.push(("try-restart iwd", "busy"));
    rig.set(OFF);
    assert_eq!(rig.policy(), PREFER);
    rig.world().fails.clear();
    assert_eq!(rig.timer(), 0);
    assert_eq!(rig.conf(), None);
    assert_eq!(rig.policy(), OFF);
}

/// Nothing was written then, so the monitor can end it later. Everything else has to be undone first.
#[test]
fn only_a_lost_connection_does_not_keep_the_module_closed() {
    let rig = Rig::iwd();
    let automatic = "automatic_high_band_reconnect";
    for (phase, operation, mutations, open) in [
        ("rollback_failed", automatic, json!({}), true),
        (
            "rollback_failed",
            automatic,
            json!({"nm_bssid": {"planned": true}}),
            false,
        ),
        ("rollback_failed", "", json!({}), false),
        ("pending", automatic, json!({}), false),
    ] {
        rig.save_journal(json!({
            "schema": 1, "phase": phase, "operation": operation, "mutations": mutations,
        }));
        let left = rig.net().only_connection_left();
        assert_eq!(left, open, "{phase} {operation} {mutations}");
    }
}

#[test]
fn a_change_under_way_or_finished_is_not_shown_as_a_failed_recovery() {
    let rig = Rig::iwd();
    for phase in [
        "pending",
        "applying",
        "verified",
        "committed",
        "rolling_back",
        "rolled_back",
    ] {
        rig.save_journal(json!({"schema": 1, "phase": phase}));
        let status = rig.net().status().unwrap();
        assert!(status["live"].get("recovery_errors").is_none(), "{phase}");
        assert_eq!(status["drift"], json!({}), "{phase}");
    }
}

/// A journal that a power cut could take away is no journal.
#[cfg(unix)]
#[test]
fn nothing_changes_before_the_disk_confirmed_the_journal() {
    use dk::fs::fault;
    let rig = Rig::iwd();
    rig.net().install_guard().unwrap();
    fault::record();
    rig.save_journal(json!({"schema": 1, "phase": "pending"}));
    let last = fault::steps().len() - 1;
    assert_eq!(fault::steps()[last], fault::Step::SyncFolder);
    rig.net().remove_journal().unwrap();
    fault::fail_at_step(last, fault::EIO);
    let answer = rig.net().set_band_policy(&json!(PREFER), &json!(false));
    fault::clear();
    assert_eq!(answer.unwrap_err().errno(), Some(fault::EIO));
    assert_eq!((rig.conf(), rig.policy()), (None, json!(OFF)));
    assert_eq!((rig.ran("--on-active"), rig.ran("try-restart")), (0, 0));
}

#[test]
fn the_log_says_which_operation_came_to_what() {
    let told = |rig: &Rig| -> Vec<Value> {
        let records = rig.env.diag.records().into_iter();
        let records = records.filter(|record| record["event"] == "transaction");
        let told = records.map(|record| {
            let of = &record["context"];
            let (pending, restored) = (&of["pending"], &of["restored"]);
            json!([
                record["level"],
                of["operation"],
                of["phase"],
                pending,
                restored
            ])
        });
        told.collect()
    };
    let rig = Rig::wpa();
    reconnect(&rig.net());
    let manual = "manual_high_band_reconnect";
    let line = |phase: &str, pending: bool| json!(["info", manual, phase, pending, false]);
    let expected = [
        line("pending", true),
        line("verified", true),
        line("committed", false),
    ];
    assert_eq!(told(&rig), expected);

    let rig = Rig::wpa();
    rig.killed_before("con up", choose(SIX_ONLY));
    rig.world().home().band = "a".into();
    assert!(rig.restarts().is_err());
    let failed = json!(["warning", "band_policy", "rollback_failed", true, false]);
    assert_eq!(told(&rig).last(), Some(&failed));
    rig.world().home().band = String::new();
    rig.restarts().unwrap();
    let undone = json!(["info", "band_policy", "rolled_back", false, true]);
    assert_eq!(told(&rig).last(), Some(&undone));
}

#[test]
fn a_guard_that_fails_without_a_word_is_still_explained() {
    let rig = Rig::iwd();
    rig.world().fails.push(("--probe", ""));
    let answer = rig.set(PREFER);
    assert_eq!(answer["error"], "rollback_watchdog_failed");
    assert_eq!(answer["detail"], "The rollback guard did not start.");
}

/// The change began without a connection; undoing it restarts iwd, which drops the network taken since.
#[test]
fn a_network_taken_meanwhile_that_does_not_come_back_is_reported() {
    let rig = Rig::iwd().with(STRICT);
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    rig.world().autoconnects = None;
    rig.world().link = None;
    rig.killed_before("try-restart iwd", choose(OFF));
    rig.world().connect(OTHER, "aa:bb:cc:00:00:99");
    rig.world().joining = Duration::from_secs(99);
    let conflicts = rig.restarts().unwrap_err();
    assert_eq!(rig.world().on(), None);
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert!(conflicts[0].starts_with("WiFi reconnect failed"));
    assert_eq!(rig.journal().unwrap()["phase"], "rollback_failed");
}

/// A policy turned off without a connection was cut off, and the user took the office's network since. It does not come
/// back at once when undoing the change restarts iwd.
fn office_taken_meanwhile() -> Rig {
    let rig = Rig::iwd().with(STRICT);
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    rig.world().autoconnects = None;
    rig.world().link = None;
    rig.killed_before("try-restart iwd", choose(OFF));
    rig.world().ap(OFFICE).frequency = 5180;
    rig.world().connect(OTHER, OFFICE);
    rig.world().joining = Duration::from_secs(99);
    rig
}

#[test]
fn a_dropped_network_is_owed_until_it_is_back() {
    let rig = office_taken_meanwhile();
    for _ in 0..2 {
        assert_eq!(rig.restarts().unwrap_err().len(), 1);
        assert_eq!(rig.journal().unwrap()["phase"], "rollback_failed");
    }
    assert_eq!(rig.timer(), 1, "nor does the guard call it done");
    rig.world().joining = Duration::from_secs(1);
    rig.world().log.clear();
    rig.restarts().unwrap();
    assert_eq!(rig.world().on().map(|(uuid, _)| uuid), Some(OTHER));
    assert_eq!(rig.ran("try-restart"), 0, "iwd was restarted already");
    // the guard had finished turning the policy off
    assert_eq!((rig.journal(), rig.policy()), (None, json!(OFF)));
}

/// NetworkManager already names a network it is still connecting to: that is no connection yet.
#[test]
fn a_network_that_is_only_connecting_does_not_end_the_recovery() {
    let rig = Rig::iwd();
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    rig.world().autoconnects = None;
    rig.killed_before("try-restart iwd", choose(PREFER));
    rig.world().connect(OTHER, OFFICE);
    let connecting = Box::new(|world: &mut World| {
        let shown = format!("50 (connecting)\n{OTHER}\n");
        world.says.push(("GENERAL.STATE,GENERAL.CON-UUID", shown));
        world.joining = Duration::from_secs(99);
    });
    rig.world().before.push(("try-restart iwd", connecting));
    for _ in 0..2 {
        assert_eq!(rig.restarts().unwrap_err().len(), 1);
        assert_eq!(rig.journal().unwrap()["rollback_owed_uuid"], OTHER);
    }
    rig.world().says.clear();
    rig.world().joining = Duration::from_secs(1);
    rig.restarts().unwrap();
    assert_eq!(rig.world().on().map(|(uuid, _)| uuid), Some(OTHER));
}

/// Before the journal says that iwd was restarted, and after.
#[test]
fn a_network_dropped_before_the_process_died_is_brought_back() {
    for (step, restarts) in [("try-restart iwd", 1), ("UUID,TYPE con show", 0)] {
        let rig = office_taken_meanwhile();
        rig.world().joining = Duration::from_secs(1);
        rig.killed_before(step, |net| drop(net.recover()));
        if restarts == 1 {
            rig.world().restart_iwd();
        }
        assert_eq!(rig.world().on(), None);
        rig.env.clock.advance(Duration::from_secs(20));
        rig.world().log.clear();
        rig.restarts().unwrap();
        let on = rig.world().on().map(|(uuid, _)| uuid.to_owned());
        assert_eq!(on.as_deref(), Some(OTHER), "{step}");
        assert_eq!(rig.ran("try-restart"), restarts, "{step}");
        assert_eq!(rig.journal(), None);
    }
}

#[test]
fn another_network_that_works_ends_the_wait_and_is_not_dropped() {
    let rig = office_taken_meanwhile();
    rig.restarts().unwrap_err();
    rig.world().connect(HOME, FIVE);
    rig.world().log.clear();
    rig.restarts().unwrap();
    assert_eq!((rig.ran("con up"), rig.ran("con down")), (0, 0));
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
    assert_eq!(rig.journal(), None);

    // also one that connects while the dropped one is waited for
    let rig = office_taken_meanwhile();
    rig.restarts().unwrap_err();
    rig.world().log.clear();
    let meanwhile = Box::new(|world: &mut World| world.connect(HOME, FIVE));
    rig.world().before.push(("UUID,TYPE con show", meanwhile));
    rig.restarts().unwrap();
    assert_eq!((rig.ran("con up"), rig.ran("con down")), (0, 0));
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
}

#[test]
fn a_dropped_network_is_not_waited_for_once_forgotten_or_on_wpa_supplicant() {
    let rig = office_taken_meanwhile();
    rig.restarts().unwrap_err();
    rig.world().profiles.retain(|profile| profile.uuid != OTHER);
    rig.restarts().unwrap();
    assert_eq!(rig.journal(), None);

    let rig = office_taken_meanwhile();
    rig.restarts().unwrap_err();
    rig.world().backend = "wpa_supplicant";
    rig.world().log.clear();
    rig.restarts().unwrap();
    assert_eq!((rig.ran("con up"), rig.ran("try-restart")), (0, 0));
    assert_eq!(rig.journal(), None);

    // which of the two it is cannot be told: nothing is forced and nothing is called done
    let rig = office_taken_meanwhile();
    rig.restarts().unwrap_err();
    rig.world().backend = "unknown";
    rig.world().log.clear();
    rig.restarts().unwrap_err();
    assert_eq!(rig.ran("con up"), 0);
}

/// The user's network comes first, then the one the operation had dropped; one of them is enough.
#[test]
fn the_users_network_is_tried_before_the_operations_own() {
    let taken = || {
        let rig = Rig::iwd();
        rig.world().profiles.push(Profile::new(OTHER, "Office"));
        rig.world().autoconnects = None;
        rig.killed_before("try-restart iwd", choose(PREFER));
        rig.world().connect(OTHER, OFFICE);
        rig.world().joining = Duration::from_secs(99);
        rig.restarts().unwrap_err();
        rig.world().joining = Duration::from_secs(1);
        rig
    };
    let rig = taken();
    rig.restarts().unwrap();
    assert_eq!(rig.world().on().map(|(uuid, _)| uuid), Some(OTHER));
    assert_eq!(rig.journal(), None);

    let rig = taken();
    rig.world().ap(OFFICE).seen = Seen::Never;
    rig.restarts().unwrap();
    assert_eq!(rig.world().on().map(|(uuid, _)| uuid), Some(HOME));
    assert_eq!(rig.journal(), None);
}

/// "Only 5/6 GHz" was put back and can be what keeps the dropped network away.
#[test]
fn a_dropped_network_does_not_keep_a_policy_from_being_turned_off() {
    let rig = office_taken_meanwhile();
    rig.world().ap(OFFICE).frequency = 2437;
    rig.world().joining = Duration::from_secs(1);
    rig.restarts().unwrap_err();
    assert!(rig.net().only_connection_left());
    assert_eq!(rig.set(PREFER)["error"], "band_policy_recovery_required");
    let answer = rig.set(OFF);
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!((rig.conf(), rig.policy()), (None, json!(OFF)));
    rig.assert_closed();
}

/// Cut off as well, that still owes the network.
#[test]
fn a_policy_turned_off_meanwhile_still_owes_the_network() {
    let rig = office_taken_meanwhile();
    rig.restarts().unwrap_err();
    rig.killed_before("try-restart iwd", choose(OFF));
    rig.world().joining = Duration::from_secs(1);
    rig.restarts().unwrap();
    assert_eq!(rig.world().on().map(|(uuid, _)| uuid), Some(OTHER));
}

/// NetworkManager can say "connected" while the radio has no link.
#[test]
fn a_connection_without_a_radio_link_is_made_again() {
    let rig = Rig::wpa();
    rig.killed_before("con up", choose(SIX_ONLY));
    rig.world().connect(HOME, LOW);
    rig.world().fails.push(("iw dev wlan0 link", "no link"));
    let up = Box::new(|world: &mut World| world.fails.clear());
    rig.world().before.push(("con up", up));
    rig.world().log.clear();
    rig.restarts().unwrap();
    assert_eq!((rig.ran("con down"), rig.ran("con up")), (1, 1));
    assert_eq!(rig.world().on().unwrap().0, HOME);
}

/// Turning a policy off was all done but for the connection.
#[test]
fn the_guard_brings_back_the_connection_a_finished_change_still_owes() {
    let rig = Rig::iwd().with(PREFER);
    rig.world().autoconnects = None;
    rig.killed_before("UUID,TYPE con show", choose(OFF));
    assert_eq!(rig.journal().unwrap()["iwd_restarted"], true);
    assert_eq!(rig.world().on(), None);
    assert_eq!(rig.timer(), 0);
    assert_eq!(rig.world().on().map(|(uuid, _)| uuid), Some(HOME));
    assert_eq!(rig.ran("try-restart"), 1);

    let rig = Rig::wpa().with(SIX_ONLY);
    rig.killed_before("con up", choose(OFF));
    assert_eq!(rig.world().on(), None);
    assert_eq!(rig.timer(), 0);
    assert_eq!(rig.world().on().map(|(uuid, _)| uuid), Some(HOME));
    assert_eq!(
        (rig.world().home().band.as_str(), rig.policy()),
        ("", json!(OFF))
    );
}

/// The way systemd starts it, down to the exit code the plugin waits for.
#[test]
fn the_guards_own_entry_answers_the_probe() {
    assert_eq!(super::super::guard(&["--probe".into()]), 0);
    assert_eq!(super::super::guard(&[]), 2);
}

#[test]
fn the_guards_log_says_how_it_ended() {
    for (joining, code, level) in [(1, 0, "info"), (99, 1, "error")] {
        let rig = Rig::wpa();
        rig.killed_before("con up", choose(SIX_ONLY));
        rig.world().joining = Duration::from_secs(joining);
        assert_eq!(rig.timer(), code);
        let logged = rig.env.diag.find("watchdog_recovery_finished").unwrap();
        assert_eq!(logged["level"], level);
        assert_eq!(logged["context"]["returncode"], code);
        assert_eq!(logged["context"]["pending"], code != 0);
    }
}

#[cfg(unix)]
#[test]
fn a_journal_that_cannot_be_looked_at_is_refused_not_taken_for_none() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::iwd();
    rig.scratch
        .write("var/lib/legiongo2companion-wifi", "a file");
    assert_eq!(rig.guard(&args()), 2);

    // in a folder that is fine, but no file: refused before the lock is taken
    let rig = Rig::iwd();
    let journal = rig.env.root.path(&args()[1]);
    std::fs::create_dir_all(&journal).unwrap();
    for folder in [journal.as_path(), journal.parent().unwrap()] {
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert_eq!(rig.guard(&args()), 2);
    assert!(!rig.env.root.path("run/wifi-optimizer-go2").exists());
}

/// The plugin holds the lock for a whole change, which can wait for slow programs; nobody else would undo it.
#[cfg(unix)]
#[test]
fn the_guard_waits_for_a_long_change_to_let_go() {
    let rig = Rig::iwd();
    rig.killed_before("try-restart iwd", choose(PREFER));
    let held = rig.net().lock(Duration::ZERO).unwrap().unwrap();
    let began = rig.env.clock.now();
    assert_eq!(rig.guard(&args()), 1);
    let waited = rig.env.clock.now() - began;
    assert!(waited >= Duration::from_secs(3 * 15 * 60), "{waited:?}");
    assert!(rig.conf().is_some(), "nothing was touched");
    drop(held);
    assert_eq!(rig.guard(&args()), 0);
    assert_eq!(rig.conf(), None);
}

/// A damaged journal asks for a value that does not read back the same.
#[test]
fn a_restored_value_is_read_back() {
    let rig = Rig::iwd();
    rig.killed_before("try-restart iwd", choose(PREFER));
    let mut journal = rig.journal().unwrap();
    journal["iwd_before"]["modifier_present"] = json!(true);
    journal["iwd_before"]["modifier_value"] = json!("0.5#1");
    rig.save_journal(Value::Object(journal));
    let conflicts = rig.restarts().unwrap_err();
    assert_eq!(conflicts, ["iwd restore could not be verified"]);
    assert_eq!(rig.journal().unwrap()["phase"], "rollback_failed");
    assert_eq!(rig.world().on().unwrap().0, HOME);
}

#[test]
fn a_network_still_connecting_is_owed_once_iwd_restarts() {
    let rig = Rig::iwd();
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    rig.killed_before("try-restart iwd", choose(PREFER));
    let connecting = format!("50 (connecting)\n{OTHER}\n");
    let state = "GENERAL.STATE,GENERAL.CON-UUID";
    rig.world().says.push((state, connecting));
    rig.killed_before("try-restart iwd", |net| drop(net.recover()));
    assert_eq!(rig.journal().unwrap()["rollback_owed_uuid"], OTHER);
}

/// One attempt of 25 seconds: the start of the plugin waits for it.
#[test]
fn the_operations_own_network_is_not_waited_for_twice() {
    let rig = Rig::iwd();
    rig.killed_before("try-restart iwd", choose(PREFER));
    rig.world().autoconnects = None;
    rig.world().joining = Duration::from_secs(99);
    let began = rig.env.clock.now();
    assert_eq!(rig.restarts().unwrap_err().len(), 1);
    let took = rig.env.clock.now() - began;
    assert!(took < Duration::from_secs(40), "{took:?}");
}
