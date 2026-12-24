// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Whatever comes while a module starts, waits or is given back: in the end it is what the user chose last.

use std::sync::mpsc;

use super::*;
use crate::battery::GIVE_BACK;

const CONTROLLERS: [Name; 4] = [Name::Vibration, Name::Rgb, Name::Remap, Name::Controller];

fn updater_begins(root: &std::path::Path, env: &Env) {
    std::fs::create_dir_all(root.join("proc/77")).unwrap();
    std::fs::write(root.join("proc/77/comm"), "fwupdtool\n").unwrap();
    env.clock.advance(Duration::from_secs(5)); // past the last look for one
}

fn updater_ends(fakes: &Fakes) {
    std::fs::remove_dir_all(fakes.root.0.join("proc/77")).unwrap();
}

/// Its first start meets an updater that has just begun.
fn meets_an_updater(fakes: &Fakes, name: Name) {
    let root = fakes.root.0.clone();
    let first = Cell::new(true);
    fakes.module(name).on("start", move |op, _| {
        if first.replace(false) {
            updater_begins(&root, &op.env);
        }
        async move { op.controller().map(|_| Value::Null) }
    });
}

#[test]
fn controllers_that_startup_left_out_for_an_updater_start_after_it() {
    run(async {
        for waited in [false, true] {
            let fakes = Fakes::new();
            meets_an_updater(&fakes, Name::Vibration);
            if waited {
                // Steam writes the parts one after another, each with a program of its own
                fakes.root.write("proc/77/comm", "fwupdtool\n");
            }
            fakes.core.start().await;
            if waited {
                updater_ends(&fakes);
                seconds(3).await;
            }
            for name in CONTROLLERS {
                let status = fakes.status(name.as_str());
                assert_eq!(status["ready"], false, "{name:?} waits");
            }
            updater_ends(&fakes);
            seconds(60).await;
            let did = fakes.did();
            for name in CONTROLLERS.map(Name::as_str) {
                assert!(has(&did, &format!("{name}.start")), "{name}: {did:?}");
                assert_eq!(fakes.status(name)["ready"], true, "{name}");
            }
        }
    });
}

async fn given_back(fakes: &Fakes, name: Name) {
    seconds(600).await;
    let (key, did) = (name.as_str(), fakes.did());
    assert!(has(&did, &format!("{key}.withdraw")), "{did:?}");
    assert_eq!(fakes.saved(key), json!({"enabled": false}));
    assert!(fakes.status(key).get("starting").is_none());
}

/// Its hardware comes after startup: a pass starts it beside the calls.
async fn comes(name: Name, prepare: impl FnOnce(&Fakes)) -> Fakes {
    let fakes = Fakes::new();
    fakes.module(name).applies.set(false);
    fakes.core.start().await;
    fakes.module(name).applies.set(true);
    fakes.did();
    prepare(&fakes);
    let core = fakes.core.clone();
    tokio::task::spawn_local(async move { core.controller_event().await });
    fakes
}

#[test]
fn a_module_turned_off_as_its_start_ends_is_given_back() {
    run(async {
        let cases = [
            (Name::Rgb, "resume"),
            (Name::Fan, "fan_give_back"), // the firmware has it before the choice is saved
        ];
        for (name, slow) in cases {
            // the second is longer than a start may hold back the next module
            for time in [5, 20] {
                let fakes = comes(name, |fakes| {
                    takes(fakes, name, "start", time);
                    takes(fakes, name, slow, 2);
                })
                .await;
                seconds(time - 1).await;
                assert_eq!(fakes.status(name.as_str())["starting"], true);
                fakes.switch(name.as_str(), false).await.unwrap();
                given_back(&fakes, name).await;
            }
        }
    });
}

#[test]
fn a_module_turned_off_during_a_start_that_fails_is_given_back() {
    run(async {
        let fakes = comes(Name::Rgb, |fakes| {
            fakes.module(Name::Rgb).on("start", |_, _| async {
                seconds(5).await;
                Err(Error::refusal("Busy."))
            });
        })
        .await;
        seconds(1).await;
        fakes.switch("rgb", false).await.unwrap();
        given_back(&fakes, Name::Rgb).await;
    });
}

