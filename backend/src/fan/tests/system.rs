// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What the fan's processes read of the system, over a folder in the place of `/` and a bus of our own.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Barrier, mpsc};
use std::time::{Duration, Instant};

use dk::{Error, Map, Value, json};
use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};

use super::bench::{Bench, until};
use super::pure::{ModelPorts, cases, model, same};
use crate::core::testing::env;
use crate::fan::backup::independent_hard_max;
use crate::fan::client::{accepted, recovered};
use crate::fan::ec::{Ec, Ports, outcome_of};
use crate::fan::guardian::{check_awake, confirm_change, stop_release};
use crate::fan::hw::{
    Channel, Console, DevPort, Files, Host, Sensors, check_owners, ec_port_claims, fan_unowned,
    foreign_writers, last_session, own_fan, remember_firmware, unproven, validated_firmware,
};
use crate::fan::sleep::{Login, SleepGuard};

const FIRMWARE: &str = "var/lib/legiongo2companion-fan/fan_firmware.json";
const HWMON: &str = "sys/class/hwmon";

#[track_caller]
fn fails<T>(result: Result<T, Error>, name: &str, text: &str) {
    let error = result.err().expect(text);
    assert_eq!((error.name(), error.message()), (name, text));
}

// ---- what the guardian told the plugin

#[test]
fn the_same_reports_are_believed() {
    for case in cases("packets") {
        let known = case["known"].as_str().unwrap();
        same(
            &case,
            accepted(known, case["packet"].clone()).map(|_| json!(true)),
        );
    }
}

#[test]
fn only_the_receipt_of_this_session_proves_a_release() {
    let object = |value: Value| value.as_object().unwrap().clone();
    let lost = "Fan watchdog connection lost; recovery is being checked.";
    let seen = object(json!({"session": "session-a", "error": lost, "rpm": 1800, "active": true}));
    let receipt = json!({"session": "session-a", "monotonic": 10.0, "automatic": true, "active": false,
        "reason": "EC owner died", "outcome": "retry", "state": {"override": 0, "automatic_reads": 3}});
    let known = recovered(&seen, object(receipt.clone()), 9.0, 11.0).unwrap();
    assert_eq!(
        Value::Object(known),
        json!({"session": "session-a", "error": "EC owner died", "rpm": 1800, "active": false, "override": 0,
            "automatic_reads": 3, "kind": "closed", "automatic": true, "target": 0, "stop_verified": false,
            "outcome": "retry"})
    );
    // a reason of the session itself says more
    let mut own = seen.clone();
    own.insert("error".into(), json!("Invalid EC temperature reading."));
    let known = recovered(&own, object(receipt.clone()), 9.0, 11.0).unwrap();
    assert_eq!(known["error"], "Invalid EC temperature reading.");
    for (key, value) in [
        ("/session", json!("session-b")),
        ("/monotonic", json!(8.9)), // before our last command
        ("/monotonic", json!(11.1)),
        ("/automatic", json!(false)),
        ("/active", json!(true)),
        ("/state/override", json!(1800)),
        ("/state/automatic_reads", json!(2)),
        ("/state", json!(null)),
    ] {
        let mut other = receipt.clone();
        *other.pointer_mut(key).unwrap() = value;
        assert_eq!(recovered(&seen, object(other), 9.0, 11.0), None, "{key}");
    }
    assert_eq!(recovered(&seen, Map::new(), 9.0, 11.0), None);
    assert_eq!(recovered(&Map::new(), object(receipt), 9.0, 11.0), None);
}

// ---- the ports and their owners

#[test]
fn a_claimed_port_is_seen_as_before() {
    for case in cases("ioports") {
        let claims = ec_port_claims(case["text"].as_str().unwrap());
        assert_eq!(case["claims"], json!(claims), "{case}");
    }
}

#[test]
fn one_access_is_one_byte_at_its_port() {
    let bench = Bench::new();
    let file = bench.path("port");
    std::fs::write(&file, [0; 0x60]).unwrap();
    let mut port = DevPort::open(&file).unwrap();
    port.write(0x4E, 7).unwrap();
    port.write(0x4F, 9).unwrap();
    assert_eq!(port.read(0x4F), Ok(9));
    let mut expected = [0; 0x60];
    (expected[0x4E], expected[0x4F]) = (7, 9);
    assert_eq!(std::fs::read(&file).unwrap(), expected);
    assert_eq!(outcome_of(&port.read(0x60).unwrap_err()), "retry");
    let mut other = DevPort::open(&file).unwrap();
    assert_eq!((port.try_lock(), other.try_lock()), (Ok(true), Ok(false)));
    port.unlock().unwrap();
    assert_eq!(other.try_lock(), Ok(true));
    symlink(&file, bench.path("link")).unwrap();
    assert!(DevPort::open(&bench.path("link")).is_err());
}

/// The path of the program is gone when Decky has deleted the plugin's folder for an update.
#[test]
fn the_processes_run_this_very_program() {
    let command = Console.program("fan-backup", &["3".into()]);
    assert_eq!(command.get_program(), "/proc/self/exe");
    assert!(command.get_args().eq(["fan-backup", "3"]));
}

