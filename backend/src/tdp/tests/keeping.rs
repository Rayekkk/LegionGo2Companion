// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The life of the module: start, the passes, the rounds after a charger change, stop and giving back.

use super::super::after_charger;
use super::*;

/// Give the stop when this write comes.
fn stop_at(bench: &Bench, stop: &Stop, write: &'static str) {
    let stop = stop.clone();
    bench.state().on_write = Some(Box::new(move |name| {
        if name.starts_with(write) {
            stop.request();
        }
    }));
}

// ---- start ----

#[test]
fn a_stopped_start_writes_nothing_more() {
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]);
        bench.applies().await;
        let (start, stop) = bench.start();
        stop.request();
        assert_eq!(start.await.unwrap_err().name(), "StartStopped");
        assert_eq!(bench.wrote(), [""; 0]);
        assert_eq!(bench.call("is_ready", json!([])).await["ready"], false);
    });
    // in the middle: neither RyzenAdj nor CPU Boost and EPP follow
    for write in ["profile=custom", "ppt_pl3_fppt"] {
        run(async {
            let mut saved = values([35, 50, 50], "custom");
            saved["extras_unlocked"] = json!(true);
            saved["cpu_boost_enabled"] = json!(false);
            saved["epp"] = json!("power");
            let bench = Bench::new("83N0")
                .with_helper()
                .saved_as(json!({"settings": saved}));
            bench.applies().await;
            let (start, stop) = bench.start();
            stop_at(&bench, &stop, write);
            assert_eq!(start.await.unwrap_err().name(), "StartStopped");
            let wrote = bench.wrote();
            assert!(wrote.last().unwrap().starts_with(write), "{wrote:?}");
            let records = bench.env.diag.records();
            let bad = |r: &&Value| r["level"] != "info";
            assert!(!records.iter().any(|r| bad(&r)), "a stop is no failure");
        });
    }
}

#[test]
fn a_stop_between_cpu_boost_and_epp_leaves_epp() {
    run(async {
        let saved = json!({"enabled": false, "cpu_boost_enabled": false, "epp": "power"});
        let bench = Bench::new("83N0").saved_as(json!({"settings": saved}));
        bench.applies().await;
        let (start, stop) = bench.start();
        stop_at(&bench, &stop, "boost1");
        assert_eq!(start.await.unwrap_err().name(), "StartStopped");
        assert_eq!(bench.wrote(), ["boost0=0", "boost1=0"]);
    });
}

#[test]
fn a_start_that_could_not_apply_is_tried_again_by_the_passes() {
    run(async {
        let bench = Bench::new("83N0");
        bench.state().refused = vec!["profile=custom"];
        let bench = bench.started().await;
        assert_eq!(bench.call("is_ready", json!([])).await["ready"], true);
        bench.event("startup_limits_unconfirmed");
        bench.state().refused.clear();
        bench.pass_after(5).await;
        assert_eq!(bench.firmware(), [16, 25, 30]);
        assert_eq!(bench.file()["settings"]["active_spl"], 16_000);
        // and then it holds: nothing more to write
        bench.wrote();
        bench.pass_after(5).await;
        assert_eq!(bench.wrote(), [""; 0]);
    });
}

#[test]
fn settings_that_cannot_be_read_stop_the_start_and_damaged_values_do_not() {
    run(async {
        let bench = Bench::new("83N0");
        bench.root.write("settings/tdp_settings.json", "{broken");
        bench.applies().await;
        assert!(bench.start().0.await.is_err());
        let ready = bench.call("is_ready", json!([])).await;
        let why = ready["error"].as_str().unwrap();
        assert!(why.contains("left untouched"), "{why}");
        bench.event("startup_failed");
        assert_eq!(bench.wrote(), [""; 0]);
    });
    run(async {
        let bench = Bench::new("83N0").saved_as(json!({
            "settings": {"spl": "x", "sppt": null, "fppt": 30_000, "epp": 7, "cpu_boost_enabled": "no",
                         "enabled": 1, "active_preset": 5},
            "game_profiles": {"7": "x", "bad id": {}, "8": {"spl": [], "epp": "Bad!", "ac_separate": 1}},
        }));
        bench.play("8");
        let bench = bench.started().await;
        assert_eq!(bench.firmware(), [16, 25, 30]);
        let state = bench.call("get_settings", json!([])).await;
        assert_eq!(state["spl"], 16_000);
        assert_eq!(
            (&state["enabled"], &state["epp"]),
            (&json!(true), &Value::Null)
        );
        let rows = bench.call("list_game_profiles", json!([])).await;
        assert_eq!(rows["profiles"].as_array().unwrap().len(), 1);
    });
    // a number saved as text counts, and a charger half without limits follows the battery one
    run(async {
        let game = json!({"spl": "20000", "sppt": 32_000, "fppt": 35_000, "ac_separate": true, "ac_spl": null});
        let bench = Bench::new("83N0").saved_as(json!({"game_profiles": {"7": game}}));
        bench.play("7");
        let bench = bench.started().await;
        assert_eq!(bench.firmware(), [20, 32, 35]);
    });
}

// ---- the charger ----

#[test]
fn the_charger_switches_the_target_and_tells_the_panel() {
    run(async {
        let mut game = values([8, 15, 20], "silent");
        for (key, value) in [("ac_spl", 20), ("ac_sppt", 32), ("ac_fppt", 35)] {
            game[key] = json!(value * 1000);
        }
        game["ac_separate"] = json!(true);
        game["ac_preset"] = json!("performance");
        let bench = Bench::new("83N0").saved_as(json!({"game_profiles": {"7": game}}));
        bench.charger(false);
        bench.play("7");
        let bench = bench.started().await;
        assert_eq!(bench.firmware(), [8, 15, 20]);
        assert_eq!(
            *bench.env.power_preset.lock().unwrap(),
            Some("silent".into())
        );
        bench.pass_after(5).await;
        assert_eq!(
            bench.sent("power_source"),
            [json!(null); 0],
            "it did not change"
        );

        bench.charger(true);
        bench.pass_after(5).await;
        assert_eq!(bench.firmware(), [20, 32, 35]);
        assert_eq!(bench.sent("power_source"), [json!({"ac": true})]);
        let preset = bench.env.power_preset.lock().unwrap().clone();
        assert_eq!(preset, Some("performance".into()));
        bench.unload().await;
        assert_eq!(*bench.env.power_preset.lock().unwrap(), None);
    });
}

#[test]
fn a_charger_change_that_could_not_be_saved_is_seen_again() {
    run(async {
        let mut saved = values([16, 25, 30], "balanced");
        saved["separate_battery_presets"] = json!(true);
        let bench = Bench::new("83N0")
            .saved_as(json!({"settings": saved}))
            .started()
            .await;
        bench.charger(false);
        bench.disk_full(true);
        bench.pass_after(5).await;
        assert_eq!(bench.sent("power_source").len(), 0);
        bench.event("enforcement_loop");
        // reading the panel's CPU status meanwhile must not use the change up
        bench
            .call("get_cpu_power_controls", json!(["", false]))
            .await;
        bench.disk_full(false);
        bench.pass_after(5).await;
        assert_eq!(bench.sent("power_source"), [json!({"ac": false})]);
        assert_eq!(bench.firmware(), [16, 16, 30]);
        assert_eq!(bench.file()["settings"]["active_sppt"], 16_000);
        bench.unload().await;
    });
}

