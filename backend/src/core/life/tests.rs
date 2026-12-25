// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod races;
mod random;
mod settles;
mod shuffled;

use super::stop::STOP_LIMIT;
use super::*;
use crate::core::testing::{Fakes, op, run, vectors};
use crate::core::work::{PAUSED, PAUSED_TEXT, STOPPED};

/// Seconds of the paused clock.
async fn seconds(n: u64) {
    tokio::time::sleep(Duration::from_secs(n)).await;
}

/// The fake works on the hardware for `time`, whatever is asked of it meanwhile.
fn takes(fakes: &Fakes, name: Name, method: &'static str, time: u64) {
    fakes.module(name).on(method, move |_, _| async move {
        seconds(time).await;
        Ok(Value::Null)
    });
}

async fn started() -> Fakes {
    let fakes = Fakes::new();
    fakes.core.start().await;
    fakes.did();
    fakes
}

fn event(fakes: &Fakes, name: &str) -> Value {
    fakes.core.env.diag.find(name).unwrap_or_default()
}

/// Call without waiting for the answer.
fn begin(
    fakes: &Fakes,
    rpc: &'static str,
    arg: &str,
) -> tokio::task::JoinHandle<Result<Value, Error>> {
    let (core, args) = (fakes.core.clone(), vec![json!(arg)]);
    tokio::task::spawn_local(async move { core.call(Source::Decky, rpc, args).await })
}

fn install_predecessor(fakes: &Fakes) {
    std::fs::create_dir(fakes.root.0.join("plugins/LeGoTDP")).unwrap();
}

fn ending(did: &[String], with: &str) -> usize {
    did.iter().filter(|d| d.ends_with(with)).count()
}

fn has(did: &[String], what: &str) -> bool {
    did.iter().any(|d| d == what)
}

const STARTING: &str = "This module is still starting. Try again in a moment.";
const DISABLED: &str = "This module is disabled. Enable it in Manage modules.";

mod startup {
    use super::*;

    #[test]
    fn modules_start_one_at_a_time_and_a_failure_stays_alone() {
        run(async {
            let fakes = Fakes::new();
            fakes.module(Name::Tdp).fails("start", "No limits.");
            fakes.module(Name::Display).applies.set(false);
            fakes.core.start().await;
            let expected = "tdp.start tdp.unload fan.start vibration.start wifi.start rgb.start remap.start \
                            battery.start controller.start";
            assert_eq!(fakes.did().join(" "), expected);
            let status = fakes.status("tdp");
            assert_eq!(status["ready"], false);
            assert_eq!(status["error"], "No limits.");
            assert_eq!(fakes.status("display")["applicable"], false);
            let context = &event(&fakes, "startup_complete")["context"];
            assert_eq!(context["failed"], "tdp");
            assert_eq!(context["not_applicable"], "display");
            assert_eq!(
                context["ready"],
                "fan,vibration,wifi,rgb,remap,battery,controller"
            );
            let refused = fakes.call("get_settings", vec![]).await.unwrap_err();
            assert_eq!(
                refused,
                "This module could not start. Retry it in Manage modules."
            );
            let refused = fakes.call("display_get_state", vec![]).await.unwrap_err();
            assert_eq!(refused, "This module does not apply to this console.");
            // a retry ends what the failed start left, then starts
            fakes.module(Name::Tdp).works("start");
            fakes.switch("tdp", true).await.unwrap();
            assert_eq!(fakes.did(), ["tdp.unload", "tdp.start"]);
            assert_eq!(fakes.status("tdp")["ready"], true);
        });
    }

    #[test]
    fn a_bug_report_says_on_what_the_plugin_started() {
        run(async {
            let fakes = Fakes::new();
            let root = &fakes.root;
            root.write("proc/sys/kernel/osrelease", "6.16.12-valve\n");
            root.write("sys/class/dmi/id/bios_version", "RRCN15WW\n");
            root.write("sys/class/dmi/id/ec_firmware_release", "\n");
            let release = "NAME=\"SteamOS\"\nVERSION_ID=\"3.9.5\"\nBUILD_ID=\n";
            root.write("etc/os-release", release);
            fakes.core.start().await;
            assert_eq!(event(&fakes, "startup")["context"]["version"], "3.1.0");
            let context = &event(&fakes, "runtime")["context"];
            assert_eq!(context["kernel"], "6.16.12-valve");
            assert_eq!(context["model"], "83N0");
            assert_eq!(context["bios"], "RRCN15WW");
            assert_eq!(context["steamos"], "3.9.5");
            // what is empty is left out
            assert!(context["ec"].is_null() && context["steamos_build"].is_null());
        });
    }

    #[test]
    fn a_hung_start_holds_back_no_other_module() {
        run(async {
            let fakes = Fakes::new();
            takes(&fakes, Name::Fan, "start", 60);
            fakes.core.start().await;
            assert_eq!(fakes.did().len(), 9);
            let slow = event(&fakes, "module_start_slow");
            assert_eq!(slow["component"], "fan");
            assert_eq!(slow["context"]["seconds"], 15.0);
            assert_eq!(
                event(&fakes, "startup_complete")["context"]["starting"],
                "fan"
            );
            let status = fakes.status("fan");
            assert_eq!(status["ready"], false);
            assert_eq!(status["starting"], true);
            assert_eq!(
                fakes.call("fan_get_state", vec![]).await.unwrap_err(),
                STARTING
            );
            assert_eq!(
                fakes.switch("fan", true).await.unwrap_err(),
                "This module is still starting. Try again when it has finished."
            );
            fakes.call("get_settings", vec![]).await.unwrap();
            seconds(50).await;
            assert_eq!(fakes.status("fan")["ready"], true);
            assert!(fakes.status("fan").get("starting").is_none());
            assert_eq!(
                event(&fakes, "module_started_late")["context"]["seconds"],
                60.0
            );
            fakes.call("fan_get_state", vec![]).await.unwrap();
        });
    }

    #[test]
    fn calls_wait_for_startup_but_the_status_does_not() {
        run(async {
            let fakes = Fakes::new();
            takes(&fakes, Name::Tdp, "start", 3);
            let began = Instant::now();
            let timed = async |rpc| {
                let answer = fakes.call(rpc, vec![]).await.unwrap();
                (answer, began.elapsed().as_secs())
            };
            let (_, state, version) = tokio::join!(
                fakes.core.start(),
                timed("get_settings"),
                timed("get_version")
            );
            assert_eq!((state.1, version.1), (3, 0));
            assert_eq!(version.0["version"], "3.1.0");
        });
    }

    /// 2.5.0 opened the calls only after the choices were back: every page waited for the Wi-Fi change.
    #[test]
    fn bringing_choices_back_holds_back_only_its_module() {
        run(async {
            let fakes = Fakes::new();
            let resume = json!({"mode": "6ghz"});
            fakes
                .save_choices(json!({"wifi": {"enabled": true, "update": true, "resume": resume}}));
            takes(&fakes, Name::Wifi, "restore", 60);
            let began = Instant::now();
            fakes.core.start().await;
            fakes.call("get_settings", vec![]).await.unwrap();
            fakes.switch("rgb", false).await.unwrap();
            assert!(began.elapsed() < Duration::from_secs(1));
            assert_eq!(fakes.status("wifi")["starting"], true);
            assert_eq!(
                fakes.call("wifi_get_status", vec![]).await.unwrap_err(),
                STARTING
            );
            seconds(61).await;
            assert_eq!(fakes.status("wifi")["ready"], true);
            assert_eq!(fakes.saved("wifi"), json!({"enabled": true}));
        });
    }

    #[test]
    fn controllers_wait_for_an_updater_an_earlier_run_left() {
        run(async {
            let fakes = Fakes::new();
            fakes.root.write("proc/77/comm", "fwupdtool\n");
            fakes.core.start().await;
            assert_eq!(
                fakes.did().join(" "),
                "tdp.start fan.start display.start wifi.start battery.start"
            );
            let status = fakes.status("rgb");
            assert_eq!(status["maintenance"], true);
            assert!(status.get("starting").is_none(), "it waits: {status}");
            let paused = fakes.call("rgb_get_status", vec![]).await.unwrap_err();
            assert_eq!(paused, PAUSED_TEXT);
            std::fs::remove_dir_all(fakes.root.0.join("proc/77")).unwrap();
            seconds(3).await;
            assert_eq!(
                fakes.did().join(" "),
                "vibration.start rgb.start remap.start controller.start"
            );
            fakes.call("rgb_get_status", vec![]).await.unwrap();
        });
    }

    #[test]
    fn an_updater_that_never_ends_keeps_the_controllers_closed() {
        run(async {
            let fakes = Fakes::new();
            fakes.root.write("proc/77/comm", "fwupdtool\n");
            fakes.core.start().await;
            seconds(1900).await;
            assert!(event(&fakes, "startup_updater_timeout").is_object());
            assert!(fakes.core.env.shared.paused());
            assert!(!has(&fakes.did(), "rgb.start"));
        });
    }