/// Nothing is opened before that.
#[test]
fn the_processes_need_what_only_the_plugin_passes_on() {
    for args in [vec![], vec!["x".to_owned()]] {
        assert_eq!(crate::fan::guardian(&args), 2);
        assert_eq!(crate::fan::backup(&args), 2);
    }
}

#[test]
fn everyone_with_the_ports_open_is_found() {
    let bench = Bench::new();
    let root = bench.root();
    std::fs::create_dir(bench.path("proc/300")).unwrap(); // ended while it was looked at
    check_owners(&root).unwrap();
    assert_eq!(foreign_writers(&root), ""); // nobody to name
    bench.holder(301, "one", "");
    bench.holder(302, "two", "");
    let text = foreign_writers(&root);
    let (one, two) = ("one (pid 301)", "two (pid 302)");
    let either = [(one, two), (two, one)];
    let either = either.map(|(a, b)| format!(" {a}, {b} have the fan controller open."));
    assert!(either.contains(&text), "{text}");
    // what cannot be read may be the one that has them
    for pid in [301, 302] {
        std::fs::remove_dir_all(bench.path(&format!("proc/{pid}/fd"))).unwrap();
    }
    check_owners(&root).unwrap();
    bench.scratch.write("proc/301/fd/7", "no link");
    assert!(check_owners(&root).is_err());
    std::fs::remove_dir_all(bench.path("proc/301/fd")).unwrap();
    bench.scratch.write("proc/301/fd", "no folder");
    assert!(check_owners(&root).is_err());
}

/// Nobody is named after a look that took longer than half a second: a process held it up.
#[test]
fn a_look_that_takes_too_long_is_given_up() {
    let bench = Bench::new();
    bench.holder(301, "one", "");
    let line = bench.path("proc/301/cmdline");
    std::fs::remove_file(&line).unwrap();
    nix::unistd::mkfifo(&line, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // open once it is being read, which then waits for the end
            let _held = std::fs::OpenOptions::new().write(true).open(&line).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(600));
        });
        assert_eq!(foreign_writers(&bench.root()), "");
    });
}

/// Programs open and close files all the time: one that is gone when its turn comes stops no session.
#[test]
fn a_file_closed_while_they_are_looked_at_is_no_error() {
    let bench = Bench::new();
    let root = bench.root();
    let folder = bench.path("proc/300/fd");
    std::fs::create_dir_all(&folder).unwrap();
    let all: Vec<_> = (0..300).map(|n| folder.join(n.to_string())).collect();
    for _ in 0..20 {
        for file in &all {
            symlink("socket:[1]", file).unwrap();
        }
        let together = Barrier::new(2);
        let looked = std::thread::scope(|scope| {
            scope.spawn(|| {
                together.wait();
                for file in all.iter().rev() {
                    std::fs::remove_file(file).unwrap();
                }
            });
            together.wait();
            check_owners(&root)
        });
        if let Err(error) = looked {
            assert_eq!(error.name(), "Retry", "{error}"); // too slow a machine
        }
    }
}

#[test]
fn the_owners_lock_is_ours_alone() {
    let bench = Bench::new();
    let root = bench.root();
    let folder = bench.run("");
    assert!(fan_unowned(&root)); // there is no lock yet
    let held = own_fan(&root).unwrap();
    assert!(!fan_unowned(&root));
    let busy = "Another Fan Control instance still owns EC recovery.";
    fails(own_fan(&root), "Retry", busy);
    drop(held);
    let mode = |mode| std::fs::set_permissions(&folder, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o755);
    fails(own_fan(&root), "Fault", "Unsafe fan runtime directory.");
    mode(0o700);
    std::fs::hard_link(bench.run("owner.lock"), bench.path("other")).unwrap();
    fails(own_fan(&root), "Fault", "Unsafe fan ownership file.");
    std::fs::remove_file(bench.run("owner.lock")).unwrap();
    symlink(bench.path("other"), bench.run("owner.lock")).unwrap();
    assert!(own_fan(&root).is_err());
    assert!(!fan_unowned(&root)); // not surely
    std::fs::remove_file(bench.run("owner.lock")).unwrap();
    let private = nix::sys::stat::Mode::S_IRWXU;
    nix::unistd::mkfifo(&bench.run("owner.lock"), private).unwrap();
    fails(own_fan(&root), "Fault", "Unsafe fan ownership file.");
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::create_dir(bench.path("elsewhere")).unwrap();
    symlink(
        bench.path("elsewhere"),
        bench.path("run/legiongo2companion-fan"),
    )
    .unwrap();
    fails(own_fan(&root), "Fault", "Unsafe fan runtime directory.");
}

