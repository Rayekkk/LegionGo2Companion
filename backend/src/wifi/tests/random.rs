// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What nmcli, iw, busctl and NetworkManager print, iwd's configuration and the module's own files, with random data.

use std::sync::{Arc, Mutex};

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::super::hw::{CmdResult, Net, Runner};
use super::super::link::{is_iwd_path, iwd_station};
use super::super::parse::*;
use super::super::scan::{FIVE_GHZ, SIX_GHZ};
use super::super::transaction::{recovery_issues, retryable};
use super::fake::OTHER;
use super::*;
use crate::core::testing::random::{any_json, cases, damage, with_other};

const KEYS: [&str; 3] = ["BandModifier2_4GHz", "BandModifier5GHz", "BandModifier6GHz"];

/// A network's name: 1 to 32 bytes of any characters.
fn ssid() -> impl Strategy<Value = String> {
    prop_oneof![
        "[ -~]{1,32}",
        "[a-z:\\\\ ]{1,16}",
        "[\u{e0}-\u{17f}]{1,16}",
        "\\PC{1,8}"
    ]
}

/// As `iw` writes it.
fn by_iw(name: &str) -> String {
    let byte = |b: u8| match b {
        b' '..=b'~' if b != b'\\' => char::from(b).to_string(),
        _ => format!("\\x{b:02x}"),
    };
    name.bytes().map(byte).collect()
}

/// As `nmcli -t` writes a value.
fn by_nmcli(name: &str) -> String {
    name.replace('\\', "\\\\").replace(':', "\\:")
}

fn bssid() -> impl Strategy<Value = String> {
    any::<[u8; 6]>().prop_map(|bytes| bytes.map(|b| format!("{b:02x}")).join(":"))
}

fn spot() -> impl Strategy<Value = BssCandidate> {
    (bssid(), 2400..7125u32, -100..0i32).prop_map(|(bssid, frequency, signal)| BssCandidate {
        bssid,
        frequency: Some(frequency),
        signal_dbm: signal.into(),
    })
}

/// Every program answers this.
struct Says(Mutex<String>);

impl Runner for Says {
    fn run(&self, _: &[&str], _: Duration, _: &dyn Fn() -> bool) -> CmdResult {
        CmdResult {
            success: true,
            stdout: self.0.lock().unwrap().clone(),
            stderr: String::new(),
        }
    }
}

/// What the module reads of a console where every program answers `text`.
fn told<T>(rig: &Rig, text: &str, read: impl FnOnce(&Net) -> T) -> T {
    let runner: Arc<dyn Runner> = Arc::new(Says(Mutex::new(text.to_owned())));
    read(&Net::of(&rig.op, &rig.memory, &runner))
}

/// A band key's value, now and then with a control character inside.
fn band_value() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => "[0-9.]{1,5}",
        1 => "[0-9.]{1,2}[\r\t\u{1}\u{7f}][0-9.]{1,2}",
        1 => Just("1\rBandModifier5GHz=2".to_owned()),
    ]
}

/// An iwd configuration with at most one [Rank], its lines as a user may write them.
fn config() -> impl Strategy<Value = (String, Option<String>)> {
    let other = select(vec![
        "# a comment",
        "",
        "[General]",
        "EnableNetworkConfiguration=true",
        "  NameResolvingService = systemd",
        "[Network]",
        ";x",
        "odd line",
        "a\rb",
        "[broken",
    ]);
    let others = || prop::collection::vec(other.clone(), 0..5);
    let modifier = prop::option::of((band_value(), select(vec!["", " "])));
    let rank = prop::option::of((modifier, prop::option::of(band_value())));
    let ending = select(vec!["", "\r", "\n"]);
    (others(), rank, others(), any::<bool>(), ending).prop_map(
        |(before, rank, after, crlf, ending)| {
            let mut lines: Vec<String> = before.into_iter().map(str::to_owned).collect();
            let mut value = None;
            if let Some((modifier, five)) = rank {
                lines.push("[Rank]".into());
                lines.extend(five.map(|v| format!("BandModifier5GHz={v}")));
                if let Some((v, space)) = modifier {
                    lines.push(format!(
                        "{space}BandModifier2_4GHz{space}={space}{v} # mine"
                    ));
                    value = Some(v);
                }
            }
            lines.extend(after.into_iter().map(str::to_owned));
            let eol = if crlf { "\r\n" } else { "\n" };
            let ending = if ending == "\n" { eol } else { ending };
            let text = lines.join(eol) + if lines.is_empty() { "" } else { ending };
            (text, value)
        },
    )
}

