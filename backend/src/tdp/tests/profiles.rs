// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Games' own profiles: made, edited while they run or not, turned off and deleted.

use super::*;

const SILENT: [i64; 3] = [8, 15, 20];
const BALANCED: [i64; 3] = [16, 25, 30];
const PERFORMANCE: [i64; 3] = [20, 32, 35];

/// A started console with Silent saved for game 7.
async fn with_profile() -> Bench {
    let profiles = json!({"7": values(SILENT, "silent")});
    let bench = Bench::new("83N0").saved_as(json!({"game_profiles": profiles}));
    bench.started().await
}

fn stored(app: &str, watts: [i64; 3], preset: &str) -> Value {
    let mut args = limits(app, watts, preset);
    args[6] = json!(true);
    args
}

#[test]
fn a_running_games_limits_become_its_profile() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.set("", PERFORMANCE, "performance").await;
        bench.play("7");
        let state = bench.set("7", SILENT, "silent").await;
        let answer = json!({"cpu_power_errors": [], "applied": true, "saved_only": false});
        assert_eq!(state, answer);
        assert_eq!(bench.firmware(), SILENT);
        let file = bench.file();
        assert_eq!(file["settings"]["spl"], 20_000, "Global stays");
        let state = bench.call("get_game_profile", json!(["7"])).await;
        let profile = json!({
            "spl": 8000, "sppt": 15000, "fppt": 20000, "preset": "silent",
            "cpu_boost_enabled": true, "epp": "balance_performance",
        });
        assert_eq!(
            (&state["exists"], &state["active"]),
            (&json!(true), &json!(true))
        );
        assert_eq!(state["profile"], profile);
        assert_eq!(state["ac_separate"], false);
        assert_eq!(state["ac_profile"]["spl"], 8000);
        assert_eq!(state["ac_profile"]["ac_preset"], "");
        assert_eq!(
            bench.event("profile_saved")["context"]["outcome"],
            "confirmed"
        );
        // a slider alone keeps the preset's name until the values say otherwise
        bench.set("7", [9, 15, 20], "").await;
        assert_eq!(bench.file()["game_profiles"]["7"]["preset"], "silent");
        let running = &bench.call("get_settings", json!([])).await["running"];
        assert_eq!(
            (&running["preset"], &running["game"]),
            (&json!("custom"), &json!(true))
        );
        let unknown = bench.call("get_game_profile", json!(["8"])).await;
        let nothing = json!({"exists": false, "active": false, "profile": {}, "ac_separate": false, "ac_profile": {}});
        assert_eq!(unknown, nothing);
        bench.unload().await;
    });
}

#[test]
fn changes_that_do_not_run_write_no_hardware() {
    run(async {
        let bench = with_profile().await;
        bench.wrote();
        let state = bench
            .call("apply_tdp", stored("7", PERFORMANCE, "performance"))
            .await;
        assert_eq!(
            state,
            json!({"applied": false, "saved_only": true, "stored": true})
        );
        assert_eq!(bench.file()["game_profiles"]["7"]["spl"], 20_000);
        // Global behind a game's own profile: it neither replaces what runs nor ends the rounds for it
        bench.play("7");
        bench.pass_after(5).await;
        assert_eq!(bench.firmware(), PERFORMANCE);
        bench.wrote();
        let state = bench.set("", SILENT, "silent").await;
        let text = "Global TDP settings saved. They will apply when no game profile is active.";
        assert_eq!(
            state,
            json!({"applied": false, "saved_only": true, "message": text})
        );
        assert_eq!(bench.wrote(), [""; 0]);
        assert_eq!(bench.file()["settings"]["active_spl"], 20_000);
        bench.disk_full(true);
        let text = bench.refusal("apply_tdp", limits("", BALANCED, "")).await;
        assert!(
            text.starts_with("Could not save global TDP settings: "),
            "{text}"
        );
        assert_eq!(bench.wrote(), [""; 0]);
        bench.disk_full(false);
        bench.play("");
        bench.pass_after(5).await;
        assert_eq!(bench.firmware(), SILENT);
        bench.unload().await;
    });
}