#[test]
fn something_else_in_the_place_of_the_runtime_folder_is_refused() {
    let bench = Bench::new();
    let (root, run) = (bench.root(), bench.path("run"));
    let folder = run.join("legiongo2companion-fan");
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
    };
    std::fs::write(&folder, "").unwrap();
    mode(&folder, 0o700);
    let text = "Unsafe fan runtime directory.";
    fails(own_fan(&root), "Fault", text);
    std::fs::remove_file(&folder).unwrap();
    if !nix::unistd::geteuid().is_root() {
        mode(&run, 0o500);
        let error = own_fan(&root).unwrap_err();
        mode(&run, 0o700);
        assert_eq!(error.errno(), Some(13)); // why there is none, not that there is none
    }
}

#[test]
#[ignore = "needs root, to give files away"]
fn owners_files_of_someone_else_are_not_trusted() {
    let bench = Bench::new();
    let (root, diag) = (bench.root(), env(&bench.scratch).diag);
    let give = |path: &Path, uid| std::os::unix::fs::chown(path, Some(uid), None).unwrap();
    // a forged record would skip the self-test
    remember_firmware(&root, &diag, &("RRCN17WW".into(), "1.17".into()));
    let file = bench.path(FIRMWARE);
    for path in [&*file, file.parent().unwrap()] {
        assert_eq!(validated_firmware(&root).len(), 2);
        give(path, 1000);
        assert_eq!(validated_firmware(&root).len(), 1);
        give(path, 0);
    }
    drop(own_fan(&root).unwrap());
    for name in ["owner.lock", ""] {
        give(&bench.run(name), 1000);
        assert_eq!(own_fan(&root).unwrap_err().name(), "Fault");
        give(&bench.run(name), 0);
    }
    own_fan(&root).unwrap();
}

#[test]
fn the_backup_sets_full_speed_only_over_the_speed_of_a_running_session() {
    let bench = Bench::new();
    let diag = env(&bench.scratch).diag;
    let _held = own_fan(&bench.root()).unwrap();
    let files = Files::create(&bench.root()).unwrap();
    let model = model(1800);
    let mut ec = Ec::new(Box::new(ModelPorts(model.clone())), &diag, None);
    let mut hard_max = |temperature| independent_hard_max(&mut ec, &files, temperature);
    let speed = || {
        let memory = &model.lock().unwrap().memory;
        u16::from_le_bytes([memory[&0xC6C8], memory[&0xC6C9]])
    };
    files
        .write("owned-target.json", json!({"rpm": 1800}))
        .unwrap();
    hard_max(100.0).unwrap(); // the fan is with the firmware
    files.mark("armed").unwrap();
    hard_max(99.9).unwrap();
    files.mark("stop").unwrap();
    hard_max(100.0).unwrap(); // the release has begun: no target any more, and no fault
    assert_eq!((speed(), files.has("hard-max")), (1800, false));
    files.unmark("stop").unwrap();
    hard_max(100.0).unwrap();
    assert_eq!((speed(), files.has("hard-max")), (4800, true));
    assert_eq!(files.owned_target(), Ok(4800));
    model.lock().unwrap().memory.insert(0xC6C9, 0x09);
    let text = "Fan ownership changed before independent hard maximum.";
    fails(hard_max(100.0), "Fault", text);
    assert_eq!(speed(), 0x09C0);
}

/// What was read first, what is read now, and how it counts when 1800 is expected.
#[test]
fn only_two_zeros_mean_that_the_firmware_took_the_fan_back() {
    let bench = Bench::new();
    let (root, diag) = (bench.root(), env(&bench.scratch).diag);
    for (first, now, name) in [
        (0, 1800, None),
        (2400, 1800, None),
        (0, 0, Some("Retry")),
        (2400, 0, Some("Fault")),
        (0, 2400, Some("Fault")),
    ] {
        let mut ec = Ec::new(Box::new(ModelPorts(model(now))), &diag, None);
        let seen = ec.transaction(|ec| confirm_change(ec, &mut None, first, 1800, &root, &diag));
        match name {
            None => assert_eq!(seen.unwrap().override_, 1800),
            Some(name) => assert_eq!(seen.unwrap_err().name(), name, "{first} {now}"),
        }
    }
    assert!(diag.find("override_misread").is_some());
}

#[test]
fn a_release_that_never_works_says_why_once() {
    let bench = Bench::new();
    let diag = env(&bench.scratch).diag;
    let _held = own_fan(&bench.root()).unwrap();
    let files = Files::create(&bench.root()).unwrap();
    files.mark("armed").unwrap();
    bench.poke_override(1800);
    bench.mark("release-fails", "1000");
    let mut ec = Ec::new(bench.host().ports().unwrap(), &diag, None);
    let released = stop_release(&mut ec, &files, "why", "pause", true);
    let text = "EC recovery is pending: Transient EC error";
    fails(released, "Fault", text);
    assert!(files.has("stop"));
}

