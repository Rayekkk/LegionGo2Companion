// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Real guardians and backups, real sockets, locks and SIGKILLs, over a file that plays the EC's two ports. The test
//! program starts itself again as `fan-guardian` and `fan-backup` ([`worker`]). Time is real here: what is tested are
//! the limits between processes.

use std::os::unix::fs::symlink;
use std::sync::Arc;

use dk::{Map, Value, json};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use super::bench::{Bench, CURVE, flat, until};
use crate::core::testing::env;
use crate::fan::client::{Client, Local};
use crate::fan::hw::{fan_unowned, monotonic, sleep};
use crate::fan::policy::{BALANCED, HARD_MAX_C};
use crate::fan::{Hardware, Watchdog};

const NEW_BIOS: (&str, &str) = ("sys/class/dmi/id/bios_version", "RRCN17WW");
const FIRMWARE: &str = "var/lib/legiongo2companion-fan/fan_firmware.json";

fn pid(client: &Client, which: &str) -> Pid {
    Pid::from_raw(client.snapshot()[which].as_i64().unwrap() as i32)
}

fn send(client: &Client, which: &str, signal: Signal) {
    kill(pid(client, which), signal).unwrap();
}

/// Until the guardian reports this.
#[track_caller]
fn reports(client: &Client, seconds: f64, wanted: impl Fn(&Map<String, Value>) -> bool) {
    let seen = until(seconds, || {
        client.pump().unwrap();
        wanted(&client.snapshot())
    });
    assert!(seen, "{:?}", client.snapshot());
}

/// How the session ended, for the plugin.
#[track_caller]
fn ended(client: &Client, seconds: f64) -> (String, String) {
    assert!(until(seconds, || client.pump().is_err()), "still runs");
    client.close().unwrap();
    let state = client.snapshot();
    assert_eq!(state["active"], false);
    assert_eq!(state["automatic"], true);
    let text = |key: &str| state[key].as_str().unwrap().to_owned();
    (text("outcome"), text("error"))
}

/// Start in a thread of its own, as the plugin does.
fn starting(bench: &Bench) -> (Arc<Client>, std::thread::JoinHandle<Result<(), dk::Error>>) {
    let client = Arc::new(bench.client());
    let same = client.clone();
    (client, std::thread::spawn(move || same.start()))
}

// ---- the end of the plugin, the guardian, the backup

#[test]
fn a_killed_plugin_gives_the_fan_back() {
    let bench = Bench::new();
    let mut plugin = bench.program("plugin").spawn().unwrap();
    assert!(until(6.0, || bench.marked("plugin-runs")));
    assert_eq!(bench.override_(), 1800);
    plugin.kill().unwrap();
    plugin.wait().unwrap();
    assert_eq!(bench.released(3.0)["outcome"], "pause");
    bench.no_fault();
}

#[test]
fn a_silent_plugin_loses_nothing() {
    let bench = Bench::new();
    let client = bench.running();
    sleep(3.5); // longer than the backup waits for the guardian
    reports(&client, 1.0, |state| {
        state["sampled_at"].as_f64() > Some(monotonic() - 1.0)
    });
    assert_eq!(client.snapshot()["active"], true);
    assert_eq!(bench.override_(), 1800);
    client.close().unwrap();
}

#[test]
fn a_killed_guardian_is_recovered_by_its_backup() {
    let bench = Bench::new();
    let client = bench.running();
    let backup = pid(&client, "backup_pid");
    let holds_back_sleep = |pid: Pid| bench.marked(&format!("inhibitor-{pid}"));
    assert!(holds_back_sleep(pid(&client, "guardian_pid")) && holds_back_sleep(backup));
    send(&client, "guardian_pid", Signal::SIGKILL);
    assert_eq!(bench.released(2.0)["reason"], "EC owner died");
    assert!(!holds_back_sleep(backup));
    assert_eq!(
        ended(&client, 2.0),
        ("retry".into(), "EC owner died".into())
    );
    let state = client.snapshot();
    assert_eq!(state["override"], 0);
    assert_eq!(state["automatic_reads"], 3);
    let record = bench.json("last-fault.json");
    assert_eq!(record["session"], state["session"]);
    assert_eq!(record["outcome"], "retry");
    assert!(client.configure(true, &CURVE).is_err());
}

