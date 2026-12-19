// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The log, the DSDT and the system's files the report is made of, with random data.

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::*;
use crate::core::testing::random::{any_json, cases, damage, with_other};
use crate::diag::safe_text;

/// A record with every field, as the log writes them.
fn record() -> impl Strategy<Value = Value> {
    let name = || "[A-Za-z0-9_.-]{1,80}";
    let level = select(vec!["debug", "info", "warning", "error", "critical"]);
    let times = (0..4_000_000_000i64, 0..1000u32);
    (
        times,
        level,
        name(),
        name(),
        0..=i64::MAX,
        "[a-z ]{0,160}",
        1..9000i64,
    )
        .prop_map(
            |((seconds, millis), level, component, event, pid, text, line)| {
                json!({
                    "time": super::super::logs::stamp(seconds, millis),
                    "level": level,
                    "component": component,
                    "event": event,
                    "pid": pid,
                    "suppressed": 3,
                    "session": "a1",
                    "operation_id": "b-2",
                    "truncated": true,
                    "context": {"reason": text, "count": line, "pending": false},
                    "error": {
                        "type": "OSError", "errno": line, "message": text,
                        "frames": [{"file": "fan.rs", "function": "write", "line": line}],
                        "causes": [{"type": "Busy", "errno": 16}],
                    },
                })
            },
        )
}

/// The EDID of the first vector.
fn edid() -> Vec<u8> {
    bytes(&vectors("report_edid")[0]["edid"])
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn a_record_is_kept_whole_and_a_spoiled_one_loses_only_its_bad_field(
        record in record(), which in any::<Index>(), other in prop::option::of(any_json()), any in any_json()
    ) {
        let mut good = record.clone();
        good["source"] = json!("backend");
        prop_assert_eq!(normalize_event(&record, "backend"), Some(good.clone()));
        prop_assert_eq!(normalize_event(&record, "other"), None);
        let (key, spoiled) = with_other(record.clone(), &which, other);
        let read = normalize_event(&spoiled, "backend");
        let needed = ["time", "level", "component", "event"].contains(&key.as_str());
        prop_assert!(read.is_some() || needed, "another {}", key);
        for (name, value) in read.iter().filter_map(Value::as_object).flatten() {
            prop_assert!(*name == key || good[name] == *value, "{} with another {}", name, key);
        }
        prop_assert_eq!(normalize_event(&any, "backend"), None);
        // only what may be in a record comes out of a nested value of any kind
        let nested = json!({"context": any, "error": any});
        let mut record = record;
        record.as_object_mut().unwrap().extend(nested.as_object().unwrap().clone());
        let read = normalize_event(&record, "backend").unwrap();
        prop_assert!(read["context"].as_object().is_none_or(|context| context.is_empty()));
        prop_assert!(read["error"].as_object().is_none_or(|error| error.len() <= 5));
    }

    #[test]
    fn a_time_is_read_with_its_offset_and_written_in_utc(
        seconds in 100_000..4_000_000_000i64, millis in 0..1000u32, (hours, minutes) in (0..24i64, 0..60i64), east in any::<bool>(),
        other in "[0-9TZ:.+-]{15,40}", damage in damage()
    ) {
        let read = |time: &str| {
            let record = json!({"time": time, "level": "info", "component": "a", "event": "b"});
            Some(normalize_event(&record, "fan")?["time"].as_str().unwrap().to_owned())
        };
        let utc = super::super::logs::stamp(seconds, millis);
        let offset = (hours * 3600 + minutes * 60) * if east { 1 } else { -1 };
        let local = super::super::logs::stamp(seconds + offset, millis);
        let sign = if east { '+' } else { '-' };
        let zoned = local.replace("+00:00", &format!("{sign}{hours:02}:{minutes:02}"));
        prop_assert_eq!(read(&zoned), Some(utc.clone()), "{}", zoned);
        prop_assert_eq!(read(&utc.replace("+00:00", "Z")), Some(utc.clone()));
        for time in [other, damage.text(&zoned)] {
            // what is read is itself such a time
            prop_assert!(read(&time).is_none_or(|time| read(&time) == Some(time.clone())), "{}", time);
        }
    }

    #[test]
    fn nothing_private_is_left_in_a_text(
        before in "[ a-z,;()]{0,12}", after in "[ ,;()]{1,4}[a-z ]{0,8}", mac in "[0-9a-fA-F]{2}([:-][0-9a-fA-F]{2}){5}",
        name in "[A-Za-z0-9]{3,12}", any in ".{0,60}"
    ) {
        for (text, secret) in [
            (format!("{before} {mac}{after}"), &mac), (format!("{before}/home/{name}/x{after}"), &name),
            (format!("{before}serial number {name}{after}"), &name), (format!("{before}SSID={name}{after}"), &name),
        ] {
            let found = scrub(&format!("{any}\n{text}\n{any}"), USER);
            let line = found.lines().find(|line| line.contains("<removed>") || line.contains("<user>"));
            prop_assert!(line.is_some_and(|line| !line.contains(secret)), "{} in {}", text, found);
        }
        let text = scrub(&format!("{before} {USER}{after}"), USER);
        prop_assert!(!text.contains(USER), "{}", text);
        let text = format!("{before} password: {name}{after} https://{name}.example/ 10.1.2.3");
        let safe = safe_text(&text, 256);
        prop_assert!(safe.contains("[redacted]") && !safe.contains("10.1.2.3"), "{}", safe);
        let safe = safe_text(&any, 20);
        prop_assert!(safe.chars().count() <= 20 && !safe.contains(char::is_control));
    }

    #[test]
    fn the_panels_name_is_read_and_its_serial_number_is_not(name in "[A-Z][A-Z0-9 ]{0,11}[A-Z0-9]", serial in "[a-z]{13}", damage in damage()) {
        let mut data = edid();
        for (at, kind, text) in [(54, 0xFC, &name), (72, 0xFF, &serial)] {
            data[at..at + 5].copy_from_slice(&[0, 0, 0, kind, 0]);
            data[at + 5..at + 18].copy_from_slice(format!("{text:\n<13}").as_bytes());
        }
        for at in [90, 108] {
            data[at..at + 18].fill(0x11);
        }
        let read = collect::edid_identity(&data).unwrap();
        assert!(read.ends_with(&format!(" name={name}")) && !read.contains(&serial), "{}", read);
        let damaged = damage.of(&data);
        let whole = damaged.len() >= 128 && damaged[..8] == data[..8];
        prop_assert_eq!(collect::edid_identity(&damaged).is_ok(), whole);
    }

    #[test]
    fn the_bands_are_those_with_a_usable_channel(
        channels in prop::collection::vec((2000..8000u32, any::<bool>()), 0..8), damage in damage()
    ) {
        let line = |(mhz, on): &(u32, bool)| {
            format!("\t\t\t* {mhz}.0 MHz [1] {}\n", if *on { "(20.0 dBm)" } else { "(disabled)" })
        };
        let list: String = channels.iter().map(line).collect();
        prop_assert!(collect::wifi_bands(&list).is_empty(), "no band yet");
        let text = format!("\tBand 1:\n{list}");
        let has = |band: std::ops::Range<u32>| channels.iter().any(|(mhz, on)| *on && band.contains(mhz));
        let bands = [("2.4 GHz", 0..3000), ("5 GHz", 3000..5925), ("6 GHz", 5925..7126)];
        let expected = Vec::from_iter(bands.into_iter().filter(|(_, band)| has(band.clone())).map(|(name, _)| name));
        prop_assert_eq!(collect::wifi_bands(&text), expected);
        prop_assert!(collect::wifi_bands(&damage.text(&text)).len() <= 3);
    }
}

