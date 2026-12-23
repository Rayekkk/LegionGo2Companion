// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use super::*;
#[cfg(unix)]
use crate::core::testing::alone;
use crate::core::testing::{Scratch, vectors};

fn log() -> (Diag, Clock, Scratch) {
    let (root, clock) = (Scratch::new(), Clock::fake());
    (Diag::new(&root.root(), &clock), clock, root)
}

#[test]
fn private_text_is_removed_as_in_2_5_0() {
    for case in vectors("safe_texts") {
        let (text, limit) = (case["text"].as_str().unwrap(), &case["limit"]);
        let safe = safe_text(text, limit.as_u64().unwrap() as usize);
        assert_eq!(safe, case["safe"].as_str().unwrap(), "{text:?}");
    }
}

#[test]
fn a_record_has_the_documented_shape() {
    let (diag, ..) = log();
    let rpc = diag.operation("decky", "apply_tdp");
    rpc.event("tdp", "limits_applied")
        .with(Key::Spl, 15)
        .with(Key::Source, "wmi")
        .with(Key::DurationMs, f64::NAN)
        .with(Key::Reason, None::<&str>)
        .log();
    let record = diag.records().remove(0);
    let keys: Vec<&String> = record.as_object().unwrap().keys().collect();
    let expected = [
        "time",
        "level",
        "component",
        "event",
        "pid",
        "session",
        "operation_id",
        "context",
    ];
    assert_eq!(keys, expected);
    assert_eq!(
        record["context"],
        json!({"source": "wmi", "operation": "apply_tdp", "spl": 15, "reason": null})
    );
    let time = record["time"].as_str().unwrap();
    assert!(
        time.len() == 29 && time.ends_with("+00:00") && &time[10..11] == "T",
        "{time}"
    );
}

#[test]
fn a_time_is_written_to_the_millisecond_in_utc() {
    assert_eq!(stamp(0, 7), "1970-01-01T00:00:00.007+00:00");
    assert_eq!(stamp(1_000_000_000, 120), "2001-09-09T01:46:40.120+00:00");
}

#[test]
fn the_fields_that_name_modules_and_times_are_written() {
    let (diag, ..) = log();
    diag.event("plugin", "module_stop_timeout")
        .with(Key::Modules, "wifi")
        .with(Key::Seconds, 15.0)
        .with(Key::Attempts, 2)
        .with(Key::Starting, "tdp")
        .with(Key::NotApplicable, "fan")
        .log();
    let context = diag.records().remove(0)["context"].take();
    for field in [
        "modules",
        "seconds",
        "attempts",
        "starting",
        "not_applicable",
    ] {
        assert!(context.get(field).is_some(), "{field}");
        assert!(Key::NAMES.contains(&field));
    }
}

#[test]
fn only_this_plugins_errors_add_their_text() {
    let (diag, ..) = log();
    let errors = [
        Error::os(Some(13), "/home/deck/secret"),
        Error::new(dk::INVALID, "a value"),
        Error::new("ModeConflict", "Two modes at /home/deck/x."),
        Error::other("no name at /home/deck/x"),
        dk::panicked(),
    ];
    for error in &errors {
        diag.event("battery", "failed").error(error).log();
    }
    let records = diag.records();
    assert_eq!(records[0]["error"]["errno"], 13);
    assert!(records[0]["error"].get("message").is_none());
    assert_eq!(records[1]["error"], json!({"type": dk::INVALID}));
    assert_eq!(
        records[2]["error"]["message"],
        "Two modes at [private-path]"
    );
    let nameless = json!({"message": "no name at [private-path]"});
    assert_eq!(records[3]["error"], nameless);
    assert!(records[4]["error"].get("message").is_none());
}

#[test]
fn a_place_in_a_library_names_its_file_and_nobody() {
    for (file, expected) in [
        ("src/fan.rs", "src/fan.rs:7"),
        (
            "/home/somebody/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.48.0/src/time/sleep.rs",
            "tokio-1.48.0/src/time/sleep.rs:7",
        ),
        (
            r"C:\Users\somebody\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\nix-0.30.1\src\errno.rs",
            "nix-0.30.1/src/errno.rs:7",
        ),
        (
            "/home/somebody/.cargo/git/checkouts/deckykit-rs-0a1b2c3d4e5f6071/f432863/crates/dk/src/fs.rs",
            "f432863/crates/dk/src/fs.rs:7",
        ),
        (
            "/rustc/ded5c06cf21d2b93bffd5d884aa6e96934ee4234/library/core/src/option.rs",
            "library/core/src/option.rs:7",
        ),
        ("/home/somebody/src/lib.rs", "lib.rs:7"),
    ] {
        let (diag, ..) = log();
        let event = diag.event("runtime", "panicked");
        event.with(Key::Place, place(file, 7)).log();
        assert_eq!(diag.records()[0]["context"]["place"], expected);
    }
}