#[test]
fn a_killed_backup_ends_the_session() {
    let bench = Bench::new();
    let client = bench.running();
    send(&client, "backup_pid", Signal::SIGKILL);
    let receipt = bench.released(3.0);
    assert_eq!(receipt["reason"], "Independent backup watchdog died.");
    assert_eq!(ended(&client, 1.0).0, "retry");
}

/// Nobody is left to release the fan, so its next session does, whichever of the two died first.
#[test]
fn the_next_session_frees_what_two_killed_processes_left() {
    for order in [
        ["guardian_pid", "backup_pid"],
        ["backup_pid", "guardian_pid"],
    ] {
        let bench = Bench::new();
        let client = bench.running_at(&flat(0, 4800));
        let folder = bench.run(client.snapshot()["session"].as_str().unwrap());
        for process in order {
            bench.send(pid(&client, process), Signal::SIGSTOP).unwrap(); // neither sees the end of the other
        }
        for process in order {
            send(&client, process, Signal::SIGKILL);
        }
        assert!(until(2.0, || fan_unowned(&bench.root())));
        assert_eq!(bench.override_(), 256); // a forced stop, the worst to be left with
        let began = monotonic();
        assert!(client.close().is_err()); // no proof
        assert!(monotonic() - began < 1.0, "nobody is left to wait for");
        assert!(client.gone() && folder.exists());
        let next = bench.started();
        assert_eq!(bench.override_(), 0);
        assert!(!folder.exists());
        next.close().unwrap();
        bench.released(0.5);
    }
}

/// Killed one after the other, the second has time to release.
#[test]
fn the_one_that_lives_longer_releases() {
    for order in [
        ["guardian_pid", "backup_pid"],
        ["backup_pid", "guardian_pid"],
    ] {
        let bench = Bench::new();
        let client = bench.running();
        send(&client, order[0], Signal::SIGKILL);
        assert!(until(1.0, || bench.override_() == 0));
        let _ = bench.send(pid(&client, order[1]), Signal::SIGKILL);
        assert!(bench.freed(1.0));
    }
}

#[test]
fn a_hanging_guardian_is_killed_and_the_selectors_put_back() {
    let bench = Bench::new();
    let client = bench.running();
    bench.mark("hang", "20");
    let receipt = bench.released(7.0);
    assert_eq!(receipt["reason"], "EC owner progress lease expired");
    assert_eq!(ended(&client, 1.0).0, "retry");
    assert_eq!(client.returncode(), Some(-9));
}

/// Wherever the two or three writes of a change are cut, the backup finds its way back.
#[test]
fn a_guardian_killed_between_two_bytes_is_recovered() {
    for (from, position) in [(1800, 1), (1800, 2), (1500, 1), (1500, 2), (1500, 3)] {
        let bench = Bench::new();
        let client = bench.running_at(&flat(from, 4800));
        bench.mark("kill-after-write", &position.to_string());
        // 100 °C: at once to 4800, from 1500 over a value in between
        bench.heat(100, 60);
        bench.released(4.0);
        assert!(until(1.0, || client.gone()));
    }
}