    /// The checks need not fall on the limit itself.
    #[test]
    fn an_updater_is_given_up_also_when_a_check_comes_late() {
        run(async {
            let fakes = Fakes::new();
            fakes.root.write("proc/77/comm", "fwupdtool\n");
            fakes.core.start().await;
            seconds(1).await;
            tokio::time::advance(Duration::from_secs(4)).await; // past a check: from here they are at odd seconds
            seconds(1900).await;
            assert!(event(&fakes, "startup_updater_timeout").is_object());
        });
    }

    #[test]
    fn a_module_that_comes_where_none_applied_starts() {
        run(async {
            let fakes = Fakes::new();
            for name in Name::ALL {
                fakes.module(name).applies.set(false);
            }
            fakes.core.start().await;
            assert!(fakes.did().is_empty());
            fakes.module(Name::Rgb).applies.set(true);
            fakes.core.controller_event().await;
            assert_eq!(fakes.did(), ["rgb.start"]);
        });
    }

    #[test]
    fn what_is_still_to_be_given_back_waits_for_its_hardware_and_for_an_updater() {
        run(async {
            let fakes = Fakes::new();
            let pending = json!({"enabled": false, "pending": true, "resume": {}});
            fakes.save_choices(json!({"display": pending, "rgb": pending}));
            fakes.module(Name::Display).applies.set(false);
            fakes.root.write("proc/77/comm", "fwupdtool\n");
            fakes.core.start().await;
            seconds(60).await;
            let did = fakes.did();
            assert_eq!(ending(&did, ".unload") + ending(&did, ".withdraw"), 0);
            std::fs::remove_dir_all(fakes.root.0.join("proc/77")).unwrap();
            seconds(3).await;
            assert!(has(&fakes.did(), "rgb.withdraw"));
            assert_eq!(fakes.saved("rgb"), json!({"enabled": false}));
            assert_eq!(fakes.saved("display"), pending);
        });
    }

    #[test]
    fn a_module_whose_hardware_appears_later_starts_then() {
        run(async {
            let fakes = Fakes::new();
            let vibration = fakes.module(Name::Vibration);
            vibration.applies.set(false);
            fakes.core.start().await;
            fakes.did();
            fakes.core.controller_event().await;
            assert!(fakes.did().is_empty());
            vibration.applies.set(true);
            fakes.core.controller_event().await;
            assert_eq!(fakes.did(), ["vibration.start"]);
            let now = event(&fakes, "modules_now_applicable");
            assert_eq!(now["context"]["modules"], "vibration");
            fakes.call("vibe_get_settings", vec![]).await.unwrap();
        });
    }

    #[test]
    fn a_module_that_comes_during_startup_starts_once() {
        run(async {
            let fakes = Fakes::new();
            let rgb = fakes.module(Name::Rgb);
            rgb.applies.set(false);
            let comes = async {
                while fakes.core.device().is_none() {
                    tokio::task::yield_now().await;
                }
                rgb.applies.set(true);
                fakes.core.controller_event().await;
            };
            tokio::join!(fakes.core.start(), comes);
            assert_eq!(ending(&fakes.did(), "rgb.start"), 1);
            assert_eq!(fakes.status("rgb")["ready"], true);
        });
    }

    #[test]
    fn of_two_modules_that_come_the_second_is_not_ready_before_its_turn() {
        run(async {
            let fakes = Fakes::new();
            for name in [Name::Vibration, Name::Rgb] {
                fakes.module(name).applies.set(false);
            }
            fakes.core.start().await;
            fakes.did();
            for name in [Name::Vibration, Name::Rgb] {
                fakes.module(name).applies.set(true);
            }
            takes(&fakes, Name::Vibration, "start", 3);
            let core = fakes.core.clone();
            let event = tokio::task::spawn_local(async move { core.controller_event().await });
            seconds(1).await;
            let rgb = fakes.status("rgb");
            assert_eq!(
                (&rgb["ready"], &rgb["starting"]),
                (&json!(false), &json!(true))
            );
            let refused = fakes.call("rgb_get_status", vec![]).await.unwrap_err();
            assert_eq!(refused, STARTING);
            // turned on by hand meanwhile it would start twice
            let refused = fakes.switch("rgb", true).await.unwrap_err();
            assert_eq!(
                refused,
                "This module is still starting. Try again when it has finished."
            );
            event.await.unwrap();
            assert_eq!(fakes.did(), ["vibration.start", "rgb.start"]);
            assert_eq!(fakes.status("rgb")["ready"], true);
        });
    }

    /// A Go 1 whose controllers' driver binds after Decky started.
    #[cfg(unix)]
    #[test]
    fn a_driver_that_binds_later_is_told() {
        run(async {
            let fakes = Fakes::new();
            fakes.module(Name::Rgb).applies.set(false);
            fakes.core.start().await;
            let told = || fakes.core.status()["device"]["controller_driver"] == true;
            assert!(!told());
            let driver = "sys/bus/hid/drivers/hid-lenovo-go";
            fakes.root.write(&format!("{driver}/bind"), "");
            let pad = "sys/bus/hid/devices/0003:17EF:61EB.0001";
            fakes.root.write(&format!("{pad}/uevent"), "");
            let link = fakes.root.0.join(pad).join("driver");
            std::os::unix::fs::symlink(fakes.root.0.join(driver), link).unwrap();
            fakes.module(Name::Rgb).applies.set(true);
            fakes.core.controller_event().await;
            assert!(told());
        });
    }

    #[test]
    fn a_module_that_panics_is_not_ready_and_hurts_no_other() {
        run(async {
            let fakes = Fakes::new();
            fakes
                .module(Name::Tdp)
                .on("start", |_, _| async { panic!("a bug") });
            fakes.core.start().await;
            assert_eq!(fakes.status("tdp")["ready"], false);
            assert_eq!(fakes.status("fan")["ready"], true);
        });
    }
}

mod switching {
    use super::*;

    #[test]
    fn off_survives_a_restart_and_on_brings_the_choices_back() {
        run(async {
            let resume = json!({"control_enabled": true});
            let fakes = started().await;
            let rgb = fakes.module(Name::Rgb);
            rgb.on("resume", |_, _| async {
                Ok(json!({"control_enabled": true}))
            });
            let status = fakes.switch("rgb", false).await.unwrap();
            assert_eq!(status["rgb"]["enabled"], false);
            assert_eq!(fakes.did(), ["rgb.resume", "rgb.unload", "rgb.withdraw"]);
            assert_eq!(
                fakes.saved("rgb"),
                json!({"enabled": false, "resume": resume})
            );
            assert_eq!(
                fakes.call("rgb_get_status", vec![]).await.unwrap_err(),
                DISABLED
            );
            fakes.switch("rgb", false).await.unwrap();
            assert!(fakes.did().is_empty(), "off already");

            let fakes = fakes.restart();
            fakes.core.start().await;
            assert!(!has(&fakes.did(), "rgb.start"));
            let restored: Rc<RefCell<Vec<Value>>> = Rc::default();
            let seen = restored.clone();
            fakes.module(Name::Rgb).on("restore", move |_, args| {
                seen.borrow_mut().extend(args);
                async { Ok(Value::Null) }
            });
            fakes.switch("rgb", true).await.unwrap();
            assert_eq!(fakes.did(), ["rgb.start", "rgb.restore"]);
            assert_eq!(*restored.borrow(), [resume]);
            assert_eq!(fakes.saved("rgb"), json!({"enabled": true}));
            fakes.switch("rgb", true).await.unwrap();
            assert!(fakes.did().is_empty(), "on already");
        });
    }

    #[test]
    fn hardware_not_given_back_stays_pending_until_it_is() {
        run(async {
            let fakes = started().await;
            fakes
                .module(Name::Battery)
                .fails("withdraw", "Still limited.");
            fakes.switch("battery", false).await.unwrap();
            let status = fakes.status("battery");
            assert_eq!(status["pending"], true);
            assert_eq!(status["error"], "Still limited.");
            assert_eq!(
                fakes.switch("battery", true).await.unwrap_err(),
                "Retry disabling this module to finish restoration first."
            );
            let fakes = fakes.restart();
            fakes
                .module(Name::Battery)
                .fails("withdraw", "Still limited.");
            fakes.core.start().await;
            seconds(1).await;
            let did = fakes.did();
            assert!(has(&did, "battery.withdraw") && !has(&did, "battery.start"));
            assert_eq!(fakes.status("battery")["pending"], true);
            fakes.module(Name::Battery).works("withdraw");
            fakes.switch("battery", false).await.unwrap();
            assert_eq!(fakes.saved("battery"), json!({"enabled": false}));
        });
    }

    /// Half given back, the module no longer says what the user had.
    #[test]
    fn a_second_try_to_turn_off_keeps_what_the_first_saved() {
        run(async {
            let fakes = started().await;
            let battery = fakes.module(Name::Battery);
            let resume = json!({"managed": true});
            battery.on("resume", |_, _| async { Ok(json!({"managed": true})) });
            battery.fails("withdraw", "Still limited.");
            fakes.switch("battery", false).await.unwrap();
            assert_eq!(fakes.saved("battery")["resume"], resume);
            battery.on("resume", |_, _| async { Ok(json!({"managed": false})) });
            battery.works("withdraw");
            fakes.did();
            fakes.switch("battery", false).await.unwrap();
            assert_eq!(fakes.did(), ["battery.unload", "battery.withdraw"]);
            let off = json!({"enabled": false, "resume": resume});
            assert_eq!(fakes.saved("battery"), off);
        });
    }