proptest! {
    #![proptest_config(cases(48))]

    /// Good lines between broken ones are read, the oldest first, and the broken ones are told of.
    #[test]
    fn the_log_is_read_past_its_broken_lines(
        records in prop::collection::vec(record(), 1..6), bad in "[^\r\n]{0,40}", at in any::<Index>(), rest in "[a-z{]{1,9}",
        damage in damage()
    ) {
        let root = Scratch::new();
        let mut lines = Vec::from_iter(records.iter().map(Value::to_string));
        lines.insert(at.index(lines.len() + 1), bad.clone());
        write_log(&root, "events.jsonl", &format!("{}\n{rest}", lines.join("\n")));
        let folder = root.root().path(crate::diag::LOG_DIR);
        let log = read_events(&folder);
        let times = |events: &[Value]| Vec::from_iter(events.iter().map(|event| event["time"].as_str().unwrap().to_owned()));
        let mut expected = times(&records);
        expected.sort();
        prop_assert_eq!(times(&log.events), expected);
        prop_assert!(log.warnings.contains("partial_records"));
        prop_assert_eq!(log.warnings.contains("malformed_records"), !bad.trim_ascii().is_empty());

        let text = damage.of((lines.join("\n") + "\n").as_bytes());
        std::fs::write(folder.join("events.jsonl"), text).unwrap();
        prop_assert!(read_events(&folder).events.len() <= records.len() + 3);
    }

    /// Anybody may write to the journal: only what root wrote under one of our names counts.
    #[test]
    fn the_journals_entries_need_our_name_and_root(record in record(), other in any_json(), which in any::<Index>()) {
        let read = |entries: &[&Value]| {
            let mut log = LogSnapshot::default();
            let lines = entries.iter().map(|entry| format!("{entry}\n"));
            let answer = Finished { code: Some(0), stdout: lines.collect::<String>().into(), ..Finished::default() };
            log.journal(Ok(answer), &|_| true);
            log.events.len()
        };
        let good = json!({"SYSLOG_IDENTIFIER": "legiongo2companion-fan", "_UID": "0", "MESSAGE": record.to_string()});
        let (_, spoiled) = with_other(good.clone(), &which, Some(other.clone()));
        prop_assert_eq!(read(&[&good, &spoiled, &other, &good]), 2);
    }

    /// Whatever the DSDT says, memory is read only inside the EC's block and at most a page of it.
    #[test]
    fn a_damaged_dsdt_never_moves_the_memory_that_is_read(damage in damage(), at in any::<Index>(), byte in any::<u8>()) {
        let good = dsdt();
        let mut one = good.clone();
        let at = at.index(one.len());
        one[at] = byte;
        for data in [good, one, damage.of(&dsdt())] {
            let root = Scratch::new();
            write_bytes(&root, "sys/firmware/acpi/tables/DSDT", &data);
            let tools = Arc::new(Fake::default());
            let whole = data == dsdt();
            let lines = ec::memory(&context(&root, go1(), &tools));
            let reads = tools.reads.lock().unwrap();
            prop_assert!(!whole || !reads.is_empty());
            for (base, length) in &*reads {
                prop_assert!((0xFE00_0000..0xFF00_0000).contains(base) && (1..=256).contains(length));
                prop_assert_eq!(base / 4096, (base + *length as u64 - 1) / 4096);
            }
            prop_assert!(lines.is_ok() || !whole);
        }
    }
}