#[test]
fn a_marker_is_there_until_it_is_taken_away() {
    let bench = Bench::new();
    let _held = own_fan(&bench.root()).unwrap();
    let files = Files::create(&bench.root()).unwrap();
    files.unmark("armed").unwrap(); // none is fine
    files.mark("armed").unwrap();
    assert!(files.has("armed"));
    files.unmark("armed").unwrap();
    assert!(!files.has("armed"));
    std::fs::create_dir(bench.run(&files.session).join("armed")).unwrap();
    assert!(files.unmark("armed").is_err());
}

#[test]
fn the_first_cause_of_a_fault_stays() {
    let bench = Bench::new();
    let _held = own_fan(&bench.root()).unwrap();
    std::fs::create_dir(bench.run("session-old")).unwrap();
    let files = Files::create(&bench.root()).unwrap();
    assert!(!bench.run("session-old").exists());
    let sample = json!({"rpm": 1800, "name": "k10temp", "nested": {"a": 1}, "flag": true});
    let sample = sample.as_object().unwrap().clone();
    files.record_fault(&"x".repeat(2000), "tach", "fault", sample);
    files.record_fault("later", "release", "retry", Map::new());
    let record = bench.json("last-fault.json");
    assert_eq!(record["reason"], "x".repeat(512));
    assert_eq!(record["sample"], json!({"rpm": 1800, "name": "k10temp"}));
    let info = std::fs::metadata(bench.run("last-fault.json")).unwrap();
    assert_eq!(info.permissions().mode() & 0o777, 0o600);
    let next = Files::create(&bench.root()).unwrap();
    next.record_fault("another session", "tach", "fault", Map::new());
    let record = bench.json("last-fault.json");
    assert_eq!(record["reason"], "another session");
    // a file of 8 KiB is none of ours
    for (size, reason) in [(8191, "another session"), (8192, "new")] {
        let text = std::fs::read_to_string(bench.run("last-fault.json")).unwrap();
        std::fs::write(bench.run("last-fault.json"), format!("{text:size$}")).unwrap();
        next.record_fault("new", "tach", "fault", Map::new());
        assert_eq!(bench.json("last-fault.json")["reason"], reason);
    }
    assert!(last_session(&bench.root()).is_empty());
    std::fs::write(bench.run("last.json"), "[]").unwrap();
    assert!(last_session(&bench.root()).is_empty());
}

/// The folder of a session can outlive it. Only the receipt of its own end says that the fan is back.
#[test]
fn a_session_owes_a_release_until_its_own_receipt() {
    let bench = Bench::new();
    let _held = own_fan(&bench.root()).unwrap();
    let files = Files::create(&bench.root()).unwrap();
    assert!(!unproven(&bench.root()), "it never had the fan");
    files.mark("armed").unwrap();
    assert!(unproven(&bench.root()));
    let own = files.session.as_str();
    for (receipt, owes) in [
        (
            json!({"session": own, "automatic": true, "outcome": "retry"}),
            false,
        ),
        (
            json!({"session": own, "automatic": false, "outcome": "fault"}),
            true,
        ),
        (json!({"session": own, "automatic": true}), true),
        (
            json!({"session": "session-other", "automatic": true, "outcome": "retry"}),
            true,
        ),
    ] {
        std::fs::write(bench.run("last.json"), receipt.to_string()).unwrap();
        assert_eq!(unproven(&bench.root()), owes, "{receipt}");
    }
}

#[test]
fn only_our_own_file_skips_the_self_test() {
    let bench = Bench::new();
    let (root, diag) = (bench.root(), env(&bench.scratch).diag);
    let pair = |bios: &str, ec: &str| (bios.to_owned(), ec.to_owned());
    let (shipped, new) = (pair("RRCN16WW", "1.16"), pair("RRCN17WW", "1.17"));
    let known = || validated_firmware(&root).into_iter().collect::<Vec<_>>();
    assert_eq!(known(), std::slice::from_ref(&shipped));
    remember_firmware(&root, &diag, &new);
    assert_eq!(known(), [shipped.clone(), new.clone()]);
    let file = bench.path(FIRMWARE);
    let good = std::fs::read(&file).unwrap();
    for bad in [
        &b"{"[..],
        b"",
        b"[]",
        br#"{"validated": 1}"#,
        br#"{"validated": [["RRCN17WW"], ["a", 1], 5]}"#,
        &[b' '; 9000],
    ] {
        std::fs::write(&file, bad).unwrap();
        assert_eq!(known(), std::slice::from_ref(&shipped));
    }
    // valid, but with more behind it than a file of ours can have
    let text = String::from_utf8(good.clone()).unwrap();
    for (size, pairs) in [(8192, 2), (8193, 1)] {
        std::fs::write(&file, format!("{text:size$}")).unwrap();
        assert_eq!(known().len(), pairs);
    }
    let folder = file.parent().unwrap();
    let mode = |mode| std::fs::set_permissions(folder, PermissionsExt::from_mode(mode)).unwrap();
    std::fs::write(&file, &good).unwrap();
    mode(0o770);
    assert_eq!(known(), std::slice::from_ref(&shipped));
    remember_firmware(&root, &diag, &pair("RRCN18WW", "1.18")); // is logged, and the session goes on
    assert!(diag.find("firmware_record_failed").is_some());
    mode(0o700);
    assert_eq!(known().len(), 2);
    std::fs::rename(&file, bench.path("other")).unwrap();
    symlink(bench.path("other"), &file).unwrap();
    assert_eq!(known(), [shipped]);
}