    /// What the hardware says after the first try is not what the user had.
    #[test]
    fn a_second_try_to_turn_off_keeps_also_that_there_was_nothing_to_bring_back() {
        run(async {
            let fakes = started().await;
            let battery = fakes.module(Name::Battery);
            battery.fails("withdraw", "Still limited.");
            fakes.switch("battery", false).await.unwrap();
            assert_eq!(fakes.saved("battery")["pending"], true);
            battery.on("resume", |_, _| async { Ok(json!({"managed": true})) });
            battery.works("withdraw");
            fakes.did();
            fakes.switch("battery", false).await.unwrap();
            assert_eq!(fakes.did(), ["battery.unload", "battery.withdraw"]);
            assert_eq!(fakes.saved("battery"), json!({"enabled": false}));
        });
    }

    #[test]
    fn a_failed_start_no_longer_matters_once_the_module_is_off() {
        run(async {
            let fakes = Fakes::new();
            fakes.module(Name::Tdp).fails("start", "No limits.");
            fakes.core.start().await;
            assert_eq!(fakes.status("tdp")["error"], "No limits.");
            fakes.switch("tdp", false).await.unwrap();
            assert_eq!(fakes.status("tdp")["error"], "");
        });
    }

    #[test]
    fn a_choice_that_cannot_be_saved_changes_nothing() {
        run(async {
            let fakes = started().await;
            fakes.switch("rgb", false).await.unwrap();
            std::fs::remove_dir_all(fakes.root.0.join("settings")).unwrap();
            fakes.root.write("settings", "a file");
            fakes.did();
            fakes.switch("tdp", false).await.unwrap_err();
            assert_eq!(fakes.did(), ["tdp.resume"]);
            assert_eq!(fakes.status("tdp")["enabled"], true);
            fakes.call("get_settings", vec![]).await.unwrap();
            fakes.did();
            // the fan goes back to the firmware all the same
            fakes.switch("fan", false).await.unwrap_err();
            assert_eq!(fakes.did(), ["fan.fan_give_back", "fan.resume"]);
        });
    }

    #[test]
    fn a_module_that_does_not_come_back_on_is_cleaned_up_first() {
        run(async {
            let fakes = started().await;
            let remap = fakes.module(Name::Remap);
            remap.on("resume", |_, _| async { Ok(json!({"enabled": true})) });
            fakes.switch("remap", false).await.unwrap();
            remap.fails("restore", "InputPlumber is not running.");
            fakes.did();
            assert_eq!(
                fakes.switch("remap", true).await.unwrap_err(),
                "InputPlumber is not running."
            );
            assert_eq!(
                fakes.did(),
                ["remap.start", "remap.restore", "remap.unload"]
            );
            let saved = fakes.saved("remap");
            assert_eq!(saved["pending"], true);
            assert_eq!(saved["resume"], json!({"enabled": true}));
            let error = &fakes.status("remap")["error"];
            assert_eq!(error, "InputPlumber is not running.");
        });
    }

    #[test]
    fn a_module_whose_start_fails_when_turned_on_is_off_with_the_reason() {
        run(async {
            let fakes = started().await;
            fakes.switch("tdp", false).await.unwrap();
            fakes.module(Name::Tdp).fails("start", "No limits.");
            let refused = fakes.switch("tdp", true).await.unwrap_err();
            assert_eq!(refused, "No limits.");
            let saved = fakes.saved("tdp");
            assert_eq!(saved["enabled"], false);
            assert_eq!(saved["pending"], true);
            assert_eq!(fakes.status("tdp")["error"], "No limits.");
        });
    }

    #[test]
    fn turning_off_during_a_hung_start_is_done_when_it_ends() {
        run(async {
            let fakes = Fakes::new();
            takes(&fakes, Name::Fan, "start", 60);
            fakes.core.start().await;
            fakes.did();
            let began = Instant::now();
            fakes.switch("fan", false).await.unwrap();
            assert!(began.elapsed() < Duration::from_secs(1));
            assert_eq!(fakes.did(), ["fan.fan_give_back", "fan.resume"]);
            assert_eq!(fakes.saved("fan")["pending"], true);
            seconds(60).await;
            assert_eq!(fakes.did(), ["fan.unload", "fan.withdraw"]);
            assert_eq!(fakes.saved("fan"), json!({"enabled": false}));
        });
    }

    #[test]
    fn turning_off_while_on_is_being_saved_is_done_too() {
        run(async {
            let fakes = Fakes::new();
            let resume = json!({"control_enabled": true});
            fakes.save_choices(json!({"rgb": {"enabled": true, "update": true, "resume": resume}}));
            let core = fakes.core.clone();
            let off = tokio::task::spawn_local(async move {
                let slot = core.slot(Name::Rgb);
                while !slot.starting.get() || slot.choice() != Choice::on() {
                    tokio::task::yield_now().await;
                }
                let args = vec![json!("rgb"), json!(false)];
                core.call(Source::Decky, "modules_set_enabled", args).await
            });
            fakes.core.start().await;
            off.await.unwrap().unwrap();
            seconds(1).await;
            assert_eq!(fakes.saved("rgb"), json!({"enabled": false}));
            assert!(has(&fakes.did(), "rgb.withdraw"));
        });
    }

    #[test]
    fn a_slow_switch_holds_back_only_its_module() {
        run(async {
            let fakes = started().await;
            takes(&fakes, Name::Wifi, "withdraw", 30);
            let began = Instant::now();
            let (off, other) = tokio::join!(fakes.switch("wifi", false), async {
                seconds(1).await;
                let refused = fakes.call("wifi_get_status", vec![]).await.unwrap_err();
                fakes.call("get_settings", vec![]).await.unwrap();
                fakes.switch("rgb", false).await.unwrap();
                (refused, began.elapsed())
            });
            off.unwrap();
            assert_eq!(other.0, DISABLED);
            assert!(other.1 < Duration::from_secs(2));
            assert_eq!(fakes.status("wifi")["enabled"], false);
        });
    }

    #[test]
    fn wrong_arguments_are_refused() {
        run(async {
            let fakes = started().await;
            for args in [
                vec![json!("x"), json!(true)],
                vec![json!("tdp"), json!(1)],
                vec![],
            ] {
                let refused = fakes.call("modules_set_enabled", args).await.unwrap_err();
                assert_eq!(refused, "Invalid module or enabled value.");
            }
        });
    }

    #[test]
    fn lost_or_invalid_choices_start_nothing_by_themselves() {
        run(async {
            let fakes = Fakes::new();
            fakes.root.write("settings/module_settings.json", "{");
            fakes.core.start().await;
            assert!(fakes.did().is_empty());
            assert_eq!(fakes.status("fan")["error"], LOST_CHOICES);

            let fakes = Fakes::new();
            fakes.save_choices(
                json!({"tdp": {"enabled": true, "resume": 1}, "fan": {"enabled": "yes"},
                "rgb": {"enabled": true}}),
            );
            fakes.core.start().await;
            let did = fakes.did();
            assert!(has(&did, "rgb.start") && has(&did, "wifi.start"));
            assert!(!has(&did, "tdp.start") && !has(&did, "fan.start"));
            assert_eq!(fakes.status("tdp")["error"], INVALID_CHOICE);
        });
    }

    /// The file may be fine: switching one module must not turn off the others in it.
    #[cfg(unix)]
    #[test]
    fn choices_that_could_not_be_read_at_the_start_stay_as_saved() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            return;
        }
        run(async {
            let fakes = Fakes::new();
            let wifi = json!({"enabled": true, "update": true, "resume": {"mode": "6ghz"}});
            fakes.save_choices(
                json!({"tdp": {"enabled": true}, "fan": {"enabled": false}, "wifi": wifi}),
            );
            let file = fakes.root.0.join("settings/module_settings.json");
            let allow = |mode| {
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            allow(0o000);
            fakes.core.start().await;
            assert!(fakes.did().is_empty());
            assert_eq!(fakes.status("wifi")["error"], LOST_CHOICES);
            fakes.switch("fan", true).await.unwrap_err();
            assert_eq!(fakes.status("fan")["error"], LOST_CHOICES);

            allow(0o600);
            fakes.switch("fan", true).await.unwrap();
            for (name, saved) in [
                ("tdp", json!({"enabled": true})),
                ("fan", json!({"enabled": true})),
                ("wifi", wifi),
                ("battery", Value::Null),
            ] {
                assert_eq!(fakes.saved(name), saved, "{name}");
            }
            assert_eq!(
                fakes.status("tdp")["enabled"],
                false,
                "off until the next start"
            );

            // damaged as well, which shows only now: nothing the user had turned off comes back. A good one without
            // choices is that of a first install: none are made up.
            let off = json!({"enabled": false, "error": LOST_CHOICES});
            for (text, others) in [
                ("{\"modules\": {\"tdp\"", off.clone()),
                ("{\"modules\": []}", off),
                ("{}", Value::Null),
            ] {
                let fakes = Fakes::new();
                fakes.save_choices(json!({"tdp": {"enabled": false}}));
                let file = fakes.root.0.join("settings/module_settings.json");
                let mode = |mode| std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(&file, mode(0o000)).unwrap();
                fakes.core.start().await;
                std::fs::set_permissions(&file, mode(0o600)).unwrap();
                std::fs::write(&file, text).unwrap();
                fakes.switch("battery", true).await.unwrap();
                assert_eq!(fakes.saved("battery"), json!({"enabled": true}));
                for name in ["tdp", "fan", "wifi"] {
                    assert_eq!(fakes.saved(name), others, "{name} {text}");
                }
            }
        });
    }
}

