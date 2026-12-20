// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Reading and deciding without a console, against the answers of 2.5.0.

use dk::{Value, json};

use super::super::parse::*;
use super::super::policy::targets;
use super::super::transaction::{recovery_issues, retryable};

fn cases(what: &str) -> Vec<Value> {
    vectors()[what].as_array().unwrap().clone()
}

fn vectors() -> Value {
    let all = include_str!("../../testdata/vectors.json");
    let mut all: Value = serde_json::from_str(all).unwrap();
    all["wifi_pure"].take()
}

fn raw(case: &Value) -> &str {
    case["raw"].as_str().unwrap()
}

#[test]
fn the_programs_are_read_as_in_2_5_0() {
    let link = "Connected to aa:bb:cc:dd:ee:ff (on wlan0)\n\tSSID: Home\\x20Net\n\tfreq: 5180.0\n\tsignal: -52 dBm\n";
    assert_eq!(json!(iw_link_fields(link)), vectors()["iw_link"]);
    for case in cases("channel_labels") {
        let label = iw_channel_label(raw(&case)).unwrap_or_default();
        assert_eq!(label, case["out"].as_str().unwrap_or_default());
    }
    for case in cases("ssid") {
        assert_eq!(
            json!(decode_escaped_ssid(raw(&case))),
            case["out"],
            "{case}"
        );
    }
    for case in cases("fields") {
        assert_eq!(json!(nmcli_fields(raw(&case))), case["out"], "{case}");
    }
    for case in cases("mhz") {
        assert_eq!(json!(parse_mhz(raw(&case))), case["out"], "{case}");
    }
    for case in cases("version") {
        let version = match parse_version(raw(&case)) {
            Some((a, b, c)) => json!([a, b, c]),
            None => json!([]),
        };
        assert_eq!(version, case["out"], "{case}");
    }
    let scan = &vectors()["scan"];
    let found = iw_scan_bss(raw(scan), "Home").into_iter().map(
        |bss| json!({"bssid": bss.bssid, "frequency": bss.frequency, "signal_dbm": bss.signal_dbm}),
    );
    assert_eq!(json!(found.collect::<Vec<_>>()), scan["out"]);
}

#[test]
fn iwds_file_is_read_edited_and_restored_as_in_2_5_0() {
    for case in cases("iwd_conf") {
        let text = case["text"].as_str();
        let snapshot = iwd_rank_snapshot_from_str(text.unwrap_or_default(), text.is_some(), false);
        assert_eq!(snapshot.to_json(), case["snapshot"], "{case}");
        assert_eq!(IwdSnapshot::from_json(&case["snapshot"]), snapshot);
        let errors = ["five", "six"].map(|b| snapshot.band_modifier_error(b).unwrap_or_default());
        assert_eq!(json!(errors), case["errors"], "{case}");
        for edit in case["edits"].as_array().unwrap() {
            let rig = super::fake::Rig::iwd();
            if let Some(text) = text {
                rig.scratch.write("etc/iwd/main.conf", text);
            }
            let cleanup = edit["cleanup"] == true;
            let result = rig.net().set_iwd_modifier(edit["value"].as_str(), cleanup);
            match edit["error"].as_str() {
                Some(text) => assert_eq!(crate::diag::shown(&result.unwrap_err()), text),
                None => {
                    result.unwrap();
                    assert_eq!(json!(rig.conf()), edit["after"], "{text:?} {edit}");
                    rig.net().restore_iwd_modifier(&snapshot).unwrap();
                    assert_eq!(json!(rig.conf()), edit["restored"], "{text:?} {edit}");
                }
            }
        }
    }
}

/// Only `\n` ends a line for the reader, so a last line with a lone `\r` is still open.
#[test]
fn a_key_added_after_a_lone_carriage_return_gets_its_own_line() {
    for (text, after) in [
        (
            "[Rank]\nBandModifier5GHz=1\r",
            "[Rank]\nBandModifier5GHz=1\r\nBandModifier2_4GHz=0.01\n",
        ),
        (
            "[General]\nCountry=PL\r",
            "[General]\nCountry=PL\r\n\n[Rank]\nBandModifier2_4GHz=0.01\n",
        ),
    ] {
        let rig = super::fake::Rig::iwd();
        rig.scratch.write("etc/iwd/main.conf", text);
        let before = rig.net().iwd_snapshot();
        rig.net().set_iwd_modifier(Some("0.01"), false).unwrap();
        assert_eq!(rig.conf().as_deref(), Some(after));
        let now = rig.net().iwd_snapshot();
        assert_eq!(now.modifier_value, "0.01");
        assert_eq!(now.five_modifier_value, before.five_modifier_value);
        rig.net().restore_iwd_modifier(&before).unwrap();
        assert_eq!(rig.conf().unwrap().trim_end(), text.trim_end());
        assert_eq!(rig.net().iwd_snapshot(), before);
    }
}

#[cfg(unix)]
#[test]
fn iwds_file_keeps_its_mode_and_is_never_written_through_a_link() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let rig = super::fake::Rig::iwd();
    rig.scratch.write("etc/iwd/main.conf", "[General]\n");
    let path = rig.env.root.path("etc/iwd/main.conf");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    rig.net().set_iwd_modifier(Some("0.01"), false).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o640);

    let target = rig.env.root.path("etc/iwd/real.conf");
    std::fs::rename(&path, &target).unwrap();
    symlink(&target, &path).unwrap();
    assert!(rig.net().set_iwd_modifier(Some("0.0"), false).is_err());
    assert!(rig.net().iwd_snapshot().unsafe_symlink);
    assert!(std::fs::read_to_string(&target).unwrap().contains("=0.01"));
}

#[test]
fn one_policy_replaces_another_as_in_2_5_0() {
    for case in cases("targets") {
        let now = IwdSnapshot::from_json(&case["iwd"]);
        let text = |key: &str| case[key].as_str().unwrap();
        let state = case["state"].as_object().unwrap();
        let found = targets(text("current"), text("mode"), state, text("band"), &now);
        let iwd = |iwd: IwdSnapshot| json!([iwd.modifier_present, iwd.modifier_value]);
        let (neutral, last) = (iwd(found.neutral_iwd), iwd(found.iwd));
        let found = json!([found.neutral_band, neutral, found.band, last]);
        assert_eq!(found, case["out"], "{case}");
    }
}

#[test]
fn a_failed_rollback_is_tried_again_as_in_2_5_0() {
    for case in cases("retryable") {
        let journal = case["journal"].as_object().unwrap();
        assert_eq!(json!(retryable(journal)), case["out"], "{case}");
    }
    assert_eq!(recovery_issues(None), Vec::<String>::new());
    let missing = recovery_issues(Some(&Default::default()));
    assert_eq!(missing, ["band policy journal has unknown phase: missing"]);
}

#[test]
fn a_space_inside_a_value_is_no_control_character() {
    let ambiguous = |inside: &str| {
        let text = format!("[Rank]\nBandModifier2_4GHz=1{inside}5\n");
        iwd_rank_snapshot_from_str(&text, true, false).ambiguous
    };
    assert!(!ambiguous(" "));
    assert!(ambiguous("\u{1f}") && ambiguous("\u{7f}"));
}

#[test]
fn only_a_whole_uuid_names_a_profile() {
    let good = "11111111-aaaa-BBBB-0000-123456789abc";
    assert!(is_valid_uuid(good));
    for wrong in [
        "",
        "--",
        &good[1..],
        &good.replace('-', "0"),
        &good.replace('a', "g"),
        &format!("{good}0"),
    ] {
        assert!(!is_valid_uuid(wrong), "{wrong:?}");
    }
}
