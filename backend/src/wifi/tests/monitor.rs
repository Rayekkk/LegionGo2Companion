// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The monitor of "Prefer 5/6 GHz".

use std::time::Duration;

use dk::json;

use super::super::hw::Net;
use super::super::monitor::{self, IDLE, POLL, RETRY, Watch};
use super::fake::{FIVE, HOME, LOW, OTHER, Profile, Rig, SIX, Seen, World};
use super::{Wifi, choose};
use crate::core::Module;
use crate::core::testing::run;
use crate::core::work::STOPPED;

const PREFER: &str = "five_six_no_24";
/// iwd is asked to scan.
const ASKS: &str = "busctl call net.connman.iwd";

/// "Prefer" is on, but iwd's quick scan saw only 2.4 GHz.
fn on_low() -> (Rig, Watch) {
    let rig = Rig::iwd().with(PREFER);
    rig.world().ap(FIVE).seen = Seen::Broad;
    rig.world().ap(SIX).seen = Seen::Never;
    rig.world().restart_iwd();
    rig.env.clock.advance(Duration::from_secs(10));
    rig.world().log.clear();
    let watch = Watch::new(&rig.net());
    (rig, watch)
}

fn looks(rig: &Rig, watch: &mut Watch, count: usize) {
    for _ in 0..count {
        let wait = watch.step(&rig.net()).unwrap().expect("the policy is on");
        rig.env.clock.advance(wait);
    }
}

#[test]
fn it_moves_up_to_five_ghz_then_once_more_to_six() {
    let (rig, mut watch) = on_low();
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
    assert_eq!((rig.ran("con down"), rig.ran("--on-active=60s")), (1, 1));
    rig.assert_closed();
    assert!(!rig.memory.lock().unwrap().discovering);

    // 6 GHz is found later: the same connection has one look left
    rig.world().ap(SIX).seen = Seen::Broad;
    rig.world().ap(SIX).signal = -30;
    looks(&rig, &mut watch, 8);
    assert_eq!(rig.world().on(), Some((HOME, 5955)));
    assert_eq!(rig.ran("con down"), 2);
    assert_eq!(watch.step(&rig.net()).unwrap(), Some(IDLE));
}

#[test]
fn a_scan_iwd_is_doing_already_serves_and_a_refused_one_does_not() {
    const SCAN: &str = "call net.connman.iwd /net/connman/iwd/0/3 net.connman.iwd.Station";
    for (scanning, reached) in [(3, 5180), (0, 2412)] {
        let (rig, mut watch) = on_low();
        rig.world()
            .fails
            .push((SCAN, "Operation already in progress"));
        rig.world().scanning = scanning;
        looks(&rig, &mut watch, 1);
        assert_eq!(rig.world().on(), Some((HOME, reached)));
        assert_eq!(rig.world().scanning, 0, "waited until it ended");
        assert_eq!(rig.ran("con down"), usize::from(scanning > 0));
        rig.assert_closed();
    }
}

#[test]
fn six_ghz_that_iwd_does_not_take_is_tried_once() {
    let (rig, mut watch) = on_low();
    rig.world().ap(SIX).seen = Seen::Broad;
    rig.world().ap(SIX).signal = -90; // iwd prefers 5 GHz
    looks(&rig, &mut watch, 40);
    assert_eq!(rig.ran("con down"), 2, "up to 5 GHz, and once for 6 GHz");
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
}

#[test]
fn it_looks_twice_then_rests_until_the_connection_changes() {
    let (rig, mut watch) = on_low();
    rig.world().ap(FIVE).seen = Seen::Never;
    assert_eq!(watch.step(&rig.net()).unwrap(), Some(POLL));
    looks(&rig, &mut watch, 30);
    let scans = rig.at(ASKS);
    assert_eq!(scans.len(), 2);
    assert!(scans[1] - scans[0] >= RETRY);
    assert_eq!(rig.ran("con down"), 0);

    // a new connection, and a wake from sleep, are looked at again
    rig.world().connect(HOME, LOW);
    looks(&rig, &mut watch, 30);
    assert_eq!(rig.ran(ASKS), 4);
    rig.env.clock.sleep_until(Some(Duration::from_secs(60)));
    looks(&rig, &mut watch, 30);
    assert_eq!(rig.ran(ASKS), 6);
}