mod band {
    use super::*;

    fn updated() -> Fakes {
        let fakes = Fakes::new();
        let resume = json!({"mode": "6ghz"});
        fakes.save_choices(json!({"wifi": {"enabled": true, "update": true, "resume": resume}}));
        fakes
    }

    fn refuse(fakes: &Fakes, code: &'static str) {
        let wifi = fakes.module(Name::Wifi);
        wifi.on("restore", move |_, _| async move {
            let answer = json!({"ok": false, "error": "Not connected.", "state": {"error": code}});
            crate::core::require_ok(&answer).map(|()| Value::Null)
        });
    }

    fn tries(fakes: &Fakes) -> usize {
        ending(&fakes.did(), "wifi.restore")
    }

    #[test]
    fn the_policy_is_tried_again_until_wifi_is_back() {
        run(async {
            let fakes = updated();
            refuse(&fakes, "no_wifi");
            fakes.core.start().await;
            seconds(50).await;
            assert_eq!(tries(&fakes), 3);
            assert_eq!(fakes.status("wifi")["ready"], true, "it works meanwhile");
            fakes.module(Name::Wifi).works("restore");
            seconds(20).await;
            assert_eq!(fakes.saved("wifi"), json!({"enabled": true}));
            let restored = event(&fakes, "band_policy_restored");
            assert_eq!(restored["context"]["attempts"], 3);
        });
    }

    #[test]
    fn after_six_refusals_or_one_failure_the_next_start_tries() {
        run(async {
            for (code, expected) in [("no_wifi", 7), ("apply_failed", 1)] {
                let fakes = updated();
                refuse(&fakes, code);
                fakes.core.start().await;
                seconds(600).await;
                assert_eq!(tries(&fakes), expected, "{code}");
                assert!(event(&fakes, "band_policy_restore_postponed").is_object());
                assert_eq!(fakes.saved("wifi")["update"], true);
            }
        });
    }

    #[test]
    fn a_new_choice_of_the_user_replaces_it() {
        run(async {
            let fakes = updated();
            refuse(&fakes, "no_wifi");
            fakes.core.start().await;
            seconds(1).await;
            let wifi = fakes.module(Name::Wifi);
            wifi.on("wifi_set_band_policy", |_, _| async {
                Ok(dk::rpc::ok(None))
            });
            let args = vec![json!("auto"), json!(false)];
            fakes.call("wifi_set_band_policy", args).await.unwrap();
            assert_eq!(fakes.saved("wifi"), json!({"enabled": true}));
            tries(&fakes);
            seconds(600).await;
            assert_eq!(tries(&fakes), 0);
        });
    }

    #[test]
    fn only_a_new_policy_that_was_accepted_replaces_it() {
        run(async {
            let fakes = updated();
            refuse(&fakes, "no_wifi");
            fakes.core.start().await;
            seconds(1).await;
            let kept = fakes.saved("wifi");
            assert_eq!(kept["resume"], json!({"mode": "6ghz"}));
            let wifi = fakes.module(Name::Wifi);
            wifi.on("wifi_get_status", |_, _| async {
                Ok(dk::rpc::ok(Some(json!({}))))
            });
            fakes.call("wifi_get_status", vec![]).await.unwrap();
            assert_eq!(fakes.saved("wifi"), kept);
            wifi.on("wifi_set_band_policy", |_, _| async {
                Ok(dk::rpc::fail("Not connected.", None))
            });
            let args = vec![json!("auto"), json!(false)];
            let refused = fakes.call("wifi_set_band_policy", args).await;
            assert_eq!(refused.unwrap_err(), "Not connected.");
            assert_eq!(fakes.saved("wifi"), kept);
        });
    }

    #[test]
    fn it_is_not_tried_again_beside_a_predecessor() {
        run(async {
            let fakes = updated();
            refuse(&fakes, "no_wifi");
            fakes.core.start().await;
            seconds(1).await;
            assert_eq!(tries(&fakes), 1);
            install_predecessor(&fakes);
            seconds(600).await;
            assert_eq!(tries(&fakes), 0);
        });
    }

    #[test]
    fn a_policy_that_does_not_apply_now_does_not_keep_wifi_off() {
        run(async {
            let fakes = Fakes::new();
            let resume = json!({"mode": "6ghz"});
            fakes.save_choices(json!({"wifi": {"enabled": false, "resume": resume}}));
            fakes.core.start().await;
            refuse(&fakes, "unsupported_backend");
            fakes.switch("wifi", true).await.unwrap();
            seconds(1).await;
            assert_eq!(fakes.status("wifi")["ready"], true);
            assert_eq!(fakes.status("wifi")["enabled"], true);
            assert_eq!(fakes.saved("wifi")["resume"], resume, "it waits");
            fakes.module(Name::Wifi).works("restore");
            seconds(20).await;
            assert_eq!(fakes.saved("wifi"), json!({"enabled": true}));

            // a choice of the user ends the wait
            refuse(&fakes, "no_wifi");
            fakes.save_choices(json!({"wifi": {"enabled": false, "resume": resume}}));
            let fakes = fakes.restart();
            fakes.core.start().await;
            refuse(&fakes, "no_wifi");
            fakes.switch("wifi", true).await.unwrap();
            seconds(1).await;
            let wifi = fakes.module(Name::Wifi);
            wifi.on("wifi_set_band_policy", |_, _| async {
                Ok(dk::rpc::ok(None))
            });
            let args = vec![json!("off"), json!(false)];
            fakes.call("wifi_set_band_policy", args).await.unwrap();
            assert_eq!(fakes.saved("wifi"), json!({"enabled": true}));
            tries(&fakes);
            seconds(600).await;
            assert_eq!(tries(&fakes), 0);
        });
    }

    #[test]
    fn an_uninstall_keeps_it_for_the_updated_plugin() {
        run(async {
            let fakes = started().await;
            let wifi = fakes.module(Name::Wifi);
            wifi.on("resume", |_, _| async { Ok(json!({"mode": "6ghz"})) });
            fakes.core.unload().await;
            fakes.core.uninstall().await;
            let kept = json!({"enabled": true, "update": true, "resume": {"mode": "6ghz"}});
            assert_eq!(fakes.saved("wifi"), kept);
        });
    }

    #[test]
    fn a_policy_that_waits_survives_an_update() {
        run(async {
            let fakes = Fakes::new();
            let resume = json!({"band_policy": "6ghz"});
            fakes.save_choices(json!({"wifi": {"enabled": false, "resume": resume}}));
            fakes.core.start().await;
            refuse(&fakes, "no_wifi");
            fakes
                .module(Name::Wifi)
                .on("resume", |_, _| async { Ok(json!({"band_policy": "off"})) });
            fakes.switch("wifi", true).await.unwrap();
            seconds(1).await;
            assert_eq!(fakes.saved("wifi")["resume"], resume);
            // off and on again beside it: the live state is not what the user chose
            fakes.switch("wifi", false).await.unwrap();
            assert_eq!(fakes.saved("wifi")["resume"], resume);
            fakes.switch("wifi", true).await.unwrap();
            fakes.core.unload().await;
            fakes.core.uninstall().await;
            assert_eq!(fakes.saved("wifi")["resume"], resume);
        });
    }