#[test]
fn a_change_for_another_moment_is_refused() {
    run(async {
        let bench = with_profile().await;
        bench.wrote();
        let expect = |app: &str, expected: Value| {
            let mut args = limits(app, PERFORMANCE, "");
            args[5] = expected;
            args
        };
        let gone = "game is no longer active";
        for (args, text) in [
            (limits("7", PERFORMANCE, ""), gone),
            (expect("", json!("7")), "foreground game changed"),
            (
                stored("8", PERFORMANCE, ""),
                "this game has no profile in use",
            ),
            (stored("", PERFORMANCE, ""), "invalid TDP request"),
            (expect("", json!("x y")), "invalid TDP request"),
            (
                json!([1.5, 2, 3, "", "", null, false]),
                "invalid TDP request",
            ),
            (
                json!([true, 2, 3, "", "", null, false]),
                "invalid TDP request",
            ),
        ] {
            assert_eq!(
                bench.refusal("apply_tdp", args.clone()).await,
                text,
                "{args}"
            );
        }
        bench.play("7");
        let text = "game is running; change its settings as the running game";
        let args = stored("7", PERFORMANCE, "");
        assert_eq!(bench.refusal("apply_tdp", args).await, text);
        for (rpc, args) in [
            ("get_game_profile", json!([""])),
            ("delete_game_profile", json!(["x y"])),
        ] {
            assert_eq!(bench.refusal(rpc, args).await, "invalid app id");
        }
        for (rpc, args) in [
            ("set_game_profile_active", json!(["7", 1])),
            (
                "set_game_ac_profile",
                json!(["7", 1, 2, 3, "yes", "", false]),
            ),
            ("set_game_ac_profile", json!(["", 1, 2, 3, true, "", false])),
        ] {
            assert_eq!(bench.refusal(rpc, args).await, "invalid profile request");
        }
        bench.play("");
        let args = json!(["8", 20_000, 32_000, 35_000, true, "", false]);
        assert_eq!(bench.refusal("set_game_ac_profile", args).await, gone);
        assert_eq!(bench.wrote(), [""; 0]);
        bench.unload().await;
    });
}

#[test]
fn a_charger_half_saved_on_battery_runs_on_the_charger() {
    run(async {
        let bench = with_profile().await;
        bench.charger(false);
        bench.play("7");
        bench.pass_after(5).await;
        assert_eq!(bench.firmware(), SILENT);
        bench.wrote();
        let own = |on| json!(["7", 20_000, 32_000, 35_000, on, "performance", false]);
        bench.call("set_game_ac_profile", own(true)).await;
        assert_eq!(bench.wrote(), [""; 0]);
        let event = bench.event("ac_profile_saved");
        assert_eq!(event["context"]["enabled"], true);
        let saved = &bench.file()["game_profiles"]["7"];
        assert_eq!(saved["ac_preset"], "performance");
        // without a name the same values keep theirs, and others do not get it
        for (spl, name) in [(20_000, "performance"), (25_000, "")] {
            let args = json!(["7", spl, 32_000, 35_000, true, "", false]);
            bench.call("set_game_ac_profile", args).await;
            assert_eq!(bench.file()["game_profiles"]["7"]["ac_preset"], name);
        }
        bench.call("set_game_ac_profile", own(true)).await;
        // on battery the sliders set what runs, not the charger half
        bench.set("7", BALANCED, "balanced").await;
        assert_eq!(bench.firmware(), BALANCED);
        bench.set("7", SILENT, "silent").await;
        bench.charger(true);
        bench.pass_after(5).await;
        assert_eq!(bench.firmware(), PERFORMANCE);
        // the sliders edit the battery half; what runs on the charger stays
        bench.set("7", BALANCED, "balanced").await;
        assert_eq!(bench.firmware(), PERFORMANCE);
        assert_eq!(bench.file()["game_profiles"]["7"]["spl"], 16_000);
        // without the half the battery values run on the charger too
        bench.call("set_game_ac_profile", own(false)).await;
        assert_eq!(bench.firmware(), BALANCED);
        assert_eq!(bench.file()["settings"]["active_spl"], 16_000);
        bench.unload().await;
    });
}