proptest! {
    #![proptest_config(cases(24))]

    /// One of the system's files with anything in it costs at most its own lines.
    #[test]
    fn the_report_is_whole_with_any_file_spoiled(which in any::<Index>(), content in prop::collection::vec(any::<u8>(), 0..200), damage in damage()) {
        let root = console();
        let (mut folders, mut files) = (vec![root.0.clone()], vec![]);
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap().flatten() {
                match entry.file_type().unwrap() {
                    kind if kind.is_dir() => folders.push(entry.path()),
                    kind if kind.is_file() => files.push(entry.path()),
                    _ => {}
                }
            }
        }
        files.sort();
        let file = &files[which.index(files.len())];
        let damaged = damage.of(&std::fs::read(file).unwrap());
        for content in [content, damaged] {
            std::fs::write(file, content).unwrap();
            let text = report(&root, go1());
            let titles = text.lines().filter(|line| line.starts_with("== ") && line.ends_with(" =="));
            prop_assert_eq!(titles.count(), SECTIONS.len() + 1, "{}", file.display());
        }
    }

    /// The Desktop folder is the user's choice, but always one below their home.
    #[cfg(unix)]
    #[test]
    fn the_file_goes_to_a_folder_below_home(inner in "[A-Za-z0-9 ]{1,9}(/[a-z\u{17c}]{1,9}){0,2}", bad in "[^\r\n\0]{0,30}", damage in damage()) {
        let root = Scratch::new();
        let account = env(&root).account.unwrap();
        let home = account.home.to_str().unwrap().to_owned();
        let folder = |settings: &[u8]| {
            root.write("home/deck/.config/user-dirs.dirs", "");
            std::fs::write(format!("{home}/.config/user-dirs.dirs"), settings).unwrap();
            let path = super::super::save::save("x", &account).unwrap();
            std::fs::remove_file(&path).unwrap();
            let path = path.strip_prefix(&format!("{home}/")).expect("it is below home").to_owned();
            path.rsplit_once('/').unwrap().0.to_owned()
        };
        let good = format!("# x\nXDG_DESKTOP_DIR=\"$HOME/{inner}\"\n");
        prop_assert_eq!(folder(good.as_bytes()), inner);
        let any = folder(format!("XDG_DESKTOP_DIR=\"$HOME/{bad}\"\n").as_bytes());
        prop_assert!(any.split('/').all(|part| !["", ".", ".."].contains(&part)));
        prop_assert!(!any.contains(['$', '`', '"']));
        folder(&damage.of(good.as_bytes()));
    }
}