    #[test]
    fn a_switch_beside_a_late_start_does_not_wait_for_the_limit() {
        run(async {
            let fakes = started().await;
            fakes.switch("rgb", false).await.unwrap();
            takes(&fakes, Name::Vibration, "start", 1);
            for name in [Name::Vibration, Name::Controller] {
                let slot = fakes.core.slot(name);
                slot.running.set(false); // still to be started
            }
            fakes.did();
            let began = tokio::time::Instant::now();
            let core = fakes.core.clone();
            let late = tokio::task::spawn_local(async move {
                core.start_modules(&[Name::Vibration, Name::Controller])
                    .await;
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            fakes.switch("rgb", true).await.unwrap();
            late.await.unwrap();
            assert!(began.elapsed() < Duration::from_secs(5));
            let did = fakes.did();
            assert!(has(&did, "vibration.start") && has(&did, "controller.start"));
        });
    }

    #[test]
    fn hardware_that_came_during_an_updater_starts_after_it() {
        run(async {
            let fakes = Fakes::new();
            fakes.module(Name::Rgb).applies.set(false);
            fakes.core.start().await;
            let env = &fakes.core.env;
            let (work, _) = op(env, Name::Vibration, Kind::Work);
            fakes.root.write("proc/77/comm", "steamos-firmwar\n");
            env.clock.advance(Duration::from_secs(3));
            work.controller().err().unwrap();
            seconds(1).await;
            fakes.module(Name::Rgb).applies.set(true);
            fakes.core.controller_event().await;
            std::fs::remove_dir_all(fakes.root.0.join("proc/77")).unwrap();
            env.clock.advance(Duration::from_secs(60));
            seconds(600).await;
            assert!(!env.shared.paused());
            let did = fakes.did();
            assert!(has(&did, "rgb.start"));
        });
    }

    #[test]
    fn a_full_disk_does_not_turn_off_a_module_that_started_late() {
        run(async {
            let fakes = Fakes::new();
            takes(&fakes, Name::Rgb, "start", 20);
            fakes.core.start().await;
            let _ = std::fs::remove_dir_all(fakes.root.0.join("settings"));
            fakes.root.write("settings", "a file");
            seconds(30).await;
            let rgb = fakes.status("rgb");
            assert_eq!(rgb["ready"], true);
            assert_eq!(rgb["enabled"], true);
            assert_eq!(rgb["pending"], false);
        });
    }
}

mod stopping {
    use super::*;

    /// 2.5.0 waited for the running Wi-Fi change before it put anything back, and was killed after 5 s.
    #[test]
    fn a_running_wifi_change_holds_back_no_other_module() {
        run(async {
            let fakes = started().await;
            takes(&fakes, Name::Wifi, "wifi_rescan_and_reconnect", 60);
            let _call = begin(&fakes, "wifi_rescan_and_reconnect", "high");
            seconds(1).await;
            fakes.did();
            let began = Instant::now();
            fakes.core.unload().await;
            let did = fakes.did();
            assert_eq!(did[0], "fan.closing");
            let first = did.iter().find(|d| d.ends_with(".unload")).unwrap();
            assert_eq!(first, "fan.unload");
            assert_eq!(ending(&did, ".unload"), 8, "all but Wi-Fi: {did:?}");
            assert!(began.elapsed() >= STOP_LIMIT);
            let late = event(&fakes, "module_stop_timeout");
            assert_eq!(late["context"]["modules"], "wifi");
            fakes.core.uninstall().await;
            let took = began.elapsed();
            assert!(took < Duration::from_millis(4800), "{took:?}");
            assert_eq!(ending(&fakes.did(), ".uninstall"), 8);
            let late = event(&fakes, "module_uninstall_timeout");
            assert_eq!(late["context"]["modules"], "wifi");
        });
    }

    #[test]
    fn a_change_that_listens_to_the_stop_is_unloaded_in_time() {
        run(async {
            let fakes = started().await;
            let wifi = fakes.module(Name::Wifi);
            wifi.on("wifi_rescan_and_reconnect", |op, _| async move {
                op.sleep(Duration::from_secs(60)).await?;
                Ok(Value::Null)
            });
            let call = begin(&fakes, "wifi_rescan_and_reconnect", "high");
            seconds(1).await;
            fakes.did();
            let began = Instant::now();
            fakes.core.unload().await;
            assert!(began.elapsed() < Duration::from_secs(1));
            assert_eq!(ending(&fakes.did(), ".unload"), 9);
            let error = call.await.unwrap().unwrap_err();
            assert_eq!(error.message(), "Companion is stopping.");
            let late = fakes.call("get_settings", vec![]).await.unwrap_err();
            let text = "Companion is paused. Restart Decky or the console to resume safely.";
            assert_eq!(late, text);
        });
    }

    #[test]
    fn a_hung_start_is_never_unloaded_beside_itself() {
        run(async {
            let fakes = Fakes::new();
            takes(&fakes, Name::Fan, "start", 60);
            fakes.core.start().await;
            fakes.did();
            fakes.core.unload().await;
            assert_eq!(ending(&fakes.did(), ".unload"), 8);
            seconds(60).await;
            assert_eq!(fakes.did(), ["fan.unload"]);
        });
    }

    #[test]
    fn a_stop_during_startup_starts_nothing_more() {
        run(async {
            let fakes = Fakes::new();
            fakes.module(Name::Fan).on("start", |op, _| async move {
                op.sleep(Duration::from_secs(10)).await?;
                Ok(Value::Null)
            });
            let began = Instant::now();
            tokio::join!(fakes.core.start(), async {
                seconds(1).await;
                fakes.core.unload().await;
            });
            assert!(began.elapsed() < Duration::from_secs(2));
            let did = fakes.did();
            assert!(
                !has(&did, "vibration.start") && has(&did, "fan.unload"),
                "{did:?}"
            );
            assert!(event(&fakes, "module_start_failed").is_null());
            assert!(event(&fakes, "module_start_stopped").is_object());
        });
    }

    #[test]
    fn a_restore_cut_short_is_done_at_the_next_start() {
        run(async {
            let fakes = Fakes::new();
            let saved = json!({"enabled": true, "update": true, "resume": {"mode": "6ghz"}});
            fakes.save_choices(json!({"wifi": saved}));
            fakes.module(Name::Wifi).on("restore", |op, _| async move {
                op.sleep(Duration::from_secs(60)).await?;
                Ok(Value::Null)
            });
            fakes.core.start().await;
            seconds(1).await;
            fakes.core.unload().await;
            fakes.core.uninstall().await;
            assert_eq!(fakes.saved("wifi"), saved);
            let fakes = fakes.restart();
            fakes.core.start().await;
            seconds(1).await;
            assert!(has(&fakes.did(), "wifi.restore"));
            assert_eq!(fakes.saved("wifi"), json!({"enabled": true}));
        });
    }

    #[test]
    fn an_uninstall_finishes_what_is_pending_and_leaves_what_is_off() {
        run(async {
            let fakes = started().await;
            fakes.switch("rgb", false).await.unwrap();
            fakes.module(Name::Battery).fails("withdraw", "No.");
            fakes.switch("battery", false).await.unwrap();
            fakes.module(Name::Battery).works("withdraw");
            fakes.module(Name::Tdp).fails("uninstall", "No.");
            fakes.core.unload().await;
            fakes.did();
            fakes.core.uninstall().await;
            let did = fakes.did();
            assert!(!did.iter().any(|d| d.starts_with("rgb.")));
            assert!(has(&did, "battery.withdraw"));
            assert!(has(&did, "controller.uninstall"), "a failure stays alone");
            assert_eq!(fakes.saved("battery"), json!({"enabled": false}));
            assert_eq!(event(&fakes, "module_stage_failed")["component"], "tdp");
        });
    }

    #[test]
    fn an_update_does_not_turn_wifi_on() {
        run(async {
            let fakes = started().await;
            fakes.switch("wifi", false).await.unwrap();
            fakes.core.unload().await;
            fakes.core.uninstall().await;
            assert_eq!(fakes.saved("wifi"), json!({"enabled": false}));
        });
    }

    /// A download or a report runs beside the modules' queues.
    #[test]
    fn a_stop_waits_for_the_work_beside_the_modules() {
        run(async {
            let fakes = started().await;
            takes(&fakes, Name::Tdp, "retry_extras", 2);
            let call = begin(&fakes, "retry_extras", "x");
            seconds(1).await;
            let began = Instant::now();
            fakes.core.unload().await;
            let took = began.elapsed().as_millis();
            assert!((900..3000).contains(&took), "{took}");
            assert!(event(&fakes, "shutdown_extras_timeout").is_null());
            call.await.unwrap().unwrap();
        });
    }

    /// With Wi-Fi's change the whole limit is gone before that work is looked at.
    #[test]
    fn that_work_gets_a_moment_also_after_the_limit() {
        run(async {
            let fakes = started().await;
            takes(&fakes, Name::Wifi, "wifi_rescan_and_reconnect", 60);
            let tdp = fakes.module(Name::Tdp);
            tdp.on("retry_extras", |_, _| async {
                tokio::time::sleep(STOP_LIMIT + Duration::from_millis(1050)).await;
                Ok(Value::Null)
            });
            let _wifi = begin(&fakes, "wifi_rescan_and_reconnect", "high");
            let _extras = begin(&fakes, "retry_extras", "x");
            seconds(1).await;
            fakes.core.unload().await;
            assert!(event(&fakes, "module_stop_timeout").is_object());
            assert!(event(&fakes, "shutdown_extras_timeout").is_null());
        });
    }

    #[test]
    fn what_is_off_or_does_not_apply_is_not_unloaded() {
        run(async {
            let fakes = Fakes::new();
            fakes.module(Name::Display).applies.set(false);
            fakes.core.start().await;
            fakes.switch("rgb", false).await.unwrap();
            fakes.did();
            fakes.core.unload().await;
            let did = fakes.did();
            assert_eq!(ending(&did, ".unload"), 7, "{did:?}");
            assert!(!has(&did, "rgb.unload") && !has(&did, "display.unload"));
        });
    }

    #[test]
    fn the_log_is_complete_and_closed_when_the_stop_ends() {
        run(async {
            let fakes = Fakes::new();
            std::fs::create_dir_all(fakes.root.0.join("var/log")).unwrap();
            fakes.core.start().await;
            fakes.core.unload().await;
            let diag = &fakes.core.env.diag;
            diag.event("plugin", "after").log();
            diag.close(); // an open one would write it now
            let log = fakes.root.read("var/log/legiongo2companion/events.jsonl");
            let last = serde_json::from_str::<Value>(log.lines().last().unwrap()).unwrap();
            assert_eq!(last["event"], "shutdown_completed");
        });
    }

    #[test]
    fn threads_end_before_their_module_is_given_back() {
        use std::sync::atomic::{AtomicBool, Ordering};
        run(async {
            let fakes = started().await;
            let ended = Arc::new(AtomicBool::new(false));
            let done = ended.clone();
            let rgb = fakes.module(Name::Rgb);
            rgb.on("unload", move |op, _| {
                let done = done.clone();
                tokio::task::spawn_local(async move {
                    let work = op.blocking(move |_| {
                        std::thread::sleep(Duration::from_millis(80));
                        done.store(true, Ordering::SeqCst);
                        Ok(())
                    });
                    work.await
                });
                // the module does not wait for it
                async {
                    tokio::task::yield_now().await;
                    Ok(Value::Null)
                }
            });
            let seen = Rc::new(Cell::new(false));
            let saw = seen.clone();
            rgb.on("withdraw", move |_, _| {
                saw.set(ended.load(Ordering::SeqCst));
                async { Ok(Value::Null) }
            });
            fakes.switch("rgb", false).await.unwrap();
            assert!(seen.get());
        });
    }
}

mod guard {
    use super::*;

    const CONFLICT: &str = "All Companion modules are paused. Uninstall LeGoTDP in Decky Settings, then restart Decky \
                            or the console.";

    #[test]
    fn with_a_predecessor_installed_nothing_starts_until_a_restart() {
        run(async {
            let fakes = Fakes::new();
            install_predecessor(&fakes);
            fakes.core.start().await;
            let status = fakes.call("get_version", vec![]).await.unwrap();
            assert_eq!(status["blocked"], true);
            assert_eq!(status["standalone_plugins"], json!(["LeGoTDP"]));
            assert_eq!(status["message"], CONFLICT);
            for rpc in [
                "get_settings",
                "modules_set_enabled",
                "updates_check",
                "save_device_report",
            ] {
                let refused = fakes.call(rpc, vec![]).await.unwrap_err();
                assert_eq!(refused, CONFLICT, "{rpc}");
            }
            let firmware = fakes.call("firmware_get_status", vec![]).await;
            assert_ne!(
                firmware,
                Err(CONFLICT.to_owned()),
                "how an update went is always told"
            );
            std::fs::remove_dir(fakes.root.0.join("plugins/LeGoTDP")).unwrap();
            seconds(6).await;
            let status = fakes.core.status();
            assert_eq!(status["blocked"], true);
            assert_eq!(status["restart_required"], true);
            fakes.core.unload().await;
            fakes.core.uninstall().await;
            let did = fakes.did();
            assert_eq!(
                ending(&did, ".closing"),
                did.len(),
                "it owned nothing: {did:?}"
            );
        });
    }

    #[test]
    fn a_predecessor_installed_later_stops_every_module_once() {
        run(async {
            let fakes = started().await;
            install_predecessor(&fakes);
            seconds(6).await;
            let did = fakes.did();
            assert_eq!(did[0], "fan.closing");
            assert_eq!(ending(&did, ".unload"), 9);
            let refused = fakes.call("get_settings", vec![]).await.unwrap_err();
            assert_eq!(refused, CONFLICT);
            seconds(20).await;
            assert!(fakes.did().is_empty());
            let sent = fakes.sent.lock().unwrap();
            assert!(sent.iter().all(|(event, _)| event == "companion_guard"));
            let blocked = sent.iter().filter(|(_, s)| s["blocked"] == true);
            assert_eq!(blocked.count(), 1);
        });
    }

    /// What the other plugin set since is not put back.
    #[test]
    fn an_uninstall_beside_a_predecessor_touches_nothing() {
        run(async {
            let fakes = started().await;
            install_predecessor(&fakes);
            seconds(6).await;
            fakes.core.unload().await;
            fakes.did();
            fakes.core.uninstall().await;
            assert!(fakes.did().is_empty());
        });
    }

    #[test]
    fn hardware_that_comes_while_the_scan_fails_starts_nothing() {
        run(async {
            let fakes = Fakes::new();
            fakes.module(Name::Rgb).applies.set(false);
            fakes.core.start().await;
            fakes.did();
            let (plugins, away) = (fakes.root.0.join("plugins"), fakes.root.0.join("away"));
            std::fs::rename(&plugins, &away).unwrap();
            seconds(6).await;
            fakes.module(Name::Rgb).applies.set(true);
            fakes.core.controller_event().await;
            assert!(fakes.did().is_empty());
        });
    }

    /// RGB's hardware came while the folder of the plugins could not be read; the folder is at the second path.
    async fn came_unscanned() -> (Fakes, std::path::PathBuf, std::path::PathBuf) {
        let fakes = Fakes::new();
        fakes.module(Name::Rgb).applies.set(false);
        fakes.core.start().await;
        fakes.did();
        let (plugins, away) = (fakes.root.0.join("plugins"), fakes.root.0.join("away"));
        std::fs::rename(&plugins, &away).unwrap();
        seconds(6).await;
        fakes.module(Name::Rgb).applies.set(true);
        fakes.core.controller_event().await;
        assert_eq!(fakes.core.status()["latched"], false);
        assert_eq!(fakes.status("rgb")["ready"], false);
        (fakes, plugins, away)
    }

    #[test]
    fn hardware_that_came_while_the_scan_failed_starts_after_a_clean_one() {
        run(async {
            let (fakes, plugins, away) = came_unscanned().await;
            std::fs::rename(&away, &plugins).unwrap();
            seconds(7).await;
            assert_eq!(fakes.did(), ["rgb.start"]);
            assert_eq!(fakes.status("rgb")["ready"], true);
            fakes.call("rgb_get_status", vec![]).await.unwrap();
            fakes.did();
            fakes.core.controller_event().await;
            seconds(300).await;
            assert!(fakes.did().is_empty());
        });
    }

    #[test]
    fn hardware_that_came_while_the_scan_failed_never_starts_beside_a_predecessor() {
        run(async {
            let (fakes, plugins, away) = came_unscanned().await;
            std::fs::rename(&away, &plugins).unwrap();
            install_predecessor(&fakes);
            seconds(60).await;
            assert_eq!(fakes.core.status()["latched"], true);
            assert!(!has(&fakes.did(), "rgb.start"));
            assert_eq!(fakes.status("rgb")["ready"], false);
        });
    }

    #[test]
    fn hardware_that_came_while_the_scan_failed_never_starts_once_it_failed_for_good() {
        run(async {
            let (fakes, plugins, away) = came_unscanned().await;
            seconds(20).await;
            std::fs::rename(&away, &plugins).unwrap();
            seconds(60).await;
            assert_eq!(fakes.core.status()["latched"], true);
            assert!(!has(&fakes.did(), "rgb.start"));
            assert_eq!(fakes.status("rgb")["ready"], false);
        });
    }

    #[test]
    fn a_stop_ends_the_wait_for_a_clean_scan() {
        run(async {
            let (fakes, plugins, away) = came_unscanned().await;
            fakes.core.unload().await;
            std::fs::rename(&away, &plugins).unwrap();
            seconds(60).await;
            assert!(!has(&fakes.did(), "rgb.start"));
            assert_eq!(fakes.status("rgb")["ready"], false);
        });
    }

    #[test]
    fn the_first_call_scans_and_the_later_ones_use_the_last_scan() {
        run(async {
            let fakes = Fakes::new();
            install_predecessor(&fakes);
            let status = fakes.call("get_version", vec![]).await.unwrap();
            assert_eq!(status["standalone_plugins"], json!(["LeGoTDP"]));

            let fakes = started().await;
            install_predecessor(&fakes);
            fakes.call("get_settings", vec![]).await.unwrap();
        });
    }

    /// Scans run every 5 s, and a failed one has tried three times.
    #[test]
    fn two_failed_scans_do_not_stop_the_modules_yet() {
        run(async {
            let fakes = started().await;
            let (plugins, away) = (fakes.root.0.join("plugins"), fakes.root.0.join("away"));
            std::fs::rename(&plugins, &away).unwrap();
            seconds(11).await;
            let status = fakes.core.status();
            assert_eq!(status["blocked"], true);
            assert_eq!(status["latched"], false);
            assert!(fakes.did().is_empty());
            let guard = event(&fakes, "guard");
            assert_eq!(guard["context"]["reason"], "inspection_unavailable");
            seconds(6).await;
            assert_eq!(fakes.core.status()["latched"], true);
            assert_eq!(ending(&fakes.did(), ".unload"), 9);
        });
    }

    #[test]
    fn a_failing_scan_closes_the_calls_and_three_stop_the_modules() {
        run(async {
            let fakes = started().await;
            let (plugins, away) = (fakes.root.0.join("plugins"), fakes.root.0.join("away"));
            std::fs::rename(&plugins, &away).unwrap();
            seconds(6).await;
            let refused = fakes.call("get_settings", vec![]).await.unwrap_err();
            let start = "Companion is paused: installed plugins could not be verified. ";
            assert!(refused.starts_with(start), "{refused}");
            assert!(fakes.did().is_empty());
            std::fs::rename(&away, &plugins).unwrap();
            seconds(6).await;
            fakes.call("get_settings", vec![]).await.unwrap();
            fakes.did();
            std::fs::rename(&plugins, &away).unwrap();
            seconds(20).await;
            assert_eq!(ending(&fakes.did(), ".unload"), 9);
            std::fs::rename(&away, &plugins).unwrap();
            seconds(6).await;
            assert_eq!(fakes.core.status()["latched"], true);
        });
    }
}

mod admission {
    use super::*;

    #[test]
    fn every_call_belongs_to_the_module_it_did_in_2_5_0() {
        let owners = vectors("owners");
        assert_eq!(owners.len(), 80);
        for case in owners {
            let rpc = case["rpc"].as_str().unwrap();
            let module = calls::owner(rpc).map(Name::as_str);
            assert_eq!(module, case["module"].as_str(), "{rpc}");
        }
    }

    /// When each of these calls, made at once, ended.
    async fn ends<const N: usize>(fakes: &Fakes, rpcs: [&'static str; N]) -> Vec<u64> {
        let began = Instant::now();
        let calls = rpcs.map(|rpc| begin(fakes, rpc, "x"));
        let mut ends = vec![];
        for call in calls {
            let ended = tokio::task::spawn_local(async move {
                call.await.unwrap().unwrap();
                began.elapsed().as_secs()
            });
            ends.push(ended);
        }
        let mut seconds = vec![];
        for end in ends {
            seconds.push(end.await.unwrap());
        }
        seconds
    }

    #[test]
    fn a_modules_calls_are_serial_and_those_of_others_are_not() {
        run(async {
            let fakes = started().await;
            takes(&fakes, Name::Wifi, "wifi_get_status", 10);
            let rpcs = ["wifi_get_status", "wifi_get_status", "rgb_get_status"];
            assert_eq!(ends(&fakes, rpcs).await, [10, 20, 0]);
            // the pads' battery levels and the remapper use the same device
            takes(
                &fakes,
                Name::Controller,
                "battery_get_controller_levels",
                10,
            );
            let rpcs = [
                "battery_get_controller_levels",
                "remap_get_status",
                "battery_get_status",
            ];
            assert_eq!(ends(&fakes, rpcs).await, [10, 10, 0]);
            // a download runs beside the limits
            takes(&fakes, Name::Tdp, "retry_extras", 10);
            assert_eq!(
                ends(&fakes, ["retry_extras", "get_settings"]).await,
                [10, 0]
            );
        });
    }

    #[test]
    fn a_call_goes_on_when_its_caller_goes_away() {
        run(async {
            let fakes = started().await;
            let done = Rc::new(Cell::new(false));
            let end = done.clone();
            fakes.module(Name::Rgb).on("rgb_set_effect", move |_, _| {
                let end = end.clone();
                async move {
                    seconds(5).await;
                    end.set(true);
                    Ok(Value::Null)
                }
            });
            let call = fakes.call("rgb_set_effect", vec![json!("solid")]);
            let left = tokio::time::timeout(Duration::from_secs(1), call).await;
            assert!(left.is_err());
            fakes.call("rgb_get_status", vec![]).await.unwrap();
            assert!(done.get(), "the next call waited for it");
        });
    }

    #[test]
    fn without_controllers_their_battery_levels_say_why() {
        run(async {
            let fakes = Fakes::new();
            fakes.module(Name::Controller).applies.set(false);
            fakes.core.start().await;
            let levels = fakes.call("battery_get_controller_levels", vec![]).await;
            let levels = levels.unwrap();
            assert_eq!(
                levels["reason"],
                "This console has no supported controllers."
            );
            assert_eq!(levels["left"], Value::Null);
        });
    }

    #[test]
    fn the_panel_is_open_while_either_frontend_says_so() {
        run(async {
            let fakes = started().await;
            let seen: Rc<RefCell<Vec<Value>>> = Rc::default();
            let active = seen.clone();
            fakes
                .module(Name::Tdp)
                .on("set_panel_active", move |_, args| {
                    active.borrow_mut().extend(args);
                    async { Ok(Value::Null) }
                });
            let say = async |source, active: Value| {
                let args = vec![active];
                fakes.core.call(source, "set_panel_active", args).await
            };
            say(Source::Decky, json!(true)).await.unwrap();
            say(Source::Desktop, json!(true)).await.unwrap();
            say(Source::Decky, json!(false)).await.unwrap();
            tokio::time::advance(Duration::from_secs(90)).await;
            say(Source::Decky, json!(false)).await.unwrap();
            assert_eq!(*seen.borrow(), [true, true, true, false].map(Value::from));
            let error = say(Source::Decky, json!(1)).await.unwrap_err();
            assert_eq!(error.message(), "active must be a boolean");
        });
    }

    #[test]
    fn maintenance_waits_for_the_controllers_then_closes_them() {
        run(async {
            let fakes = started().await;
            takes(&fakes, Name::Rgb, "rgb_set_effect", 2);
            let _call = begin(&fakes, "rgb_set_effect", "solid");
            seconds(1).await;
            let (old, _) = op(&fakes.core.env, Name::Rgb, Kind::Work);
            let began = Instant::now();
            let maintenance = fakes.core.maintenance().await.unwrap();
            assert_eq!(began.elapsed().as_secs(), 1);
            for rpc in ["remap_get_status", "battery_get_controller_levels"] {
                assert_eq!(fakes.call(rpc, vec![]).await.unwrap_err(), PAUSED_TEXT);
            }
            let refused = fakes.switch("controller", false).await.unwrap_err();
            assert_eq!(refused, PAUSED_TEXT);
            fakes.call("battery_get_status", vec![]).await.unwrap();
            fakes.switch("wifi", false).await.unwrap();
            assert!(fakes.core.controllers_open().is_err());
            assert!(fakes.core.maintenance().await.is_err());
            drop(maintenance);
            fakes.call("remap_get_status", vec![]).await.unwrap();
            assert!(old.check().is_err(), "work from before it may not go on");
        });
    }

    #[test]
    fn maintenance_leaves_the_firmware_calls_and_the_report_open() {
        run(async {
            let fakes = started().await;
            let _maintenance = fakes.core.maintenance().await.unwrap();
            for rpc in ["firmware_install", "save_device_report"] {
                assert!(fakes.core.admit(rpc, &[]).is_ok(), "{rpc}");
            }
            // only a switch names a module
            for args in [vec![], vec![json!("wifi")]] {
                let refused = fakes.core.admit("updates_download", &args).unwrap_err();
                assert_eq!(refused.message(), PAUSED_TEXT);
            }
        });
    }

    #[test]
    fn a_download_reaches_the_updater() {
        run(async {
            let fakes = started().await;
            // refused before anything is asked of the network
            let refused = fakes
                .call("updates_download", vec![json!("x"), json!("stable")])
                .await;
            let text = "The version must be a stable X.Y.Z number.";
            assert_eq!(refused.unwrap_err(), text);
        });
    }

    /// 2.5.0 looked for one only at its start and went on writing the pads while Steam or Discover updated them.
    #[test]
    fn an_updater_that_begins_later_pauses_the_controllers_until_it_ends() {
        run(async {
            let fakes = started().await;
            let env = &fakes.core.env;
            let (work, _) = op(env, Name::Rgb, Kind::Work);
            drop(work.controller().unwrap());
            fakes.root.write("proc/77/comm", "steamos-firmwar\n");
            env.clock.advance(Duration::from_secs(3));
            let refused = work.controller().err().unwrap();
            assert_eq!(refused.message(), PAUSED_TEXT);
            fakes.call("wifi_get_status", vec![]).await.unwrap();
            seconds(1).await;
            assert!(event(&fakes, "controllers_wait_for_updater").is_object());
            assert_eq!(fakes.status("rgb")["maintenance"], true);
            let paused = fakes.call("rgb_get_status", vec![]).await.unwrap_err();
            assert_eq!(paused, PAUSED_TEXT);
            seconds(3600).await;
            assert!(env.shared.paused(), "for as long as it runs");
            std::fs::remove_dir_all(fakes.root.0.join("proc/77")).unwrap();
            seconds(3).await;
            fakes.call("rgb_get_status", vec![]).await.unwrap();
            assert!(work.controller().is_err(), "old work may not go on");
            assert!(op(env, Name::Rgb, Kind::Work).0.controller().is_ok());
            assert!(fakes.did().iter().all(|d| !d.ends_with(".start")));
        });
    }

    /// The panel asks for it at every wake, when SteamOS may look for updates; the vibration's own watch does it later.
    #[test]
    fn a_reapply_that_meets_an_updater_is_answered_and_not_refused() {
        run(async {
            let fakes = started().await;
            let vibration = fakes.module(Name::Vibration);
            vibration.on("vibe_reapply", |op, _| async move {
                op.controller().map(|_| Value::Null)
            });
            let reapply = || fakes.core.call(Source::Decky, "vibe_reapply", vec![]);
            assert_eq!(reapply().await.unwrap()["ok"], true);
            fakes.root.write("proc/77/comm", "fwupdmgr\n");
            fakes.core.env.clock.advance(Duration::from_secs(3));
            // the first one finds the updater, the next one the pause
            for _ in 0..2 {
                let answer = reapply().await.unwrap();
                assert_eq!(answer, json!({"ok": false, "error": PAUSED_TEXT}));
                seconds(1).await;
            }
            assert_eq!(ending(&fakes.did(), ".vibe_reapply"), 2);
            fakes.call("vibe_get_settings", vec![]).await.unwrap_err();
            let other = fakes.core.call(Source::Decky, "vibe_get_settings", vec![]);
            assert_eq!(other.await.unwrap_err().name(), PAUSED);
        });
    }

    #[test]
    fn a_module_whose_start_met_an_updater_starts_after_it() {
        run(async {
            let fakes = Fakes::new();
            let root = fakes.root.0.clone();
            fakes.module(Name::Rgb).on("start", move |op, _| {
                let comm = root.join("proc/77/comm");
                async move {
                    if op.env.clock.now().as_secs() == 1000 {
                        std::fs::create_dir_all(comm.parent().unwrap()).unwrap();
                        std::fs::write(comm, "fwupdmgr\n").unwrap();
                        op.env.clock.advance(Duration::from_secs(5));
                    }
                    op.controller().map(|_| Value::Null)
                }
            });
            fakes.core.start().await;
            assert_eq!(fakes.status("rgb")["ready"], false);
            std::fs::remove_dir_all(fakes.root.0.join("proc/77")).unwrap();
            seconds(5).await;
            assert_eq!(fakes.status("rgb")["ready"], true);
        });
    }

    #[test]
    fn choices_an_updater_kept_waiting_come_back_after_it() {
        run(async {
            let fakes = started().await;
            let root = fakes.root.0.clone();
            let rgb = fakes.module(Name::Rgb);
            rgb.on("resume", |_, _| async {
                Ok(json!({"control_enabled": true}))
            });
            fakes.switch("rgb", false).await.unwrap();
            let first = Rc::new(std::cell::Cell::new(true));
            rgb.on("restore", move |op, _| {
                let comm = root.join("proc/77/comm");
                let first = first.replace(false);
                async move {
                    if first {
                        std::fs::create_dir_all(comm.parent().unwrap()).unwrap();
                        std::fs::write(comm, "fwupdmgr\n").unwrap();
                        op.env.clock.advance(Duration::from_secs(5));
                    }
                    op.controller().map(|_| Value::Null)
                }
            });
            let _ = fakes.switch("rgb", true).await;
            assert_ne!(fakes.saved("rgb"), json!({"enabled": true}));
            std::fs::remove_dir_all(fakes.root.0.join("proc/77")).unwrap();
            seconds(60).await;
            assert_eq!(fakes.saved("rgb"), json!({"enabled": true}));
        });
    }

    #[test]
    fn maintenance_gives_up_when_the_controllers_stay_busy() {
        run(async {
            let fakes = started().await;
            takes(&fakes, Name::Rgb, "rgb_set_effect", 60);
            let _call = begin(&fakes, "rgb_set_effect", "solid");
            seconds(1).await;
            let error = fakes.core.maintenance().await.err().unwrap();
            let text = "Controller settings are still being applied. Try again.";
            assert_eq!(error.message(), text);
            fakes.call("remap_get_status", vec![]).await.unwrap();
        });
    }
}

mod answers {
    use super::*;

    #[test]
    fn changes_are_logged_with_how_they_went() {
        run(async {
            let fakes = started().await;
            let rgb = fakes.module(Name::Rgb);
            rgb.on("rgb_set_effect", |_, args| async move {
                match args[0].as_str().unwrap() {
                    "good" => Ok(dk::rpc::ok(None)),
                    "plain" => Ok(json!(1)),
                    "bad" => Ok(dk::rpc::fail("Not confirmed.", None)),
                    "refused" => {
                        Ok(json!({"ok": false, "error": "No.", "state": {"error": "no_wifi"}}))
                    }
                    "failed" => {
                        Ok(json!({"ok": false, "error": "No.", "state": {"error": "apply_failed"}}))
                    }
                    "stopped" => Err(Error::new(STOPPED, "Companion is stopping.").into_refusal()),
                    _ => Err(Error::new("ModeConflict", "Two modes.")),
                }
            });
            let cases = [
                ("good", "rpc_completed", "succeeded"),
                ("plain", "rpc_completed", "returned"),
                ("bad", "rpc_failed", "not_confirmed"),
                ("refused", "rpc_completed", "refused"),
                ("failed", "rpc_failed", "not_confirmed"),
                ("stopped", "rpc_completed", "refused"),
                ("private", "rpc_failed", "not_confirmed"),
            ];
            for (how, action, outcome) in cases {
                let before = fakes.core.env.diag.records().len();
                let _ = fakes.call("rgb_set_effect", vec![json!(how)]).await;
                let records = fakes.core.env.diag.records().split_off(before);
                let names: Vec<&Value> = records.iter().map(|r| &r["event"]).collect();
                assert_eq!(names, ["rpc_started", action], "{how}");
                assert_eq!(records[1]["context"]["outcome"], outcome, "{how}");
                assert_eq!(records[0]["operation_id"], records[1]["operation_id"]);
                assert!(
                    !format!("{records:?}").contains("private"),
                    "no argument is logged"
                );
            }
        });
    }

    #[test]
    fn a_modules_own_answer_is_passed_on_as_it_is() {
        run(async {
            let fakes = started().await;
            let answer = dk::rpc::fail("Not confirmed.", Some(json!({"enabled": false})));
            let own = answer.clone();
            fakes.module(Name::Rgb).on("rgb_set_effect", move |_, _| {
                let own = own.clone();
                async { Ok(own) }
            });
            let passed = fakes.core.call(Source::Decky, "rgb_set_effect", vec![]);
            assert_eq!(passed.await.unwrap(), answer);
        });
    }

    #[test]
    fn a_refusal_is_passed_on_without_what_only_the_core_reads() {
        run(async {
            let fakes = started().await;
            fakes.module(Name::Rgb).on("rgb_set_effect", |_, _| async {
                let answer = json!({"ok": false, "error": "No.", "state": {"error": "no_wifi"}});
                crate::core::require_ok(&answer).map(|()| Value::Null)
            });
            let call = fakes.core.call(Source::Decky, "rgb_set_effect", vec![]);
            let error = call.await.unwrap_err();
            assert!(error.is_refusal() && error.message() == "No.");
            assert!(error.extra().is_empty(), "{:?}", error.extra());
        });
    }

    #[test]
    fn a_failure_is_not_passed_on_as_a_refusal() {
        run(async {
            let fakes = started().await;
            fakes.module(Name::Rgb).on("rgb_set_effect", |_, _| async {
                Err(Error::new("ModeConflict", "Two modes."))
            });
            let call = fakes.core.call(Source::Decky, "rgb_set_effect", vec![]);
            let error = call.await.unwrap_err();
            assert_eq!(
                (error.name(), error.message()),
                ("ModeConflict", "Two modes.")
            );
            assert!(!error.is_refusal());
        });
    }

    #[test]
    fn a_call_and_what_its_module_logs_share_an_id_a_caller_and_a_length() {
        run(async {
            for (source, name) in [(Source::Decky, "decky"), (Source::Desktop, "desktop")] {
                let fakes = started().await;
                let rgb = fakes.module(Name::Rgb);
                rgb.on("rgb_set_effect", |op, _| async move {
                    seconds(2).await;
                    op.event("effect_applied").log();
                    Ok(Value::Null)
                });
                let call = fakes.core.call(source, "rgb_set_effect", vec![]);
                call.await.unwrap();
                let completed = event(&fakes, "rpc_completed");
                assert_eq!(completed["context"]["source"], name);
                let ms = completed["context"]["duration_ms"].as_f64().unwrap();
                assert!((1999.0..2100.0).contains(&ms), "{ms}");
                let applied = event(&fakes, "effect_applied");
                assert!(applied["operation_id"].is_string());
                assert_eq!(applied["operation_id"], completed["operation_id"]);
            }
        });
    }

    #[test]
    fn a_read_that_answers_a_failure_is_logged_once() {
        run(async {
            let fakes = started().await;
            let rgb = fakes.module(Name::Rgb);
            rgb.on("rgb_get_status", |_, _| async {
                Ok(dk::rpc::fail("No rings.", None))
            });
            for _ in 0..3 {
                fakes.call("rgb_get_status", vec![]).await.unwrap_err();
            }
            let records = fakes.core.env.diag.records().into_iter();
            let calls = records.map(|r| r["event"].clone());
            let calls = calls.filter(|event| event.as_str().unwrap().starts_with("rpc_"));
            assert_eq!(Vec::from_iter(calls), ["rpc_health"]);
        });
    }

    #[test]
    fn reads_are_logged_only_when_they_begin_to_fail_or_work_again() {
        run(async {
            let fakes = started().await;
            let rgb = fakes.module(Name::Rgb);
            for _ in 0..3 {
                fakes.call("rgb_get_status", vec![]).await.unwrap();
            }
            rgb.fails("rgb_get_status", "No rings.");
            for _ in 0..3 {
                fakes.call("rgb_get_status", vec![]).await.unwrap_err();
            }
            rgb.works("rgb_get_status");
            fakes.call("rgb_get_status", vec![]).await.unwrap();
            let records = fakes.core.env.diag.records().into_iter();
            let health: Vec<Value> = records
                .filter(|r| r["event"] == "rpc_health")
                .map(|r| r["context"]["status"].clone())
                .collect();
            assert_eq!(health, ["failed", "ok"]);
        });
    }
}