#[test]
fn a_profile_turned_off_is_kept_and_one_deleted_is_gone() {
    run(async {
        let bench = with_profile().await;
        bench.play("7");
        bench.pass_after(5).await;
        let before = bench.file()["game_profiles"]["7"].clone();
        bench
            .call("set_game_profile_active", json!(["7", false]))
            .await;
        assert_eq!(bench.firmware(), BALANCED);
        assert_eq!(
            bench.file()["inactive_game_profiles"]["7"]["spl"],
            before["spl"]
        );
        let state = bench.call("get_game_profile", json!(["7"])).await;
        assert_eq!(
            (&state["exists"], &state["active"]),
            (&json!(true), &json!(false))
        );
        bench
            .call("set_game_profile_active", json!(["7", true]))
            .await;
        assert_eq!(bench.firmware(), SILENT);
        assert_eq!(bench.file()["inactive_game_profiles"], json!({}));
        bench.event("profile_active");
        bench.event("profile_inactive");
        // one that never was starts from Global
        bench
            .call("set_game_profile_active", json!(["8", true]))
            .await;
        assert_eq!(bench.firmware(), SILENT, "the game in front goes on");
        let rows = bench.call("list_game_profiles", json!([])).await;
        let row = |app, spl, preset| {
            json!({"app_id": app, "active": true, "ac_separate": false, "preset": preset, "spl": spl,
                   "ac_preset": "", "ac_spl": spl})
        };
        let mut rows = rows["profiles"].as_array().unwrap().clone();
        rows.sort_by_key(|row| row["app_id"].to_string());
        assert_eq!(rows, [row("7", 8000, "silent"), row("8", 16_000, "")]);
        bench.call("delete_game_profile", json!(["7"])).await;
        assert_eq!(bench.firmware(), BALANCED);
        assert!(bench.file()["game_profiles"].get("7").is_none());
        assert_eq!(
            bench.event("profile_deleted")["context"]["outcome"],
            "confirmed"
        );
        bench.unload().await;
    });
}

/// Its CPU settings work without RyzenAdj and the firmware's limits, and only a profile that is on can be changed.
#[test]
fn a_profile_is_turned_on_and_off_where_nothing_sets_limits() {
    run(async {
        let mut profile = values(SILENT, "silent");
        profile["epp"] = json!("power");
        let mut global = values(BALANCED, "balanced");
        global["epp"] = json!("balance_power");
        let saved = json!({"settings": global, "inactive_game_profiles": {"7": profile}});
        let bench = Bench::new("83N0").saved_as(saved);
        std::fs::remove_dir_all(bench.root.0.join("sys/class/firmware-attributes")).unwrap();
        let bench = bench.started().await;
        let caps = bench.call("get_caps", json!([])).await;
        assert_eq!(caps["tdp_available"], false);
        bench.play("7");
        bench.pass_after(5).await;
        assert_eq!(bench.cpu().1, "balance_power");
        bench
            .call("set_game_profile_active", json!(["7", true]))
            .await;
        assert_eq!(bench.cpu().1, "power");
        let file = bench.file();
        assert_eq!(file["inactive_game_profiles"], json!({}));
        assert_eq!(file["game_profiles"]["7"]["spl"], profile["spl"]);
        bench
            .call(
                "set_epp",
                json!(["balance_performance", "7", false, "7", false]),
            )
            .await;
        assert_eq!(bench.cpu().1, "balance_performance");
        bench
            .call("set_game_profile_active", json!(["7", false]))
            .await;
        assert_eq!(bench.cpu().1, "balance_power");
        assert_eq!(bench.file()["game_profiles"], json!({}));
        bench.unload().await;
    });
}

