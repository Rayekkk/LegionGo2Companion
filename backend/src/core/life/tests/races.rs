// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! A stop, a predecessor or an updater that comes while a module starts or waits for its turn.

use super::*;

/// Stop the plugin while `held` keeps a module's queue for another second.
async fn unload_while(fakes: &Fakes, held: Held) {
    tokio::join!(fakes.core.unload(), async {
        seconds(1).await;
        drop(held);
    });
}

fn waiting() -> Choice {
    Choice {
        resume: Map::from_iter([("control_enabled".to_owned(), json!(true))]),
        ..Choice::on()
    }
}

#[test]
fn a_module_still_to_be_given_back_is_left_to_the_next_start_by_a_stop() {
    run(async {
        let fakes = Fakes::new();
        let pending = json!({"enabled": false, "pending": true, "resume": {}});
        fakes.save_choices(json!({ "rgb": pending }));
        let held = fakes.core.hold(&[Name::Rgb]).await;
        fakes.core.start().await;
        unload_while(&fakes, held).await;
        let did = fakes.did();
        assert!(has(&did, "rgb.unload") && !has(&did, "rgb.withdraw"));
        assert_eq!(fakes.saved("rgb"), pending);
        let fakes = fakes.restart();
        fakes.core.start().await;
        seconds(1).await;
        assert!(has(&fakes.did(), "rgb.withdraw"));
        assert_eq!(fakes.saved("rgb"), json!({"enabled": false}));
    });
}

#[test]
fn a_choice_that_waits_for_its_turn_is_not_brought_back_after_a_stop() {
    run(async {
        let fakes = started().await;
        let slot = fakes.core.slot(Name::Rgb);
        slot.choice.replace(Some(waiting()));
        let held = fakes.core.hold(&[Name::Rgb]).await;
        fakes.core.settle(Name::Rgb);
        unload_while(&fakes, held).await;
        let did = fakes.did();
        assert!(has(&did, "rgb.unload") && !has(&did, "rgb.restore"));
        assert_eq!(slot.choice(), waiting());
    });
}

#[test]
fn an_updater_that_ends_turns_no_module_on() {
    run(async {
        let fakes = started().await;
        let rgb = fakes.module(Name::Rgb);
        rgb.on("resume", |_, _| async { Ok(json!({"enabled": true})) });
        fakes.switch("rgb", false).await.unwrap();
        let off = fakes.saved("rgb");
        fakes.did();
        let env = &fakes.core.env;
        let (work, _) = op(env, Name::Vibration, Kind::Work);
        fakes.root.write("proc/77/comm", "steamos-firmwar\n");
        env.clock.advance(Duration::from_secs(3));
        work.controller().err().unwrap();
        seconds(1).await;
        std::fs::remove_dir_all(fakes.root.0.join("proc/77")).unwrap();
        seconds(5).await;
        assert!(!env.shared.paused());
        assert!(fakes.did().is_empty());
        assert_eq!(fakes.saved("rgb"), off);
    });
}

#[test]
fn a_predecessor_installed_during_startup_stops_the_rest_of_it() {
    run(async {
        let fakes = Fakes::new();
        takes(&fakes, Name::Fan, "start", 12);
        takes(&fakes, Name::Vibration, "unload", 20);
        tokio::join!(fakes.core.start(), async {
            seconds(1).await;
            install_predecessor(&fakes);
            // the fan has started, and vibration still stops
            seconds(13).await;
            assert_eq!(fakes.core.status()["blocked"], true);
            let vibration = fakes.status("vibration");
            assert!(vibration.get("starting").is_none(), "{vibration}");
        });
        seconds(1).await;
        let did = fakes.did();
        assert!(has(&did, "fan.start") && has(&did, "fan.unload"));
        assert!(!has(&did, "vibration.start"), "{did:?}");
    });
}

#[test]
fn a_late_start_brings_the_choices_back_unless_a_predecessor_came() {
    run(async {
        for conflict in [false, true] {
            let fakes = Fakes::new();
            let saved = waiting().to_json();
            fakes.save_choices(json!({ "rgb": saved }));
            takes(&fakes, Name::Rgb, "start", 30);
            fakes.core.start().await;
            if conflict {
                install_predecessor(&fakes);
            }
            seconds(20).await;
            let expected = match conflict {
                true => saved,
                false => json!({"enabled": true}),
            };
            assert_eq!(has(&fakes.did(), "rgb.restore"), !conflict);
            assert_eq!(fakes.saved("rgb"), expected);
        }
    });
}

/// Off, with what the user had, and nothing of it done to the hardware.
fn stayed_off(fakes: &Fakes, name: Name) {
    let (key, did) = (name.as_str(), fakes.did());
    for step in ["start", "restore"] {
        assert!(!has(&did, &format!("{key}.{step}")), "{did:?}");
    }
    let own = |d: &&String| d.starts_with(&format!("{key}."));
    let last = did.iter().rfind(own).unwrap();
    assert_eq!(*last, format!("{key}.withdraw"));
    let off = json!({"enabled": false, "resume": waiting().resume});
    assert_eq!(fakes.saved(key), off);
    let status = fakes.status(key);
    assert_eq!(status["enabled"], false);
    assert!(status.get("starting").is_none());
    assert!(event(fakes, "module_started_late").is_null());
}