fn snapshot() -> impl Strategy<Value = IwdSnapshot> {
    let text = || "[ -~]{0,6}";
    let key = || (any::<bool>(), 0..5usize, text());
    (
        any::<[bool; 4]>(),
        prop::option::of(text()),
        0..5usize,
        [key(), key(), key()],
    )
        .prop_map(|(flags, content, sections, [two, five, six])| IwdSnapshot {
            file_exists: flags[0],
            empty_file_content: content,
            rank_section_present: flags[1],
            rank_section_count: sections,
            ambiguous: flags[2],
            unsafe_symlink: flags[3],
            modifier_present: two.0,
            modifier_count: two.1,
            modifier_value: two.2,
            five_modifier_present: five.0,
            five_modifier_count: five.1,
            five_modifier_value: five.2,
            six_modifier_present: six.0,
            six_modifier_count: six.1,
            six_modifier_value: six.2,
        })
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn a_name_reads_the_same_from_both_programs(name in ssid(), other in ".{0,40}", damage in damage()) {
        let fits = (1..=32).contains(&name.len()).then(|| name.clone());
        prop_assert_eq!(decode_escaped_ssid(&by_iw(&name)), fits);
        prop_assert_eq!(nmcli_unescape(&by_nmcli(&name)), name.clone());
        let octal: String = name.bytes().map(|b| format!("\\{b:03o}")).collect();
        prop_assert_eq!(decode_escaped_ssid(&octal), (name.len() <= 32).then_some(name.clone()));
        for text in [other, damage.text(&by_iw(&name))] {
            if let Some(read) = decode_escaped_ssid(&text) {
                prop_assert!((1..=32).contains(&read.len()) && read.len() <= text.len());
            }
        }
    }

    #[test]
    fn a_row_of_nmcli_is_split_where_it_was_joined(values in prop::collection::vec("[ -~\u{e9}]{0,8}", 1..5), odd in "[a-z:]{0,8}") {
        let row = Vec::from_iter(values.iter().map(|value| by_nmcli(value))).join(":");
        prop_assert_eq!(nmcli_fields(&row), values);
        assert!(nmcli_fields(&format!("{odd}\\")).is_empty(), "cut inside an escape");
    }

    #[test]
    fn numbers_are_read_with_their_unit_and_nothing_else(
        mhz in 0..=100_000u32, half in 0..10u32, dbm in -120..0i32, version in any::<(u16, u16, u16)>(),
        before in "[a-z ]{0,8}", after in "[a-z -]{0,8}", other in "\\PC{0,12}"
    ) {
        for text in [format!("{mhz}"), format!(" {mhz} MHz"), format!("{mhz}mhz\n")] {
            prop_assert_eq!(parse_mhz(&text), Some(mhz), "{}", text);
        }
        prop_assert_eq!(parse_mhz(&format!("{mhz}.{half} MHz")), (mhz < 100_000 || half == 0).then_some(mhz));
        assert_eq!(parse_mhz(&format!("{} MHz", u64::from(mhz) + 100_001)), None);
        assert_eq!(parse_mhz(&format!("-{mhz}")), None);
        assert_eq!(parse_mhz(&format!("{mhz} kHz")), None);
        prop_assert!(parse_mhz(&other).is_none_or(|found| found <= 100_000));
        prop_assert_eq!(parse_signal(&format!(" {dbm}.00\n")), f64::from(dbm));
        assert_eq!(parse_signal(&format!("{dbm} dBm")), -999.0);
        let (major, minor, patch) = version;
        let expected = (u32::from(major), u32::from(minor), u32::from(patch));
        let read = |text: String| parse_version(&text);
        assert_eq!(read(format!("{before}{major}.{minor}.{patch}{after}")), Some(expected));
        assert_eq!(read(format!("{before}{major}.{minor}{after}")), Some((expected.0, expected.1, 0)));
        prop_assert_eq!(read(before), None);
        assert_eq!(read(format!("99999999999{major}.{minor}")), None);
        let digit = other.bytes().any(|b| b.is_ascii_digit());
        prop_assert!(digit || read(other).is_none());
    }

    /// The link's fields, and no panic or field of another access point from a damaged answer.
    #[test]
    fn the_link_is_read_field_by_field(spot in spot(), name in ssid(), rate in 1..5000u32, damage in damage()) {
        let frequency = spot.frequency.unwrap();
        let text = format!(
            "Connected to {} (on wlan0)\n\tSSID: {}\n\tfreq: {frequency}.0\n\tsignal: {} dBm\n\ttx bitrate: {rate} MBit/s\n",
            spot.bssid, by_iw(&name), spot.signal_dbm
        );
        let fields = iw_link_fields(&text);
        prop_assert_eq!(parse_mhz(&fields["frequency"]), Some(frequency));
        prop_assert_eq!(&fields["signal_dbm"], &format!("{} dBm", spot.signal_dbm));
        prop_assert_eq!(&fields["tx_bitrate"], &format!("{rate} MBit/s"));
        prop_assert_eq!(iw_link_bssid(&text), spot.bssid);
        prop_assert_eq!(iw_link_ssid(&text), Some(name).filter(|name| name.len() <= 32));
        let damaged = damage.text(&text);
        let found = iw_link_bssid(&damaged);
        prop_assert!(found.is_empty() || is_valid_bssid(&found));
        prop_assert!(iw_link_fields(&damaged).len() <= 3);
        prop_assert!(iw_link_ssid(&damaged).is_none_or(|name| (1..=32).contains(&name.len())));
    }

    #[test]
    fn the_channel_is_shown_with_its_width(channel in 1..234u32, width in select(vec![20, 40, 80, 160, 320]), other in ".{0,30}") {
        let line = format!("Interface wlan0\n\tchannel {channel} (5180 MHz), width: {width} MHz, center1: 5210 MHz\n");
        prop_assert_eq!(iw_channel_label(&line), Some(format!("{channel} ({width} MHz)")));
        assert_eq!(iw_channel_label(&format!("\tchannel {channel}\n")), Some(channel.to_string()));
        prop_assert!(other.contains("channel") || iw_channel_label(&other).is_none());
    }

    /// Other networks and broken entries between the good ones change nothing.
    #[test]
    fn a_scan_gives_the_access_points_of_this_network(
        spots in prop::collection::vec((spot(), any::<bool>()), 0..6), name in ssid(), bad in "[ -~]{0,20}", at in any::<Index>(),
        damage in damage()
    ) {
        prop_assume!(name.len() <= 32);
        let other = if name == "Office" { "Home" } else { "Office" };
        let mut entries = Vec::from_iter(spots.iter().map(|(spot, ours)| {
            format!(
                "BSS {}(on wlan0)\n\tfreq: {}\n\tsignal: {:.2} dBm\n\tSSID: {}\n",
                spot.bssid, spot.frequency.unwrap(), spot.signal_dbm, by_iw(if *ours { &name } else { other })
            )
        }));
        // an entry without a name
        entries.insert(at.index(entries.len() + 1), format!("BSS {bad}\n\tfreq: {bad}\n\tsignal: {bad}\n"));
        let text = entries.concat();
        let ours = spots.iter().filter(|(_, ours)| *ours).map(|(spot, _)| spot.clone());
        prop_assert_eq!(iw_scan_bss(&text, &name), Vec::from_iter(ours));
        for spot in iw_scan_bss(&damage.text(&text), &name) {
            prop_assert!(spot.bssid.is_empty() || is_valid_bssid(&spot.bssid));
        }
    }

    #[test]
    fn iwds_configuration_gives_the_rank_keys((text, value) in config(), damage in damage(), twice in "[0-9.]{1,4}") {
        let found = iwd_rank_snapshot_from_str(&text, true, false);
        prop_assert_eq!(found.modifier_present, value.is_some());
        let value = value.unwrap_or_default();
        prop_assert_eq!(&found.modifier_value, &value);
        prop_assert_eq!(found.ambiguous, value.contains(char::is_control), "only the key that is written counts");
        prop_assert!(iwd_rank_snapshot_from_str(&text, true, true).ambiguous, "a file that cannot be trusted");
        let two = format!("[Rank]\n{0}={twice}\n{0}={twice}\n", KEYS[0]);
        prop_assert!(iwd_rank_snapshot_from_str(&two, true, false).ambiguous);
        let damaged = iwd_rank_snapshot_from_str(&damage.text(&text), true, false);
        prop_assert!(damaged.rank_section_present || !damaged.modifier_present);
        prop_assert_eq!(damaged.modifier_present, damaged.modifier_count > 0);
    }

    /// A value set is the value read; taking it away gives every line back that was there. What can be changed can be
    /// put back.
    #[test]
    fn a_changed_configuration_keeps_every_other_line((text, value) in config(), new in "[0-9.]{1,5}", bad in "[0-9]\u{1}") {
        let changed = edit_iwd_rank_modifier(&text, true, Some(&new), false);
        prop_assert_eq!(changed.is_err(), value.iter().any(|value| value.contains(char::is_control)));
        let Ok(set) = changed else { return Ok(()) };
        let set = set.unwrap();
        let found = iwd_rank_snapshot_from_str(&set, true, false);
        prop_assert!(found.modifier_present && !found.ambiguous);
        prop_assert_eq!(&found.modifier_value, &new);
        let five = iwd_rank_snapshot_from_str(&text, true, false).five_modifier_value;
        prop_assert_eq!(found.five_modifier_value, five);
        let others = |text: &str| {
            let lines = text.lines().map(str::trim_end).filter(|line| {
                !line.is_empty() && !line.trim_start().starts_with(KEYS[0]) && *line != "[Rank]"
            });
            Vec::from_iter(lines.map(str::to_owned))
        };
        prop_assert_eq!(others(&set), others(&text));
        let back = edit_iwd_rank_modifier(&set, true, None, !text.contains("[Rank]")).unwrap().unwrap_or_default();
        prop_assert_eq!(others(&back), others(&text));
        prop_assert!(!iwd_rank_snapshot_from_str(&back, true, false).modifier_present);
        prop_assert_eq!(back.contains("[Rank]"), text.contains("[Rank]"));
        if let Some(value) = &value {
            let restored = edit_iwd_rank_modifier(&set, true, Some(value), false).unwrap().unwrap();
            prop_assert_eq!(&iwd_rank_snapshot_from_str(&restored, true, false).modifier_value, value);
            prop_assert_eq!(others(&restored), others(&text));
        } else {
            prop_assert_eq!(edit_iwd_rank_modifier(&text, true, None, false).unwrap(), Some(text.clone()));
        }
        prop_assert!(edit_iwd_rank_modifier(&text, true, Some(&bad), false).is_err());
    }

    #[test]
    fn a_saved_snapshot_reads_back_the_same(snapshot in snapshot(), which in any::<Index>(), other in prop::option::of(any_json())) {
        let saved = snapshot.to_json();
        prop_assert_eq!(IwdSnapshot::from_json(&saved), snapshot);
        // one wrong value changes that one only
        let (key, damaged) = with_other(saved.clone(), &which, other);
        let mut read = IwdSnapshot::from_json(&damaged).to_json();
        if key == "unsafe_symlink" {
            read.as_object_mut().unwrap().shift_remove(&key);
        }
        for (name, value) in saved.as_object().unwrap().iter().filter(|(name, _)| **name != key) {
            prop_assert_eq!(&read[name], value, "{} with another {}", name, key);
        }
    }

    /// Only a journal that still says what to put back is tried again; an unknown one keeps the settings closed.
    #[test]
    fn a_damaged_journal_is_never_taken_for_a_finished_one(
        which in any::<Index>(), other in prop::option::of(any_json()), phase in "[a-z_]{0,12}", any in any_json()
    ) {
        let journal = json!({
            "schema": 1, "phase": "rollback_failed", "settings_before": {"band_policy": "off"},
            "mutations": {"iwd": {"planned": true}}, "rollback_conflicts": ["x"],
        });
        prop_assert!(retryable(journal.as_object().unwrap()));
        let (key, damaged) = with_other(journal.clone(), &which, other);
        let map = damaged.as_object().unwrap();
        if ["schema", "settings_before", "mutations"].contains(&key.as_str()) && retryable(map) {
            prop_assert!(map[&key] == journal[&key] || key == "settings_before");
        }
        let known = ["pending", "applying", "verified", "committed", "rolling_back", "rolled_back"];
        for phase in [damaged["phase"].as_str().unwrap_or_default(), &phase] {
            let mut journal = map.clone();
            journal.insert("phase".into(), json!(phase));
            prop_assert_eq!(recovery_issues(Some(&journal)).is_empty(), known.contains(&phase));
        }
        let any = any.as_object().cloned().unwrap_or_default();
        prop_assert!(!retryable(&any) && !recovery_issues(Some(&any)).is_empty());
    }

    #[test]
    fn only_iwds_own_objects_are_passed_on(tail in "[A-Za-z0-9_/]{1,20}", other in ".{0,30}", iface in "[a-z0-9]{1,8}", any in any_json()) {
        let path = format!("/net/connman/iwd/{tail}");
        prop_assert!(is_iwd_path(&path));
        for wrong in [format!("{path} x"), format!("{path}-"), other] {
            prop_assert!(!is_iwd_path(&wrong), "{}", wrong);
        }
        let station = json!({"net.connman.iwd.Device": {"Name": {"data": iface}}, "net.connman.iwd.Station": {}});
        let mut objects = Map::from_iter([("/net/connman/iwd/x-y".to_owned(), station.clone()), ("/x".to_owned(), any)]);
        prop_assert_eq!(iwd_station(&objects, &iface), None);
        objects.insert(path.clone(), station.clone());
        prop_assert_eq!(iwd_station(&objects, &iface), Some(path.as_str()));
        objects.insert("/net/connman/iwd/second/one".into(), station);
        prop_assert_eq!(iwd_station(&objects, &iface), None, "two of them");
    }
}