#[test]
fn sigterm_releases_after_the_transaction() {
    let bench = Bench::new();
    let client = bench.running();
    bench.mark("term-after-write", "1");
    let _ = client.configure(true, &flat(4800, 4800));
    let receipt = bench.released(3.0);
    let text = "Stopped by SIGTERM; firmware automatic restored.";
    assert_eq!(receipt["reason"], text);
    assert_eq!(receipt["outcome"], "pause");
    client.close().unwrap();
    assert_eq!(client.returncode(), Some(0));

    let bench = Bench::new();
    let client = bench.running();
    let backup = pid(&client, "backup_pid");
    send(&client, "guardian_pid", Signal::SIGTERM);
    send(&client, "backup_pid", Signal::SIGTERM);
    assert_eq!(bench.released(3.0)["outcome"], "pause");
    assert!(!bench.marked(&format!("inhibitor-{backup}")));
    bench.no_fault();
}

/// Decky deletes the plugin's folder before an update stops the plugin.
#[test]
fn a_deleted_plugin_folder_takes_no_protection_away() {
    let bench = Bench::new();
    bench.mark("own-program", "");
    bench.mark("delete-program", ""); // between the start of the guardian and of its backup
    let client = bench.running();
    assert!(!bench.path("plugin").exists());
    assert_eq!(bench.override_(), 1800);
    send(&client, "guardian_pid", Signal::SIGKILL);
    assert_eq!(bench.released(2.0)["reason"], "EC owner died");
}

// ---- stopping

#[test]
fn a_stop_during_the_start_releases_and_ends() {
    let bench = Bench::new();
    bench.poke_override(1800); // what an earlier session left
    bench.mark("hang", "0.6");
    let (client, start) = starting(&bench);
    assert!(until(3.0, || !bench.marked("hang")));
    let began = monotonic();
    client.withdraw();
    // it may have become ready just before it heard of the stop
    if start.join().unwrap().is_ok() {
        client.close().unwrap();
    }
    assert!(monotonic() - began < 4.0);
    bench.released(1.0);

    assert_eq!(bench.client().close(), Ok(())); // one that never started has nothing to prove
    let stopped = bench.client();
    stopped.withdraw();
    assert!(stopped.start().is_err());
    assert!(stopped.gone());
}

#[test]
fn a_stop_during_the_self_test_releases_and_ends() {
    let bench = Bench::new();
    bench.scratch.write(NEW_BIOS.0, NEW_BIOS.1);
    bench.mark("tach", "100"); // never follows, so the test goes on
    let (client, start) = starting(&bench);
    assert!(until(5.0, || bench.override_() == 3000));
    let began = monotonic();
    client.withdraw();
    let error = start.join().unwrap().unwrap_err();
    assert!(monotonic() - began < 3.0);
    assert_eq!(error.name(), "Pause");
    let text = "Fan check cancelled; firmware automatic restored.";
    assert_eq!(error.message(), text);
    assert_eq!(bench.released(1.0)["outcome"], "pause");
}

#[test]
fn a_guardian_killed_during_the_self_test_is_recovered() {
    let bench = Bench::new();
    bench.scratch.write(NEW_BIOS.0, NEW_BIOS.1);
    bench.mark("tach", "100");
    let (_, start) = starting(&bench);
    assert!(until(5.0, || bench.override_() == 3000));
    let guardian = bench.guardian();
    kill(guardian, Signal::SIGKILL).unwrap();
    assert!(start.join().unwrap().is_err());
    assert_eq!(bench.released(2.0)["reason"], "EC owner died");
    assert!(!bench.path(FIRMWARE).exists());
}

#[test]
fn a_stop_is_quick() {
    let bench = Bench::new();
    let client = bench.running();
    let began = monotonic();
    client.withdraw();
    assert!(until(1.0, || bench.override_() == 0));
    client.close().unwrap();
    assert!(monotonic() - began < 2.5);
    let state = client.snapshot();
    assert_eq!(state["kind"], "closed");
    assert_eq!(state["outcome"], "pause");
    assert_eq!(client.returncode(), Some(0));
    assert_eq!(bench.released(0.5)["outcome"], "pause");
    assert!(!bench.run(state["session"].as_str().unwrap()).exists());
    bench.no_fault();
}