/// Its work with the controllers comes `time` seconds after it began.
fn reaches_the_controllers_after(fakes: &Fakes, method: &'static str, time: u64) {
    fakes.module(Name::Rgb).on(method, move |op, _| async move {
        seconds(time).await;
        op.controller().map(|_| Value::Null)
    });
}

/// Off, with a choice to bring back.
async fn rgb_off() -> Fakes {
    let fakes = started().await;
    let rgb = fakes.module(Name::Rgb);
    rgb.on("resume", |_, _| async {
        Ok(json!({"control_enabled": true}))
    });
    fakes.switch("rgb", false).await.unwrap();
    fakes
}

async fn short_updater(fakes: &Fakes) {
    let env = &fakes.core.env;
    updater_begins(&fakes.root.0, env);
    let (work, _) = op(env, Name::Vibration, Kind::Work);
    work.controller().err().unwrap();
    seconds(1).await;
    updater_ends(fakes);
}

#[test]
fn choices_a_pause_cut_short_come_back_after_it() {
    run(async {
        for own in [false, true] {
            let fakes = rgb_off().await;
            // still busy when the updater has ended, and when the try gives up (5 s)
            reaches_the_controllers_after(&fakes, "restore", 7);
            let (on, ()) = tokio::join!(fakes.switch("rgb", true), async {
                seconds(1).await;
                match own {
                    // the try alone, given up while the module is busy
                    true => assert!(fakes.core.maintenance().await.is_err()),
                    false => short_updater(&fakes).await,
                }
            });
            assert_eq!(on.unwrap_err(), PAUSED_TEXT);
            seconds(60).await;
            assert_eq!(fakes.saved("rgb"), json!({"enabled": true}), "{own}");
            assert_eq!(fakes.status("rgb")["ready"], true, "{own}");
        }
    });
}

#[test]
fn a_module_turned_on_as_an_updater_begins_starts_after_it() {
    run(async {
        let fakes = rgb_off().await;
        meets_an_updater(&fakes, Name::Rgb);
        assert_eq!(fakes.switch("rgb", true).await.unwrap_err(), PAUSED_TEXT);
        let status = fakes.status("rgb");
        assert_eq!(
            (&status["enabled"], &status["pending"]),
            (&json!(true), &json!(false))
        );
        updater_ends(&fakes);
        seconds(60).await;
        assert_eq!(fakes.status("rgb")["ready"], true);
        assert_eq!(fakes.saved("rgb"), json!({"enabled": true}));
    });
}

#[test]
fn a_module_that_did_not_come_back_on_says_why_until_the_user_turns_it_off() {
    run(async {
        let fakes = rgb_off().await;
        let rgb = fakes.module(Name::Rgb);
        rgb.fails("restore", "No rings.");
        fakes.switch("rgb", true).await.unwrap_err();
        // also when giving the hardware back works only the second time
        rgb.fails("withdraw", "Still lit.");
        for (pending, error) in [(true, "Still lit."), (false, "No rings.")] {
            drop(fakes.core.maintenance().await.unwrap());
            seconds(1).await;
            let status = fakes.status("rgb");
            assert_eq!(status["pending"], pending);
            assert_eq!(status["error"], error);
            rgb.works("withdraw");
        }
        let resume = json!({"control_enabled": true});
        let off = json!({"enabled": false, "resume": resume, "error": "No rings."});
        assert_eq!(fakes.saved("rgb"), off);
        let fakes = fakes.restart();
        fakes.core.start().await;
        assert_eq!(fakes.status("rgb")["error"], "No rings.");

        fakes.switch("rgb", true).await.unwrap();
        assert_eq!(fakes.status("rgb")["error"], "");
        assert_eq!(fakes.saved("rgb"), json!({"enabled": true}));

        // turned off by the user it has no reason any more, whatever comes after
        let fakes = rgb_off().await;
        let rgb = fakes.module(Name::Rgb);
        rgb.fails("start", "Busy.");
        fakes.switch("rgb", true).await.unwrap_err();
        rgb.fails("withdraw", "Still lit.");
        fakes.switch("rgb", false).await.unwrap();
        rgb.works("withdraw");
        drop(fakes.core.maintenance().await.unwrap());
        seconds(1).await;
        assert_eq!(fakes.status("rgb")["error"], "");
        assert_eq!(fakes.status("rgb")["pending"], false);
    });
}