#[test]
fn it_reconnects_at_most_twice_for_one_connection() {
    let (rig, mut watch) = on_low();
    // iwd sees 5 GHz in its scan but always lands on 2.4 GHz
    for _ in 0..9 {
        let low = Box::new(|world: &mut World| {
            world.ap(FIVE).seen = Seen::Never;
        });
        rig.world().before.push(("con down", low));
        let back = Box::new(|world: &mut World| {
            world.ap(FIVE).seen = Seen::Broad;
        });
        rig.world().before.push(("Station Scan", back));
    }
    looks(&rig, &mut watch, 60);
    assert_eq!(rig.ran("con down"), 2);
    assert_eq!(rig.world().on(), Some((HOME, 2412)));
    rig.assert_closed();
}

#[test]
fn it_leaves_alone_what_the_user_chose() {
    type Make = fn(&Rig);
    let cases: [Make; 4] = [
        |rig| rig.world().home().band = "bg".into(),
        |rig| rig.world().home().bssid = LOW.into(),
        |rig| rig.world().profiles.push(Profile::new(OTHER, "Home")),
        |rig| {
            let outside = "[Rank]\nBandModifier2_4GHz=0.9\n";
            rig.scratch.write("etc/iwd/main.conf", outside);
        },
    ];
    for make in cases {
        let (rig, mut watch) = on_low();
        make(&rig);
        looks(&rig, &mut watch, 20);
        assert_eq!((rig.ran("con down"), rig.ran("systemd-run")), (0, 0));
    }
}

#[test]
fn iwd_moving_up_by_itself_is_not_interrupted() {
    let (rig, mut watch) = on_low();
    let roams = Box::new(|world: &mut World| {
        let five = world.ap(FIVE).clone();
        world.link.as_mut().unwrap().1 = five; // the same activation
    });
    rig.world().before.push(("iw dev wlan0 scan", roams));
    looks(&rig, &mut watch, 3);
    assert_eq!(rig.ran("con down"), 0);
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
}

#[test]
fn a_failed_attempt_brings_the_network_back_and_its_journal_does_not_stay() {
    let (rig, mut watch) = on_low();
    // every activation fails for a while
    rig.world().joining = Duration::from_secs(99);
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.world().on(), None);
    assert_eq!(rig.journal().unwrap()["phase"], "rollback_failed");
    let net = rig.net();
    assert!(net.recover().is_err() && net.only_connection_left());
    looks(&rig, &mut watch, 2);
    assert!(rig.journal().is_some(), "still offline");
    // the user connects again
    rig.world().joining = Duration::from_secs(1);
    rig.world().connect(HOME, LOW);
    rig.world().log.clear();
    let mut watch = Watch::new(&net);
    rig.world().ap(FIVE).seen = Seen::Never;
    looks(&rig, &mut watch, 1);
    rig.assert_closed();
    assert_eq!((rig.ran("con down"), rig.ran("con up")), (0, 0));
}

#[test]
fn the_guard_finishes_an_attempt_cut_off_while_disconnected() {
    let (rig, mut watch) = on_low();
    rig.killed_before("con up", |net: &Net| drop(watch.step(net)));
    assert_eq!(rig.world().on(), None);
    assert_eq!(rig.timer(), 0);
    assert_eq!(rig.world().on().unwrap().0, HOME);
    assert_eq!(rig.policy(), PREFER);
}

#[test]
fn a_replaced_card_is_not_reconnected_by_the_guard() {
    let (rig, mut watch) = on_low();
    rig.killed_before("con up", |net: &Net| drop(watch.step(net)));
    rig.scratch.write("sys/class/net/wlan0/ifindex", "9\n");
    assert_eq!(rig.timer(), 1);
    assert_eq!(rig.ran("con up"), 0);
    let conflicts = rig.journal().unwrap()["rollback_conflicts"].clone();
    let expected = "The WiFi device changed during automatic reconnection";
    assert_eq!(conflicts, json!([expected]));
}

#[test]
fn it_runs_no_programs_while_the_radio_is_off() {
    let (rig, mut watch) = on_low();
    looks(&rig, &mut watch, 1);
    rig.scratch.write("sys/class/net/wlan0/operstate", "down\n");
    rig.world().link = None;
    looks(&rig, &mut watch, 1);
    rig.world().log.clear();
    looks(&rig, &mut watch, 5);
    assert_eq!(rig.world().log.len(), 0);
    rig.scratch.write("sys/class/net/wlan0/operstate", "up\n");
    looks(&rig, &mut watch, 1);
    assert!(rig.ran("device show") > 0);
}