/// In a process of its own: the handler is the whole process's.
#[cfg(unix)]
#[test]
fn a_panic_leaves_its_place_and_not_its_message() {
    let done = alone("diag::tests::a_panic_alone").output().unwrap();
    let text = String::from_utf8_lossy(&done.stdout);
    assert!(done.status.success(), "{text}");
}

#[cfg(unix)]
#[test]
#[ignore = "started by the test above"]
fn a_panic_alone() {
    let (diag, ..) = log();
    diag.note_panics();
    let failed = dk::caught(|| -> Result<(), Error> { panic!("a secret") });
    assert_eq!(failed, Err(dk::panicked()));
    let record = diag.find("panicked").unwrap();
    assert_eq!(record["level"], "error");
    let place = record["context"]["place"].as_str().unwrap();
    let (file, line) = place.split_once(':').unwrap();
    assert!(file.ends_with("tests.rs") && line.parse::<u32>().is_ok());
    assert!(!record.to_string().contains("secret"));
}

#[test]
fn repeats_are_counted_for_a_minute() {
    let (diag, clock, _root) = log();
    let fail = |store: &str| {
        diag.event("settings", "failed")
            .with(Key::Store, store)
            .repeat()
            .log()
    };
    fail("a");
    fail("a");
    fail("a");
    fail("b");
    assert_eq!(diag.records().len(), 2);
    clock.advance(Duration::from_secs(60));
    fail("a");
    let records = diag.records();
    assert_eq!(records.len(), 3);
    assert_eq!(records[2]["suppressed"], 2);
}

#[test]
fn so_many_repeats_are_remembered_and_the_oldest_is_forgotten() {
    let (diag, ..) = log();
    let logged = |store: usize| {
        let before = diag.records().len();
        let event = diag.event("settings", "failed").repeat();
        event.with(Key::Store, store).log();
        diag.records().len() > before
    };
    assert!((0..REMEMBERED).all(logged));
    assert!(!logged(0)); // and is now the newest
    assert!(logged(REMEMBERED));
    assert!(!logged(2));
    assert!(logged(1));
}

#[test]
fn a_polled_state_is_logged_when_it_changes() {
    let (diag, clock, _root) = log();
    let ok = || diag.transition("tdp", "reconcile", "ok").baseline().log();
    let bad = |error: &Error| {
        let event = diag.transition("tdp", "reconcile", "failed").baseline();
        event.warning().error(error).log()
    };
    ok();
    ok();
    assert!(diag.records().is_empty(), "a healthy start is no news");
    bad(&Error::os(Some(5), ""));
    bad(&Error::os(Some(5), ""));
    bad(&Error::os(Some(16), ""));
    ok();
    ok();
    assert!(diag.records()[0]["context"].get("repeated").is_none());
    let status: Vec<Value> = diag
        .records()
        .into_iter()
        .map(|r| r["context"]["status"].clone())
        .collect();
    assert_eq!(status, ["failed", "failed", "ok"]);
    bad(&Error::os(Some(5), ""));
    clock.advance(Duration::from_secs(61));
    bad(&Error::os(Some(5), ""));
    assert_eq!(diag.records().last().unwrap()["context"]["repeated"], 1);
}

#[test]
fn a_first_state_is_kept_back_only_when_it_is_good_and_expected() {
    let (diag, ..) = log();
    let state = |key| diag.transition("tdp", key, "state");
    state("a").baseline().log();
    assert!(diag.records().is_empty());
    state("b").log();
    state("c").baseline().warning().log();
    let logged: Vec<Value> = diag
        .records()
        .into_iter()
        .map(|r| r["event"].clone())
        .collect();
    assert_eq!(logged, ["b", "c"]);
}