#[test]
fn a_start_a_pause_cut_short_is_made_again_after_it() {
    run(async {
        for own in [false, true] {
            let fakes = comes(Name::Rgb, |fakes| {
                reaches_the_controllers_after(fakes, "start", 3);
                takes(fakes, Name::Rgb, "unload", 5); // still cleaning up when the pause has ended
            })
            .await;
            seconds(1).await;
            match own {
                true => drop(fakes.core.maintenance().await),
                false => {
                    seconds(1).await;
                    updater_begins(&fakes.root.0, &fakes.core.env);
                    seconds(2).await; // the start has met it
                    updater_ends(&fakes);
                }
            }
            seconds(60).await;
            assert_eq!(fakes.status("rgb")["ready"], true, "{own}");
        }
    });
}

#[test]
fn hardware_that_comes_during_a_maintenance_starts_after_it() {
    run(async {
        let fakes = Fakes::new();
        fakes.module(Name::Rgb).applies.set(false);
        fakes.core.start().await;
        let maintenance = fakes.core.maintenance().await.unwrap();
        fakes.module(Name::Rgb).applies.set(true);
        fakes.core.controller_event().await;
        assert!(!has(&fakes.did(), "rgb.start"));
        drop(maintenance);
        seconds(1).await;
        assert_eq!(fakes.status("rgb")["ready"], true);
    });
}

#[test]
fn a_module_that_waits_for_its_turn_does_not_start_beside_a_predecessor() {
    run(async {
        let fakes = started().await;
        fakes.switch("tdp", false).await.unwrap();
        let turn = fakes.core.turn.lock().await; // another module starts
        let (on, ()) = tokio::join!(fakes.switch("tdp", true), async {
            seconds(1).await;
            install_predecessor(&fakes);
            seconds(8).await;
            assert_eq!(fakes.core.status()["latched"], true);
            drop(turn);
        });
        assert_eq!(on.unwrap_err(), "Companion is stopping.");
        seconds(60).await;
        assert!(!has(&fakes.did(), "tdp.start"));
        assert!(fakes.status("tdp").get("starting").is_none());
    });
}

#[test]
fn a_module_that_waits_long_for_its_queue_does_not_start_beside_a_predecessor() {
    run(async {
        // the controller module shares its queue
        let fakes = Fakes::new();
        fakes.module(Name::Remap).applies.set(false);
        fakes.core.start().await;
        fakes.module(Name::Remap).applies.set(true);
        let levels = "battery_get_controller_levels";
        takes(&fakes, Name::Controller, levels, 40);
        let _call = begin(&fakes, levels, "x");
        seconds(1).await;
        tokio::join!(fakes.core.controller_event(), async {
            seconds(1).await;
            install_predecessor(&fakes);
        });
        seconds(60).await;
        assert!(!has(&fakes.did(), "remap.start"));
    });
}

#[test]
fn a_failed_module_cleaned_up_while_a_predecessor_comes_does_not_start() {
    run(async {
        let fakes = Fakes::new();
        fakes.module(Name::Rgb).fails("start", "Busy.");
        fakes.core.start().await;
        takes(&fakes, Name::Rgb, "unload", 8);
        fakes.did();
        let (on, ()) = tokio::join!(fakes.switch("rgb", true), async {
            seconds(1).await;
            install_predecessor(&fakes);
        });
        on.unwrap_err();
        seconds(60).await;
        assert!(!has(&fakes.did(), "rgb.start"));
    });
}

#[test]
fn a_module_whose_turn_comes_while_the_scan_fails_starts_after_a_clean_one() {
    run(async {
        let fakes = started().await;
        fakes.switch("tdp", false).await.unwrap();
        let turn = fakes.core.turn.lock().await;
        let (plugins, away) = (fakes.root.0.join("plugins"), fakes.root.0.join("away"));
        fakes.did();
        let (on, ()) = tokio::join!(fakes.switch("tdp", true), async {
            seconds(1).await;
            std::fs::rename(&plugins, &away).unwrap();
            seconds(5).await;
            drop(turn);
            seconds(1).await;
            assert!(fakes.did().is_empty());
            std::fs::rename(&away, &plugins).unwrap();
        });
        assert_eq!(on.unwrap()["tdp"]["ready"], true);
        assert_eq!(fakes.did(), ["tdp.start"]);
    });
}

