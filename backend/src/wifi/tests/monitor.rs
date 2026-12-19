// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The monitor of "Prefer 5/6 GHz".

use std::time::Duration;

use dk::json;

use super::super::hw::Net;
use super::super::monitor::{IDLE, POLL, RETRY, Watch};
use super::fake::{FIVE, HOME, LOW, OTHER, Profile, Rig, SIX, Seen, World};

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
