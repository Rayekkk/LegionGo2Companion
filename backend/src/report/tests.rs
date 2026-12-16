// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use std::collections::BTreeSet;
use std::fs;
use std::time::{Duration, Instant};

use serde_json::json;

use super::logs::{MAX_EVENTS, normalize_event, parse_journal_lines, read_events};
use super::{Report, collect_report, events_section, save_report_file, scrub};
use crate::core::testing::{Scratch, env, run};
use crate::core::{Account, Core};

#[test]
fn privacy_scrubber_removes_mac_home_user_and_private_lines() {
    let raw = "\
model: Legion Go 2
MAC: aa:bb:cc:dd:ee:ff
path: /home/deck/Desktop/report.txt
owner: deck did this
serial_number: 12345
SSID: SecretWifi
";
    let cleaned = scrub(raw, "deck");
    assert!(cleaned.contains("model: Legion Go 2"));
    assert!(cleaned.contains("MAC: <removed>"));
    assert!(cleaned.contains("path: /home/<user>/Desktop/report.txt"));
    assert!(cleaned.contains("owner: <removed> did this"));
    assert!(!cleaned.contains("12345"));
    assert!(!cleaned.contains("SecretWifi"));
}

#[test]
fn missing_log_directory_never_reports_no_warnings() {
    let scratch = Scratch::new();
    let missing = scratch.root().path("var/log/does-not-exist");

    // REP 1: when log directory is missing/unreadable, report must NOT say "no warnings or errors".
    let lines = events_section(&missing);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("unavailable: log could not be read"));
    assert!(lines[0].contains("backend_missing"));
    assert!(!lines[0].contains("no warnings"));
}

#[test]
fn readable_log_with_only_info_reports_no_warnings_and_normalizes_events() {
    let scratch = Scratch::new();
    let dir = scratch.root().path("var/log/companion");
    fs::create_dir_all(&dir).unwrap();
    let ev = json!({
        "time": "2026-12-15T12:00:00.000+00:00",
        "level": "info",
        "component": "plugin",
        "event": "started",
    });
    fs::write(dir.join("events.jsonl"), format!("{ev}\n")).unwrap();

    let snap = read_events(&dir, MAX_EVENTS);
    assert_eq!(snap.events.len(), 1);
    assert!(snap.warnings.is_empty());
    assert_eq!(snap.sources, vec!["backend"]);

    let lines = events_section(&dir);
    assert_eq!(lines, vec!["no warnings or errors"]);
}

#[test]
fn report_collects_hardware_sections_and_parses_worker_journal_lines() {
    let scratch = Scratch::new();
    scratch.write("sys/class/dmi/id/product_name", "83N0\n");
    scratch.write(
        "sys/class/firmware-attributes/lenovo-wmi-other-0/attributes/ppt_pl1_spl/current_value",
        "25\n",
    );
    scratch.write(
        "sys/class/firmware-attributes/lenovo-wmi-other-0/attributes/ppt_pl1_spl/min_value",
        "5\n",
    );
    scratch.write(
        "sys/class/firmware-attributes/lenovo-wmi-other-0/attributes/ppt_pl1_spl/max_value",
        "35\n",
    );
    scratch.write(
        "sys/class/power_supply/BAT0/charge_types",
        "Standard [Long_Life]\n",
    );
    scratch.write(
        "sys/class/platform-profile/platform-profile-0/profile",
        "custom\n",
    );
    scratch.write(
        "sys/class/platform-profile/platform-profile-0/choices",
        "low-power balanced performance custom\n",
    );
    scratch.write("sys/class/hwmon/hwmon0/name", "legion_fan\n");
    scratch.write("sys/class/hwmon/hwmon0/fan1_input", "3200\n");
    scratch.write("sys/class/hwmon/hwmon1/name", "secret_custom_sensor\n");
    scratch.write("sys/class/hwmon/hwmon1/temp1_input", "42000\n");
    scratch.write(
        "sys/class/power_supply/hid-aabbccddeeff-battery/scope",
        "Device\n",
    );
    scratch.write(
        "sys/class/power_supply/hid-aabbccddeeff-battery/capacity",
        "80\n",
    );
    scratch.write("sys/class/net/wlan0/operstate", "up\n");

    let text = collect_report(
        &scratch.root(),
        &scratch.root().path("var/log/legiongo2companion"),
        "3.0.0",
        "deck",
        Instant::now() + Duration::from_secs(5),
        None,
    );
    assert!(text.contains("== Firmware attributes =="));
    assert!(text.contains("ppt_pl1_spl: 25 (min=5, max=35)"));
    assert!(text.contains("== Battery and power =="));
    assert!(text.contains("BAT0: charge_types=Standard [Long_Life]"));
    assert!(text.contains("peripheral1: capacity=80"));
    assert!(!text.contains("hid-"));
    assert!(text.contains("== Platform profile =="));
    assert!(text.contains("profile=custom"));
    assert!(text.contains("== Fan sensors =="));
    assert!(text.contains("legion_fan: fan1_input=3200"));
    assert!(text.contains("<removed>: temp1_input=42000"));
    assert!(!text.contains("secret_custom_sensor"));
    assert!(text.contains("== Network =="));
    assert!(text.contains("wlan0: operstate=up"));

    let wifi_msg = json!({
        "time": "2026-12-15T12:01:00.000+00:00",
        "level": "warning",
        "component": "wifi",
        "event": "rollback_triggered",
    })
    .to_string();
    let fan_msg = json!({
        "time": "2026-12-15T12:02:00.000Z",
        "level": "info",
        "component": "fan",
        "event": "curve_applied",
    })
    .to_string();
    let spoofed_msg = json!({
        "time": "2026-12-15T12:03:00.000Z",
        "level": "error",
        "component": "fan",
        "event": "spoofed_event",
    })
    .to_string();
    let journal = format!(
        "{}\nnot-json\n{}\n{}\n",
        json!({"_UID": "0", "SYSLOG_IDENTIFIER": "legiongo2companion-wifi", "MESSAGE": wifi_msg}),
        json!({"_UID": "0", "SYSLOG_IDENTIFIER": "legiongo2companion-fan", "MESSAGE": fan_msg}),
        json!({"_UID": "1000", "SYSLOG_IDENTIFIER": "legiongo2companion-fan", "MESSAGE": spoofed_msg}),
    );
    let mut warnings = BTreeSet::new();
    let mut sources = BTreeSet::new();
    let evs = parse_journal_lines(&journal, &mut warnings, &mut sources);
    assert_eq!(evs.len(), 2);
    assert!(sources.contains("wifi"));
    assert!(sources.contains("fan"));
    assert!(warnings.is_empty());
    // +00:00 normalized to Z
    assert_eq!(evs[0]["time"], json!("2026-12-15T12:01:00.000Z"));
}