#[test]
fn a_record_is_one_bounded_line_of_ascii() {
    let (diag, ..) = log();
    let mut event = diag.event("plugin", "long");
    for key in [Key::Reason, Key::Stage, Key::Scope, Key::Mode, Key::Model] {
        event = event.with(key, "ż\n".repeat(200));
    }
    event.detail(&"\u{1f422}".repeat(600)).log();
    let line = &diag.shared.written.lock().unwrap()[0];
    assert!(line.len() <= MAX_RECORD && line.is_ascii() && !line.contains('\n'));
    let record: Value = serde_json::from_str(line).unwrap();
    assert_eq!(record["truncated"], true);
}

#[test]
fn a_record_still_too_long_loses_its_last_fields() {
    let (diag, ..) = log();
    let mut event = diag.event("plugin", "long");
    let keys = [
        Key::Reason,
        Key::Stage,
        Key::Scope,
        Key::Mode,
        Key::Model,
        Key::Attribute,
        Key::Store,
        Key::Phase,
        Key::Component,
        Key::Version,
        Key::Code,
        Key::Bios,
        Key::Kernel,
        Key::Previous,
    ];
    for key in keys {
        event = event.with(key, "ż".repeat(200));
    }
    event.error(&Error::os(Some(5), "")).log();
    let line = diag.shared.written.lock().unwrap()[0].clone();
    assert!(line.len() <= MAX_RECORD, "{}", line.len());
    let record: Value = serde_json::from_str(&line).unwrap();
    let context = &record["context"];
    assert_eq!(context["reason"], "ż".repeat(64));
    assert!(context.get("previous").is_none());
    assert_eq!(record["error"]["errno"], 5);
}

#[test]
fn names_that_are_not_plain_are_unknown() {
    let (diag, ..) = log();
    diag.event("a b", &"x".repeat(65)).log();
    let record = diag.records().remove(0);
    assert_eq!(
        (&record["component"], &record["event"]),
        (&json!("unknown"), &json!("unknown"))
    );
}

fn lines(root: &Scratch, file: &str) -> Vec<Value> {
    let text = root.read(&format!("{LOG_DIR}/{file}"));
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn early_records_reach_the_file_and_close_writes_what_is_queued() {
    let (diag, _, root) = log();
    std::fs::create_dir_all(root.0.join("var/log")).unwrap();
    diag.event("plugin", "early").log();
    diag.open();
    for _ in 0..50 {
        diag.event("plugin", "later").log();
    }
    diag.close();
    diag.event("plugin", "after").log(); // dropped, without an error
    let written = lines(&root, "events.jsonl");
    assert_eq!(written.len(), 51);
    assert_eq!(written[0]["event"], "early");
}

#[test]
fn the_newest_early_records_are_kept() {
    let (diag, _, root) = log();
    std::fs::create_dir_all(root.0.join("var/log")).unwrap();
    for i in 0..EARLY + 3 {
        diag.event("plugin", "early").with(Key::Count, i).log();
    }
    diag.open();
    diag.close();
    let written = lines(&root, "events.jsonl");
    let count = |record: &Value| record["context"]["count"].as_u64().unwrap() as usize;
    let counts: Vec<usize> = written.iter().map(count).collect();
    assert_eq!(counts, Vec::from_iter(3..EARLY + 3));
}

#[test]
fn the_end_waits_for_the_thread_that_writes() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (queue, lines) = std::sync::mpsc::sync_channel::<Option<String>>(4);
    let (end, ended) = std::sync::mpsc::channel();
    let told = Arc::new(AtomicBool::new(false));
    let seen = told.clone();
    let thread = std::thread::spawn(move || {
        while let Ok(line) = lines.recv() {
            if line.is_none() {
                seen.store(true, Ordering::SeqCst);
                let _ = end.send(());
                return;
            }
        }
    });
    let dropped = Arc::default();
    let writer = Writer {
        queue,
        dropped,
        ended,
    };
    writer.emit("{}".into());
    writer.close();
    assert!(told.load(Ordering::SeqCst));
    thread.join().unwrap();
}

#[test]
fn the_end_is_told_also_to_a_thread_behind_with_a_full_queue() {
    // Again for a machine that let the one second of patience pass.
    let told = (0..5).any(|_| {
        let (queue, lines) = std::sync::mpsc::sync_channel::<Option<String>>(1);
        let (end, ended) = std::sync::mpsc::channel();
        let (closing, close) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            close.recv().unwrap();
            std::thread::sleep(Duration::from_millis(50));
            let told = lines.iter().any(|line| line.is_none());
            let _ = end.send(());
            told
        });
        let dropped = Arc::default();
        let writer = Writer {
            queue,
            dropped,
            ended,
        };
        writer.emit("{}".into());
        closing.send(()).unwrap();
        writer.close();
        thread.join().unwrap()
    });
    assert!(told);
}