/// The game goes on with the CPU settings of Global.
#[test]
fn a_profile_is_deleted_where_nothing_sets_limits() {
    run(async {
        let mut profile = values(SILENT, "silent");
        profile["epp"] = json!("power");
        let mut global = values(BALANCED, "balanced");
        global["epp"] = json!("balance_power");
        let saved = json!({"settings": global, "game_profiles": {"7": profile}});
        let bench = Bench::new("83N0").saved_as(saved);
        std::fs::remove_dir_all(bench.root.0.join("sys/class/firmware-attributes")).unwrap();
        let bench = bench.started().await;
        bench.play("7");
        bench.pass_after(60).await;
        assert_eq!(bench.cpu().1, "power");
        bench.call("delete_game_profile", json!(["7"])).await;
        assert_eq!(bench.cpu().1, "balance_power");
        assert_eq!(bench.file()["game_profiles"], json!({}));
        bench.unload().await;
    });
}

/// The firmware gave its range before and not now: the limits could not follow, and nobody would try again.
#[test]
fn a_switch_while_the_firmware_does_not_answer_is_refused() {
    let silent = |bench: &Bench| bench.state().unreadable = vec![("ppt_pl1_spl/max_value", 5)];
    let why = "the firmware did not answer with its TDP limits; try again";
    run(async {
        let mut profile = values(SILENT, "silent");
        profile["epp"] = json!("power");
        let mut global = values([16, 25, 30], "balanced");
        global["epp"] = json!("balance_power");
        let saved = json!({"settings": global, "game_profiles": {"7": profile}});
        let bench = Bench::new("83N0").saved_as(saved).started().await;
        bench.play("7");
        bench.pass_after(5).await;
        for on in [false, true] {
            let (before, runs) = (bench.file(), bench.firmware());
            silent(&bench);
            bench.wrote();
            let text = bench
                .refusal("set_game_profile_active", json!(["7", on]))
                .await;
            assert_eq!((text.as_str(), bench.wrote().len()), (why, 0));
            bench.state().unreadable.clear();
            assert_eq!((bench.file(), bench.firmware()), (before, runs), "{text}");
            bench
                .call("set_game_profile_active", json!(["7", on]))
                .await;
        }
        assert_eq!(bench.firmware(), SILENT);
        bench.unload().await;
    });
    // 40/43/53 W is above what is assumed without an answer
    let own = [40, 43, 53];
    for playing in ["7", ""] {
        run(async {
            let saved = json!({"inactive_game_profiles": {"7": values(own, "custom")}});
            let bench = Bench::new("83N6").saved_as(saved).started().await;
            bench.play(playing);
            bench.pass_after(5).await;
            let before = bench.file();
            silent(&bench);
            let args = json!(["7", true]);
            let text = bench.refusal("set_game_profile_active", args.clone()).await;
            assert_eq!(text, why);
            assert_eq!(
                bench.refusal("set_extras_unlocked", json!([false])).await,
                why
            );
            assert_eq!(bench.file(), before);
            bench.state().unreadable.clear();
            bench.call("set_game_profile_active", args).await;
            assert_eq!(bench.file()["game_profiles"]["7"]["spl"], 40_000);
            // a game that does not run is turned off without its limits
            if playing.is_empty() {
                silent(&bench);
                let args = json!(["7", false]);
                bench.call("set_game_profile_active", args).await;
                let kept = &bench.file()["inactive_game_profiles"]["7"];
                assert_eq!(kept["fppt"], 53_000);
            }
            bench.unload().await;
        });
    }
}

/// 40/43/53 W is above what is assumed without an answer: nothing may be saved from that, and a CPU setting needs no
/// range at all.
#[test]
fn saved_limits_are_not_lowered_while_the_firmware_does_not_answer() {
    run(async {
        let own = [40, 43, 53];
        let saved = json!({"settings": values(own, "custom"), "game_profiles": {"7": values(own, "custom")}});
        let bench = Bench::new("83N6").saved_as(saved).started().await;
        bench.play("8");
        bench.pass_after(5).await;
        let before = bench.file();
        bench.state().unreadable = vec![("ppt_pl1_spl/max_value", 5)];
        let why = "the firmware did not answer with its TDP limits; try again";
        let text = bench.refusal("apply_tdp", stored("7", [39, 43, 53], "custom"));
        assert_eq!(text.await, why);
        let charger = json!(["7", 40_000, 43_000, 53_000, true, "custom", true]);
        assert_eq!(bench.refusal("set_game_ac_profile", charger).await, why);
        assert_eq!(bench.file(), before);
        bench
            .call("set_epp", json!(["power", "8", false, "8", false]))
            .await;
        let mut file = bench.file();
        let new = file["game_profiles"]["8"].take();
        let watts = ["spl", "sppt", "fppt"].map(|key| new[key].clone());
        assert_eq!(
            (json!(watts), &new["epp"]),
            (json!([40_000, 43_000, 53_000]), &json!("power"))
        );
        // Global behind a running profile
        let before = bench.file();
        assert_eq!(
            bench.refusal("apply_tdp", limits("", own, "custom")).await,
            why
        );
        assert_eq!(bench.file(), before);
        bench.state().unreadable.clear();
        bench.unload().await;
    });
}