/// The waits before the rounds are 0.5, 1.5, 3 and 6 s.
#[test]
fn rounds_after_a_charger_change_put_the_target_back_until_it_holds() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.unload().await; // the loops: here only the rounds run
        bench.tdp.passes.control.inner().ready = true;
        let wait = |ms| tokio::time::sleep(Duration::from_millis(ms));
        let overwrite = || {
            bench
                .machine
                .put(&format!("{WMI}/{}/current_value", PPT[1]), "15")
        };
        bench.charger(false);
        bench.pass().await;
        bench.wrote();
        overwrite();
        wait(400).await;
        assert_eq!(bench.wrote(), [""; 0]);
        // the firmware refuses the first time
        bench.state().refused = vec!["ppt", "profile"];
        wait(200).await;
        assert!(!bench.wrote().is_empty());
        bench.state().refused.clear();
        wait(1300).await;
        assert_eq!(bench.wrote(), [""; 0]);
        wait(200).await;
        assert_eq!(bench.firmware(), [16, 25, 30]);
        bench.wrote();
        // it holds: these rounds are over
        overwrite();
        wait(20_000).await;
        assert_eq!(bench.wrote(), [""; 0]);

        // a round that cannot go on ends them
        bench.charger(true);
        bench.pass().await;
        bench.disk_full(true);
        overwrite();
        wait(600).await;
        bench.event("ac_settle_failed");
        bench.disk_full(false);
        bench.wrote();
        wait(20_000).await;
        assert_eq!(bench.wrote(), [""; 0]);
        bench.unload().await;
    });
}

#[test]
fn a_stop_in_the_middle_of_a_round_is_no_failure() {
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]).started().await;
        // the charger brought the firmware's own mode and limits
        bench.env.clock.advance(Duration::from_secs(20));
        bench.machine.put(&format!("{PROFILE}/profile"), "balanced");
        let now = bench.env.clock.now();
        bench.state().smu = Some((now, [16.0, 25.0, 30.0]));
        let (op, stop) = op(&bench.env, Name::Tdp, Kind::Work);
        stop_at(&bench, &stop, "ppt_pl3_fppt");
        bench.wrote();
        let rounds = after_charger(op.clone(), bench.tdp.passes.control.clone(), 0);
        assert_eq!(rounds.await.unwrap_err().name(), "StartStopped");
        assert_eq!(bench.wrote().last().unwrap(), "ppt_pl3_fppt=45");
        assert!(bench.env.diag.find("ac_settle_failed").is_none());
        // nor is it one of a pass
        bench.tdp.passes.run(&op).await;
        let passes = bench.events("enforcement_loop");
        assert!(passes.iter().all(|r| r["level"] == "info"), "{passes:?}");
        bench.unload().await;
    });
}

#[test]
fn newer_choices_end_the_rounds_before_them() {
    run(async {
        let silent = values([8, 15, 20], "silent");
        let bench = Bench::new("83N0")
            .saved_as(json!({"game_profiles": {"7": silent}}))
            .started()
            .await;
        let wait = |ms| tokio::time::sleep(Duration::from_millis(ms));
        bench.charger(false);
        bench.pass().await;
        // a game right after the charger: rounds of its own, for its own target
        bench.play("7");
        bench.env.clock.advance(Duration::from_secs(1));
        bench.call("set_active_app", json!(["7"])).await;
        assert_eq!(bench.firmware(), [8, 15, 20]);
        bench
            .machine
            .put(&format!("{WMI}/{}/current_value", PPT[0]), "16");
        wait(600).await;
        assert_eq!(bench.firmware(), [8, 15, 20]);

        // limits the user sets now are not undone by rounds for the ones before
        bench.charger(true);
        bench.pass().await;
        bench.set("7", [20, 32, 35], "performance").await;
        let sppt = format!("{WMI}/{}/current_value", PPT[1]);
        bench.machine.put(&sppt, "15"); // for the passes to see, not for these rounds
        bench.wrote();
        wait(600).await;
        assert_eq!(bench.wrote(), [""; 0]);
        bench.machine.put(&sppt, "32");
        wait(3_000).await;
        assert_eq!(bench.firmware(), [20, 32, 35]);

        // nor is anything written once TDP is off
        bench.charger(false);
        bench.pass().await;
        bench.call("set_plugin_enabled", json!([false])).await;
        bench.wrote();
        wait(4_000).await;
        assert_eq!(bench.wrote(), [""; 0]);
        bench.unload().await;
    });
}

#[test]
fn battery_presets_run_the_firmwares_own_battery_values() {
    for (model, want) in [("83N0", [16, 16, 30]), ("83N6", [15, 15, 30])] {
        run(async {
            let bench = Bench::new(model);
            bench.charger(false);
            let bench = bench.started().await;
            let on = bench.firmware();
            bench
                .call("set_separate_battery_presets", json!([true]))
                .await;
            assert_eq!(bench.firmware(), want);
            let state = bench.call("get_settings", json!([])).await;
            assert_eq!(state["battery_preset"], "balanced");
            let running = &state["running"];
            assert_eq!(
                (&running["battery"], &running["game"]),
                (&json!(true), &json!(false))
            );
            assert_eq!(state["sppt"], json!(on[1] * 1000), "the choice stays");
            // the same values picked as Custom are Custom
            bench.set("", want, "custom").await;
            assert_eq!(bench.firmware(), want);
            let running = &bench.call("get_settings", json!([])).await["running"];
            assert_eq!(
                (&running["battery"], &running["preset"]),
                (&json!(false), &json!("custom"))
            );
            bench.set("", on, "balanced").await;
            assert_eq!(bench.firmware(), want);
            bench.charger(true);
            bench.pass_after(5).await;
            assert_eq!(bench.firmware(), on);
            // a slider of Custom is what the user means, on battery too
            bench.charger(false);
            bench.pass_after(5).await;
            bench.set("", [18, 25, 30], "custom").await;
            assert_eq!(bench.firmware(), [18, 25, 30]);
            bench.unload().await;
        });
    }
}

#[test]
fn the_charger_is_read_once_while_its_events_are_watched() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        let control = &bench.tdp.passes.control;
        let reads = || std::mem::take(&mut bench.state().online_reads);
        reads();
        bench.pass().await;
        bench.pass().await;
        assert_eq!(reads(), 2, "nobody tells of a change");

        control.inner().watch_ac(true);
        for _ in 0..3 {
            bench.pass_after(5).await;
        }
        assert_eq!(reads(), 1);
        control.inner().forget_ac(); // an event
        bench.charger(false);
        bench.pass_after(5).await;
        assert_eq!(reads(), 1);
        assert_eq!(bench.sent("power_source"), [json!({"ac": false})]);
        // a missed event heals within a minute
        bench.charger(true);
        bench.pass_after(61).await;
        assert_eq!(bench.sent("power_source").len(), 2);
        // and a wake asks again
        reads();
        bench.env.clock.sleep_until(Some(Duration::from_secs(5000)));
        bench.pass().await;
        assert_eq!(reads(), 1);
        // an event during a read: what was read may be from before it, so it is not kept
        control.inner().forget_ac();
        let during = control.clone();
        bench.state().on_read = Some(Box::new(move |path| {
            if path.ends_with("online") {
                during.inner().forget_ac();
            }
        }));
        bench.pass_after(5).await;
        bench.state().on_read = None;
        bench.charger(false);
        reads();
        bench.pass_after(5).await;
        assert_eq!(reads(), 1);
        assert_eq!(bench.sent("power_source").len(), 3);
        bench.unload().await;
    });
}