#[test]
fn a_sleep_shows_as_a_gap_between_two_clocks() {
    let mut before = None;
    check_awake(&mut before).unwrap();
    *before.as_mut().unwrap() += 0.5; // no more than the clocks may differ
    check_awake(&mut before).unwrap();
    *before.as_mut().unwrap() -= 1.0;
    let text = "Suspend/resume detected; firmware automatic restored.";
    fails(check_awake(&mut before), "Pause", text);
    // it is the difference between them, 0 on a console that has never slept
    let clock = |id| std::time::Duration::from(nix::time::clock_gettime(id).unwrap());
    let boot = clock(nix::time::ClockId::CLOCK_BOOTTIME);
    let apart = (boot - clock(nix::time::ClockId::CLOCK_MONOTONIC).min(boot)).as_secs_f64();
    let seen = (0..20).any(|_| {
        let mut gap = None;
        check_awake(&mut gap).unwrap();
        (gap.unwrap() - apart).abs() < 0.25 // unless this program had to wait between the two
    });
    assert!(seen);
}

/// Only a sleep during the session counts.
#[test]
fn a_console_that_slept_before_is_awake() {
    // a time namespace whose clocks are as far apart as after a sleep
    let slept = |program: &Path, args: &[&str]| {
        let mut command = Command::new("unshare");
        command.args(["--user", "--map-root-user", "--time", "--boottime", "1000"]);
        command.arg(program).args(args).output()
    };
    if !slept(Path::new("true"), &[]).is_ok_and(|done| done.status.success()) {
        eprintln!("skipped: no time namespaces here");
        return;
    }
    let test = "fan::tests::system::awake_after_a_sleep";
    let program = std::env::current_exe().unwrap();
    let done = slept(&program, &["--exact", test, "--ignored"]).unwrap();
    let text = String::from_utf8_lossy(&done.stdout);
    assert!(done.status.success() && text.contains("1 passed"), "{text}");
}

#[test]
#[ignore = "started by the test above"]
fn awake_after_a_sleep() {
    let mut before = None;
    check_awake(&mut before).unwrap();
    assert!(before > Some(900.0), "{before:?}");
    check_awake(&mut before).unwrap();
}

// ---- the sensors

#[test]
fn both_sensors_and_their_limits() {
    let bench = Bench::new();
    let root = bench.root();
    let mut sensors = Sensors::open(&root).unwrap();
    bench.heat(10, 105);
    let read = sensors.read().unwrap();
    assert_eq!(read.highest(), 105.0);
    assert_eq!(read.to_json(), json!({"k10temp": 10.0, "amdgpu": 105.0}));
    for (cpu, gpu) in [(9, 50), (50, 106), (106, 50)] {
        bench.heat(cpu, gpu);
        let text = "Invalid APU temperature reading.";
        fails(sensors.read(), "Fault", text);
        assert_eq!(sensors.last["code"], "sensor_range");
    }
    bench
        .scratch
        .write(&format!("{HWMON}/hwmon1/temp1_input"), "x\n");
    assert_eq!(outcome_of(&sensors.read().err().unwrap()), "fault");
    assert_eq!(sensors.last["sensor_name"], "k10temp"); // still 106 °C
    std::fs::remove_dir_all(bench.path(&format!("{HWMON}/hwmon0"))).unwrap();
    let text = "Both independent APU sensors are required.";
    fails(Sensors::open(&root), "Retry", text);
}

/// 2.5.0 turned the fan off for good when an external graphics card was connected or unplugged.
#[test]
fn an_external_card_is_not_the_apu() {
    let bench = Bench::new();
    let root = bench.root();
    bench.heat(45, 44);
    let card = |hwmon: u32, label: &str, temperature: u32| {
        let folder = format!("{HWMON}/hwmon{hwmon}");
        bench.scratch.write(&format!("{folder}/name"), "amdgpu\n");
        bench
            .scratch
            .write(&format!("{folder}/in0_label"), "vddgfx\n");
        let temperature = format!("{temperature}000\n");
        bench
            .scratch
            .write(&format!("{folder}/temp1_input"), &temperature);
        if !label.is_empty() {
            bench.scratch.write(&format!("{folder}/in1_label"), label);
        }
    };
    // the only one is taken as it is
    assert_eq!(
        Sensors::open(&root).unwrap().read().unwrap().highest(),
        45.0
    );
    card(7, "", 90);
    let ambiguous = "Ambiguous APU temperature sensors.";
    fails(Sensors::open(&root), "Fault", ambiguous); // neither shows an APU's rail
    let label = format!("{HWMON}/hwmon1/in1_label");
    bench.scratch.write(&label, "vddnb\n");
    let mut sensors = Sensors::open(&root).unwrap();
    assert_eq!(sensors.read().unwrap().to_json()["amdgpu"], 44.0);
    card(8, "vddnb\n", 50);
    fails(Sensors::open(&root), "Fault", ambiguous);
}