/// A change that raced the switch would make a second profile, and the tuned one would be lost.
#[test]
fn a_change_for_a_profile_that_was_just_turned_off_is_refused() {
    run(async {
        let bench = with_profile().await;
        bench.play("7");
        bench.pass_after(5).await;
        bench
            .call("set_game_profile_active", json!(["7", false]))
            .await;
        let before = bench.file();
        bench.wrote();
        for (rpc, args) in [
            ("set_epp", json!(["power", "7", false, "7", false])),
            ("set_cpu_boost", json!([false, "7", false, "7", false])),
            ("apply_tdp", limits("7", PERFORMANCE, "performance")),
            (
                "set_game_ac_profile",
                json!(["7", 20_000, 32_000, 35_000, true, "performance", false]),
            ),
        ] {
            let why = "this game's profile is turned off; turn it on to change its settings";
            let text = bench.refusal(rpc, args).await;
            assert!(text.contains(why), "{rpc}: {text}");
        }
        assert_eq!(bench.file(), before);
        assert_eq!(bench.wrote(), [""; 0]);
        bench
            .call("set_game_profile_active", json!(["7", true]))
            .await;
        assert_eq!(bench.firmware(), SILENT);
        bench.unload().await;
    });
}

#[test]
fn only_a_new_profile_meets_the_limit_of_512() {
    run(async {
        let many = |range: std::ops::Range<usize>| {
            let all = range.map(|n| (n.to_string(), values(SILENT, "silent")));
            Value::Object(all.collect())
        };
        let bench = Bench::new("83N0")
            .saved_as(
                json!({"game_profiles": many(100..500), "inactive_game_profiles": many(500..612)}),
            )
            .started()
            .await;
        bench.play("7");
        let text = bench
            .refusal("apply_tdp", limits("7", PERFORMANCE, ""))
            .await;
        assert!(
            text.contains("maximum number of game profiles reached"),
            "{text}"
        );
        bench.play("100");
        bench.set("100", PERFORMANCE, "").await;
        bench
            .call("set_game_profile_active", json!(["600", true]))
            .await;
        bench.call("delete_game_profile", json!(["601"])).await;
        bench.play("7");
        bench.set("7", PERFORMANCE, "").await;
        let count = |key| bench.file()[key].as_object().unwrap().len();
        assert_eq!(
            count("game_profiles") + count("inactive_game_profiles"),
            512
        );
        bench.unload().await;
    });
    // a file that has more keeps them
    run(async {
        let all = (0..600).map(|n| ((n + 100).to_string(), values(SILENT, "silent")));
        let all = Value::Object(all.collect());
        let bench = Bench::new("83N0")
            .saved_as(json!({"game_profiles": all}))
            .started()
            .await;
        bench.call("delete_game_profile", json!(["100"])).await;
        assert_eq!(
            bench.file()["game_profiles"].as_object().unwrap().len(),
            599
        );
        bench.unload().await;
    });
}