#[test]
fn every_kind_of_power_supply_is_understood() {
    for (files, online) in [
        (&[("AC/type", "Mains"), ("AC/online", "1")][..], true),
        (
            &[
                ("AC/type", "Mains"),
                ("AC/online", "0"),
                ("BAT0/status", "Charging"),
            ],
            false,
        ),
        (
            &[
                ("usb/type", "USB"),
                ("usb/online", "1"),
                ("BAT0/status", "Discharging"),
            ],
            false,
        ),
        (&[("BAT0/status", "Not charging")], true),
        (&[("BAT0/status", "Full")], true),
        (&[("BAT0/status", "Unknown")], false),
        (&[], false),
    ] {
        run(async {
            let bench = Bench::new("83N0");
            let base = "sys/class/power_supply";
            std::fs::remove_dir_all(bench.root.0.join(base)).unwrap();
            for (path, value) in files {
                bench.root.write(&format!("{base}/{path}"), value);
            }
            let source = bench.call("get_power_source", json!([])).await;
            assert_eq!(source, json!({"ac": online}), "{files:?}");
        });
    }
}

// ---- games ----

#[test]
fn a_game_brings_its_limits_and_its_end_the_global_ones() {
    run(async {
        let silent = values([8, 15, 20], "silent");
        let bench = Bench::new("83N0")
            .saved_as(json!({"game_profiles": {"7": silent}}))
            .started()
            .await;
        // told by the panel: at once
        bench.call("set_active_app", json!(["7"])).await;
        assert_eq!(bench.firmware(), [8, 15, 20]);
        bench.wrote();
        bench.call("set_active_app", json!(["7"])).await;
        assert_eq!(bench.wrote(), [""; 0], "the same one again");
        bench.call("set_active_app", json!([""])).await;
        assert_eq!(bench.firmware(), [16, 25, 30]);
        // and found by the pass when no panel tells
        bench.env.clock.advance(Duration::from_secs(60));
        bench.play("7");
        bench.pass().await;
        assert_eq!(bench.firmware(), [8, 15, 20]);
        let reasons: Vec<Value> = bench.events("limits_applied");
        let reasons: Vec<&Value> = reasons.iter().map(|e| &e["context"]["reason"]).collect();
        assert_eq!(reasons, ["startup", "game", "global", "game"]);
        bench.play("");
        bench.pass_after(5).await;
        assert_eq!(bench.firmware(), [16, 25, 30]);
        let text = bench.refusal("set_active_app", json!(["x y"])).await;
        assert_eq!(text, "invalid app id");
        bench.unload().await;
    });
}

#[test]
fn a_target_that_fails_is_tried_after_5_s_and_from_the_third_time_after_a_minute() {
    run(async {
        let silent = values([8, 15, 20], "silent");
        let bench = Bench::new("83N0")
            .saved_as(json!({"game_profiles": {"7": silent}}))
            .started()
            .await;
        bench.play("7");
        bench.state().refused = vec!["profile=custom", "ppt"];
        let mut tries = vec![];
        for second in 0..140 {
            bench.wrote();
            bench.pass_after(1).await;
            if bench.wrote().contains(&"profile=custom".to_owned()) {
                tries.push(second);
            }
        }
        assert_eq!(tries, [0, 5, 10, 70, 130]);
        // another target does not wait
        bench.play("");
        bench.state().refused.clear();
        bench.pass_after(1).await;
        assert_eq!(bench.firmware(), [16, 25, 30]);
        bench.unload().await;
    });
}

#[test]
fn turned_off_it_writes_nothing_but_cpu_choices_and_follows_reports_without_passes() {
    run(async {
        let mut saved = values([16, 25, 30], "balanced");
        saved["enabled"] = json!(false);
        let silent = values([8, 15, 20], "silent");
        let bench = Bench::new("83N0")
            .saved_as(json!({"settings": saved, "game_profiles": {"7": silent}}))
            .started()
            .await;
        bench.call("set_active_app", json!(["7"])).await;
        bench.charger(false);
        bench.pass_after(5).await;
        assert!(bench.tdp.passes.control.follows("7"));
        bench.call("reapply", json!([])).await;
        assert_eq!(bench.wrote(), [""; 0]);
        assert_eq!(bench.mode(), "balanced");
        assert_eq!(bench.sent("power_source"), [json!(null); 0]);
        let text = bench
            .refusal("apply_tdp", limits("", [20, 32, 35], ""))
            .await;
        assert_eq!(text, "plugin disabled");
        bench.unload().await;
    });
}

// ---- drift ----

#[test]
fn ryzenadj_drift_detects_reverted_sppt_within_6w_band() {
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]).started().await;
        let set = |limits| {
            let now = bench.env.clock.now();
            bench.state().smu = Some((now, limits));
        };
        bench.wrote();
        // SPL is read watts below what was set under load
        set([31.0, 50.0, 50.0]);
        bench.pass_after(20).await;
        assert_eq!(bench.wrote(), [""; 0]);
        set([35.0, 46.0, 50.0]);
        bench.pass_after(20).await;
        assert_eq!(bench.wrote().len(), 1);
        assert_eq!(bench.machine.smu(), [35.0, 50.0, 50.0]);
        bench.unload().await;
    });
}

/// Each question starts a program.
#[test]
fn ryzenadj_is_asked_for_the_limits_at_most_every_15_s() {
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]).started().await;
        let asked = || std::mem::take(&mut bench.state().infos);
        asked();
        for _ in 0..3 {
            bench.pass_after(4).await;
        }
        assert_eq!(asked(), 1);
        bench.pass_after(15).await;
        assert_eq!(asked(), 1);
        // no answer is not kept
        bench.state().info = Some(UNREADABLE);
        bench.pass_after(15).await;
        bench.pass_after(4).await;
        assert_eq!(asked(), 2);
        bench.unload().await;
    });
}

/// An older one shows the limits before the change: taken for a drift, they would be written again.
#[test]
fn the_panels_sample_counts_only_when_it_is_younger_than_the_limits() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.call("set_panel_active", json!([true])).await;
        let control = &bench.tdp.passes.control;
        control.refresh_info(&bench.op).unwrap();
        for (seconds, watts, preset) in
            [(0, [20, 32, 35], "performance"), (1, [8, 15, 20], "silent")]
        {
            bench.env.clock.advance(Duration::from_secs(seconds));
            bench.set("", watts, preset).await;
            bench.wrote();
            bench.pass().await;
            assert_eq!(bench.wrote(), [""; 0], "{preset}");
        }
        bench.unload().await;
    });
}

#[test]
fn limits_that_were_put_back_get_all_their_tries_the_next_time() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        let sppt = format!("{WMI}/{}/current_value", PPT[1]);
        for time in 0..5 {
            bench.machine.put(&sppt, "15");
            bench.pass_after(5).await;
            assert_eq!(bench.firmware(), [16, 25, 30], "{time}");
            bench.pass_after(5).await;
        }
        bench.unload().await;
    });
}