/// Wi-Fi with a band policy that an update left to be brought back.
fn updated() -> Fakes {
    let fakes = Fakes::new();
    let resume = json!({"band_policy": "6ghz"});
    fakes.save_choices(json!({"wifi": {"enabled": true, "update": true, "resume": resume}}));
    fakes
}

#[test]
fn a_failed_save_leaves_the_newer_choice() {
    run(async {
        let fakes = updated();
        takes(&fakes, Name::Wifi, "restore", 1);
        fakes.core.start().await;
        let saving = fakes.core.saving.lock().await;
        seconds(2).await; // the policy is back, and that waits to be saved
        let (settings, away) = (fakes.root.0.join("settings"), fakes.root.0.join("away"));
        std::fs::rename(&settings, &away).unwrap();
        fakes.root.write("settings", "a full disk");
        let core = fakes.core.clone();
        let room = tokio::task::spawn_local(async move {
            let _second = core.saving.lock().await;
            std::fs::remove_file(&settings).unwrap();
            std::fs::rename(&away, &settings).unwrap();
        });
        let (off, ()) = tokio::join!(fakes.switch("wifi", false), async {
            seconds(1).await;
            drop(saving);
        });
        off.unwrap();
        room.await.unwrap();
        seconds(60).await;
        assert_eq!(fakes.saved("wifi")["enabled"], false);
        assert_eq!(fakes.status("wifi")["enabled"], false);
    });
}

/// The charging limit goes also when nothing can be saved, like the fan; the module itself stays on.
#[test]
fn a_battery_module_that_cannot_be_saved_as_off_gives_the_mode_back() {
    run(async {
        let fakes = started().await;
        let (settings, away) = (fakes.root.0.join("settings"), fakes.root.0.join("away"));
        std::fs::rename(&settings, &away).unwrap();
        fakes.root.write("settings", "a full disk");
        fakes.did();
        fakes.switch("tdp", false).await.unwrap_err();
        assert!(!fakes.did().contains(&"tdp.withdraw".to_owned()));
        let told = "Companion no longer limits charging";
        fakes.module(Name::Battery).fails(GIVE_BACK, told);
        let error = fakes.switch("battery", false).await.unwrap_err();
        assert_eq!(error, told);
        assert!(
            fakes
                .did()
                .contains(&"battery.battery_give_back".to_owned())
        );
        assert_eq!(fakes.status("battery")["enabled"], true);
    });
}

/// A disk that gets stuck while it is written to.
struct Stuck(mpsc::Sender<()>, mpsc::Receiver<()>);

impl From<Stuck> for Value {
    fn from(Stuck(reached, freed): Stuck) -> Self {
        reached.send(()).unwrap();
        let _ = freed.recv();
        Value::Null
    }
}

/// No choice gets saved before the result is dropped.
fn disk_stuck(fakes: &Fakes) -> mpsc::Sender<()> {
    let store = fakes.core.store.borrow().clone().unwrap();
    let ((reached, stuck), (free, freed)) = (mpsc::channel(), mpsc::channel());
    std::thread::spawn(move || store.set("modules", Stuck(reached, freed)));
    stuck.recv().unwrap();
    free
}

#[derive(Debug, PartialEq)]
enum Met {
    /// The pass over the modules comes to it.
    Pass,
    /// It waits for its turn, which comes.
    Turn,
    /// Its start ends.
    Started,
}