#[test]
fn a_device_unplugged_while_they_are_listed_is_worth_another_try() {
    let bench = Bench::new();
    // its folder is listed, its files are gone already
    std::fs::create_dir(bench.path(&format!("{HWMON}/hwmon9"))).unwrap();
    let error = Sensors::open(&bench.root()).err().unwrap();
    assert_eq!(error.name(), "Retry", "{error}");
}

#[test]
fn packets_never_wait_for_the_other_side() {
    let (ours, theirs) = Channel::pair().unwrap();
    assert!(!ours.readable(0.0).unwrap());
    theirs.send(&json!({"a": 1})).unwrap();
    theirs.send(&json!({"b": 2})).unwrap();
    assert_eq!(ours.receive().unwrap().unwrap(), b"{\"a\":1}");
    let full = (0..100_000).find_map(|_| theirs.send(&json!("x".repeat(4000))).err());
    assert_eq!(full.unwrap().errno(), Some(11));
    ours.receive().unwrap();
    theirs.finish().unwrap();
    while ours.receive().unwrap().is_some() {}
    assert!(ours.readable(0.0).unwrap());
}

// ---- sleep

/// A string on the bus.
fn text(data: &mut Vec<u8>, text: &str) {
    data.resize(data.len().next_multiple_of(4), 0);
    data.extend((text.len() as u32).to_le_bytes());
    data.extend(text.as_bytes());
    data.push(0);
}

fn message(kind: u8, fields: &[(u8, &str)], reply_to: u32, files: u32, body: &[u8]) -> Vec<u8> {
    let mut head = vec![];
    for (code, value) in fields {
        head.resize(head.len().next_multiple_of(8), 0);
        match code {
            8 => {
                head.extend([8, 1, b'g', 0, value.len() as u8]);
                head.extend(value.as_bytes());
                head.push(0);
            }
            _ => {
                head.extend([*code, 1, b's', 0]);
                text(&mut head, value);
            }
        }
    }
    for (code, value) in [(5, reply_to), (9, files)] {
        if value > 0 {
            head.resize(head.len().next_multiple_of(8), 0);
            head.extend([code, 1, b'u', 0]);
            head.extend(value.to_le_bytes());
        }
    }
    let mut data = vec![b'l', kind, 0, 1];
    for number in [body.len() as u32, 1, head.len() as u32] {
        data.extend(number.to_le_bytes());
    }
    data.extend(head);
    data.resize(data.len().next_multiple_of(8), 0);
    data.extend(body);
    data
}

const LOGIN1: &str = "org.freedesktop.login1";

fn sleep_signal(sender: &str, preparing: bool) -> Vec<u8> {
    let interface = "org.freedesktop.login1.Manager";
    let member = "PrepareForSleep";
    let fields = [(2, interface), (3, member), (7, sender), (8, "b")];
    message(4, &fields, 0, 0, &u32::from(preparing).to_le_bytes())
}

fn owner_changed(name: &str) -> Vec<u8> {
    let mut body = vec![];
    for value in [name, ":1.5", ""] {
        text(&mut body, value);
    }
    let interface = "org.freedesktop.DBus";
    let fields = [
        (2, interface),
        (3, "NameOwnerChanged"),
        (7, interface),
        (8, "sss"),
    ];
    message(4, &fields, 0, 0, &body)
}

/// What the bus does differently from a console that is awake.
#[derive(Clone, Copy, PartialEq)]
enum Odd {
    Nothing,
    Preparing,
    SleepBetween,
    Refuses(&'static str, &'static str),
    NoOwner,
    NoFile,
    NoAnswer(&'static str),
    Hangup,
    NoAuth,
}

/// A bus with login1 on it, its connection, what it was asked, and the other end of the inhibitor.
struct FakeBus {
    bench: Bench,
    asked: mpsc::Receiver<(&'static str, Vec<u8>)>,
    stream: mpsc::Receiver<UnixStream>,
    inhibitor: UnixStream,
}

impl FakeBus {
    fn new(odd: Odd) -> Self {
        let bench = Bench::new();
        let listener = UnixListener::bind(bench.path("bus")).unwrap();
        let (inhibitor, given) = UnixStream::pair().unwrap();
        let (asked, asks) = mpsc::channel();
        let (streams, stream) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut bus, _) = listener.accept().unwrap();
            let _ = streams.send(bus.try_clone().unwrap());
            let _ = serve(&mut bus, odd, &asked, given);
        });
        Self {
            bench,
            asked: asks,
            stream,
            inhibitor,
        }
    }

    fn open(&self) -> Result<Login, Error> {
        Login::open(&self.bench.path("bus"))
    }
}