#[test]
fn a_mode_that_is_no_longer_offered_is_not_one_someone_took() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.wrote();
        std::fs::remove_dir_all(bench.root.0.join(PROFILE)).unwrap();
        bench.pass_after(5).await;
        assert_eq!(bench.wrote(), [""; 0]);
        assert!(bench.env.diag.find("drift_apply_failed").is_none());
        bench.unload().await;
    });
}

#[test]
fn a_mode_someone_else_took_is_taken_back() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench
            .machine
            .put(&format!("{PROFILE}/profile"), "performance");
        bench.wrote();
        bench.pass_after(5).await;
        assert_eq!(bench.mode(), "custom");
        assert_eq!(bench.firmware(), [16, 25, 30]);
        // the values alone prove nothing: RyzenAdj is asked what really runs, twice a minute at most
        let bench = Bench::new("83N0").with_helper().started().await;
        bench.wrote();
        bench.state().info = Some((
            0,
            "| STAPM LIMIT | 16 |\n| PPT LIMIT SLOW | 30 |\n| PPT LIMIT FAST | 35 |",
        ));
        bench.pass_after(31).await;
        assert!(!bench.wrote().is_empty());
        bench.unload().await;
    });
}

#[test]
fn a_target_the_hardware_never_reaches_is_accepted_after_three_tries() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        let sppt = format!("{WMI}/{}/current_value", PPT[1]);
        bench.wrote();
        bench.state().ignored = vec!["ppt_pl2"];
        let tries = async |sppt_now: &str, passes| {
            let mut tries = 0;
            bench.machine.put(&sppt, sppt_now);
            for _ in 0..passes {
                bench.wrote();
                bench.pass_after(5).await;
                tries += usize::from(!bench.wrote().is_empty());
                bench.machine.put(&sppt, sppt_now); // where the hardware stops
            }
            tries
        };
        assert_eq!(tries("20", 2).await, 2);
        let failed = bench.events("drift_apply_failed");
        assert_eq!(failed[0]["level"], "info", "one miss is expected");
        assert_eq!(failed[1]["level"], "warning", "the second is not");
        assert_eq!(failed[1]["context"]["count"], 2);
        assert_eq!(tries("20", 6).await, 1);
        // it moved again: three more
        assert_eq!(tries("15", 8).await, 3);
        // reached again, the next drift gets all three
        bench.state().ignored.clear();
        bench.machine.put(&sppt, "25");
        bench.pass_after(5).await;
        bench.state().ignored = vec!["ppt_pl2"];
        assert_eq!(tries("20", 8).await, 3);
        // and so does another target, also where the hardware stops at the same limits
        bench.state().ignored.clear();
        bench.set("", [16, 27, 30], "custom").await;
        bench.state().ignored = vec!["ppt_pl2"];
        assert_eq!(tries("20", 8).await, 3);
        // also one that is set while the tries for the last one go on
        bench.state().ignored.clear();
        bench.set("", [16, 25, 30], "custom").await;
        bench.state().ignored = vec!["ppt_pl2"];
        assert_eq!(tries("20", 2).await, 2);
        bench.state().ignored.clear();
        bench.set("", [16, 27, 30], "custom").await;
        bench.state().ignored = vec!["ppt_pl2"];
        assert_eq!(tries("20", 8).await, 3);
        bench.unload().await;
    });
}

/// The attributes keep what was written: only RyzenAdj tells that the processor runs something else.
#[test]
fn limits_the_attributes_hide_are_tried_three_times_for_each_cause() {
    run(async {
        let bench = Bench::new("83N0").with_helper().started().await;
        let tries = async |info| {
            bench.state().info = Some((0, info));
            let mut tries = 0;
            for _ in 0..6 {
                bench.wrote();
                bench.pass_after(31).await;
                tries += usize::from(!bench.wrote().is_empty());
                bench.pass_after(5).await;
                assert_eq!(bench.wrote(), [""; 0], "not asked again so soon");
            }
            tries
        };
        let near = "| STAPM LIMIT | 9 |\n| PPT LIMIT SLOW | 26 |\n| PPT LIMIT FAST | 29 |";
        assert_eq!(tries(near).await, 0);
        let slow = "| STAPM LIMIT | 16 |\n| PPT LIMIT SLOW | 27 |\n| PPT LIMIT FAST | 30 |";
        assert_eq!(tries(slow).await, 3);
        let fast = "| STAPM LIMIT | 16 |\n| PPT LIMIT SLOW | 25 |\n| PPT LIMIT FAST | 45 |";
        assert_eq!(tries(fast).await, 3);
        assert_eq!(tries(near).await, 0);
        assert_eq!(tries(fast).await, 3);
        let low = "| STAPM LIMIT | 16 |\n| PPT LIMIT SLOW | 25 |\n| PPT LIMIT FAST | 20 |";
        assert_eq!(tries(low).await, 3);
        // each time they came back the next loss gets all its tries
        for time in 0..5 {
            for (info, lost) in [(fast, true), (near, false)] {
                bench.state().info = Some((0, info));
                bench.wrote();
                bench.pass_after(31).await;
                assert_eq!(!bench.wrote().is_empty(), lost, "{time} {info}");
            }
        }
        bench.unload().await;
    });
}

/// RyzenAdj's table cannot be read on some processors: then only the mode tells that the limits are gone.
const UNREADABLE: (i32, &str) = (1, "CPU Family: Strix\nUnable to read the power table");

#[test]
fn extras_lost_with_the_mode_come_back_also_without_a_readable_table() {
    for info in [Some(UNREADABLE), None] {
        run(async {
            let bench = Bench::new("83N0").with_extras([35, 50, 50]);
            bench.state().info = info;
            let bench = bench.started().await;
            bench.pass_after(20).await;
            bench.wrote();
            for _ in 0..3 {
                bench.pass_after(20).await;
            }
            assert_eq!(bench.wrote(), [""; 0], "still in custom: {info:?}");
            bench
                .machine
                .put(&format!("{PROFILE}/profile"), "performance");
            let now = bench.env.clock.now();
            bench.state().wmi_written = now; // a new mode brings the firmware's own limits
            bench.pass_after(20).await;
            assert_eq!(bench.mode(), "custom", "{info:?}");
            assert_eq!(bench.machine.smu(), [35.0, 50.0, 50.0], "{info:?}");
            bench.wrote();
            bench.pass_after(20).await;
            assert_eq!(bench.wrote(), [""; 0], "{info:?}");
            bench.unload().await;
        });
    }
}

#[test]
fn a_mode_someone_keeps_taking_is_taken_back_three_times() {
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]);
        bench.state().info = Some(UNREADABLE);
        let bench = bench.started().await;
        bench.pass_after(5).await;
        // `every`: after how many passes the other program takes the mode again
        let tries = async |every: usize| {
            let mut tries = 0;
            for pass in 0..12 {
                if pass % every == 0 {
                    bench
                        .machine
                        .put(&format!("{PROFILE}/profile"), "performance");
                }
                bench.wrote();
                bench.pass_after(5).await;
                tries += usize::from(!bench.wrote().is_empty());
            }
            tries
        };
        assert_eq!(tries(1).await, 3);
        assert!(!held(&bench).await);
        // "custom" for over a minute: the next loss gets all three, also when some passes see "custom" in between
        bench.machine.put(&format!("{PROFILE}/profile"), "custom");
        bench.pass_after(61).await;
        assert!(held(&bench).await);
        assert_eq!(tries(2).await, 3);
        // the same limits applied again do not wait for that minute
        bench.set("", [35, 50, 50], "custom").await;
        assert!(held(&bench).await);
        assert_eq!(tries(1).await, 3);
        bench.unload().await;
    });
}

