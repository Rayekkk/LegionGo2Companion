// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Real guardians and backups, real sockets, locks and SIGKILLs, over a file that plays the EC's two ports. The test
//! program starts itself again as `fan-guardian` and `fan-backup` ([`worker`]). Time is real here: what is tested are
//! the limits between processes.

use std::os::unix::fs::symlink;
use std::process::Command;
use std::sync::Arc;

use dk::{Error, Map, Value, json};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use super::bench::{Bench, CURVE, flat, stat, until};
use crate::core::testing::{env, op, run};
use crate::core::work::Kind;
use crate::core::{Env, Module, Name, Root};
use crate::fan::client::{Client, Local};
use crate::fan::ec::{Ports, TIMED_OUT, fault};
use crate::fan::hw::{Channel, Host, Times, fan_unowned, monotonic, sleep};
use crate::fan::policy::{BALANCED, Curve, HARD_MAX_C, Settings};
use crate::fan::{Fan, Hardware, Watchdog};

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
    let backup = pid(&client, "backup_pid");
    let worked = || {
        let stat = stat(backup.as_raw()).unwrap();
        stat[11].parse::<u32>().unwrap() + stat[12].parse::<u32>().unwrap()
    };
    let before = worked();
    sleep(3.5); // longer than the backup waits for the guardian
    // hundredths of a second of the processor: it sleeps between its looks
    assert!(worked() - before < 35, "{}", worked() - before);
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

/// A session whose two processes are killed without a release.
fn killed_together(bench: &Bench, order: [&str; 2]) -> Client {
    let client = bench.started();
    // a receipt from before the fan is taken, which proves nothing afterwards
    assert!(until(2.0, || bench.json("last.json")["automatic"] == true));
    client.configure(true, &flat(0, 4800)).unwrap();
    killed(bench, &client, order);
    assert_eq!(bench.override_(), 256); // a forced stop, the worst to be left with
    client
}

fn killed(bench: &Bench, client: &Client, order: [&str; 2]) {
    for process in order {
        bench.send(pid(client, process), Signal::SIGSTOP).unwrap(); // neither sees the end of the other
    }
    for process in order {
        send(client, process, Signal::SIGKILL);
    }
    assert!(until(2.0, || fan_unowned(&bench.root())));
}

/// The graphics driver is not there yet, or the console is too hot: it needs its fan all the more.
const NO_TEMPERATURE: [fn(&Bench); 2] = [
    |bench| bench.scratch.write("sys/class/hwmon/hwmon1/name", "late\n"),
    |bench| bench.heat(106, 44),
];

#[test]
fn the_next_session_frees_the_fan_also_without_a_temperature() {
    let errors = [
        ("Retry", "Both independent APU sensors are required."),
        ("Fault", "Invalid APU temperature reading."),
    ];
    for (break_it, expected) in NO_TEMPERATURE.into_iter().zip(errors) {
        let bench = Bench::new();
        killed_together(&bench, ["guardian_pid", "backup_pid"]);
        break_it(&bench);
        let client = bench.client();
        let error = client.start().unwrap_err();
        assert_eq!((error.name(), error.message()), expected);
        assert_eq!(client.snapshot()["automatic"], true);
        bench.released(0.5);
    }
}

/// The plugin starts with the fan off, or is removed: nobody else would give the fan back.
#[test]
fn a_leftover_is_released_also_without_a_temperature() {
    for break_it in NO_TEMPERATURE {
        for removed in [false, true] {
            let bench = Bench::new();
            killed_together(&bench, ["guardian_pid", "backup_pid"]);
            break_it(&bench);
            let env = env(&bench.scratch);
            let fan = Fan::with(Arc::new(Local(bench.host())));
            run(async {
                match removed {
                    true => fan.uninstall(op(&env, Name::Fan, Kind::Cleanup).0).await,
                    false => fan.start(op(&env, Name::Fan, Kind::Start).0).await,
                }
                .unwrap();
                let ask = op(&env, Name::Fan, Kind::Work).0;
                let state = fan.call(ask, "fan_get_state", vec![]).await.unwrap();
                assert_eq!(state["error"], "");
            });
            bench.released(0.5);
            assert!(env.diag.find("orphan_release_failed").is_none());
        }
    }
}

/// Another tool gave the fan back: the record of our killed session ends with the look that saw it.
#[test]
fn what_was_seen_with_the_firmware_is_owed_no_more() {
    let bench = Bench::new();
    killed_together(&bench, ["guardian_pid", "backup_pid"]);
    let tool = || bench.holder(4_000_000, "othertool\n", "othertool\0");
    tool();
    let (env, fan) = module(&bench, false);
    run(async {
        fan.start(op(&env, Name::Fan, Kind::Start).0).await.unwrap();
        bench.poke_override(0);
        std::fs::remove_dir_all(bench.path("proc/4000000")).unwrap();
        wait(60).await;
        tool();
        let off = op(&env, Name::Fan, Kind::Cleanup).0;
        fan.withdraw(off).await.unwrap();
    });
}

/// An override that a crash of the console left has no record: a last look that fails is told, and asked again.
#[test]
fn a_module_that_could_not_look_at_the_fan_is_not_off() {
    let bench = Bench::new();
    bench.poke_override(256);
    let ports = bench.lock_ports();
    let (env, fan) = module(&bench, false);
    let off = || fan.withdraw(op(&env, Name::Fan, Kind::Cleanup).0);
    run(async {
        fan.start(op(&env, Name::Fan, Kind::Start).0).await.unwrap();
        off().await.unwrap_err();
        drop(ports);
        off().await.unwrap();
        assert_eq!(bench.override_(), 0);
    });
    // a sensor that is missing for good hides nothing
    for break_it in NO_TEMPERATURE {
        let bench = Bench::new();
        break_it(&bench);
        let (env, fan) = module(&bench, false);
        run(async {
            fan.start(op(&env, Name::Fan, Kind::Start).0).await.unwrap();
            let off = op(&env, Name::Fan, Kind::Cleanup).0;
            fan.withdraw(off).await.unwrap();
        });
    }
}