#[test]
fn it_waits_on_wpa_supplicant_and_ends_with_the_policy() {
    let (rig, mut watch) = on_low();
    rig.world().backend = "wpa_supplicant";
    looks(&rig, &mut watch, 3);
    assert_eq!((rig.ran("busctl"), rig.ran(" scan ")), (0, 0));
    rig.world().backend = "iwd";
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
    assert_eq!(rig.set("off")["success"], true);
    assert_eq!(watch.step(&rig.net()).unwrap(), None);
}

#[test]
fn a_card_that_answers_late_is_served() {
    let (rig, mut watch) = on_low();
    rig.world().driver = "unknown";
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.ran(ASKS), 0);
    rig.world().driver = "mt7921e";
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
}

#[test]
fn a_stop_ends_the_scan_but_not_a_reconnection() {
    let (rig, mut watch) = on_low();
    let stop = rig.stop.clone();
    let asked = Box::new(move |_: &mut World| stop.request());
    rig.world().before.push(("Station Scan", asked));
    let result = watch.step(&rig.net());
    assert_eq!(result.unwrap_err().name(), crate::core::work::STOPPED);
    assert_eq!(rig.ran("con down"), 0);

    let (rig, mut watch) = on_low();
    let stop = rig.stop.clone();
    let asked = Box::new(move |_: &mut World| stop.request());
    rig.world().before.push(("con down", asked));
    watch.step(&rig.net()).unwrap();
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
    rig.assert_closed();
}

#[test]
fn another_network_taken_after_a_reconnection_is_looked_at_at_once() {
    let (rig, mut watch) = on_low();
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.ran(ASKS), 1);
    rig.world().connect(OTHER, "aa:bb:cc:00:00:99");
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.ran(ASKS), 2);
}

#[test]
fn a_fall_from_six_ghz_is_looked_at_again() {
    let (rig, mut watch) = on_low();
    rig.world().ap(FIVE).seen = Seen::Never;
    looks(&rig, &mut watch, 30);
    assert_eq!(rig.ran(ASKS), 2, "nothing is left to try");
    rig.world().roam(SIX);
    looks(&rig, &mut watch, 1);
    rig.world().roam(LOW);
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.ran(ASKS), 3);
}

#[test]
fn it_rests_on_six_ghz_at_once() {
    let (rig, mut watch) = on_low();
    rig.world().connect(HOME, SIX);
    assert_eq!(watch.step(&rig.net()).unwrap(), Some(IDLE));
    assert_eq!(rig.ran(ASKS), 0);
}

/// 6 GHz may be seen only from 5 GHz, so a move up from 2.4 GHz gives one look more; a start on 5 GHz does not.
#[test]
fn a_move_up_from_low_gives_one_look_more() {
    let (rig, mut watch) = on_low();
    looks(&rig, &mut watch, 9);
    assert_eq!((rig.ran(ASKS), rig.world().on()), (2, Some((HOME, 5180))));
    rig.world().ap(SIX).seen = Seen::Broad;
    rig.world().ap(SIX).signal = -30;
    looks(&rig, &mut watch, 9);
    assert_eq!((rig.ran(ASKS), rig.world().on()), (3, Some((HOME, 5955))));

    // also on the lowest frequency of the band
    for frequency in [5180, 4900] {
        let (rig, mut watch) = on_low();
        rig.world().ap(FIVE).frequency = frequency;
        rig.world().connect(HOME, FIVE);
        rig.world().ap(SIX).seen = Seen::Broad;
        rig.world().ap(SIX).signal = -90; // iwd stays on 5 GHz
        looks(&rig, &mut watch, 1);
        assert_eq!(rig.ran("con down"), 1);
        rig.world().ap(SIX).seen = Seen::Never;
        looks(&rig, &mut watch, 40);
        let ran = (rig.ran(ASKS), rig.ran("con down"));
        assert_eq!(ran, (2, 1), "{frequency}");
    }
}

#[test]
fn the_lowest_frequency_of_six_ghz_is_six_ghz() {
    let (rig, mut watch) = on_low();
    rig.world().ap(SIX).frequency = 5925;
    rig.world().ap(SIX).seen = Seen::Broad;
    let roams = Box::new(|world: &mut World| world.roam(SIX));
    rig.world().before.push(("iw dev wlan0 scan", roams));
    looks(&rig, &mut watch, 3);
    assert_eq!(rig.ran("con down"), 0);
    assert_eq!(rig.world().on(), Some((HOME, 5925)));
}