#[test]
fn extras_ryzenadj_could_not_bring_back_are_tried_until_it_works() {
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]);
        bench.state().info = Some(UNREADABLE);
        let bench = bench.started().await;
        bench.pass_after(5).await;
        bench.state().smu_code = 1;
        bench
            .machine
            .put(&format!("{PROFILE}/profile"), "performance");
        bench.wrote();
        for _ in 0..30 {
            bench.pass_after(5).await;
        }
        let wrote = bench.wrote();
        let runs = wrote.iter().filter(|write| write.starts_with("ryzenadj"));
        // after 5 s twice, then once a minute
        assert_eq!(runs.count(), 5, "{wrote:?}");
        let event = bench.event("drift_apply_failed");
        assert_eq!(event["context"]["returncode"], 1, "{event}");
        bench.state().smu_code = 0;
        for _ in 0..12 {
            bench.pass_after(5).await;
        }
        assert_eq!(bench.machine.smu(), [35.0, 50.0, 50.0]);
        let wrote = bench.wrote();
        let runs = wrote.iter().filter(|write| write.starts_with("ryzenadj"));
        assert_eq!(runs.count(), 1, "{wrote:?}");
        bench.unload().await;
    });
}

#[test]
fn a_mode_the_plugin_never_took_is_not_lost() {
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]);
        std::fs::remove_dir_all(bench.root.0.join(WMI)).unwrap();
        bench.state().info = Some(UNREADABLE);
        let bench = bench.started().await;
        bench.pass_after(5).await;
        assert!(bench.wrote().iter().any(|w| w.starts_with("ryzenadj")));
        assert_eq!(bench.mode(), "balanced");
        for _ in 0..3 {
            bench.pass_after(20).await;
        }
        assert_eq!(bench.wrote(), [""; 0]);
        bench.unload().await;
    });
}

// ---- wake, panel ----

#[test]
fn a_wake_applies_everything_again() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench
            .call("set_cpu_boost", json!([false, "", false, null, false]))
            .await;
        bench.machine.put(&format!("{POLICY}1/boost"), "1");
        bench.wrote();
        bench.pass_after(5).await;
        assert_eq!(bench.wrote(), [""; 0]);
        bench.env.clock.sleep_until(Some(Duration::from_secs(9000)));
        bench.pass_after(5).await;
        assert_eq!(bench.cpu().0, "0");
        assert!(bench.wrote().contains(&"ppt_pl1_spl=16".to_owned()));
        // without one the CPU choices are looked at once a minute
        bench.machine.put(&format!("{POLICY}1/boost"), "1");
        bench.pass_after(30).await;
        assert_eq!(bench.cpu().0, "1");
        bench.pass_after(31).await;
        assert_eq!(bench.cpu().0, "0");
        bench.unload().await;
    });
}

#[cfg(unix)] // Windows has no file names with a colon
#[test]
fn the_panels_sample_is_fresh_or_missing() {
    run(async {
        let bench = Bench::new("83N0");
        let rapl = "sys/class/powercap/intel-rapl:0";
        bench.root.write(&format!("{rapl}/name"), "package-0");
        bench.root.write(&format!("{rapl}/energy_uj"), "1000000");
        assert_eq!(bench.refusal("get_tdp_info", json!([])).await, "not ready");
        let bench = bench.started().await;
        let info = async || bench.call("get_tdp_info", json!([])).await;
        let none = json!({"values": {}, "sample_age_seconds": null});
        assert_eq!(info().await, none);
        let second = |ms| tokio::time::sleep(Duration::from_millis(ms));
        second(4100).await;
        assert_eq!(info().await, none, "nobody looks");

        bench.call("set_panel_active", json!([true])).await;
        second(2000).await;
        bench.root.write(&format!("{rapl}/energy_uj"), "21000000");
        bench.env.clock.advance(Duration::from_secs(2));
        second(2000).await;
        let values = json!({
            "spl_limit": 16.0, "sppt_limit": 25.0, "fppt_limit": 30.0, "package_draw": 10.0, "source": "wmi",
        });
        let same = |now: &Value| {
            let keys = values.as_object().unwrap();
            keys.iter().all(|(key, value)| &now[key] == value)
        };
        assert!(same(&info().await["values"]), "{}", info().await);
        assert!(same(&bench.sent("tdp_info").last().unwrap()["values"]));
        // a sensor that failed leaves no old number
        std::fs::remove_dir_all(bench.root.0.join(rapl)).unwrap();
        bench.env.clock.advance(Duration::from_secs(2));
        second(2000).await;
        assert!(info().await["values"].get("package_draw").is_none());
        // the panel closed: its values grow old
        bench.call("set_panel_active", json!([false])).await;
        bench.env.clock.advance(Duration::from_secs(7));
        let old = info().await;
        assert_eq!(old, json!({"values": {}, "sample_age_seconds": 7.0}));
        bench.unload().await;
    });
}

#[test]
fn a_sample_that_fails_does_not_end_the_panels_values() {
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]).started().await;
        bench.call("set_panel_active", json!([true])).await;
        bench.state().unstartable = true;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(bench.event("info_stream")["level"], "warning");
        assert_eq!(bench.sent("tdp_info"), [json!(null); 0]);
        bench.state().unstartable = false;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let sent = bench.sent("tdp_info");
        assert_eq!(sent.last().unwrap()["values"]["sppt_limit"], 50.0);
        bench.unload().await;
    });
}

#[test]
fn the_loops_run_until_the_unload() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.charger(false);
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(bench.sent("power_source"), [json!({"ac": false})]);
        bench.unload().await;
        assert_eq!(bench.call("is_ready", json!([])).await["ready"], false);
        bench.wrote();
        bench.charger(true);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(bench.sent("power_source").len(), 1);
        assert_eq!(bench.wrote(), [""; 0]);
    });
}

// ---- giving back ----

#[test]
fn giving_back_restores_what_the_system_had() {
    run(async {
        let bench = Bench::new("83N0");
        bench
            .machine
            .put(&format!("{PROFILE}/profile"), "performance");
        for policy in 0..2 {
            bench.machine.put(&format!("{POLICY}{policy}/boost"), "0");
        }
        let bench = bench.started().await;
        bench
            .call("set_cpu_boost", json!([true, "", false, null, false]))
            .await;
        bench
            .call("set_epp", json!(["power", "", false, null, false]))
            .await;
        bench.uninstall().await.unwrap();
        assert_eq!(bench.mode(), "performance");
        assert_eq!(bench.cpu(), ("0".into(), "balance_performance".into()));
        let settings = &bench.file()["settings"];
        assert_eq!(
            (&settings["epp"], &settings["enabled"]),
            (&json!("power"), &json!(true))
        );
        bench.unload().await;
    });
}