/// An EC that can never be read: no port file, or a tach that cannot be.
const NO_LOOK: [fn(&Bench); 2] = [
    |bench| std::fs::remove_file(bench.path("ec")).unwrap(),
    |bench| bench.poke(0xC6C0, &[0xFF, 0xFF]),
];

#[test]
fn a_fan_that_can_never_be_looked_at_is_told_once() {
    for (case, break_it) in NO_LOOK.into_iter().enumerate() {
        let bench = Bench::new();
        break_it(&bench);
        let (env, fan) = module(&bench, false);
        let off = || fan.withdraw(op(&env, Name::Fan, Kind::Cleanup).0);
        run(async {
            fan.start(op(&env, Name::Fan, Kind::Start).0).await.unwrap();
            let told = off().await.unwrap_err();
            assert!(told.message().contains("Retry the cleanup"), "{told:?}");
            assert!(env.diag.find("release_unconfirmed").is_none(), "{case}");
            off().await.unwrap_or_else(|e| panic!("{case}: {e:?}"));
            assert!(env.diag.find("release_unconfirmed").is_some(), "{case}");
        });
    }
}

/// What a killed session left is ours to release, by its record and then by what the module remembers.
#[test]
fn a_release_that_is_owed_is_told_every_time_without_a_look() {
    for (case, break_it) in NO_LOOK.into_iter().enumerate() {
        let bench = Bench::new();
        killed_together(&bench, ["guardian_pid", "backup_pid"]);
        break_it(&bench);
        let (env, fan) = module(&bench, false);
        let off = || fan.withdraw(op(&env, Name::Fan, Kind::Cleanup).0);
        run(async {
            for _ in 0..3 {
                assert!(off().await.is_err(), "{case}: with the record");
            }
            std::fs::remove_dir_all(bench.path("run/legiongo2companion-fan")).unwrap();
            for _ in 0..3 {
                assert!(off().await.is_err(), "{case}: without it");
            }
        });
        assert!(env.diag.find("release_unconfirmed").is_none(), "{case}");
    }
}

/// A look that works in between releases what it finds, and the next one that fails is told again.
#[test]
fn a_look_that_works_again_releases_and_starts_over() {
    let bench = Bench::new();
    bench.poke_override(256);
    let (env, fan) = module(&bench, false);
    let off = || fan.withdraw(op(&env, Name::Fan, Kind::Cleanup).0);
    run(async {
        let ports = bench.lock_ports();
        off().await.unwrap_err();
        drop(ports);
        off().await.unwrap();
        assert_eq!(bench.override_(), 0);
        let _ports = bench.lock_ports();
        off().await.unwrap_err();
    });
}

/// Whoever holds the ports too long for a look: that says nothing about the fan, and our record says it is ours.
#[test]
fn a_leftover_is_released_also_when_the_look_at_it_failed() {
    for removed in [false, true] {
        let bench = Bench::new();
        killed_together(&bench, ["guardian_pid", "backup_pid"]);
        let env = env(&bench.scratch);
        let fan = Fan::with(Arc::new(Local(bench.host())));
        bench.hold_ports_until_a_session();
        run(async {
            match removed {
                true => fan.uninstall(op(&env, Name::Fan, Kind::Cleanup).0).await,
                false => fan.start(op(&env, Name::Fan, Kind::Start).0).await,
            }
            .unwrap();
        });
        bench.released(0.5);
    }
}

