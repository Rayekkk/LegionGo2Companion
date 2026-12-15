// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use std::fs;

use serde_json::json;

use super::logs::{MAX_EVENTS, read_events};
use super::{events_section, scrub};
use crate::core::testing::Scratch;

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