#[test]
fn the_log_says_whether_a_look_was_completed() {
    for (fails, level, outcome) in [(false, "info", "ready"), (true, "warning", "failed")] {
        let (rig, mut watch) = on_low();
        if fails {
            rig.world().fails.push(("Station Scan", "no"));
        }
        looks(&rig, &mut watch, 1);
        let logged = rig.env.diag.find("automatic_discovery").unwrap();
        assert_eq!(logged["level"], level);
        assert_eq!(logged["context"]["outcome"], outcome);
    }
}

/// The connection is NetworkManager's own there: nothing is left to wait for.
#[test]
fn a_switch_to_wpa_supplicant_ends_a_failed_attempt() {
    let (rig, mut watch) = on_low();
    rig.world().joining = Duration::from_secs(99);
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.journal().unwrap()["phase"], "rollback_failed");
    rig.world().backend = "wpa_supplicant";
    rig.world().log.clear();
    looks(&rig, &mut watch, 1);
    rig.assert_closed();
    assert_eq!((rig.ran("con up"), rig.world().on()), (0, None));
}

/// Another number of the card after a restart of the console does not make it another card.
#[test]
fn a_restarted_console_gets_its_connection_back() {
    let (rig, mut watch) = on_low();
    rig.killed_before("con up", |net: &Net| drop(watch.step(net)));
    let boot = "proc/sys/kernel/random/boot_id";
    rig.scratch.write(boot, "the-next-boot\n");
    rig.scratch.write("sys/class/net/wlan0/ifindex", "9\n");
    rig.restarts().unwrap();
    assert_eq!(rig.world().on().unwrap().0, HOME);
    rig.assert_closed();
}

#[test]
fn it_goes_on_after_a_failed_look_and_ends_with_the_stop() {
    const CONFIG: &str = "NetworkManager --print-config";
    let (rig, _) = on_low();
    let lock = rig.env.root.path("run/wifi-optimizer-go2");
    let path = lock.clone();
    let breaks = Box::new(move |_: &mut World| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "a file").unwrap();
    });
    let mends = Box::new(move |_: &mut World| std::fs::remove_file(&lock).unwrap());
    let stop = rig.stop.clone();
    let stops = Box::new(move |_: &mut World| stop.request());
    rig.world().before.push((CONFIG, breaks)); // in the first look
    rig.world().before.push((CONFIG, mends)); // in the second
    rig.world().before.push(("con down", stops));
    let ended = run(monitor::run(rig.op.clone(), rig.net()));
    assert_eq!(ended.unwrap_err().name(), STOPPED);
    assert!(rig.env.diag.find("automatic_discovery_failed").is_some());
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
    rig.assert_closed();
}

/// The change is undone, so the module starts; the network it dropped is waited for here.
#[test]
fn a_network_an_undone_change_dropped_is_waited_for() {
    let (rig, _) = on_low();
    rig.world().profiles.push(Profile::new(OTHER, "Office"));
    rig.world().autoconnects = None;
    rig.world().connect(HOME, LOW); // nothing connects by itself any more
    rig.world().link = None;
    rig.killed_before("try-restart iwd", |net: &Net| {
        drop(net.set_band_policy(&json!("off"), &json!(false)));
    });
    rig.world().connect(OTHER, "aa:bb:cc:00:00:99");
    rig.world().joining = Duration::from_secs(99);
    rig.restarts().unwrap_err();
    assert!(rig.net().only_connection_left());
    let mut watch = Watch::new(&rig.net());
    looks(&rig, &mut watch, 2);
    assert!(rig.journal().is_some(), "still offline");
    rig.world().connect(OTHER, "aa:bb:cc:00:00:99");
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.journal(), None);
    assert_eq!(rig.world().on().map(|(uuid, _)| uuid), Some(OTHER));
}

#[test]
fn iwds_scan_is_waited_for_also_when_it_starts_late() {
    let (rig, mut watch) = on_low();
    let starts = Box::new(|world: &mut World| world.scanning = 3);
    rig.world().before.push(("Scanning", Box::new(|_| {})));
    rig.world().before.push(("Scanning", starts));
    looks(&rig, &mut watch, 1);
    assert_eq!(rig.ran("Scanning"), 5, "not yet, three times, and the end");
    assert_eq!(rig.world().on(), Some((HOME, 5180)));
}