/// The EC refuses the release for longer than one session tries it.
#[test]
fn a_release_the_ec_refused_at_the_start_is_tried_again() {
    for on in [false, true] {
        let bench = Bench::new();
        killed_together(&bench, ["guardian_pid", "backup_pid"]);
        bench.mark("release-fails", "12");
        let (env, fan) = module(&bench, on);
        run(async {
            fan.start(op(&env, Name::Fan, Kind::Start).0).await.unwrap();
            for _ in 0..600 {
                if bench.freed(0.0) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            bench.released(0.5);
            let ask = op(&env, Name::Fan, Kind::Work).0;
            let state = fan.call(ask, "fan_get_state", vec![]).await.unwrap();
            assert_eq!(state["settings"]["enabled"], false, "{on}: {state}");
            fan.closing();
            fan.unload(op(&env, Name::Fan, Kind::Cleanup).0)
                .await
                .unwrap();
        });
    }
}

/// A look says why there is no temperature, whoever has the fan, and that an override is left.
#[test]
fn a_look_without_a_temperature_still_sees_an_override() {
    for (left, state) in [(0, "firmware_auto"), (1800, "external_override")] {
        let bench = Bench::new();
        bench.poke_override(left);
        bench.heat(106, 44);
        let seen = Local(bench.host()).read_automatic(&env(&bench.scratch).diag);
        let text = "Invalid APU temperature reading.";
        assert_eq!(
            (&seen["valid"], &seen["error"]),
            (&json!(false), &json!(text))
        );
        let ownership = &seen["ownership"];
        assert_eq!(ownership["state"], state);
        assert_eq!(
            (&ownership["blocked"], &ownership["reason"]),
            (&json!(true), &json!(text))
        );
        assert_eq!(bench.override_(), i64::from(left));
    }
}

/// Nobody is left to release the fan, so its next session does, whichever of the two died first.
#[test]
fn the_next_session_frees_what_two_killed_processes_left() {
    for order in [
        ["guardian_pid", "backup_pid"],
        ["backup_pid", "guardian_pid"],
    ] {
        let bench = Bench::new();
        let client = killed_together(&bench, order);
        let folder = bench.run(client.snapshot()["session"].as_str().unwrap());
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
        let backup = pid(&client, "backup_pid");
        bench.send(backup, Signal::SIGSTOP).unwrap(); // else it may set full speed first
        // 100 °C: at once to 4800, from 1500 over a value in between
        bench.heat(100, 60);
        assert!(until(4.0, || client.gone()));
        kill(backup, Signal::SIGCONT).unwrap();
        bench.released(4.0);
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

/// It takes no fault for what is none, and does not kill a guardian that can still end by itself.
#[test]
fn a_backup_told_to_end_releases_the_fan() {
    let bench = Bench::new();
    let client = bench.running();
    let guardian = pid(&client, "guardian_pid");
    bench.send(guardian, Signal::SIGSTOP).unwrap();
    send(&client, "backup_pid", Signal::SIGTERM);
    assert!(until(4.0, || bench.inhibitors() == [guardian.as_raw()]));
    assert_eq!(bench.override_(), 0);
    kill(guardian, Signal::SIGCONT).unwrap();
    assert_eq!(ended(&client, 3.0).0, "pause");
    assert_eq!(client.returncode(), Some(0));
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

// ---- a release that is owed, whatever comes first

/// A module on this console, its fan saved as on or off.
fn module(bench: &Bench, on: bool) -> (Env, Fan) {
    let mut saved = Settings::default().to_json();
    saved["enabled"] = json!(on);
    let saved = json!({ "state": saved }).to_string();
    bench.scratch.write("settings/fan_settings.json", &saved);
    let fan = Fan::with(Arc::new(Local(bench.host())));
    (env(&bench.scratch), fan)
}

/// Seconds of the module; what the processes do in them takes its real time.
async fn wait(seconds: u64) {
    tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
}

/// What is in the way of the first plugin that finds the fan as the two killed processes left it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Trouble {
    Nothing,
    /// The ports are busy until its session starts: only its look fails.
    Look,
    /// The EC refuses the release for as long as this plugin lives, and the next one's look fails.
    Release,
    /// The ports are busy for as long as this plugin lives, and the next one's look fails.
    Ports,
    /// Another program has the ports open for as long as this plugin lives, and the next one's look fails.
    Program,
}

/// What that plugin is asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Asked {
    On,
    Off,
    ModuleOff,
    Uninstall,
}

/// The state once the fan runs, or is off with the firmware, or this many seconds have passed.
async fn settled(bench: &Bench, env: &Env, fan: &Fan, seconds: u64) -> Value {
    let mut state = Value::Null;
    for _ in 0..seconds {
        wait(1).await;
        let ask = op(env, Name::Fan, Kind::Work).0;
        state = fan.call(ask, "fan_get_state", vec![]).await.unwrap();
        let off = state["settings"]["enabled"] == false && bench.override_() == 0;
        if state["telemetry"]["active"] == true || off {
            break;
        }
    }
    state
}

/// One order of events: both processes killed, then this plugin, then its next start (after an update or a restart).
/// Never lost: the firmware has the fan, or the next chance tries again. A module turned off and an uninstall have no
/// later chance of their own, so they say when it did not work.
async fn an_order(taken: bool, trouble: Trouble, asked: Asked) {
    let bench = Bench::new();
    match taken {
        true => drop(killed_together(&bench, ["guardian_pid", "backup_pid"])),
        false => {
            let client = bench.started();
            killed(&bench, &client, ["guardian_pid", "backup_pid"]);
        }
    }
    let case = format!("{taken} {trouble:?} {asked:?}");
    let left = bench.override_();
    let (env, fan) = module(&bench, asked == Asked::On);
    let mut busy = None;
    match trouble {
        Trouble::Nothing => {}
        Trouble::Look => bench.hold_ports_until_a_session(),
        Trouble::Release => bench.mark("release-fails", "9999"),
        Trouble::Ports => busy = Some(bench.lock_ports()),
        Trouble::Program => bench.holder(4_000_000, "othertool\n", "othertool\0"),
    }
    let cleanup = || op(&env, Name::Fan, Kind::Cleanup).0;
    let last_chance = match asked {
        Asked::ModuleOff => Some(fan.withdraw(cleanup()).await),
        Asked::Uninstall => Some(fan.uninstall(cleanup()).await),
        _ => None,
    };
    if let Some(answer) = &last_chance {
        // without a record a look that failed says nothing, also where the fan was never taken
        let unseen = !taken && matches!(trouble, Trouble::Look | Trouble::Ports);
        let done = bench.override_() == 0 && !unseen;
        assert_eq!(answer.is_ok(), done, "{case}: {answer:?}");
    } else {
        fan.start(op(&env, Name::Fan, Kind::Start).0).await.unwrap();
        // on a busy computer it may take one more try
        let patience = match trouble {
            Trouble::Nothing | Trouble::Look => 60,
            _ => 4,
        };
        settled(&bench, &env, &fan, patience).await;
        fan.closing();
        let _ = fan.unload(cleanup()).await; // an error: it is still owed
    }
    match trouble {
        // what was not done was told, and is asked again below
        Trouble::Nothing | Trouble::Look if matches!(last_chance, Some(Err(_))) => {}
        Trouble::Nothing | Trouble::Look => {
            assert!(until(10.0, || bench.override_() == 0), "{case}");
        }
        Trouble::Release => {
            bench.unmark("release-fails");
            bench.hold_ports_until_a_session();
        }
        Trouble::Ports => {
            assert_eq!(bench.override_(), left, "{case}");
            drop(busy);
            bench.hold_ports_until_a_session();
        }
        Trouble::Program => {
            assert_eq!(
                bench.override_(),
                left,
                "{case}: nothing is written beside it"
            );
            std::fs::remove_dir_all(bench.path("proc/4000000")).unwrap();
            bench.hold_ports_until_a_session();
        }
    }

    let fan = Fan::with(Arc::new(Local(bench.host())));
    if asked == Asked::ModuleOff && last_chance.is_some_and(|answer| answer.is_err()) {
        if !taken {
            bench.free_ports(); // no session of ours will
        }
        fan.withdraw(cleanup()).await.unwrap(); // the core asks again
        assert_eq!(bench.override_(), 0, "{case}");
    } else if asked != Asked::ModuleOff {
        fan.start(op(&env, Name::Fan, Kind::Start).0).await.unwrap();
        let mut state = settled(&bench, &env, &fan, 60).await;
        let runs = state["telemetry"]["active"] == true;
        assert!(runs || bench.override_() == 0, "{case}: {state}");
        if runs {
            // the user's own session, which no try from before takes away
            let session = state["telemetry"]["session"].clone();
            wait(60).await;
            let ask = op(&env, Name::Fan, Kind::Work).0;
            state = fan.call(ask, "fan_get_state", vec![]).await.unwrap();
            assert_eq!(state["telemetry"]["active"], true, "{case}: {state}");
            assert_eq!(state["telemetry"]["session"], session, "{case}");
        }
        fan.closing();
        fan.unload(cleanup()).await.unwrap();
    }
    bench.free_ports(); // where there was nothing to release, no session took them
    assert!(bench.freed(1.0), "{case}: {}", bench.override_());
}

#[test]
fn a_release_that_is_owed_is_never_lost() {
    let troubles = [
        Trouble::Nothing,
        Trouble::Look,
        Trouble::Release,
        Trouble::Ports,
        Trouble::Program,
    ];
    std::thread::scope(|scope| {
        for taken in [false, true] {
            for trouble in troubles {
                for asked in [Asked::On, Asked::Off, Asked::ModuleOff, Asked::Uninstall] {
                    scope.spawn(move || run(an_order(taken, trouble, asked)));
                }
            }
        }
    });
}

/// login1 restarts, or the bus is away for a moment, just when a session starts.
#[test]
fn a_start_without_login1_is_tried_again() {
    let bench = Bench::new();
    bench.mark("no-bus-once", "");
    let error = bench.client().start().unwrap_err();
    // tried again after both: the backup, which loses its guardian, may be the first to write down why
    assert!(["Retry", "Pause"].contains(&error.name()), "{error:?}");
    let text = "Fan suspend protection is unavailable.";
    assert!(error.message().ends_with(text), "{error}");
    bench.released(0.5);

    bench.mark("no-bus-once", "");
    let (env, fan) = module(&bench, true);
    run(async {
        fan.start(op(&env, Name::Fan, Kind::Start).0).await.unwrap();
        let mut state = Value::Null;
        for _ in 0..20 {
            wait(1).await;
            let ask = op(&env, Name::Fan, Kind::Work).0;
            state = fan.call(ask, "fan_get_state", vec![]).await.unwrap();
            if state["telemetry"]["active"] == true {
                break;
            }
        }
        assert!(!bench.marked("no-bus-once"));
        assert_eq!(state["telemetry"]["active"], true, "{state}");
        assert_eq!(state["settings"]["enabled"], true, "{state}");
        assert_eq!(state["error"], "");
        fan.closing();
        let end = op(&env, Name::Fan, Kind::Cleanup).0;
        fan.unload(end).await.unwrap();
    });
}

/// What a crash of the console left has no record, and the first session never got as far as writing.
#[test]
fn a_first_start_that_fails_does_not_leave_an_old_override() {
    let bench = Bench::new();
    bench.poke_override(256);
    bench.mark("misread-once", "");
    let (env, fan) = module(&bench, true);
    run(async {
        fan.start(op(&env, Name::Fan, Kind::Start).0).await.unwrap();
        wait(60).await;
        let ask = op(&env, Name::Fan, Kind::Work).0;
        let state = fan.call(ask, "fan_get_state", vec![]).await.unwrap();
        assert!(!bench.marked("misread-once"));
        assert_eq!(state["settings"]["enabled"], false, "{state}");
        assert!(bench.freed(0.5), "{state}");
        let note = "Firmware automatic restored by a release-only session.";
        assert!(state["error"].as_str().unwrap().ends_with(note), "{state}");
    });
}

/// The session of a plugin that is still there: its files say `armed` too.
#[test]
fn a_session_that_runs_is_never_taken_for_a_leftover() {
    let bench = Bench::new();
    let client = bench.running();
    let (env, fan) = module(&bench, false);
    run(async {
        fan.start(op(&env, Name::Fan, Kind::Start).0).await.unwrap();
        wait(60).await;
        let end = op(&env, Name::Fan, Kind::Cleanup).0;
        fan.uninstall(end).await.unwrap_err();
    });
    client.pump().unwrap();
    assert_eq!(bench.override_(), 1800);
    client.close().unwrap();
    bench.released(0.5);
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

/// While its backup lives the fan is not free, but it is not waited for without a limit.
#[test]
fn a_guardian_gives_its_backup_two_seconds_to_end() {
    let bench = Bench::new();
    let client = bench.running();
    let session = client.snapshot()["session"].as_str().unwrap().to_owned();
    let backup = pid(&client, "backup_pid");
    bench.send(backup, Signal::SIGSTOP).unwrap();
    let channel = client.channel().unwrap();
    let began = monotonic();
    client.withdraw();
    let closed = until_packet(&channel, |packet| packet["kind"] == "closed");
    assert!(monotonic() - began >= 2.0, "{closed}");
    assert_eq!(closed["automatic"], true);
    assert!(until(10.0, || client.gone()));
    assert!(bench.run(&session).exists(), "the backup still needs it");
    kill(backup, Signal::SIGCONT).unwrap();
    bench.released(5.0);
    assert!(until(5.0, || !bench.run(&session).exists()));
    bench.no_fault();
}

/// The guardian cannot prove the release any more, so the plugin waits for its backup's.
#[test]
fn a_release_by_the_backup_is_waited_for() {
    let bench = Bench::new();
    let client = bench.running();
    bench.mark("release-fails", "4"); // each costs it a tenth of a second
    send(&client, "guardian_pid", Signal::SIGKILL);
    assert_eq!(client.close(), Ok(()));
    assert_eq!(client.snapshot()["error"], "EC owner died");
    bench.released(0.5);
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

/// The fan's lock held for a moment longer than the backup waits for it is no reason to kill the guardian.
#[test]
fn a_slow_transaction_at_a_hundred_degrees_is_not_killed_by_its_backup() {
    let bench = Bench::new();
    let client = bench.running_at(&flat(1500, 2000));
    bench.heat(60, HARD_MAX_C as i64);
    bench.mark("hang", "1.0"); // longer than the backup waits for the fan, shorter than its lease
    reports(&client, 5.0, |state| {
        state["target"] == 4800 && state["override"] == 4800 && state["active"] == true
    });
    bench.no_fault();
    client.close().unwrap();
}

/// The backup's target is no foreign one: the guardian takes it over, and goes on from there.
#[test]
fn full_speed_set_by_the_backup_is_taken_over() {
    let bench = Bench::new();
    let client = bench.running();
    let session = client.snapshot()["session"].as_str().unwrap().to_owned();
    bench.full_speed(&session, 4800);
    reports(&client, 4.0, |state| state["target"] == 4800);
    assert!(!bench.run(&session).join("hard-max").exists());
    assert_eq!(client.snapshot()["active"], true);
    client.close().unwrap();
    bench.no_fault();
}

/// Full speed in the EC alone does not prove that the backup set it.
#[test]
fn full_speed_the_backup_did_not_write_down_is_a_fault() {
    let bench = Bench::new();
    let client = bench.running();
    let session = client.snapshot()["session"].as_str().unwrap().to_owned();
    bench.full_speed(&session, 1800);
    let text = "Independent hard maximum readback changed.";
    assert_eq!(ended(&client, 4.0), ("fault".into(), text.into()));
    bench.released(1.0);
}

#[test]
fn a_curve_set_at_a_hundred_degrees_starts_with_full_speed() {
    let bench = Bench::new();
    let client = bench.running_at(&flat(1500, 2000));
    let [guardian, backup] = ["guardian_pid", "backup_pid"].map(|which| pid(&client, which));
    for process in [backup, guardian] {
        bench.send(process, Signal::SIGSTOP).unwrap(); // the command is the first thing it sees then
    }
    bench.heat(HARD_MAX_C as i64, 60);
    let channel = client.channel().unwrap();
    let curve = flat(1600, 2000);
    let command = json!({"op": "configure", "enabled": true, "curve": curve, "revision": 2});
    channel.send(&command).unwrap();
    kill(guardian, Signal::SIGCONT).unwrap();
    let answer = until_packet(&channel, |packet| packet["kind"] == "configured");
    assert_eq!(answer["revision"], 2);
    assert_eq!(answer["target"], 4800);
    kill(backup, Signal::SIGCONT).unwrap();
    client.close().unwrap();
}

/// 100 °C beside a guardian that hangs: whether the backup set full speed, and what it wrote down at the end. A busy
/// machine may read the temperature too late, which is a retry before the fan is looked at: then once more.
#[track_caller]
fn hot_beside_a_frozen_guardian(curve: &Curve, before: impl Fn(&Bench)) -> (bool, Value) {
    for _ in 0..5 {
        let bench = Bench::new();
        let client = bench.running_at(curve);
        bench
            .send(pid(&client, "guardian_pid"), Signal::SIGSTOP)
            .unwrap();
        before(&bench);
        bench.heat(HARD_MAX_C as i64, 60);
        let cooled = until(1.5, || bench.override_() == 4800);
        let receipt = bench.released(6.0);
        assert!(until(1.0, || client.gone()));
        assert_eq!(client.returncode(), Some(-9));
        if receipt["reason"] != "Stale/slow APU temperature acquisition." {
            return (cooled, receipt);
        }
    }
    panic!("the temperature was never read in time");
}

#[test]
fn the_backup_cools_beside_a_frozen_guardian() {
    let (cooled, receipt) = hot_beside_a_frozen_guardian(&flat(0, 2000), |_| {});
    assert!(cooled, "{receipt}");
}

/// Only a lock that is held is worth another look: an override of somebody else ends the session at once.
#[test]
fn a_foreign_override_beside_a_frozen_guardian_is_a_fault() {
    let foreign = |bench: &Bench| bench.poke_override(2400);
    let (cooled, receipt) = hot_beside_a_frozen_guardian(&flat(1500, 2000), foreign);
    let text = "Fan ownership changed before independent hard maximum.";
    assert_eq!(
        (cooled, &receipt["outcome"], &receipt["reason"]),
        (false, &json!("fault"), &json!(text))
    );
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

/// The rotor coasts: that is neither a fault yet nor a stop already.
#[test]
fn a_fan_gets_its_time_to_stop() {
    let bench = Bench::new();
    bench.mark("tach", "900");
    let client = bench.running_at(&flat(0, 4800));
    let first = client.snapshot()["samples"].as_i64().unwrap();
    reports(&client, 10.0, |state| {
        state["samples"].as_i64() >= Some(first + 4)
    });
    let state = client.snapshot();
    assert_eq!(state["active"], true);
    assert_eq!(state["stop_verified"], false);
    bench.poke(0xC6C0, &[0, 0]);
    reports(&client, 4.0, |state| state["stop_verified"] == true);
    client.close().unwrap();
    bench.no_fault();
}

/// The answer to a new curve says so only when the fan stands still and the EC asks for nothing.
#[test]
fn the_answer_to_a_stop_tells_whether_the_fan_stands_still() {
    for (tach, curve, stands) in [
        ("0", flat(0, 4800), true),
        ("900", flat(0, 4800), false),
        ("0", CURVE, false),
    ] {
        let bench = Bench::new();
        bench.mark("tach", tach);
        let client = bench.started();
        let channel = client.channel().unwrap();
        let command = json!({"op": "configure", "enabled": true, "curve": curve, "revision": 1});
        channel.send(&command).unwrap();
        let answer = until_packet(&channel, |packet| packet["kind"] == "configured");
        assert_eq!(answer["stop_verified"], stands, "{answer}");
        client.close().unwrap();
    }
}

/// Without any cooling, each time the curve changes.
#[test]
fn a_lower_curve_slows_the_fan() {
    let bench = Bench::new();
    let client = bench.running();
    assert_eq!(client.snapshot()["writes"], 1);
    client.configure(true, &flat(3000, 4800)).unwrap();
    reports(&client, 4.0, |state| state["target"] == 3000);
    assert_eq!(client.snapshot()["writes"], 2);
    client.configure(true, &flat(1500, 4800)).unwrap();
    reports(&client, 15.0, |state| state["target"].as_i64() < Some(3000));
    client.close().unwrap();
}

/// The first packet of this kind.
#[track_caller]
fn until_packet(channel: &Channel, wanted: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..50 {
        assert!(channel.readable(5.0).unwrap(), "silent");
        let packet = channel.receive().unwrap().expect("the end");
        let packet = serde_json::from_slice(&packet).unwrap();
        if wanted(&packet) {
            return packet;
        }
    }
    panic!("not among 50 packets");
}

/// The EC, the sensors, the socket and /run are used as often as planned, not as often as possible.
#[test]
fn a_session_keeps_its_pace() {
    let bench = Bench::new();
    let client = bench.started();
    let channel = client.channel().unwrap();
    let telemetry = |least: i64| {
        until_packet(&channel, |packet| {
            packet["kind"] == "telemetry" && packet["samples"].as_i64() >= Some(least)
        })
    };
    // once a second without a curve
    let first = telemetry(1);
    let later = telemetry(first["samples"].as_i64().unwrap() + 2);
    let at = |packet: &Value| packet["sampled_at"].as_f64().unwrap();
    assert!(at(&later) - at(&first) > 1.999, "{first} {later}");
    assert_eq!(later["stop_verified"], false); // it stands still by the firmware's will
    // with one the EC and the report each half a second, the receipt each two
    client.configure(true, &CURVE).unwrap();
    while channel.receive().is_ok() {}
    let (began, looks) = (monotonic(), bench.looks());
    let (mut reports, mut receipts, mut pulses) = (0, vec![], vec![]);
    let session = client.snapshot()["session"].as_str().unwrap().to_owned();
    let seen = until(20.0, || {
        while channel.receive().is_ok() {
            reports += 1;
        }
        let at = bench.json("last.json")["monotonic"].as_f64();
        if let Some(at) = at.filter(|at| receipts.last() != Some(at)) {
            receipts.push(at);
        }
        let pulse = bench.json(&format!("{session}/pulse.json"))["monotonic"].as_f64();
        pulses.extend(pulse.filter(|at| pulses.last() != Some(at)));
        receipts.len() == 4
    });
    assert!(seen, "{receipts:?}");
    let looks = bench.looks().wrapping_sub(looks);
    let most = (monotonic() - began) / 0.5 + 2.0;
    assert!(f64::from(reports) <= most, "{reports} reports, not {most}");
    assert!(f64::from(looks) <= most, "{looks} readings, not {most}");
    let most = (monotonic() - began) + 2.0; // a sign of life each second
    assert!(pulses.len() as f64 <= most, "{pulses:?}");
    let spaced = receipts.windows(2).all(|pair| pair[1] - pair[0] > 1.999);
    assert!(spaced, "{receipts:?}");
    client.close().unwrap();
}

/// As with a plugin that hangs: what cannot be told to it is left out.
#[test]
fn a_session_goes_on_while_nobody_reads_its_reports() {
    let bench = Bench::new();
    let (ours, its) = Channel::pair().unwrap();
    let same = Channel(its.0.try_clone().unwrap());
    let mut program = bench.host().program("fan-guardian", &["0".into()]);
    let mut guardian = program.stdin(its.0).spawn().unwrap();
    drop(program);
    until_packet(&ours, |packet| packet["kind"] == "ready");
    let command = json!({"op": "configure", "enabled": true, "curve": CURVE, "revision": 1});
    ours.send(&command).unwrap();
    until_packet(&ours, |packet| packet["kind"] == "configured");
    while same.send(&json!({"kind": "x"})).is_ok() {}
    drop(same);
    let full = monotonic();
    let receipt = || bench.json("last.json");
    let later = until(20.0, || receipt()["monotonic"].as_f64() > Some(full + 2.0));
    assert!(later && receipt()["active"] == true, "{}", receipt());
    assert_eq!(bench.override_(), 1800);
    drop(ours);
    assert!(guardian.wait().unwrap().success());
    assert_eq!(bench.released(1.0)["outcome"], "pause");
}

#[test]
fn saving_again_and_again_does_not_put_off_the_check_of_a_stop() {
    let bench = Bench::new();
    bench.mark("stop-settle", "1.5");
    bench.mark("tach", "900");
    let client = bench.running_at(&flat(0, 4800));
    let gave_up = until(10.0, || {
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
    // an earlier one, and the last one once more
    for revision in [1, 2] {
        let bench = Bench::new();
        let client = bench.running();
        client.configure(false, &CURVE).unwrap();
        let stale =
            json!({"op": "configure", "enabled": true, "curve": CURVE, "revision": revision});
        client.channel().unwrap().send(&stale).unwrap();
        let text = "Stale/invalid fan configuration.";
        assert_eq!(ended(&client, 2.0), ("fault".into(), text.into()));
        bench.released(1.0);
    }
}

#[test]
fn a_guardian_that_does_not_answer_in_time_is_a_retry() {
    let bench = Bench::new();
    let client = bench.running();
    bench.mark("hang", "2.5"); // longer than the plugin waits, shorter than the backup does
    let error = client.configure(true, &flat(3000, 4800)).unwrap_err();
    assert_eq!(error.name(), TIMED_OUT);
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
        assert_eq!((error.name(), error.message()), ("Fault", text));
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
fn owners_that_cannot_be_looked_up_are_not_a_foreign_one() {
    let bench = Bench::new();
    std::fs::remove_file(bench.path("proc/modules")).unwrap();
    let seen = Local(bench.host()).read_automatic(&env(&bench.scratch).diag);
    assert_eq!(seen["valid"], false);
    assert_eq!(seen["ownership"]["blocked"], true);
    assert_eq!(seen["ownership"]["state"], "unavailable");
}

/// A console whose EC answers slowly.
struct Slow(Arc<dyn Host>);

impl Host for Slow {
    fn root(&self) -> Root {
        self.0.root()
    }

    fn ports(&self) -> Result<Box<dyn Ports>, Error> {
        sleep(0.8);
        self.0.ports()
    }

    fn program(&self, _role: &str, _args: &[String]) -> Command {
        unreachable!("a look starts nothing")
    }
}

#[test]
fn a_look_that_took_long_is_no_reading() {
    let bench = Bench::new();
    let seen = Local(Arc::new(Slow(bench.host()))).read_automatic(&env(&bench.scratch).diag);
    assert_eq!(seen["valid"], false);
    let text = "Passive fan reading exceeded its time budget.";
    assert_eq!(seen["error"], text);
}

#[test]
fn the_console_itself_is_asked() {
    let bench = Bench::new();
    let local = Local(bench.host());
    let before = monotonic();
    let now = local.now();
    assert!((before..=monotonic()).contains(&now) && now != 1.0);
    assert_eq!(local.platform(), Ok(false));
    assert!(local.last_session().is_empty());
    bench.running().close().unwrap();
    assert_eq!(local.last_session()["outcome"], "pause");
    for (name, value) in [
        ("product_name", "83N1"),
        ("product_version", "Legion Go 8AHP2"),
        ("bios_version", "RQCN10WW"),
    ] {
        let file = format!("sys/class/dmi/id/{name}");
        bench.scratch.write(&file, value);
    }
    assert_eq!(local.platform(), Ok(true)); // a beta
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
        bench.mark("self-test", "2");
        bench.mark(marker, content);
        let error = bench.client().start().unwrap_err();
        assert_eq!((error.name(), error.message()), ("Fault", changed));
        assert_eq!(bench.released(1.0)["outcome"], "fault");
        assert!(!bench.path(FIRMWARE).exists());
    }
}

/// The self-test never makes the fan slower than the firmware has it.
#[test]
fn the_self_test_asks_for_more_than_the_fan_runs_at() {
    for (rpm, target) in [(2199u16, 3000), (2200, 4800)] {
        let bench = Bench::new();
        bench.scratch.write(NEW_BIOS.0, NEW_BIOS.1);
        bench.poke(0xC6C0, &rpm.to_le_bytes());
        bench.mark("tach", "100"); // goes on until it is stopped
        let (client, start) = starting(&bench);
        assert!(until(10.0, || bench.override_() == target), "{rpm}");
        client.withdraw();
        assert!(start.join().unwrap().is_err());
        bench.released(2.0);
    }
}

/// One reading may be chance, two in a row are enough.
#[test]
fn the_self_test_wants_the_target_followed_twice() {
    for (readings, seconds, passes) in [("1", "1", false), ("2", "5", true)] {
        let bench = Bench::new();
        bench.scratch.write(NEW_BIOS.0, NEW_BIOS.1);
        bench.mark("self-test", seconds);
        bench.mark("follows-for", readings);
        let client = bench.client();
        assert_eq!(client.start().is_ok(), passes, "{readings}");
        assert_eq!(bench.path(FIRMWARE).exists(), passes);
        let _ = client.close();
        bench.released(2.0);
    }
}

/// Within 15 %, which is 450 RPM here.
#[test]
fn the_self_test_takes_a_fan_that_turns_about_as_fast_as_asked() {
    for (tach, seconds, passes) in [("2560", "5", true), ("2500", "1", false)] {
        let bench = Bench::new();
        bench.scratch.write(NEW_BIOS.0, NEW_BIOS.1);
        bench.mark("self-test", seconds);
        bench.mark("tach", tach);
        let client = bench.client();
        assert_eq!(client.start().is_ok(), passes, "{tach}");
        let _ = client.close();
        bench.released(2.0);
    }
}

/// The heat is the cause then, not the BIOS.
#[test]
fn full_speed_during_the_self_test_is_not_blamed_on_the_firmware() {
    for _ in 0..5 {
        let bench = Bench::new();
        bench.scratch.write(NEW_BIOS.0, NEW_BIOS.1);
        bench.mark("tach", "100");
        let (_, start) = starting(&bench);
        assert!(until(10.0, || bench.override_() == 3000));
        bench.heat(100, 60);
        let error = start.join().unwrap().unwrap_err();
        let last = bench.released(2.0);
        assert!(!bench.path(FIRMWARE).exists());
        if error.name() == "Retry" {
            continue; // the backup held the ports too long on a busy computer: that is told instead
        }
        let text = "Fan override changed during the self-test.";
        assert_eq!((error.message(), &last["reason"]), (text, &json!(text)));
        return;
    }
    panic!("the ports were never free in time");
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
        assert_eq!((error.name(), error.message()), ("Fault", text));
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

// ---- a guardian that only says what a script says

/// Its socket is its standard input, its folder the one of the markers.
struct Scripted(Arc<dyn Host>, String);

impl Host for Scripted {
    fn root(&self) -> Root {
        self.0.root()
    }

    fn ports(&self) -> Result<Box<dyn Ports>, Error> {
        self.0.ports()
    }

    fn program(&self, _role: &str, _args: &[String]) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", &self.1]);
        command.current_dir(self.root().path("test"));
        command
    }

    fn times(&self) -> Times {
        self.0.times()
    }
}

/// For the marker, but not for ever.
const WAIT: &str = "i=0; until [ -e go ] || [ $((i+=1)) -gt 3000 ]; do sleep 0.02; done\n";
const UNTIL_THE_END: &str = "cat <&0 >/dev/null\n";

fn says(kind: &str, more: Value) -> String {
    let mut packet = json!({"kind": kind, "session": "session-x", "active": false, "automatic": true, "error": ""});
    let more = more.as_object().unwrap().clone();
    packet.as_object_mut().unwrap().extend(more);
    format!("printf %s '{packet}' >&0\n")
}

#[track_caller]
fn scripted(bench: &Bench, script: &[&str]) -> Client {
    let script = says("ready", json!({})) + &script.concat();
    let client = Client::new(Arc::new(Scripted(bench.host(), script)));
    client.start().unwrap();
    client
}

#[test]
fn one_look_takes_everything_that_was_reported() {
    let bench = Bench::new();
    let telemetry = |samples: i64| says("telemetry", json!({ "samples": samples }));
    let (one, two, three) = (telemetry(1), telemetry(2), telemetry(3));
    let script = [WAIT, &one, &two, &three, "touch said\n", UNTIL_THE_END];
    let client = scripted(&bench, &script);
    assert!(client.connected() && !client.gone());
    bench.mark("go", "");
    assert!(until(10.0, || bench.marked("said")));
    client.pump().unwrap();
    assert_eq!(client.snapshot()["samples"], 3);
    // one client is one session
    let error = client.start().unwrap_err();
    assert_eq!(error.message(), "A fresh fan session is required.");
    client.pump().unwrap();
    assert!(client.close().is_err()); // it never said that the fan is back
}

/// It dies with our message unread, which the system reports as a reset before its last packet.
#[test]
fn the_last_words_of_a_dead_guardian_are_heard() {
    let bench = Bench::new();
    let closed =
        json!({"error": "EC owner died", "outcome": "retry", "override": 0, "automatic_reads": 3});
    let client = scripted(&bench, &[WAIT, &says("closed", closed)]);
    client.channel().unwrap().send(&json!({})).unwrap();
    bench.mark("go", "");
    assert!(until(10.0, || client.gone()));
    assert_eq!(client.pump().unwrap_err().message(), "EC owner died");
    let state = client.snapshot();
    assert_eq!(state["kind"], "closed");
    assert_eq!(state["outcome"], "retry");
    assert_eq!(client.close(), Ok(()));
}

/// Killed by its backup, which failed first: the connection is gone a moment before the process.
#[test]
fn a_connection_lost_before_the_guardian_is_ready_is_a_retry() {
    let bench = Bench::new();
    let script = "exec 0<&-; sleep 0.5".to_owned();
    let client = Client::new(Arc::new(Scripted(bench.host(), script)));
    let error = client.start().unwrap_err();
    let text = "Fan watchdog exited before it was ready.";
    assert_eq!((error.name(), error.message()), ("Retry", text));
}

/// Three seconds, and what a self-test may take.
#[test]
fn a_guardian_that_says_nothing_is_given_up() {
    let bench = Bench::new();
    bench.mark("self-test", "0");
    let client = Arc::new(Client::new(Arc::new(Scripted(bench.host(), WAIT.into()))));
    let same = client.clone();
    let began = monotonic();
    let start = std::thread::spawn(move || (same.start(), monotonic()));
    assert!(until(30.0, || !client.connected() && monotonic() > began + 1.0));
    let given_up = monotonic() - began;
    bench.mark("go", "");
    let (started, _) = start.join().unwrap();
    assert_eq!(started.unwrap_err().name(), TIMED_OUT);
    assert!(given_up >= 3.0, "{given_up}");
}

#[test]
fn an_answer_that_is_not_the_wish_is_a_fault() {
    let answer = |active: bool, automatic: bool| {
        let more = json!({"revision": 1, "active": active, "automatic": automatic});
        says("configured", more)
    };
    for (enabled, active, automatic) in [
        (true, false, true),
        (true, false, false),
        (false, true, false),
        (false, false, false),
    ] {
        let bench = Bench::new();
        // after the command, which it waits for
        let script = [
            "head -c 1 <&0 >/dev/null\n",
            &answer(active, automatic),
            WAIT,
        ];
        let client = scripted(&bench, &script);
        let error = client.configure(enabled, &CURVE).unwrap_err();
        let text = "Fan intent was not confirmed by EC readback.";
        assert_eq!(error.message(), text, "{enabled} {active} {automatic}");
        bench.mark("go", "");
        assert!(client.close().is_err());
    }
}

/// /run can be full: then there is no receipt.
#[test]
fn the_last_packet_alone_decides_whether_the_fan_is_back() {
    let pending = "EC recovery is pending: EC busy";
    let proven = json!({"override": 0, "automatic_reads": 3});
    let unproven = json!({"automatic": false, "error": pending});
    for (last, result) in [(proven, Ok(())), (unproven, Err(fault(pending)))] {
        let bench = Bench::new();
        let client = scripted(&bench, &[UNTIL_THE_END, &says("closed", last)]);
        assert_eq!(client.close(), result);
        assert_eq!(client.snapshot()["kind"], "closed");
        assert!(!client.connected());
    }
}

#[test]
fn a_full_socket_is_no_lost_connection() {
    let bench = Bench::new();
    let client = scripted(&bench, &[WAIT, UNTIL_THE_END]);
    let channel = client.channel().unwrap();
    while channel.send(&json!("x".repeat(4000))).is_ok() {}
    let error = client.configure(true, &CURVE).unwrap_err();
    assert_eq!(error.errno(), Some(11));
    assert!(client.connected());
    channel.finish().unwrap(); // nothing can be sent any more
    let error = client.configure(true, &CURVE).unwrap_err();
    let lost = "Fan watchdog connection lost; recovery is being checked.";
    assert_eq!((error.name(), error.message()), ("Fault", lost));
    assert!(!client.connected());
    bench.mark("go", "");
    assert!(client.close().is_err());
}

#[test]
fn a_guardian_that_never_ends_is_not_waited_for_without_a_limit() {
    let bench = Bench::new();
    let client = Arc::new(scripted(&bench, &[WAIT]));
    let same = client.clone();
    let close = std::thread::spawn(move || same.close());
    assert!(until(40.0, || close.is_finished())); // 9 s
    let text = "Independent EC recovery is still running.";
    assert_eq!(close.join().unwrap(), Err(fault(text)));
    assert!(!client.gone());
    bench.mark("go", "");
    assert!(until(10.0, || client.gone()));
}