proptest! {
    #![proptest_config(cases(48))]

    #[test]
    fn the_cards_state_is_read_from_any_answer(
        state in prop_oneof![0..130u32, Just(100)], uuid in "[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", damage in damage(),
        other in ".{0,40}", iface in "[a-z0-9]{1,15}"
    ) {
        let rig = Rig::iwd();
        let read = |text: &str| told(&rig, text, |net| net.connection_state(Some("wlan0")));
        let shown = format!("{state} (words)\n{uuid}\n");
        let name = match state {
            100 => "connected",
            40..=90 => "connecting",
            _ => "disconnected",
        };
        prop_assert_eq!(read(&shown), (name, uuid));
        for text in [damage.text(&shown), other.clone()] {
            let (state, uuid) = read(&text);
            prop_assert!(uuid.is_empty() || is_valid_uuid(&uuid));
            prop_assert!(state != "connected" || !uuid.is_empty());
        }
        prop_assume!(!other.contains(":wifi"));
        let listed = format!("lo:loopback\nbad name!:wifi\n{other}\n{iface}:wifi\nsecond:wifi\n");
        prop_assert_eq!(told(&rig, &listed, Net::wifi_interface), Some(iface));
        let found = told(&rig, &damage.text(&listed), Net::wifi_interface);
        prop_assert!(found.is_none_or(|name| is_valid_iface(&name)));
    }

    #[test]
    fn the_channels_in_use_are_listed_by_band(
        channels in prop::collection::vec((2400..7200u32, any::<bool>()), 0..10), damage in damage(), other in ".{0,40}"
    ) {
        let rig = Rig::iwd();
        let line = |(mhz, on): &(u32, bool)| {
            let end = if *on { "(20.0 dBm)" } else { "(disabled)" };
            format!("\t\t\t* {mhz}.0 MHz [1] {end}\n")
        };
        let text: String = channels.iter().map(line).collect();
        let (five, six) = told(&rig, &text, Net::enabled_high_channels);
        for (found, band) in [(five, FIVE_GHZ), (six, SIX_GHZ)] {
            let on = channels.iter().filter(|(mhz, on)| *on && band.contains(mhz));
            let on = std::collections::BTreeSet::from_iter(on.map(|(mhz, _)| *mhz));
            prop_assert_eq!(found, Vec::from_iter(on));
        }
        let (five, six) = told(&rig, &(damage.text(&text) + &other), Net::enabled_high_channels);
        prop_assert!(five.iter().all(|mhz| FIVE_GHZ.contains(mhz)));
        prop_assert!(six.iter().all(|mhz| SIX_GHZ.contains(mhz)));
    }

    /// A saved network's name and the check of all of them: one wrong line is refused, never skipped.
    #[test]
    fn saved_profiles_are_read_whole_or_not_at_all(
        name in ssid(), hidden in any::<bool>(), damage in damage(), other in ".{0,20}", line in "[a-z.-]{1,12}"
    ) {
        prop_assume!(name.len() <= 32);
        let rig = Rig::iwd();
        let read = |text: &str| told(&rig, text, |net| net.profile_ssid(HOME));
        let yes = if hidden { "yes" } else { "no" };
        let shown = format!("{HOME}\n{}\n{yes}", by_nmcli(&name));
        prop_assert_eq!(read(&shown), Some(name.clone()));
        prop_assert_eq!(read(&shown.replace(HOME, OTHER)), None, "another profile");
        for text in [format!("{shown}\nx{other}"), format!("{HOME}\n{yes}"), other] {
            prop_assert_eq!(read(&text), None, "{}", text);
        }
        let found = read(&damage.text(&shown));
        prop_assert!(found.is_none_or(|name| !name.is_empty() && name.len() <= 32));

        prop_assume!(name != "--");
        rig.world().home().ssid = by_nmcli(&name);
        prop_assert_eq!(rig.net().iwd_profile_conflict(HOME, false), "");
        let spoiled = format!("{HOME}:802-11-wireless\n{line}");
        let text = told(&rig, &spoiled, |net| net.iwd_profile_conflict(HOME, false));
        prop_assert_eq!(text, "Saved WiFi profiles could not be verified before restarting iwd.");
    }

    /// What was saved is read; a damaged journal keeps everything closed and a damaged setting is its default.
    #[test]
    fn the_modules_files_are_read_back_or_refused(
        any in any_json(), time in any::<u32>(), damage in damage(), which in any::<Index>()
    ) {
        let rig = Rig::iwd();
        let net = rig.net();
        let journal = net.root.path(BAND_POLICY_JOURNAL_FILE);
        let object = json!({"schema": 1, "phase": "pending", "created_at": time, "mutations": any});
        let object = object.as_object().unwrap().clone();
        net.save_journal(&object).unwrap();
        prop_assert_eq!(net.load_journal(), Some(object));
        let damaged = damage.of(&std::fs::read(&journal).unwrap());
        std::fs::write(&journal, &damaged).unwrap();
        let read = net.load_journal().expect("a file that is there is no missing one");
        if serde_json::from_slice::<Map<String, Value>>(&damaged).is_err() {
            prop_assert_eq!(&read["phase"], "unreadable");
            prop_assert!(!recovery_issues(Some(&read)).is_empty() && !retryable(&read));
        }

        let saved = json!({
            "driver": "mt7921e", "device_family": "legion_go_2", "device_label": "x", "band_policy": PREFER,
            "band_policy_state": {"applied": {}}, "last_applied": time,
        });
        let (key, spoiled) = with_other(saved.clone(), &which, Some(any));
        std::fs::write(net.settings.join("wifi_settings.json"), spoiled.to_string()).unwrap();
        let read = net.load_settings().unwrap();
        prop_assert_eq!(read.len(), 6);
        for (name, value) in saved.as_object().unwrap() {
            let same_type = std::mem::discriminant(value) == std::mem::discriminant(&read[name]);
            prop_assert!(same_type && (*name == key || read[name] == *value), "{} with another {}", name, key);
        }
    }
}