/// iwd scans, and the radio needs no second scan.
#[test]
fn a_move_to_six_ghz_during_iwds_scan_ends_the_look() {
    let (rig, mut watch) = on_low();
    let roams = Box::new(|world: &mut World| world.roam(SIX));
    rig.world().before.push(("Scanning", roams));
    looks(&rig, &mut watch, 1);
    assert_eq!((rig.ran(" scan "), rig.ran("con down")), (0, 0));
    assert_eq!(rig.world().on(), Some((HOME, 5955)));
}

#[test]
fn a_connection_that_cannot_be_told_apart_is_left_alone() {
    const PATH: &str = "/org/freedesktop/NetworkManager/ActiveConnection/";
    for (uuid, number) in [(HOME, "x"), ("not-a-uuid", "1")] {
        let (rig, mut watch) = on_low();
        let shown = format!("100 (connected)\n{uuid}\n{PATH}{number}\n");
        rig.world().says.push(("GENERAL.CON-PATH", shown));
        looks(&rig, &mut watch, 1);
        assert_eq!(rig.ran(ASKS), 0, "{uuid} {number}");
    }
}

#[test]
fn a_radio_that_is_off_is_looked_at_again_after_the_rest() {
    let (rig, mut watch) = on_low();
    rig.scratch.write("sys/class/net/wlan0/operstate", "down\n");
    looks(&rig, &mut watch, 1);
    rig.world().link = None;
    watch.step(&rig.net()).unwrap();
    rig.world().log.clear();
    rig.env.clock.advance(IDLE);
    watch.step(&rig.net()).unwrap();
    assert!(rig.ran("device show") > 0);
}

#[test]
fn a_stop_during_a_look_is_no_failure() {
    let (rig, _) = on_low();
    let stop = rig.stop.clone();
    let stops = Box::new(move |_: &mut World| stop.request());
    rig.world().before.push(("Station Scan", stops));
    let ended = run(monitor::run(rig.op.clone(), rig.net()));
    assert_eq!(ended.unwrap_err().name(), STOPPED);
    assert!(rig.env.diag.find("automatic_discovery_failed").is_none());
}

const STRICT: &str = "five_six_only";
const SIX_ONLY: &str = "six_ghz_only";

/// The router is gone from the moment `text` runs.
fn router_goes_before(rig: &Rig, text: &'static str) {
    let goes = Box::new(|world: &mut World| {
        world.aps.iter_mut().for_each(|ap| ap.seen = Seen::Never);
    });
    rig.world().before.push((text, goes));
}

fn router_is_back(rig: &Rig) {
    let mut world = rig.world();
    world.aps.iter_mut().for_each(|ap| ap.seen = Seen::Always);
    world.connect(HOME, SIX); // nothing better for "Prefer" to look for
    world.log.clear();
}

/// A change from `before` to `wanted` that lost its network, and was undone but for that.
fn network_lost(backend: &'static str, before: &str, wanted: &str) -> Rig {
    let rig = Rig::new(backend);
    let rig = if before == "off" {
        rig
    } else {
        rig.with(before)
    };
    let drops = if backend == "iwd" {
        "try-restart iwd"
    } else {
        "con down"
    };
    router_goes_before(&rig, drops);
    assert_eq!(rig.set(wanted)["success"], false);
    assert_eq!(rig.world().on(), None);
    assert_eq!(rig.timer(), 1, "the guard has tried too");
    assert_eq!(rig.journal().unwrap()["phase"], "rollback_failed");
    rig
}

/// Nothing about the network itself was touched.
fn assert_untouched(rig: &Rig) {
    let changes = ["con up", "con down", "con mod", "try-restart", "Connect"];
    assert_eq!(changes.map(|text| rig.ran(text)), [0; 5]);
}

#[test]
fn a_network_that_returns_opens_the_settings_with_every_policy() {
    for (backend, before, wanted) in [
        ("iwd", "off", PREFER),
        ("iwd", "off", STRICT),
        ("iwd", STRICT, PREFER),
        ("iwd", PREFER, STRICT),
        ("wpa_supplicant", "off", SIX_ONLY),
    ] {
        let rig = network_lost(backend, before, wanted);
        let mut watch = Watch::new(&rig.net());
        looks(&rig, &mut watch, 3);
        let status = rig.net().status().unwrap();
        assert_eq!(status["live"]["recovery_required"], true, "still offline");

        router_is_back(&rig);
        let next = watch.step(&rig.net()).unwrap();
        assert_eq!(next.is_some(), before == PREFER, "{before} {wanted}");
        rig.assert_closed();
        assert_untouched(&rig);
        assert_eq!(rig.policy(), before);
        assert_eq!(rig.world().on(), Some((HOME, 5955)));
        let status = rig.net().status().unwrap();
        assert!(status["live"].get("recovery_required").is_none());
    }
}