#[test]
fn a_release_is_repeated_until_it_works() {
    let bench = Bench::new();
    let client = bench.running();
    // the backup's whole first round; then it looks for a guardian that is already gone
    bench.mark("release-fails", "8");
    send(&client, "guardian_pid", Signal::SIGKILL);
    bench.released(6.0);
    assert_eq!(bench.content("release-fails").unwrap(), "0");
}

/// /run is full: what cannot be written down never keeps the override.
#[test]
fn a_full_run_folder_never_holds_up_a_release() {
    for killed in [false, true] {
        let bench = Bench::new();
        let client = bench.running();
        let session = bench.run(client.snapshot()["session"].as_str().unwrap());
        // a link to nowhere cannot be opened for writing, and is not there when asked for
        symlink("/nowhere/stop", session.join("stop")).unwrap();
        std::fs::create_dir(session.join("reason.json")).unwrap();
        match killed {
            true => send(&client, "guardian_pid", Signal::SIGKILL),
            false => client.withdraw(),
        }
        let last = bench.run("last.json");
        let _ = std::fs::remove_file(&last);
        let _ = std::fs::create_dir(&last);
        assert!(until(6.0, || bench.override_() == 0));
        assert!(bench.freed(4.0));
    }
}

// ---- what the guardian decides

#[test]
fn a_curve_runs_stops_and_is_turned_off() {
    let bench = Bench::new();
    let client = bench.running();
    let state = client.snapshot();
    assert_eq!(state["target"], 1800);
    assert_eq!(state["override"], 1800);
    assert_eq!(state["active"], true);
    assert_eq!(state["automatic"], false);
    let temperatures = json!({"k10temp": 45.0, "amdgpu": 44.0});
    assert_eq!(state["temperatures"], temperatures);
    // a stop is not the firmware's own control
    client.configure(true, &flat(0, 4800)).unwrap();
    reports(&client, 12.0, |state| state["stop_verified"] == true);
    let state = client.snapshot();
    assert_eq!(state["target"], 0);
    assert_eq!(state["override"], 256);
    // it starts again at once when it gets warm
    bench.heat(99, 60);
    reports(&client, 1.5, |state| state["target"].as_i64() >= Some(1500));
    client.configure(false, &CURVE).unwrap();
    let state = client.snapshot();
    assert_eq!(state["automatic"], true);
    assert_eq!(state["override"], 0);
    assert_eq!(state["stop_verified"], false);
    assert_eq!(bench.override_(), 0);
    bench.heat(45, 44);
    client.configure(true, &CURVE).unwrap();
    assert_eq!(bench.override_(), 1800);
    client.close().unwrap();
    bench.no_fault();
}

#[test]
fn the_hotter_sensor_counts_and_the_ec_may_disagree() {
    let bench = Bench::new();
    bench.heat(45, 85);
    bench.poke(0xC307, &[40]);
    let client = bench.running_at(&BALANCED);
    assert_eq!(client.snapshot()["target"], 4400);
    bench.heat(72, 47);
    reports(&client, 1.5, |state| {
        state["temperatures"]["k10temp"] == 72.0
    });
    let state = client.snapshot();
    assert_eq!(state["active"], true);
    assert_eq!(state["ec_temperature"], 40);
    client.close().unwrap();
    bench.no_fault();
}

#[test]
fn a_hundred_degrees_is_full_speed_whatever_the_curve_says() {
    let bench = Bench::new();
    let client = bench.running_at(&flat(1500, 2000));
    bench.heat(60, HARD_MAX_C as i64);
    assert!(until(1.5, || bench.override_() == 4800));
    reports(&client, 1.5, |state| state["target"] == 4800);
    sleep(1.0); // the guardian and its backup agree on it
    reports(&client, 1.0, |state| {
        state["override"] == 4800 && state["active"] == true
    });
    client.close().unwrap();
}