#[test]
fn a_module_that_could_not_be_saved_as_off_goes_on() {
    run(async {
        for met in [Met::Pass, Met::Turn, Met::Started] {
            let fakes = Fakes::new();
            let resume = json!({"fix": true});
            fakes.save_choices(
                json!({"display": {"enabled": true, "update": true, "resume": resume}}),
            );
            // before it in the pass
            let first = fakes.module(Name::Tdp);
            first.applies.set(met != Met::Pass);
            let display = fakes.module(Name::Display);
            display.applies.set(false);
            fakes.core.start().await;
            first.applies.set(true);
            display.applies.set(true);
            takes(&fakes, Name::Tdp, "start", 5);
            takes(&fakes, Name::Display, "start", 5);
            takes(&fakes, Name::Display, "restore", 1);
            let turn = match met {
                Met::Turn => Some(fakes.core.turn.lock().await),
                _ => None,
            };
            let core = fakes.core.clone();
            let pass = tokio::task::spawn_local(async move { core.controller_event().await });
            seconds(1).await;

            let slot = fakes.core.slot(Name::Display);
            let disk = disk_stuck(&fakes);
            let (settings, away) = (fakes.root.0.join("settings"), fakes.root.0.join("away"));
            std::fs::rename(&settings, &away).unwrap();
            fakes.root.write("settings", "a full disk");
            let (off, ()) = tokio::join!(fakes.switch("display", false), async {
                while slot.enabled() {
                    tokio::task::yield_now().await;
                }
                drop(turn);
                // the clock does not run by itself while something is being saved
                tokio::time::advance(Duration::from_secs(5)).await;
                pass.await.unwrap();
                while slot.starting.get() {
                    tokio::task::yield_now().await;
                }
                drop(disk);
            });
            off.unwrap_err();
            std::fs::remove_file(&settings).unwrap();
            std::fs::rename(&away, &settings).unwrap();
            seconds(60).await;
            let status = fakes.status("display");
            assert_eq!(status["ready"], true, "{met:?}: {status}");
            assert!(has(&fakes.did(), "display.restore"), "{met:?}");
            assert_eq!(fakes.saved("display"), json!({"enabled": true}));
        }
    });
}

/// Ask for each a second after the one before, the last once the module starts; what the last came to.
async fn asked(fakes: &Fakes, first: &[bool], last: bool) -> Value {
    for method in ["withdraw", "start"] {
        takes(fakes, Name::Wifi, method, 10);
    }
    let ask = |on: bool| {
        let (core, args) = (fakes.core.clone(), vec![json!("wifi"), json!(on)]);
        tokio::task::spawn_local(async move {
            core.call(Source::Decky, "modules_set_enabled", args).await
        })
    };
    let mut answers = vec![];
    for on in first {
        answers.push(ask(*on));
        seconds(1).await;
    }
    seconds(12 - first.len() as u64).await;
    answers.push(ask(last));
    for answer in answers {
        answer.await.unwrap().unwrap();
    }
    seconds(600).await;
    fakes.status("wifi")
}

#[test]
fn of_several_switches_the_last_counts() {
    run(async {
        // also both frontends turning it on, then one turning it off while it starts
        for first in [&[false, true, true][..], &[false, true, true, true]] {
            let fakes = started().await;
            let status = asked(&fakes, first, false).await;
            assert_eq!(status["enabled"], false, "{first:?}: {:?}", fakes.did());
            assert_eq!(fakes.saved("wifi"), json!({"enabled": false}));
        }
        let fakes = started().await;
        let first = [false, true, false];
        let status = asked(&fakes, &first, true).await;
        assert_eq!(status["ready"], true, "{:?}", fakes.did());
        assert_eq!(status["enabled"], true);
    });
}

#[test]
fn turned_on_again_while_off_is_being_saved_it_is_on() {
    run(async {
        let fakes = comes(Name::Fan, |fakes| {
            takes(fakes, Name::Fan, "start", 5);
            takes(fakes, Name::Fan, "fan_give_back", 5);
        })
        .await;
        seconds(4).await;
        let (off, on) = tokio::join!(fakes.switch("fan", false), async {
            seconds(2).await; // the start has ended
            fakes.switch("fan", true).await
        });
        off.unwrap();
        on.unwrap();
        seconds(60).await;
        let did = fakes.did();
        assert_eq!(did.last().unwrap(), "fan.start", "{did:?}");
        assert_eq!(fakes.saved("fan"), json!({"enabled": true}));
        assert_eq!(fakes.status("fan")["ready"], true);
    });
}