#[test]
fn every_part_is_given_back_even_when_one_fails() {
    run(async {
        let mut saved = values([16, 25, 30], "balanced");
        saved["cpu_boost_enabled"] = json!(false);
        let game = json!({"spl": 8000, "ac_epp": "power"}); // only a game manages EPP
        let bench = Bench::new("83N0")
            .saved_as(json!({"settings": saved, "game_profiles": {"7": game}}))
            .started()
            .await;
        for policy in 0..2 {
            let epp = format!("{POLICY}{policy}/energy_performance_preference");
            bench.machine.put(&epp, "power");
        }
        bench.state().refused = vec!["profile=balanced"];
        let text = "TDP: Balanced firmware profile was not confirmed";
        let error = bench.uninstall().await.unwrap_err();
        assert_eq!(error.message(), text);
        // a write that is accepted and changes nothing is no success either
        bench.state().refused.clear();
        bench.state().ignored = vec!["profile=balanced"];
        let error = bench.uninstall().await.unwrap_err();
        assert_eq!(error.message(), text);
        bench.state().ignored.clear();
        assert_eq!(bench.cpu(), ("1".into(), "balance_performance".into()));
        for policy in 0..2 {
            bench.machine.put(&format!("{POLICY}{policy}/boost"), "0");
        }
        bench.state().refused = vec!["boost"];
        let error = bench.uninstall().await.unwrap_err();
        assert!(error.message().starts_with("CPU Boost: "), "{error:?}");
        assert_eq!(bench.mode(), "balanced");
    });
    // nothing managed: only the limits
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.wrote();
        bench.uninstall().await.unwrap();
        assert_eq!(bench.wrote(), ["profile=balanced"]);
    });
    // and a Go 2 without a platform profile: its firmware may have taken limits while it had one
    for helper in [true, false] {
        run(async {
            let bench = Bench::new("83N0");
            std::fs::remove_dir_all(bench.root.0.join(PROFILE)).unwrap();
            let bench = if helper { bench.with_helper() } else { bench };
            let bench = bench.started().await;
            bench.wrote();
            let back = bench.uninstall().await;
            assert_eq!(back.is_ok(), helper);
            let wrote = if helper {
                &["ryzenadj --max-performance"][..]
            } else {
                &[]
            };
            assert_eq!(bench.wrote(), wrote);
        });
    }
    // RyzenAdj may fail without a word
    run(async {
        let bench = Bench::new("83N0").with_helper();
        std::fs::remove_dir_all(bench.root.0.join(PROFILE)).unwrap();
        let bench = bench.started().await;
        bench.state().smu_code = 1;
        let error = bench.uninstall().await.unwrap_err();
        assert_eq!(error.message(), "TDP: restoration was not confirmed");
    });
}

#[test]
fn the_systems_own_values_are_saved_once_before_the_first_write() {
    run(async {
        let bench = Bench::new("83N0");
        bench.applies().await;
        let file = bench.root.0.join("settings/tdp_settings.json");
        let seen = Arc::new(Mutex::new(None));
        let first = seen.clone();
        bench.state().on_write = Some(Box::new(move |_| {
            let read = || serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap();
            let mut first = first.lock().unwrap();
            first.get_or_insert_with(|| read()["baseline"].clone());
        }));
        bench.start().0.await.unwrap();
        let baseline = json!({
            "platform_profile": "balanced", "cpu_boost_enabled": true, "epp": "balance_performance",
        });
        assert_eq!(*seen.lock().unwrap(), Some(baseline.clone()));
        bench.set("", [20, 32, 35], "performance").await;
        assert_eq!(bench.file()["baseline"], baseline);
        bench.unload().await;
    });
    // without it nothing may be written
    run(async {
        let bench = Bench::new("83N0");
        bench.applies().await;
        bench.disk_full(true);
        // the store reads its copy from before, so let it open first
        bench.disk_full(false);
        bench.call("get_settings", json!([])).await;
        bench.disk_full(true);
        assert!(bench.start().0.await.is_err());
        assert_eq!(bench.wrote(), [""; 0]);
        let error = &bench.call("is_ready", json!([])).await["error"];
        assert_ne!(error, "");
    });
    // an update from a version without it: the hardware may hold our own values until a boot
    run(async {
        let saved = json!({"settings": values([16, 25, 30], "balanced")});
        let bench = Bench::new("83N0").saved_as(saved).started().await;
        let pending = json!({"pending": true, "after_boot": "boot-1"});
        assert_eq!(bench.file()["baseline"], pending);
        bench.unload().await;
        let Bench { root, .. } = bench;
        root.write("proc/sys/kernel/random/boot_id", "boot-2");
        root.write(&format!("{PROFILE}/profile"), "low-power");
        let bench = Bench::over(root).started().await;
        assert_eq!(bench.file()["baseline"]["platform_profile"], "low-power");
        bench.uninstall().await.unwrap();
        assert_eq!(bench.mode(), "low-power");
    });
    // one that never read them: what the hardware has may be ours, so the defaults are given back
    run(async {
        let mut saved = values([16, 25, 30], "balanced");
        saved["cpu_boost_enabled"] = json!(false);
        let bench = Bench::new("83N0").saved_as(json!({"settings": saved, "baseline": {}}));
        for policy in 0..2 {
            bench.machine.put(&format!("{POLICY}{policy}/boost"), "0");
        }
        let bench = bench.started().await;
        assert_eq!(bench.file()["baseline"], json!({}));
        bench.uninstall().await.unwrap();
        assert_eq!(bench.cpu().0, "1");
    });
}

/// Without a boot id nobody knows whether the hardware still holds our own values.
#[test]
fn without_a_boot_id_the_hardwares_values_are_not_taken_for_the_systems() {
    for (saved, now) in [("boot-1", ""), ("", "boot-1")] {
        run(async {
            let pending = json!({"pending": true, "after_boot": saved});
            let on = json!({"enabled": true});
            let bench = Bench::new("83N0").saved_as(json!({"settings": on, "baseline": pending}));
            bench.root.write("proc/sys/kernel/random/boot_id", now);
            bench
                .machine
                .put(&format!("{PROFILE}/profile"), "performance");
            let bench = bench.started().await;
            assert_eq!(bench.firmware(), [16, 25, 30]);
            assert_eq!(bench.file()["baseline"], pending);
            bench.uninstall().await.unwrap();
            assert_eq!(bench.mode(), "balanced");
        });
    }
}

#[test]
fn the_plugins_own_mode_is_never_saved_as_the_systems() {
    run(async {
        let bench = Bench::new("83N0");
        bench.machine.put(&format!("{PROFILE}/profile"), "custom");
        let bench = bench.started().await;
        let baseline = &bench.file()["baseline"];
        assert_eq!(baseline["epp"], "balance_performance");
        assert!(baseline["platform_profile"].is_null(), "{baseline}");
        bench.uninstall().await.unwrap();
        assert_eq!(bench.mode(), "balanced");
    });
    // nor given back when a file has it, and neither is one this kernel does not offer
    for saved in ["custom", "quiet"] {
        run(async {
            let baseline = json!({"platform_profile": saved});
            let bench = Bench::new("83N0").saved_as(json!({"baseline": baseline}));
            let bench = bench.started().await;
            bench.uninstall().await.unwrap();
            assert_eq!(bench.mode(), "balanced", "{saved}");
        });
    }
}