#[test]
fn normalize_event_sanitizes_context_error_and_validates_utc_time() {
    let bad_time = json!({
        "time": "not-a-timestamp",
        "level": "info",
        "component": "plugin",
        "event": "started",
    });
    assert!(normalize_event(&bad_time, "backend").is_none());

    let ev = json!({
        "time": "2026-12-15T12:00:00+00:00",
        "level": "error",
        "component": "wifi",
        "event": "failed",
        "context": {
            "reason": "password=supersecret\nline2",
            "unknown_key": "must_be_dropped",
            "count": 3
        },
        "error": {
            "type": "OSError",
            "errno": 13,
            "message": "path /home/deck/secret failed",
            "extra_field": "dropped"
        }
    });
    let norm = normalize_event(&ev, "wifi").unwrap();
    assert_eq!(norm["time"], json!("2026-12-15T12:00:00Z"));
    let ctx = norm["context"].as_object().unwrap();
    assert!(!ctx.contains_key("unknown_key"));
    assert_eq!(ctx["count"], json!(3));
    assert!(!ctx["reason"].as_str().unwrap().contains("supersecret"));
    let err = norm["error"].as_object().unwrap();
    assert!(!err.contains_key("extra_field"));
    assert!(!err["message"].as_str().unwrap().contains("/home/deck"));
}

#[test]
fn events_section_filters_older_than_24_hours() {
    let scratch = Scratch::new();
    let dir = scratch.root().path("var/log/old-events");
    fs::create_dir_all(&dir).unwrap();
    let old_ev = json!({
        "time": "2020-01-01T00:00:00Z",
        "level": "error",
        "component": "tdp",
        "event": "old_failure",
    });
    fs::write(dir.join("events.jsonl"), format!("{old_ev}\n")).unwrap();

    let lines = events_section(&dir);
    assert_eq!(lines, vec!["no warnings or errors"]);
}

#[test]
fn save_device_report_refuses_when_account_is_unknown() {
    run(async {
        let scratch = Scratch::new();
        let mut e = env(&scratch);
        e.account = None;
        let core = Core::new(e, Vec::new());
        let report = Report::new(&core.env);

        let err = report.save(&core).await.unwrap_err();
        assert!(err.shown().contains("console user is unknown"));
    });
}

#[test]
fn concurrent_save_device_report_coalesces_into_one_file() {
    run(async {
        let scratch = Scratch::new();
        let mut e = env(&scratch);
        let home = scratch.root().path("home/deck");
        fs::create_dir_all(&home).unwrap();
        e.account = Some(Account {
            name: "deck".into(),
            home,
            uid: 1000,
            gid: 1000,
        });
        let core = Core::new(e, Vec::new());
        let report = Report::new(&core.env);

        let (r1, r2) = tokio::join!(report.save(&core), report.save(&core));
        let v1 = r1.unwrap();
        let v2 = r2.unwrap();
        assert_eq!(v1["ok"], json!(true));
        assert_eq!(v1["state"]["path"], v2["state"]["path"]);

        // Dropping an in-flight save future must clear `inflight` so later calls never wedge.
        {
            let fut = report.save(&core);
            tokio::pin!(fut);
            let _ = tokio::time::timeout(Duration::from_nanos(1), &mut fut).await;
        }
        assert!(report.inflight.borrow().is_none());
        let after = report.save(&core).await.unwrap();
        assert_eq!(after["ok"], json!(true));
    });
}

#[cfg(unix)]
#[test]
fn save_report_file_refuses_symlink_directory() {
    let scratch = Scratch::new();
    let real = scratch.root().path("real");
    fs::create_dir_all(&real).unwrap();
    let link = scratch.root().path("Desktop");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let err = save_report_file(&link, "hello\n", None).unwrap_err();
    assert!(err.shown().contains("unsafe"));
}