#[test]
fn the_backup_cools_beside_a_frozen_guardian() {
    let bench = Bench::new();
    let client = bench.running_at(&flat(0, 2000));
    bench
        .send(pid(&client, "guardian_pid"), Signal::SIGSTOP)
        .unwrap();
    bench.heat(100, 60);
    assert!(until(1.5, || bench.override_() == 4800));
    bench.released(6.0);
    assert!(until(1.0, || client.gone()));
    assert_eq!(client.returncode(), Some(-9));
}

#[test]
fn a_fan_that_does_not_turn_is_given_back() {
    for tach in ["0", "800"] {
        let bench = Bench::new();
        bench.mark("tach-grace", "1");
        bench.mark("tach", tach);
        let client = bench.running_at(&flat(1500, 4800));
        let text = "Fan did not reach a stable running speed.";
        assert_eq!(ended(&client, 5.0), ("fault".into(), text.into()));
        assert_eq!(bench.json("last-fault.json")["stage"], "tach");
        bench.released(1.0);
    }
}

#[test]
fn saving_again_and_again_does_not_put_off_the_check_of_a_stop() {
    let bench = Bench::new();
    bench.mark("stop-settle", "1");
    bench.mark("tach", "900");
    let client = bench.running_at(&flat(0, 4800));
    let gave_up = until(3.0, || {
        sleep(0.3);
        client.configure(true, &flat(0, 4800)).is_err()
    });
    assert!(gave_up);
    let text = "Fan stop did not reach zero; firmware automatic restored.";
    assert_eq!(ended(&client, 1.0).1, text);
}

#[test]
fn one_disturbed_read_changes_nothing() {
    let bench = Bench::new();
    let client = bench.running();
    bench.mark("misread-once", "");
    assert!(until(2.0, || !bench.marked("misread-once")));
    sleep(1.2);
    reports(&client, 1.0, |state| {
        state["override"] == 1800 && state["active"] == true
    });
    client.close().unwrap();
    bench.no_fault();
}

#[test]
fn a_firmware_that_takes_the_fan_back_is_worth_another_try() {
    let bench = Bench::new();
    let client = bench.running();
    bench.poke(0xC683, &[3]);
    bench.poke_override(0);
    let text = "Firmware took the fan back (read 0 then 0, expected 1800, power mode 3).";
    assert_eq!(ended(&client, 2.0), ("retry".into(), text.into()));
    assert_eq!(bench.json("last-fault.json")["reason"], text);
    bench.released(1.0);
    bench.running().close().unwrap();
}

#[test]
fn a_foreign_writer_is_a_fault_and_named() {
    let bench = Bench::new();
    let client = bench.running();
    bench.holder(4242, "ryzen_smu_cli", "");
    bench.poke_override(2400);
    let text = "Fan override changed outside its owner (read 2400 then 2400, expected 1800, power mode 0). \
                ryzen_smu_cli (pid 4242) has the fan controller open.";
    assert_eq!(ended(&client, 2.0), ("fault".into(), text.into()));
    bench.released(1.0);
}

#[test]
fn bad_temperatures_are_a_fault_with_their_readings() {
    let bench = Bench::new();
    let client = bench.running();
    bench.poke(0xC307, &[255]);
    let text = "Invalid EC temperature reading.";
    assert_eq!(ended(&client, 2.0), ("fault".into(), text.into()));
    let record = bench.json("last-fault.json");
    assert_eq!(record["outcome"], "fault");
    assert_eq!(record["stage"], "ec_readback");
    assert_eq!(record["sample"]["ec_temperature"], 255);
    assert_eq!(record["sample"]["cpu_temperature"], 45.0);
    assert!(record["sample"]["sensor_started_at"].is_number());

    let bench = Bench::new();
    let client = bench.running();
    bench.heat(106, 60);
    let text = "Invalid APU temperature reading.";
    assert_eq!(ended(&client, 2.0), ("fault".into(), text.into()));
    bench.released(1.0);
}