#[test]
fn what_the_panel_shows_is_what_this_console_can_run() {
    run(async {
        let mut game = values([45, 60, 70], "own");
        game["ac_spl"] = json!(50_000);
        let bench = Bench::new("83N0")
            .saved_as(
                json!({"settings": values([45, 60, 70], "own"), "game_profiles": {"7": game}}),
            )
            .started()
            .await;
        let state = bench.call("get_settings", json!([])).await;
        assert_eq!(
            [&state["spl"], &state["sppt"], &state["fppt"]],
            [35_000, 50_000, 50_000]
        );
        assert_eq!(state["active_fppt"], 45_000, "Extras are locked");
        let state = bench.call("get_game_profile", json!(["7"])).await;
        assert_eq!(state["profile"]["spl"], 35_000);
        assert_eq!(state["ac_profile"]["spl"], 35_000);
        let rows = bench.call("list_game_profiles", json!([])).await;
        assert_eq!(rows["profiles"][0]["ac_spl"], 35_000);
        bench.unload().await;
    });
}

#[test]
fn settings_of_every_released_version_are_taken_as_they_are() {
    let global = json!({
        "spl": 12_000, "sppt": 18_000, "fppt": 24_000, "enabled": true, "extras_unlocked": true,
        "advanced_tdp_control": false, "cpu_boost_enabled": false, "epp": "balance_power",
        "active_spl": 12_000, "active_sppt": 18_000, "active_fppt": 24_000, "active_preset": "silent",
    });
    let game = json!({
        "spl": 20_000, "sppt": 25_000, "fppt": 30_000, "preset": "performance", "ac_separate": true,
        "ac_spl": 25_000, "ac_sppt": 30_000, "ac_fppt": 35_000, "ac_preset": "max",
        "cpu_boost_enabled": true, "epp": "performance", "ac_cpu_boost_enabled": true, "ac_epp": "performance",
    });
    let old = json!({"schema_version": 2, "settings": global, "game_profiles": {"1091500": game}});
    let mut newer = old.clone();
    newer["baseline"] = json!({"pending": true});
    newer["inactive_game_profiles"] = json!({"570": game});
    for (version, saved) in [("2.1.0", old), ("2.2.0", newer)] {
        run(async {
            let bench = Bench::new("83N0")
                .with_helper()
                .saved_as(saved)
                .started()
                .await;
            bench
                .call("set_separate_battery_presets", json!([true]))
                .await;
            let file = bench.file();
            let kept = |now: &Value, before: &Value| {
                for (key, value) in before.as_object().unwrap() {
                    if !key.starts_with("active_") {
                        assert_eq!(&now[key], value, "{version} {key}");
                    }
                }
            };
            kept(&file["settings"], &global);
            kept(&file["game_profiles"]["1091500"], &game);
            if version == "2.2.0" {
                kept(&file["inactive_game_profiles"]["570"], &game);
            }
            bench.unload().await;
        });
    }
}

/// A new installation leaves the console alone. Everything 2.5.0 saved, also only a game's profile, was with TDP on.
#[test]
fn tdp_starts_off_only_where_nothing_was_saved() {
    run(async {
        let bench = Bench::new("83N0").fresh().started().await;
        let state = bench.call("get_settings", json!([])).await;
        assert_eq!(state["enabled"], false);
        bench.play("7");
        bench.pass_after(5).await;
        assert_eq!(bench.wrote(), Vec::<String>::new());
        bench.call("set_plugin_enabled", json!([true])).await;
        assert_eq!(bench.firmware(), BALANCED);
        bench.unload().await;

        let profile = json!({"7": values(SILENT, "silent")});
        let saved = [
            json!({"settings": {}}),
            json!({"settings": {"spl": 16000, "sppt": 25000, "fppt": 30000, "active_preset": "balanced"}}),
            json!({"game_profiles": profile}),
            json!({"inactive_game_profiles": profile}),
        ];
        for file in saved {
            let bench = Bench::new("83N0").saved_as(file.clone()).started().await;
            let state = bench.call("get_settings", json!([])).await;
            assert_eq!(state["enabled"], true, "{file}");
            assert_eq!(bench.firmware(), BALANCED, "{file}");
            bench.unload().await;
        }
        let off = json!({"settings": {"enabled": false}, "game_profiles": profile});
        let bench = Bench::new("83N0").saved_as(off).started().await;
        assert_eq!(bench.wrote(), Vec::<String>::new());
        bench.unload().await;
    });
}