#[test]
fn turning_tdp_on_tells_when_the_limits_could_not_be_given_back() {
    run(async {
        let mut saved = values([16, 25, 30], "balanced");
        saved["enabled"] = json!(false);
        let bench = Bench::new("83N0").saved_as(json!({"settings": saved}));
        let bench = bench.started().await;
        bench.state().refused = vec!["profile=custom", "profile=balanced"];
        assert_eq!(
            bench.refusal("set_plugin_enabled", json!([true])).await,
            "cannot select custom profile; hardware rollback failed; check limits"
        );
        assert_eq!(bench.file()["settings"]["enabled"], false);
        bench.unload().await;
    });
}

#[test]
fn turning_tdp_off_gives_the_limits_back_and_on_takes_them_again() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench
            .call("set_epp", json!(["power", "", false, null, false]))
            .await;
        let state = bench.call("set_plugin_enabled", json!([false])).await;
        assert_eq!(state, json!({"cpu_power_errors": []}));
        assert_eq!(
            (bench.mode(), bench.cpu().1),
            ("balanced".into(), "power".into())
        );
        assert_eq!(*bench.env.power_preset.lock().unwrap(), None);
        bench.call("set_plugin_enabled", json!([true])).await;
        assert_eq!(bench.mode(), "custom");
        assert_eq!(bench.firmware(), [16, 25, 30]);
        bench.unload().await;
    });
}

/// A stop has 4 s in all: a RyzenAdj that hangs must leave time to give the console back, and the limits it set
/// meanwhile are undone. A healthy one is not cut in the middle.
#[test]
fn a_stop_ends_a_ryzenadj_that_hangs_and_the_console_is_given_back() {
    let extras = values([35, 46, 46], "custom"); // the firmware holds the nearest limits already
    let global = values([16, 25, 30], "balanced");
    for (before, hangs) in [(&extras, false), (&extras, true), (&global, true)] {
        run(async {
            let mut saved = before.clone();
            saved["extras_unlocked"] = json!(true);
            saved["epp"] = json!("power");
            let baseline = json!({
                "platform_profile": "balanced", "cpu_boost_enabled": true, "epp": "balance_performance"
            });
            let bench = Bench::new("83N0").with_helper();
            let bench = bench.saved_as(json!({"settings": saved, "baseline": baseline}));
            let bench = bench.started().await;
            let limits_before = (bench.firmware(), bench.machine.smu());
            bench.wrote();
            let (op, stop) = op(&bench.env, Name::Tdp, Kind::Work);
            match hangs {
                true => bench.state().hangs = Some(stop),
                false => bench.state().slow = Some(stop),
            }
            let args = limits("", [35, 49, 50], "").as_array().unwrap().clone();
            let answer = bench.tdp.call(op, "apply_tdp", args).await;
            let after = (bench.firmware(), bench.machine.smu());
            match hangs {
                true => {
                    assert_eq!(answer.unwrap_err().name(), crate::core::work::STOPPED);
                    assert_eq!(after, limits_before, "{:?}", bench.wrote());
                }
                // it was let finish, and what it set is what is saved
                false => {
                    assert_eq!(answer.unwrap()["ok"], true);
                    assert_eq!(after.1, [35.0, 49.0, 50.0]);
                    let saved = bench.file()["settings"].clone();
                    let limits = ["spl", "sppt", "fppt"].map(|key| saved[key].clone());
                    assert_eq!(json!(limits), json!([35000, 49000, 50000]));
                }
            }
            bench.uninstall().await.unwrap();
            // The one that set the limits is ended by the stop. The one that undoes Extras has what is left of the 2 s,
            // at least 0.5 s of which are over. Not measured: a busy computer adds to it as it likes.
            let hung = bench.state().hung.clone();
            match hung.as_slice() {
                [] => assert!(!hangs),
                [(_, early), undone @ ..] => {
                    let short = |(limit, _): &(Duration, bool)| limit.as_millis() <= 1500;
                    assert!(*early && undone.len() < 2, "{hung:?}");
                    assert!(undone.iter().all(short), "{hung:?}");
                }
            }
            assert_eq!(bench.mode(), "balanced");
            assert_eq!(bench.cpu(), ("1".into(), "balance_performance".into()));
        });
    }
}

/// A Go 2 without a platform profile gets its limits back through RyzenAdj, which must not take the CPU's turn. The
/// same for one that a stop meets while it gives something back.
#[test]
fn an_uninstall_gives_a_hanging_ryzenadj_a_short_time() {
    let run_of = |stopped: bool| {
        run(async move {
            let mut saved = values([16, 25, 30], "balanced");
            saved["epp"] = json!("power");
            let bench = Bench::new("83N0")
                .with_helper()
                .saved_as(json!({"settings": saved, "baseline": {"epp": "balance_performance"}}));
            std::fs::remove_dir_all(bench.root.0.join(PROFILE)).unwrap();
            let bench = bench.started().await;
            let (op, stop) = op(&bench.env, Name::Tdp, Kind::Cleanup);
            if stopped {
                stop.request();
            }
            bench.state().hangs = Some(stop); // which comes now at the latest
            let error = bench.tdp.uninstall(op).await.unwrap_err();
            assert_eq!(error.message(), "TDP: timeout");
            let hung = bench.state().hung.clone();
            match stopped {
                true => assert_eq!(hung, [(Duration::from_secs(2), false)]),
                false => assert!(matches!(hung[..], [(_, true)]), "{hung:?}"),
            }
            assert_eq!(bench.cpu().1, "balance_performance");
        })
    };
    run_of(true);
    run_of(false);
}

/// A write that failed says nothing about what the hardware holds.
#[test]
fn limits_whose_writes_failed_are_put_back_once_they_work() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        let sppt = format!("{WMI}/{}/current_value", PPT[1]);
        bench.machine.put(&sppt, "15");
        bench.state().refused = vec!["ppt", "profile=custom"];
        for _ in 0..30 {
            bench.pass_after(5).await;
        }
        bench.state().refused.clear();
        for _ in 0..12 {
            bench.pass_after(5).await;
        }
        assert_eq!(bench.firmware(), [16, 25, 30]);
        assert_eq!(bench.mode(), "custom");
        bench.unload().await;
    });
}

/// Without a readable table nothing else notices that the firmware's own limits stayed.
#[test]
fn a_last_round_that_failed_is_made_up_for_by_the_passes() {
    for firmware in [true, false] {
        run(async {
            let bench = Bench::new("83N0").with_extras([35, 50, 50]);
            if !firmware {
                std::fs::remove_dir_all(bench.root.0.join(WMI)).unwrap();
            }
            bench.state().info = Some(UNREADABLE);
            let bench = bench.started().await;
            bench.unload().await; // the loops: here only the rounds run
            bench.tdp.passes.control.inner().ready = true;
            bench.charger(false);
            bench.pass().await;
            tokio::time::sleep(Duration::from_secs(8)).await;
            let now = bench.env.clock.now();
            bench.state().smu = Some((now, [16.0, 25.0, 30.0]));
            bench.state().smu_code = 1;
            tokio::time::sleep(Duration::from_secs(5)).await; // the last one
            bench.pass_after(5).await;
            assert_eq!(bench.machine.smu(), [16.0, 25.0, 30.0]);
            bench.state().smu_code = 0;
            bench.pass_after(5).await;
            assert_eq!(bench.machine.smu(), [35.0, 50.0, 50.0], "{firmware}");
            bench.wrote();
            for _ in 0..15 {
                bench.pass_after(5).await;
            }
            assert_eq!(bench.wrote(), [""; 0], "{firmware}");
            bench.unload().await;
        });
    }
}