fn line(bus: &mut UnixStream) -> std::io::Result<String> {
    let mut line = vec![];
    while !line.ends_with(b"\r\n") {
        let mut byte = [0];
        bus.read_exact(&mut byte)?;
        line.extend(byte);
    }
    Ok(String::from_utf8(line).unwrap())
}

fn serve(
    bus: &mut UnixStream,
    odd: Odd,
    asked: &mpsc::Sender<(&'static str, Vec<u8>)>,
    inhibitor: UnixStream,
) -> std::io::Result<()> {
    let uid = nix::unistd::geteuid().to_string();
    let uid: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
    assert_eq!(line(bus)?, format!("\0AUTH EXTERNAL {uid}\r\n"));
    if odd == Odd::NoAuth {
        return bus.write_all(b"REJECTED EXTERNAL\r\n");
    }
    bus.write_all(b"OK 0123456789abcdef\r\n")?;
    assert_eq!(line(bus)?, "NEGOTIATE_UNIX_FD\r\n");
    bus.write_all(b"AGREE_UNIX_FD\r\n")?;
    assert_eq!(line(bus)?, "BEGIN\r\n");
    let mut inhibitor = Some(inhibitor);
    loop {
        let mut data = vec![0; 16];
        bus.read_exact(&mut data)?;
        let number = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        let (body, serial, fields) = (number(4), number(8), number(12));
        let more = (fields as usize).next_multiple_of(8) + body as usize;
        data.resize(16 + more, 0);
        bus.read_exact(&mut data[16..])?;
        let is = |member: &&&str| {
            let mut field = vec![3, 1, b's', 0];
            text(&mut field, member);
            data.windows(field.len()).any(|part| part == field)
        };
        let members = ["Hello", "AddMatch", "GetNameOwner", "Inhibit", "Get"];
        let member = *members.iter().find(is).unwrap();
        asked.send((member, data)).unwrap();
        let reply = |signature: &str, body: &[u8]| {
            message(2, &[(7, ":1.5"), (8, signature)], serial, 0, body)
        };
        let mut words = vec![];
        match odd {
            Odd::Refuses(what, name) if what == member => {
                text(&mut words, "no");
                let fields = [(4, name), (7, ":1.5"), (8, "s")];
                bus.write_all(&message(3, &fields, serial, 0, &words))?;
                continue;
            }
            Odd::NoAnswer(what) if what == member => continue,
            Odd::Hangup if member == "Inhibit" => return bus.shutdown(std::net::Shutdown::Both),
            _ => {}
        }
        match member {
            "Hello" => {
                text(&mut words, ":1.99");
                bus.write_all(&reply("s", &words))?;
                bus.write_all(&owner_changed(":1.99"))?; // a signal for someone else
            }
            "GetNameOwner" => {
                let mut late = vec![];
                text(&mut late, ":1.6");
                let fields = [(7, ":1.6"), (8, "s")];
                bus.write_all(&message(2, &fields, serial + 100, 0, &late))?; // answers another call
                let error = [(4, "org.example.Error"), (7, ":1.5"), (8, "s")];
                bus.write_all(&message(3, &error, serial + 100, 0, &late))?; // and so does this
                text(&mut words, if odd == Odd::NoOwner { "" } else { ":1.5" });
                bus.write_all(&reply("s", &words))?;
            }
            "Inhibit" if odd == Odd::NoFile => bus.write_all(&reply("h", &[0; 4]))?,
            "Inhibit" => {
                if odd == Odd::SleepBetween {
                    bus.write_all(&sleep_signal(":1.5", true))?;
                }
                let data = message(2, &[(7, ":1.5"), (8, "h")], serial, 1, &[0; 4]);
                let given = inhibitor.take().unwrap();
                let (parts, files) = ([std::io::IoSlice::new(&data)], [given.as_raw_fd()]);
                let rights = [ControlMessage::ScmRights(&files)];
                let flags = MsgFlags::empty();
                let sent = sendmsg::<()>(bus.as_raw_fd(), &parts, &rights, flags, None)?;
                assert_eq!(sent, data.len());
            }
            "Get" => {
                let preparing = u8::from(odd == Odd::Preparing);
                let value = [1, b'b', 0, 0, preparing, 0, 0, 0];
                bus.write_all(&reply("v", &value))?;
            }
            _ => bus.write_all(&reply("", &[]))?,
        }
    }
}

fn held(inhibitor: &UnixStream) -> bool {
    inhibitor.set_nonblocking(true).unwrap();
    let mut inhibitor = inhibitor;
    matches!(inhibitor.read(&mut [0]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

#[test]
fn the_inhibitor_is_held_as_long_as_the_session() {
    let bus = FakeBus::new(Odd::Nothing);
    let mut login = bus.open().unwrap();
    let asked: Vec<_> = bus.asked.try_iter().collect();
    let members: Vec<_> = asked.iter().map(|(member, _)| *member).collect();
    // the signals first: no sleep can begin unseen between two of them
    let order = [
        "Hello",
        "AddMatch",
        "AddMatch",
        "GetNameOwner",
        "Inhibit",
        "Get",
    ];
    assert_eq!(members, order);
    // each call has a number of its own, never 0
    let serials = asked.iter().map(|(_, data)| data[8..12].to_vec());
    assert!(serials.eq((1..=6u32).map(|n| n.to_le_bytes().to_vec())));
    let mut arguments = vec![];
    let why = "Release custom fan override before sleep";
    for argument in ["sleep", "LegionGo2Companion", why, "delay"] {
        text(&mut arguments, argument);
    }
    assert!(asked[4].1.ends_with(&arguments));
    // the guardian looks in every round: a quiet bus is not waited for
    let began = Instant::now();
    for _ in 0..20 {
        login.check().unwrap();
    }
    assert!(began.elapsed() < Duration::from_secs(10));
    assert!(held(&bus.inhibitor));
    drop(login);
    // a program that another test starts right now has the descriptor too, until its exec
    let until = Instant::now() + Duration::from_secs(5);
    while held(&bus.inhibitor) {
        assert!(Instant::now() < until, "the inhibitor is still held");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_session_never_starts_into_a_sleep() {
    let preparing = "Sleep is preparing; fan control remains off.";
    let requested = "Suspend requested; firmware automatic restored before sleep.";
    let refused = "org.freedesktop.login1.OperationInProgress";
    for (odd, text) in [
        (Odd::Preparing, preparing),
        (Odd::SleepBetween, requested),
        (Odd::Refuses("Inhibit", refused), preparing),
    ] {
        let bus = FakeBus::new(odd);
        fails(bus.open(), "Pause", text);
        assert!(until(1.0, || !held(&bus.inhibitor)));
    }
}

#[test]
fn no_protection_no_fan() {
    let outcome = |odd| outcome_of(&FakeBus::new(odd).open().err().unwrap()).to_owned();
    assert_eq!(outcome(Odd::NoOwner), "fault");
    assert_eq!(outcome(Odd::NoFile), "fault");
    assert_eq!(outcome(Odd::Hangup), "pause"); // the bus went away
    assert_eq!(outcome(Odd::NoAnswer("Inhibit")), "retry");
    assert_eq!(outcome(Odd::NoAnswer("Hello")), "retry");
    let denied = "org.freedesktop.DBus.Error.AccessDenied";
    for odd in [Odd::NoAuth, Odd::Refuses("Inhibit", denied)] {
        let error = FakeBus::new(odd).open().err().unwrap();
        assert_eq!(outcome_of(&error), "fault", "{error}");
    }
    assert!(Login::open(Path::new("/nowhere/bus")).is_err());
}

#[test]
fn a_refusal_of_the_bus_keeps_its_cause() {
    for (name, errno, outcome) in [
        ("org.freedesktop.DBus.Error.AccessDenied", 13, "fault"),
        ("org.freedesktop.DBus.Error.ServiceUnknown", 113, "fault"),
        ("org.freedesktop.DBus.Error.NameHasNoOwner", 6, "fault"),
        ("org.freedesktop.DBus.Error.NoReply", 110, "retry"),
        ("org.freedesktop.DBus.Error.Timeout", 110, "retry"),
        ("org.freedesktop.DBus.Error.Failed", 5, "fault"),
    ] {
        let bus = FakeBus::new(Odd::Refuses("Inhibit", name));
        let error = bus.open().err().unwrap();
        assert_eq!((error.errno(), outcome_of(&error)), (Some(errno), outcome));
        let text = ": Fan suspend protection is unavailable.";
        assert!(error.message().ends_with(text), "{error}");
    }
}

#[test]
fn every_sign_of_a_sleep_ends_the_session() {
    let check = |signals: &[Vec<u8>]| {
        let bus = FakeBus::new(Odd::Nothing);
        let mut login = bus.open().unwrap();
        let mut stream = bus.stream.recv().unwrap();
        for signal in signals {
            stream.write_all(signal).unwrap();
        }
        login.check()
    };
    let awake = sleep_signal(":1.5", false);
    check(&[]).unwrap();
    check(&[awake.clone(), owner_changed("org.example")]).unwrap();
    let requested = "Suspend requested; firmware automatic restored before sleep.";
    fails(
        check(&[awake.clone(), sleep_signal(":1.5", true)]),
        "Pause",
        requested,
    );
    let restarted = "login1 restarted; fan sleep protection must be renewed.";
    fails(check(&[owner_changed(LOGIN1)]), "Pause", restarted);
    let foreign = "Unexpected sleep signal owner; fan control withdrawn.";
    fails(check(&[sleep_signal(":1.6", true)]), "Fault", foreign);
    let flood = "Fan sleep event queue exceeded its bounded budget.";
    fails(check(&vec![awake; 40]), "Fault", flood);
    // the bus goes away
    let bus = FakeBus::new(Odd::Nothing);
    let mut login = bus.open().unwrap();
    let stream = bus.stream.recv().unwrap();
    stream.shutdown(std::net::Shutdown::Both).unwrap();
    assert_eq!(outcome_of(&login.check().unwrap_err()), "pause");
}