#[test]
fn a_module_turned_off_just_before_its_turn_does_not_start() {
    run(async {
        let cases = [
            (Name::Rgb, "resume"),
            (Name::Remap, "resume"), // shares its queue with the controller module
            (Name::Fan, "fan_set_enabled"),
        ];
        for (name, slow) in cases {
            // the second is longer than a start may hold back the next module
            for time in [5, 40] {
                let fakes = Fakes::new();
                for failed in [name, Name::Controller] {
                    fakes.module(failed).fails("start", "Busy.");
                }
                fakes.core.start().await;
                for failed in [name, Name::Controller] {
                    fakes.module(failed).works("start");
                }
                let module = fakes.module(name);
                module.on("resume", |_, _| async {
                    Ok(Value::Object(waiting().resume))
                });
                module.on(slow, move |_, _| async move {
                    seconds(time).await;
                    Ok(Value::Object(waiting().resume))
                });
                fakes.did();
                let (off, ()) = tokio::join!(fakes.switch(name.as_str(), false), async {
                    seconds(1).await;
                    fakes.core.start_modules(&[name, Name::Controller]).await;
                });
                off.unwrap();
                seconds(90).await;
                assert_eq!(fakes.status("controller")["ready"], true);
                stayed_off(&fakes, name);
            }
        }
    });
}

#[test]
fn a_module_turned_off_while_it_waits_for_its_turn_does_not_start() {
    run(async {
        for time in [5, 40] {
            let fakes = Fakes::new();
            fakes.save_choices(json!({"rgb": waiting().to_json()}));
            fakes.module(Name::Rgb).fails("start", "Busy.");
            fakes.core.start().await;
            fakes.module(Name::Rgb).works("start");
            fakes.did();
            let held = fakes.core.hold(&[Name::Rgb]).await;
            tokio::join!(fakes.core.start_modules(&[Name::Rgb]), async {
                seconds(1).await;
                fakes.switch("rgb", false).await.unwrap();
                assert_eq!(fakes.saved("rgb")["pending"], true);
                seconds(time).await;
                drop(held);
            });
            seconds(90).await;
            stayed_off(&fakes, Name::Rgb);
        }
    });
}

/// The module after it waits for that start no longer than one start may hold back the next.
#[test]
fn a_pass_goes_past_a_module_that_a_switch_is_starting() {
    run(async {
        let fakes = Fakes::new();
        for name in [Name::Rgb, Name::Battery] {
            fakes.module(name).fails("start", "Busy.");
        }
        fakes.core.start().await;
        takes(&fakes, Name::Rgb, "start", 40);
        fakes.module(Name::Battery).works("start");
        let began = Instant::now();
        let (on, ()) = tokio::join!(fakes.switch("rgb", true), async {
            seconds(1).await;
            assert_eq!(fakes.status("rgb")["starting"], true);
            let names = [Name::Rgb, Name::Battery];
            fakes.core.start_modules(&names).await;
        });
        on.unwrap();
        assert_eq!(fakes.status("battery")["ready"], true);
        assert!(began.elapsed() < Duration::from_secs(16));
        seconds(90).await;
        assert_eq!(fakes.status("rgb")["ready"], true);
    });
}

#[test]
fn a_module_retried_while_a_pass_comes_to_it_starts_once() {
    run(async {
        for pass_first in [false, true] {
            // the second is longer than a start may hold back the next module
            for time in [5, 40] {
                let fakes = Fakes::new();
                fakes.save_choices(json!({"rgb": waiting().to_json()}));
                fakes.module(Name::Rgb).fails("start", "Busy.");
                fakes.core.start().await;
                takes(&fakes, Name::Rgb, "start", time);
                fakes.did();
                // the switch waits for the controller's queue before it comes to the one of RGB
                let held = match pass_first {
                    true => fakes.core.hold(&[Name::Controller]).await,
                    false => vec![],
                };
                let (on, ()) = tokio::join!(fakes.switch("rgb", true), async {
                    match pass_first {
                        true => seconds(1).await,
                        // until the switch has the queue, before it marks the module as starting
                        false => {
                            while fakes.core.slot(Name::Rgb).queue.try_lock().is_ok() {
                                tokio::task::yield_now().await;
                            }
                        }
                    }
                    fakes.core.start_modules(&[Name::Rgb]).await;
                    drop(held);
                });
                let on = &on.unwrap()["rgb"];
                assert_eq!(on["enabled"], true);
                assert!(on["ready"] == true || on["starting"] == true, "{on}");
                seconds(90).await;
                let did = fakes.did();
                let once = ["rgb.unload", "rgb.start", "rgb.restore"];
                assert_eq!(did, once, "pass first: {pass_first}, {time} s");
                assert_eq!(fakes.saved("rgb"), json!({"enabled": true}));
                let status = fakes.status("rgb");
                assert_eq!(status["ready"], true);
                assert!(status.get("starting").is_none());
                // turned off and on again it does start
                fakes.switch("rgb", false).await.unwrap();
                fakes.switch("rgb", true).await.unwrap();
                seconds(90).await;
                assert_eq!(ending(&fakes.did(), "rgb.start"), 1);
            }
        }
    });
}