#[test]
fn a_write_that_works_ends_the_wait_after_the_failed_ones() {
    for by in ["a change", "off and on", "a round"] {
        run(async {
            let bench = Bench::new("83N0").started().await;
            bench.unload().await; // the loops: here only the rounds run
            bench.tdp.passes.control.inner().ready = true;
            let sppt = format!("{WMI}/{}/current_value", PPT[1]);
            bench.machine.put(&sppt, "15");
            bench.state().refused = vec!["ppt", "profile=custom"];
            bench.charger(false);
            for _ in 0..3 {
                bench.pass_after(5).await; // the next one is due in a minute
            }
            bench.state().refused.clear();
            match by {
                "a change" => drop(bench.set("", [16, 25, 30], "balanced").await),
                "off and on" => {
                    bench.call("set_plugin_enabled", json!([false])).await;
                    bench.call("set_plugin_enabled", json!([true])).await;
                }
                _ => tokio::time::sleep(Duration::from_secs(1)).await,
            }
            assert_eq!(bench.firmware(), [16, 25, 30], "{by}");
            bench.machine.put(&sppt, "15");
            bench.pass_after(5).await;
            bench.pass_after(5).await;
            assert_eq!(bench.firmware(), [16, 25, 30], "{by}");
            bench.unload().await;
        });
    }
}

/// Whether the panels may say that the limits run.
async fn held(bench: &Bench) -> bool {
    bench.call("get_settings", json!([])).await["running"]["held"] == true
}

/// The same limits applied again after the plugin gave up run again.
#[test]
fn limits_applied_again_count_as_held() {
    for by in ["a change", "a game"] {
        run(async {
            let same = json!({"game_profiles": {"7": values([16, 25, 30], "balanced")}});
            let bench = Bench::new("83N0").saved_as(same).started().await;
            bench.set("", [16, 25, 30], "balanced").await;
            let taken = async || {
                for _ in 0..12 {
                    bench
                        .machine
                        .put(&format!("{PROFILE}/profile"), "performance");
                    bench.wrote();
                    bench.pass_after(5).await;
                }
            };
            taken().await;
            assert!(!held(&bench).await, "{by}");
            match by {
                "a change" => drop(bench.set("", [16, 25, 30], "balanced").await),
                _ => {
                    bench.play("7");
                    bench.pass_after(5).await;
                }
            }
            assert_eq!(bench.mode(), "custom", "{by}");
            assert!(held(&bench).await, "{by}");
            bench.pass_after(5).await;
            assert!(held(&bench).await, "{by}");
            taken().await; // the tries begin anew, and end again
            assert!(!held(&bench).await, "{by}");
            bench.unload().await;
        });
    }
}

/// Also limits that never ran: at the start, of a game, after a charger change.
#[test]
fn limits_the_firmware_refuses_from_the_start_are_not_held() {
    for by in ["the start", "a game", "the charger"] {
        run(async {
            let silent = json!({"game_profiles": {"7": values([8, 15, 20], "silent")}});
            let bench = Bench::new("83N0").saved_as(silent);
            if by == "the start" {
                bench.state().refused = vec!["ppt"];
            }
            let bench = bench.started().await;
            bench.state().refused = vec!["ppt"];
            match by {
                "a game" => bench.play("7"),
                "the charger" => {
                    let sppt = format!("{WMI}/{}/current_value", PPT[1]);
                    bench.machine.put(&sppt, "15");
                    bench.charger(false);
                }
                _ => {}
            }
            bench.pass_after(5).await;
            assert!(held(&bench).await, "{by}: not given up after one try");
            for _ in 0..23 {
                bench.pass_after(5).await;
            }
            assert!(!held(&bench).await, "{by}");
            bench.state().refused.clear();
            for _ in 0..13 {
                bench.pass_after(5).await;
            }
            assert!(held(&bench).await, "{by}");
            bench.unload().await;
        });
    }
}

/// Taken but held differently: the page still shows the limits from before the game.
#[test]
fn limits_of_a_game_the_firmware_holds_differently_are_not_held() {
    run(async {
        let game = json!({"game_profiles": {"7": values([20, 32, 35], "performance")}});
        let bench = Bench::new("83N0").saved_as(game).started().await;
        bench.state().ignored = vec!["ppt_pl2"];
        bench.play("7");
        for _ in 0..24 {
            bench.pass_after(5).await;
        }
        assert!(!held(&bench).await);
        bench.state().ignored.clear();
        for _ in 0..13 {
            bench.pass_after(5).await;
        }
        assert!(held(&bench).await);
        bench.unload().await;
    });
}

/// How often the console went through a low profile.
fn dips(wrote: &[String]) -> usize {
    wrote.iter().filter(|w| *w == "profile=low-power").count()
}

/// Each trip through a low profile costs power for a moment, and a mode somebody chose meanwhile is theirs.
#[test]
fn a_firmware_that_refuses_for_good_is_left_in_its_mode_after_three_tries() {
    // it refuses the limits: in place they are still tried, and held once they are taken
    run(async {
        let bench = Bench::new("83N0").started().await;
        let sppt = format!("{WMI}/{}/current_value", PPT[1]);
        bench.machine.put(&sppt, "15");
        bench.state().refused = vec!["ppt"];
        bench.wrote();
        for _ in 0..720 {
            bench.pass_after(5).await;
        }
        assert_eq!(dips(&bench.wrote()), 3);
        assert_eq!(bench.mode(), "custom");
        assert!(!held(&bench).await);
        bench.state().refused.clear();
        for _ in 0..12 {
            bench.pass_after(5).await;
        }
        assert_eq!(bench.firmware(), [16, 25, 30]);
        assert_eq!(dips(&bench.wrote()), 0);
        assert!(held(&bench).await);
    });
    // it refuses "custom", RyzenAdj fails, or the limits are refused: the mode chosen after that stays
    for fault in ["profile=custom", "ryzenadj", "ppt"] {
        run(async {
            let mut bench = Bench::new("83N0");
            if fault == "ryzenadj" {
                bench = bench.with_extras([35, 50, 50]);
                bench.state().info = Some(UNREADABLE);
            }
            let bench = bench.started().await;
            bench.pass_after(5).await;
            bench.state().refused = vec![fault];
            bench.state().smu_code = 1;
            let mode = format!("{PROFILE}/profile");
            bench.machine.put(&mode, "performance");
            for _ in 0..12 {
                bench.pass_after(5).await;
            }
            bench.wrote();
            for minute in 0..60 {
                bench.machine.put(&mode, "performance");
                for _ in 0..12 {
                    bench.pass_after(5).await;
                }
                assert_eq!(bench.mode(), "performance", "{fault} {minute}");
            }
            assert_eq!(bench.wrote(), [""; 0], "{fault}");
            assert!(!held(&bench).await, "{fault}");
            // the next change takes the mode again
            bench.state().refused.clear();
            bench.state().smu_code = 0;
            bench.env.clock.sleep_until(Some(Duration::from_secs(9000)));
            bench.pass_after(5).await;
            assert_eq!(bench.mode(), "custom", "{fault}");
            bench.unload().await;
        });
    }
}