#[cfg(unix)]
#[test]
fn a_link_that_took_the_place_of_the_log_is_not_written_through() {
    let root = Scratch::new();
    root.write("victim", "untouched");
    let log = root.0.join("events.jsonl");
    std::os::unix::fs::symlink(root.0.join("victim"), &log).unwrap();
    assert!(file::open_append(&log).is_err());
    std::fs::remove_file(&log).unwrap();
    assert_eq!(file::open_append(&log).unwrap().1, 0);
}

#[test]
fn lost_records_are_counted_in_the_file() {
    let root = Scratch::new();
    std::fs::create_dir_all(root.0.join("var/log")).unwrap();
    let writer = Writer::open(&root.0.join(LOG_DIR), "s".into()).unwrap();
    let lost = std::sync::atomic::Ordering::Relaxed;
    writer.dropped.fetch_add(3, lost); // as a full queue does
    writer.emit(r#"{"event":"a"}"#.into());
    writer.emit(r#"{"event":"b"}"#.into());
    writer.close();
    let written = lines(&root, "events.jsonl");
    let events: Vec<&Value> = written.iter().map(|r| &r["event"]).collect();
    assert_eq!(events, ["diagnostic_events_dropped", "a", "b"]);
    assert_eq!(written[0]["context"]["count"], 3);
}

/// Also: a later start goes on with the files it finds.
#[test]
fn a_rotation_that_fails_loses_no_older_file() {
    let root = Scratch::new();
    let file = |i: usize| format!("{LOG_DIR}/{}", FILES[i]);
    let full = "x".repeat(MAX_BYTES as usize - 1);
    root.write(&file(0), &full);
    root.write(&file(1), "older");
    let folder = root.0.join(LOG_DIR);
    let writer = Writer::open(&folder, "s".into()).unwrap();
    // no file can take this place
    std::fs::create_dir(root.0.join(file(2))).unwrap();
    writer.emit("{}".into());
    writer.close();
    assert!(root.read(&file(0)) == full);
    assert_eq!(root.read(&file(1)), "older");
    std::fs::remove_dir(root.0.join(file(2))).unwrap();
    let writer = Writer::open(&folder, "s".into()).unwrap();
    writer.emit("{}".into());
    writer.close();
    assert_eq!(root.read(&file(0)), "{}\n");
    assert!(root.read(&file(1)) == full);
    assert_eq!(root.read(&file(2)), "older");
}

#[test]
fn three_files_of_a_megabyte_are_kept() {
    let root = Scratch::new();
    std::fs::create_dir_all(root.0.join("var/log")).unwrap();
    let writer = Writer::open(&root.0.join(LOG_DIR), "s".into()).unwrap();
    let line = format!("{{\"a\": \"{}\"}}", "x".repeat(4000));
    for _ in 0..1100 {
        writer.queue.send(Some(line.clone())).unwrap(); // waits, where `emit` would lose a line
    }
    writer.close();
    for name in FILES {
        let size = std::fs::metadata(root.0.join(LOG_DIR).join(name))
            .unwrap()
            .len();
        assert!(size > 0 && size <= MAX_BYTES, "{name}: {size}");
    }
    let count = std::fs::read_dir(root.0.join(LOG_DIR)).unwrap().count();
    assert_eq!(count, 3);
}

#[cfg(unix)]
#[test]
fn the_log_is_private_and_links_are_refused() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let root = Scratch::new();
    root.write("var/log/victim", "untouched");
    let folder = root.0.join(LOG_DIR);
    let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o777;
    Writer::open(&folder, "s".into()).unwrap().close();
    assert_eq!(mode(&folder), 0o700);
    assert_eq!(mode(&folder.join("events.jsonl")), 0o600);
    symlink(root.0.join("var/log/victim"), folder.join("events.jsonl.1")).unwrap();
    assert!(Writer::open(&folder, "s".into()).is_err());
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::create_dir(root.0.join("elsewhere")).unwrap();
    symlink(root.0.join("elsewhere"), &folder).unwrap();
    assert!(Writer::open(&folder, "s".into()).is_err());
    assert_eq!(root.read("var/log/victim"), "untouched");
    assert_eq!(
        std::fs::read_dir(root.0.join("elsewhere")).unwrap().count(),
        0
    );
}

#[cfg(unix)]
#[test]
fn without_a_file_records_go_to_the_journal() {
    let root = Scratch::new();
    std::fs::create_dir_all(root.0.join("run/systemd/journal")).unwrap();
    let socket = root.0.join("run/systemd/journal/socket");
    let journal = std::os::unix::net::UnixDatagram::bind(socket).unwrap();
    let diag = Diag::new(&root.root(), &Clock::fake());
    diag.event("plugin", "early").failure().log();
    diag.open(); // there is no /var/log
    let mut data = [0; 8192];
    let size = journal.recv(&mut data).unwrap();
    let text = String::from_utf8_lossy(&data[..size]).into_owned();
    let start = "SYSLOG_IDENTIFIER=legiongo2companion-backend\nPRIORITY=3\nMESSAGE={";
    assert!(text.starts_with(start), "{text}");
    let worker = Diag::worker(&root.root(), &Clock::fake(), "fan");
    let size = journal.recv(&mut data).unwrap(); // why the file could not be used
    assert!(String::from_utf8_lossy(&data[..size]).contains("file_sink_unavailable"));
    worker.event("fan", "lease").log();
    let size = journal.recv(&mut data).unwrap();
    let text = String::from_utf8_lossy(&data[..size]).into_owned();
    assert!(text.starts_with("SYSLOG_IDENTIFIER=legiongo2companion-fan\nPRIORITY=6"));
    assert!(text.contains(r#""source":"worker""#));
}

#[cfg(unix)]
#[test]
fn after_the_end_only_an_uninstall_still_writes() {
    let (diag, _, root) = log();
    std::fs::create_dir_all(root.0.join("run/systemd/journal")).unwrap();
    let socket = root.0.join("run/systemd/journal/socket");
    let journal = std::os::unix::net::UnixDatagram::bind(socket).unwrap();
    journal.set_nonblocking(true).unwrap(); // what was sent is there at once
    let mut data = [0; 8192];
    diag.close();
    diag.event("plugin", "after").log();
    assert!(journal.recv(&mut data).is_err());
    diag.reopen();
    diag.event("plugin", "uninstalled").log();
    let size = journal.recv(&mut data).unwrap();
    assert!(String::from_utf8_lossy(&data[..size]).contains("uninstalled"));
}

#[cfg(target_os = "linux")]
#[test]
fn old_decky_logs_are_removed_but_not_the_current_one_or_links() {
    let root = Scratch::new();
    for i in 0..14 {
        root.write(&format!("logs/{i:02}.log"), "x");
        let time = UNIX_EPOCH + Duration::from_secs(1000 + i);
        let file = std::fs::File::open(root.0.join(format!("logs/{i:02}.log"))).unwrap();
        file.set_modified(time).unwrap();
    }
    root.write("logs/notes.txt", "x");
    root.write("outside", "x");
    std::os::unix::fs::symlink(root.0.join("outside"), root.0.join("logs/link.log")).unwrap();
    let folder = root.0.join("logs");
    let gone = rotate_decky_logs(&folder, Some(&folder.join("01.log")), 10).unwrap();
    assert_eq!(gone, 3);
    for (name, exists) in [
        ("00.log", false),
        ("01.log", true),
        ("03.log", false),
        ("04.log", true),
        ("notes.txt", true),
        ("link.log", true),
    ] {
        let there = std::fs::symlink_metadata(folder.join(name)).is_ok();
        assert_eq!(there, exists, "{name}");
    }
    std::os::unix::fs::symlink(&folder, root.0.join("linked")).unwrap();
    assert_eq!(
        rotate_decky_logs(&root.0.join("linked"), None, 0).unwrap(),
        0
    );
    // a file in the folder's place is no failure
    let file = rotate_decky_logs(&root.0.join("outside"), None, 0);
    assert_eq!(file.unwrap(), 0);
}

#[test]
fn quoted_text_escapes_quotes_and_control_characters() {
    for (text, shown) in [
        ("plain ~", "'plain ~'"),
        ("it's", "\"it's\""),
        ("it's \"so\"", "'it\\'s \"so\"'"),
        ("a\\b\n\r\t", "'a\\\\b\\n\\r\\t'"),
        ("\0\x1f \x7f", "'\\x00\\x1f \\x7f'"),
        ("ż", "'ż'"),
    ] {
        assert_eq!(quoted(text), shown);
    }
}
