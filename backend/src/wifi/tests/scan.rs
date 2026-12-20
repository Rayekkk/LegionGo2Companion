// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Which access points count as in reach.

use std::time::Duration;

use super::super::scan::Bands;
use super::fake::{FIVE, HOME, Rig, SIX, Seen};

fn visible(rig: &Rig, rescan: bool) -> Bands {
    let channels: (&[u32], &[u32]) = (&[5180, 5260, 5280], &[5955]);
    let link = Some(("wlan0", HOME));
    rig.net().visible_bands(link, rescan, channels, true)
}

#[test]
fn one_scan_that_shows_both_bands_is_enough() {
    let rig = Rig::iwd();
    let bands = visible(&rig, true);
    assert_eq!((bands.five_ghz, bands.six_ghz), (1, 1));
    assert!(bands.fresh_high);
    assert_eq!((rig.ran(" scan "), rig.ran("--rescan yes")), (1, 0));
}

#[test]
fn what_a_scan_showed_is_remembered_for_a_minute() {
    let rig = Rig::iwd();
    visible(&rig, true);
    rig.world().ap(FIVE).seen = Seen::Never;
    rig.world().ap(SIX).seen = Seen::Never;
    let bands = visible(&rig, true);
    assert_eq!((bands.five_ghz, bands.six_ghz), (1, 1));
    assert!(!bands.fresh_high);
    rig.env.clock.advance(Duration::from_secs(61));
    let bands = visible(&rig, true);
    assert_eq!((bands.five_ghz, bands.six_ghz), (0, 0));
}

#[test]
fn networkmanagers_list_counts_for_this_network_and_is_remembered_too() {
    let rig = Rig::iwd();
    let list = "AA\\:BB\\:CC\\:00\\:00\\:05:Home:5180 MHz:70\n\
                AA\\:BB\\:CC\\:00\\:00\\:06:Office:5955 MHz:70\n";
    rig.world().says.push(("dev wifi list", list.into()));
    let expected = Bands {
        five_ghz: 1,
        ..Bands::default()
    };
    assert_eq!(visible(&rig, false), expected);
    assert_eq!((rig.ran(" scan "), rig.ran("--rescan yes")), (0, 0));
    // the next list has only the one in use
    rig.world().says.clear();
    assert_eq!(visible(&rig, false).five_ghz, 1);
}

#[test]
fn a_list_that_answers_is_enough_to_say_that_nothing_better_is_there() {
    let rig = Rig::wpa();
    rig.world().fails.push((" scan ", "busy"));
    let answer = rig.high();
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["better_band_found"], false);
    assert_eq!((rig.ran("--rescan yes"), rig.ran("con down")), (1, 0));
}

/// The whole band is asked for before its single DFS channels.
#[test]
fn five_ghz_a_broad_scan_missed_is_looked_for_on_its_channels() {
    let rig = Rig::iwd();
    rig.world().ap(FIVE).seen = Seen::Channels;
    let bands = visible(&rig, true);
    assert_eq!(bands.five_ghz, 1);
    assert!(bands.two_ghz > 0);
    assert_eq!(rig.ran("scan freq 5180 5260 5280 ssid Home"), 1);
}

#[test]
fn a_scan_of_the_channels_is_enough_when_the_broad_one_fails() {
    let rig = Rig::wpa();
    rig.world().fails.push(("wlan0 scan ssid", "busy"));
    let answer = rig.high();
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["selected_frequency"], 5180);
}

#[test]
fn an_access_point_listed_twice_counts_with_its_best_signal() {
    let rig = Rig::iwd();
    let bss = |bssid: &str, signal: i32| {
        format!("BSS {bssid}(on wlan0)\n\tfreq: 5180\n\tsignal: {signal}.00 dBm\n\tSSID: Home\n")
    };
    let other = "aa:bb:cc:00:00:15";
    let shown = [(FIVE, -80), (other, -60), (FIVE, -40), (FIVE, -90)];
    let shown = shown.map(|(bssid, signal)| bss(bssid, signal)).concat();
    rig.world().says.push((" scan ", shown));
    let found = rig.net().high_band_candidates("wlan0", HOME, 4900);
    let found = found.unwrap().into_iter();
    let found: Vec<_> = found.map(|bss| (bss.bssid, bss.signal_dbm)).collect();
    assert_eq!(found, [(FIVE.into(), -40.0), (other.into(), -60.0)]);
}