/// The module's own watch does it, after a change, after a start without a network and after a reconnection.
#[test]
fn the_module_watches_for_the_network_with_every_policy() {
    async fn opens(rig: &Rig, module: &Wifi) {
        assert!(rig.journal().is_some());
        router_is_back(rig);
        for _ in 0..1000 {
            if rig.journal().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(rig.journal(), None);
        assert_untouched(rig);
        module.unload(rig.op.clone()).await.unwrap();
    }
    run(async {
        let rig = Rig::iwd();
        let module = rig.module();
        module.start(rig.op.clone()).await.unwrap();
        router_goes_before(&rig, "try-restart iwd");
        assert_eq!(choose(&module, &rig.op, PREFER).await["ok"], false);
        opens(&rig, &module).await;

        let rig = network_lost("iwd", "off", PREFER);
        let module = rig.module();
        module.start(rig.op.clone()).await.unwrap();
        opens(&rig, &module).await;

        let rig = Rig::wpa();
        let module = rig.module();
        module.start(rig.op.clone()).await.unwrap();
        router_goes_before(&rig, "con down");
        let up = module.call(rig.op.clone(), "wifi_rescan_and_reconnect", vec![]);
        assert_eq!(up.await.unwrap()["ok"], false);
        assert_eq!(rig.world().home().bssid, "");
        opens(&rig, &module).await;
    });
}

#[test]
fn a_change_not_undone_yet_is_not_closed_by_a_network() {
    // a value changed outside stands in the way
    let rig = Rig::wpa();
    rig.killed_before("con up", |net: &Net| {
        drop(net.set_band_policy(&json!(SIX_ONLY), &json!(false)));
    });
    rig.world().home().band = "a".into();
    rig.restarts().unwrap_err();
    let left = rig.journal();
    assert_eq!(left.as_ref().unwrap()["phase"], "rollback_failed");
    router_is_back(&rig);
    let mut watch = Watch::new(&rig.net());
    looks(&rig, &mut watch, 3);
    assert_eq!((rig.journal(), rig.world().log.len()), (left, 0));

    // the guard is at it, then done
    rig.save_journal(json!({"schema": 1, "phase": "rolling_back"}));
    looks(&rig, &mut watch, 1);
    assert!(rig.journal().is_some());
    rig.save_journal(json!({"schema": 1, "phase": "rolled_back"}));
    assert_eq!(watch.step(&rig.net()).unwrap(), None);
}

/// NetworkManager can say "connected" while the radio has no link: that is neither working nor ours to drop.
#[test]
fn a_connection_without_a_radio_link_does_not_open_the_settings() {
    let rig = network_lost("iwd", "off", PREFER);
    router_is_back(&rig);
    rig.world().fails.push(("iw dev wlan0 link", "no link"));
    let mut watch = Watch::new(&rig.net());
    looks(&rig, &mut watch, 2);
    assert!(rig.journal().is_some());
    assert_untouched(&rig);
}

#[test]
fn waiting_for_a_network_runs_no_programs_while_the_radio_is_off() {
    let rig = network_lost("iwd", "off", PREFER);
    rig.scratch.write("sys/class/net/wlan0/operstate", "down\n");
    let mut watch = Watch::new(&rig.net());
    looks(&rig, &mut watch, 1);
    rig.world().log.clear();
    looks(&rig, &mut watch, 5);
    assert_eq!(rig.world().log.len(), 0);
    rig.scratch.write("sys/class/net/wlan0/operstate", "up\n");
    router_is_back(&rig);
    assert_eq!(watch.step(&rig.net()).unwrap(), None);
    rig.assert_closed();
}

#[cfg(unix)]
#[test]
fn a_journal_the_guard_works_on_is_left_to_it() {
    let rig = network_lost("iwd", "off", PREFER);
    router_is_back(&rig);
    let held = rig.net().lock(Duration::ZERO).unwrap().unwrap();
    let mut watch = Watch::new(&rig.net());
    looks(&rig, &mut watch, 2);
    assert!(rig.journal().is_some());
    drop(held);
    assert_eq!(watch.step(&rig.net()).unwrap(), None);
    rig.assert_closed();
}