#[test]
fn an_old_command_ends_the_session() {
    let bench = Bench::new();
    let client = bench.running();
    client.configure(false, &CURVE).unwrap();
    let stale = json!({"op": "configure", "enabled": true, "curve": CURVE, "revision": 1});
    client.channel().unwrap().send(&stale).unwrap();
    let text = "Stale/invalid fan configuration.";
    assert_eq!(ended(&client, 2.0), ("fault".into(), text.into()));
    bench.released(1.0);
}

#[test]
fn a_guardian_that_does_not_answer_in_time_is_a_retry() {
    let bench = Bench::new();
    let client = bench.running();
    bench.mark("hang", "2.5"); // longer than the plugin waits, shorter than the backup does
    let error = client.configure(true, &flat(3000, 4800)).unwrap_err();
    assert_eq!(error.name(), "TimeoutError");
    assert_eq!(client.timeout(), Some(error));
    client.close().unwrap();
    assert_eq!(client.snapshot()["automatic"], true);
    assert_eq!(bench.override_(), 0);
}

// ---- sleep

#[test]
fn the_fan_is_released_before_the_console_sleeps() {
    let bench = Bench::new();
    let client = bench.running();
    bench.mark("prepare-sleep", "");
    let text = "Suspend requested before sleep";
    assert_eq!(ended(&client, 2.0), ("pause".into(), text.into()));
    bench.released(1.0);
    assert!(until(1.0, || bench.inhibitors().is_empty()));
    bench.unmark("prepare-sleep");
    bench.mark("sleep-in-progress", "");
    let error = bench.client().start().unwrap_err();
    assert_eq!(error.name(), "Pause"); // must not cost one of the few retries
    bench.unmark("sleep-in-progress");
    assert!(until(2.0, || fan_unowned(&bench.root())));
    bench.running().close().unwrap();
    bench.no_fault();
}

// ---- the start

#[test]
fn a_second_session_changes_nothing() {
    let bench = Bench::new();
    let first = bench.running();
    let error = bench.client().start().unwrap_err();
    assert_eq!(error.name(), "Retry");
    let text = "Another Fan Control instance still owns EC recovery.";
    assert_eq!(error.message(), text);
    first.pump().unwrap();
    assert_eq!(bench.override_(), 1800);
    first.close().unwrap();
}

#[test]
fn an_owner_of_the_ports_keeps_them() {
    let bench = Bench::new();
    bench.holder(77, "other\u{1b}tool", "");
    bench.poke_override(2000);
    let refused = |text: &str| {
        let client = bench.client();
        let error = client.start().unwrap_err();
        assert_eq!((error.name(), error.message()), ("RuntimeError", text));
        assert!(client.gone());
        let session = client.snapshot()["session"].as_str().unwrap().to_owned();
        assert!(!bench.run(&session).exists());
        assert_eq!(bench.override_(), 2000);
        let seen = Local(bench.host()).read_automatic(&env(&bench.scratch).diag);
        assert_eq!(seen["ownership"]["state"], "foreign_owner");
        assert_eq!(seen["error"], text);
        assert_eq!(seen["valid"], false);
    };
    refused("other?tool (pid 77) is using the fan controller.");
    for own in [
        "python3\0/x/fan_guardian.py\x004\0",
        "/proc/self/exe\0fan-backup\x003\0",
    ] {
        bench.holder(77, "backend", own);
        refused("Another Companion Fan Control session (pid 77) is using the fan controller.");
    }
    std::fs::remove_dir_all(bench.path("proc/77")).unwrap();
    bench
        .scratch
        .write("proc/ioports", "  004e-004f : legion-ec\n");
    refused("Another driver (legion-ec) is using the fan controller.");
    bench.scratch.write("proc/ioports", "");
    let modules = "legion_laptop 1 0 - Live 0x0\ngpd_fan 1 0\n";
    bench.scratch.write("proc/modules", modules);
    refused("Conflicting fan driver gpd_fan, legion_laptop is loaded.");
}