#[test]
fn a_band_policy_that_waits_for_wifi_outlasts_a_switch_and_a_failed_scan() {
    run(async {
        for switched in [true, false] {
            let fakes = updated();
            fakes.module(Name::Wifi).on("restore", |_, _| async {
                let answer = json!({"ok": false, "state": {"error": "no_wifi"}});
                crate::core::require_ok(&answer).map(|()| Value::Null)
            });
            fakes.core.start().await;
            seconds(1).await;
            if switched {
                fakes.switch("wifi", false).await.unwrap();
                fakes.switch("wifi", true).await.unwrap();
                fakes.did();
                seconds(50).await;
                let tries = ending(&fakes.did(), "wifi.restore");
                assert_eq!(tries, 2, "one wait at a time");
            } else {
                // the scan fails just when the policy is tried again
                seconds(13).await;
                let (plugins, away) = (fakes.root.0.join("plugins"), fakes.root.0.join("away"));
                std::fs::rename(&plugins, &away).unwrap();
                seconds(8).await;
                std::fs::rename(&away, &plugins).unwrap();
            }
            fakes.module(Name::Wifi).works("restore");
            seconds(30).await;
            assert_eq!(fakes.core.status()["latched"], false);
            assert_eq!(fakes.saved("wifi"), json!({"enabled": true}), "{switched}");
        }
    });
}

#[test]
fn a_panic_while_choices_come_back_or_hardware_is_given_back_ends_with_an_error() {
    run(async {
        const CRASHED: &str = "The module stopped unexpectedly.";
        let fakes = rgb_off().await;
        let rgb = fakes.module(Name::Rgb);
        rgb.on("restore", |_, _| async { panic!("a bug") });
        fakes.did();
        fakes.switch("rgb", true).await.unwrap_err();
        assert_eq!(fakes.did(), ["rgb.start", "rgb.restore", "rgb.unload"]);
        let status = fakes.status("rgb");
        assert!(status.get("starting").is_none());
        assert_eq!(status["pending"], true);
        assert!(status["error"].as_str().unwrap().contains(CRASHED));
        // it can be turned off, and what the user had is kept
        rgb.on("withdraw", |_, _| async { panic!("a bug") });
        fakes.switch("rgb", false).await.unwrap();
        let status = fakes.status("rgb");
        assert_eq!(status["pending"], true);
        assert!(status["error"].as_str().unwrap().contains(CRASHED));
        rgb.works("withdraw");
        rgb.works("restore");
        fakes.switch("rgb", false).await.unwrap();
        fakes.switch("rgb", true).await.unwrap();
        assert_eq!(fakes.status("rgb")["ready"], true);
        assert!(has(&fakes.did(), "rgb.restore"));

        // after an update it stays on, as after a start that panicked
        let fakes = updated();
        let wifi = fakes.module(Name::Wifi);
        wifi.on("restore", |_, _| async { panic!("a bug") });
        fakes.core.start().await;
        seconds(1).await;
        let status = fakes.status("wifi");
        assert_eq!(status["enabled"], true);
        assert_eq!(status["ready"], false);
        assert!(status.get("starting").is_none());
        assert!(status["error"].as_str().unwrap().contains(CRASHED));
    });
}

#[test]
fn a_panic_while_stopping_still_gives_the_hardware_back_in_time() {
    run(async {
        for method in ["unload", "uninstall", "withdraw", "resume"] {
            let fakes = started().await;
            let wifi = fakes.module(Name::Wifi);
            if method == "withdraw" {
                // only what is still to be given back is withdrawn at the stop
                wifi.fails("withdraw", "Busy.");
                fakes.switch("wifi", false).await.unwrap();
            }
            wifi.on(method, |_, _| async { panic!("a bug") });
            fakes.did();
            let began = Instant::now();
            fakes.core.unload().await;
            fakes.core.uninstall().await;
            assert!(began.elapsed() < Duration::from_secs(1), "{method}");
            let did = fakes.did();
            let last = match method {
                "withdraw" => "wifi.withdraw",
                _ => "wifi.uninstall",
            };
            assert!(has(&did, last), "{method}: {did:?}");
            assert_eq!(ending(&did, ".uninstall") + ending(&did, ".withdraw"), 9);
            let logged = match method {
                "withdraw" => "module_recovery_failed",
                "resume" => "band_policy_not_kept",
                _ => "module_stage_failed",
            };
            assert_eq!(event(&fakes, logged)["component"], "wifi", "{method}");
        }
    });
}