/// A preset saved while the firmware allowed more or less is still no choice of the user's own.
#[test]
fn own_limits_outlive_a_preset_of_another_firmware_range() {
    for (then, now) in [([35, 37, 45], [30, 32, 40]), ([30, 32, 40], [35, 37, 45])] {
        run(async {
            let bench = Bench::new("83N0").started().await;
            bench.set("", [12, 15, 20], "custom").await;
            bench.ceilings(then);
            bench.set("", then, "max").await;
            bench.ceilings(now);
            bench.set("", SILENT, "silent").await;
            let state = bench.call("get_settings", json!([])).await;
            assert_eq!(state["custom_spl"], 12_000, "{then:?}");
            // picked in a panel that read the range before it changed
            bench.set("", [12, 16, 20], "custom").await;
            bench.set("", then.map(|w| w.min(30)), "max").await;
            let state = bench.call("get_settings", json!([])).await;
            assert_eq!(state["custom_sppt"], 16_000, "{then:?}");
            bench.unload().await;
        });
    }
}

/// A preset leaves the user's own limits where the panels find them again: of Global, a game and its charger half.
#[test]
fn own_limits_outlive_a_preset() {
    run(async {
        // as 2.5.0 saved it
        let saved = json!({"settings": values([12, 14, 18], "custom")});
        let bench = Bench::new("83N0").saved_as(saved).started().await;
        let own =
            |half: &Value| ["spl", "sppt", "fppt"].map(|key| half[format!("custom_{key}")].clone());
        let watts = |w: [i64; 3]| w.map(|w| json!(w * 1000));
        let nothing = [Value::Null, Value::Null, Value::Null];
        assert_eq!(own(&bench.call("get_settings", json!([])).await), nothing);
        bench.set("", SILENT, "silent").await;
        bench.set("", BALANCED, "balanced").await;
        assert_eq!(bench.firmware(), BALANCED);
        let state = bench.call("get_settings", json!([])).await;
        assert_eq!(own(&state), watts([12, 14, 18]));

        bench.play("7");
        bench.set("7", [9, 10, 11], "custom").await;
        let profile = bench.call("get_game_profile", json!(["7"])).await;
        assert_eq!(own(&profile["profile"]), nothing, "a game has its own");
        bench.set("7", SILENT, "silent").await;
        for (target, preset) in [([13, 14, 15], "custom"), (PERFORMANCE, "performance")] {
            let [spl, sppt, fppt] = target.map(|w| w * 1000);
            let args = json!(["7", spl, sppt, fppt, true, preset, false]);
            bench.call("set_game_ac_profile", args).await;
        }
        let profile = bench.call("get_game_profile", json!(["7"])).await;
        assert_eq!(own(&profile["profile"]), watts([9, 10, 11]));
        assert_eq!(own(&profile["ac_profile"]), watts([13, 14, 15]));
        // "This game + charger" copies the game's limits without a name; as 2.5.0 did
        bench.set("7", [9, 10, 11], "custom").await;
        for (separate, target, preset) in [
            (false, [9, 10, 11], ""),
            (true, [9, 10, 11], ""),
            (true, SILENT, "silent"),
        ] {
            let [spl, sppt, fppt] = target.map(|w| w * 1000);
            let args = json!(["7", spl, sppt, fppt, separate, preset, false]);
            bench.call("set_game_ac_profile", args).await;
        }
        let half = bench.call("get_game_profile", json!(["7"])).await["ac_profile"].take();
        assert_eq!(own(&half), watts([9, 10, 11]));
        // Global while the game runs, and the profile of a game that does not
        bench.set("", [21, 22, 23], "custom").await;
        bench.set("", SILENT, "silent").await;
        bench.play("");
        bench.pass_after(5).await;
        bench
            .call("apply_tdp", stored("7", [6, 7, 8], "custom"))
            .await;
        bench.call("apply_tdp", stored("7", SILENT, "silent")).await;
        let state = bench.call("get_settings", json!([])).await;
        assert_eq!(own(&state), watts([21, 22, 23]));
        let profile = bench.call("get_game_profile", json!(["7"])).await;
        assert_eq!(own(&profile["profile"]), watts([6, 7, 8]));
        bench.unload().await;
    });
}