#[test]
fn what_a_killed_session_left_is_released_at_the_start() {
    let bench = Bench::new();
    bench.poke_override(1800);
    let look = || Local(bench.host()).read_automatic(&env(&bench.scratch).diag);
    assert_eq!(look()["ownership"]["state"], "external_override");
    assert_eq!(bench.override_(), 1800); // looking changes nothing
    let client = bench.started();
    let state = client.snapshot();
    assert_eq!(state["override"], 0);
    assert_eq!(state["automatic"], true);
    client.close().unwrap();
    bench.released(0.5);
    let seen = look();
    assert_eq!(seen["ownership"]["state"], "firmware_auto");
    assert_eq!(seen["valid"], true);
    assert_eq!(seen["automatic"], true);
}

/// 2.5.0 forgot that it had begun: what a failed write left stayed, with the fan at a fixed speed.
#[test]
fn a_release_at_the_start_that_fails_is_finished() {
    let bench = Bench::new();
    bench.poke_override(1800);
    bench.mark("release-fails", "3");
    let error = bench.client().start().unwrap_err();
    assert_eq!(error.message(), "Transient EC error");
    let receipt = bench.released(3.0);
    assert_eq!(receipt["reason"], "Transient EC error");
    bench.running().close().unwrap();
}

#[test]
fn a_new_bios_is_tested_once() {
    let bench = Bench::new();
    bench.scratch.write(NEW_BIOS.0, NEW_BIOS.1);
    let client = bench.started();
    let state = client.snapshot();
    assert_eq!(state["override"], 0);
    assert_eq!(state["automatic_reads"], 3);
    client.close().unwrap();
    let known: Value = serde_json::from_str(&bench.scratch.read(FIRMWARE)).unwrap();
    assert_eq!(known, json!({"validated": [["RRCN17WW", "1.16"]]}));
    let mode = |path: &std::path::Path| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    };
    let file = bench.path(FIRMWARE);
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(file.parent().unwrap()), 0o700);
    bench.mark("tach", "0"); // a second test would fail
    assert!(until(2.0, || fan_unowned(&bench.root())));
    bench.running().close().unwrap();
}

#[test]
fn a_new_bios_that_works_otherwise_is_refused() {
    let changed =
        "This BIOS/EC version changed how the fan is controlled; Fan Control stays on automatic.";
    for (marker, content) in [("tach", "800"), ("ignore-target", "")] {
        let bench = Bench::new();
        bench.scratch.write(NEW_BIOS.0, NEW_BIOS.1);
        bench.mark("self-test", "1");
        bench.mark(marker, content);
        let error = bench.client().start().unwrap_err();
        assert_eq!((error.name(), error.message()), ("RuntimeError", changed));
        assert_eq!(bench.released(1.0)["outcome"], "fault");
        assert!(!bench.path(FIRMWARE).exists());
    }
}

#[test]
fn an_unproven_interface_that_looks_wrong_gets_no_write() {
    let unknown = "Unknown fan override on this BIOS/EC version; Fan Control was not started.";
    for (found, temperature, text) in [
        (1800, 45, unknown),
        (3000, 255, "Invalid EC temperature reading."),
    ] {
        let bench = Bench::new();
        bench.poke(0xC301, &[17]);
        bench.poke(0xC307, &[temperature]);
        bench.poke_override(found);
        let client = bench.client();
        let error = client.start().unwrap_err();
        assert_eq!((error.name(), error.message()), ("RuntimeError", text));
        assert!(client.gone());
        assert_eq!(bench.override_(), i64::from(found));
        assert_eq!(bench.json("last-fault.json")["outcome"], "fault");
    }
    // the target of a self-test that was killed is ours
    let bench = Bench::new();
    bench.poke(0xC301, &[17]);
    bench.poke_override(3000);
    bench.started().close().unwrap();
}
