// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! CPU Boost and EPP: global, per game, and for a game's charger half.

use super::*;

const SILENT: [i64; 3] = [8, 15, 20];

/// The arguments after the value, as rpcs.rs completes them.
fn scope(value: Value, app: &str, ac: bool) -> Value {
    json!([value, app, ac, null, false])
}

fn on_off(boost: &str, epp: &str) -> (String, String) {
    (boost.into(), epp.into())
}

fn epp_path(policy: usize) -> String {
    format!("{POLICY}{policy}/energy_performance_preference")
}

#[test]
fn both_controls_are_shown_and_set_for_everything() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        let state = bench
            .call("get_cpu_power_controls", json!(["", false]))
            .await;
        assert_eq!(
            state,
            json!({
                "available": true,
                "cpu_boost": {"available": true, "enabled": true, "error": ""},
                "epp": {
                    "available": true, "value": "balance_performance",
                    "profiles": ["default", "performance", "balance_performance", "balance_power", "power"],
                    "numeric_supported": true, "numeric_value": 128, "error": "", "min": 0, "max": 255,
                },
                "error": "",
                "profile": {"app_id": "", "ac_profile": false, "active": true, "cpu_boost_enabled": null, "epp": null},
            })
        );
        bench.wrote();
        bench
            .call("set_cpu_boost", scope(json!(false), "", false))
            .await;
        let state = bench.call("set_epp", scope(json!("77"), "", false)).await;
        assert_eq!(state["epp"]["numeric_value"], 77);
        assert_eq!(
            bench.wrote(),
            ["boost0=0", "boost1=0", "epp0=77", "epp1=77"]
        );
        assert_eq!(bench.file()["settings"]["epp"], "77");
        // a change of limits resets EPP: it comes last
        bench.set("", [20, 32, 35], "performance").await;
        assert_eq!(bench.cpu(), on_off("0", "77"));
        let event = bench.event("cpu_profile_saved");
        assert_eq!(event["context"]["scope"], "global");
        assert_eq!(event["context"]["outcome"], "applied");
        for (rpc, value, text) in [
            ("set_cpu_boost", json!(1), "invalid CPU Boost value"),
            ("set_epp", json!("256"), "invalid or unsupported EPP value"),
            (
                "set_epp",
                json!("turbo"),
                "invalid or unsupported EPP value",
            ),
            ("set_epp", json!(null), "invalid or unsupported EPP value"),
        ] {
            assert_eq!(bench.refusal(rpc, scope(value, "", false)).await, text);
        }
        bench.unload().await;
    });
}

#[test]
fn the_default_epp_is_confirmed_by_the_name_it_stands_for() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        // the kernel answers "default" with the name the console booted with
        let paths = [0, 1].map(|policy| bench.root.0.join(epp_path(policy)));
        bench.state().ignored = vec!["epp"];
        for path in &paths {
            std::fs::write(path, "performance").unwrap();
        }
        bench
            .call("set_epp", scope(json!("default"), "", false))
            .await;
        assert_eq!(bench.file()["settings"]["epp"], "default");
        bench.unload().await;
    });
}

#[test]
fn a_write_one_policy_refuses_is_taken_back_everywhere() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        let before = bench.file()["settings"].clone();
        bench.state().refused = vec!["boost1=0"];
        let text = bench
            .refusal("set_cpu_boost", scope(json!(false), "", false))
            .await;
        assert!(!text.is_empty());
        assert_eq!(bench.machine.get(&format!("{POLICY}0/boost")), "1");
        assert_eq!(bench.file()["settings"], before, "the choice too");

        // when that fails the choice stays, and with it the giving back
        bench.state().refused = vec!["boost1=0", "boost0=1"];
        bench
            .refusal("set_cpu_boost", scope(json!(false), "", false))
            .await;
        assert_eq!(bench.file()["settings"]["cpu_boost_enabled"], false);
        bench.state().refused.clear();
        bench.uninstall().await.unwrap();
        assert_eq!(bench.machine.get(&format!("{POLICY}0/boost")), "1");
    });
    // a write that says yes and does nothing is no success
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.state().ignored = vec!["epp"];
        bench
            .refusal("set_epp", scope(json!("power"), "", false))
            .await;
        assert!(bench.file()["settings"]["epp"].is_null());
        bench.unload().await;
    });
}

#[test]
fn a_choice_that_cannot_be_saved_never_reaches_the_hardware() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.wrote();
        bench.disk_full(true);
        let text = bench
            .refusal("set_cpu_boost", scope(json!(false), "", false))
            .await;
        assert!(text.starts_with("settings persist failed: "), "{text}");
        assert_eq!(bench.wrote(), [""; 0]);
        bench.disk_full(false);
        // the hardware refuses and the disk is full by then
        let (file, away) = (
            bench.root.0.join("settings/tdp_settings.json"),
            bench.root.0.join("away"),
        );
        bench.state().refused = vec!["boost"];
        bench.state().on_write = Some(Box::new(move |_| {
            if std::fs::rename(&file, &away).is_ok() {
                let _ = std::fs::create_dir(&file);
            }
        }));
        let text = bench
            .refusal("set_cpu_boost", scope(json!(false), "", false))
            .await;
        assert!(text.contains("; settings revert failed: "), "{text}");
        bench.state().on_write = None;
        bench.unload().await;
    });
}

#[test]
fn offline_cpu_policy_returning_ebusy_does_not_disable_epp() {
    run(async {
        let bench = Bench::new("83N0");
        bench.state().busy = vec!["policy1/energy_performance_preference"];
        let bench = bench.started().await;
        let state = bench
            .call("get_cpu_power_controls", json!(["", false]))
            .await;
        assert_eq!(state["epp"]["available"], true);
        assert_eq!(state["epp"]["value"], "balance_performance");
        let state = bench
            .call("set_epp", scope(json!("performance"), "", false))
            .await;
        assert_eq!(state["epp"]["value"], "performance");
        bench.unload().await;
    });
}

#[test]
fn an_epp_the_running_cpus_refuse_is_an_error_and_not_saved() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        let before = bench.file()["settings"]["epp"].clone();
        bench.state().refused = vec!["epp"];
        let answer = bench.answer("set_epp", scope(json!("power"), "", false));
        let answer = answer.await.unwrap();
        assert_eq!(answer["ok"], false, "{answer}");
        assert_eq!(bench.file()["settings"]["epp"], before);
        bench.unload().await;
    });
}

#[test]
fn a_control_some_policies_do_not_have_is_not_offered() {
    run(async {
        let bench = Bench::new("83N0");
        std::fs::remove_file(bench.root.0.join(epp_path(1))).unwrap();
        let bench = bench.started().await;
        let text = "EPP is missing from one or more CPU policies";
        let state = bench
            .answer("get_cpu_power_controls", json!(["", false]))
            .await;
        let state = state.unwrap();
        assert_eq!(
            (&state["ok"], &state["error"]),
            (&json!(false), &json!(text))
        );
        assert_eq!(state["state"]["cpu_boost"]["available"], true);
        bench.wrote();
        bench
            .refusal("set_epp", scope(json!("power"), "", false))
            .await;
        assert_eq!(bench.wrote(), [""; 0]);
        // the limits do not depend on it
        bench.set("", [20, 32, 35], "performance").await;
        bench.unload().await;
    });
}

#[test]
fn a_kernel_without_numbers_gets_the_nearest_name_and_the_number_stays_saved() {
    for (saved, name) in [
        ("77", "balance_performance"),
        ("204", "balance_power"),
        ("26", "performance"),
    ] {
        run(async {
            let mut settings = values([16, 25, 30], "balanced");
            settings["epp"] = json!(saved);
            let bench = Bench::new("83N0").saved_as(json!({"settings": settings}));
            for policy in 0..2 {
                let path = format!("{POLICY}{policy}/energy_performance_available_preferences");
                bench.root.write(
                    &path,
                    "default performance balance_performance balance_power power",
                );
            }
            let bench = bench.started().await;
            assert_eq!(bench.cpu().1, name);
            let state = bench
                .call("get_cpu_power_controls", json!(["", false]))
                .await;
            let note = state["epp"]["compatibility_note"].as_str().unwrap();
            let spaced = name.replace('_', " ");
            assert!(
                note.contains(&format!("Saved EPP {saved} uses {spaced} when")),
                "{note}"
            );
            assert_eq!(bench.file()["settings"]["epp"], saved);
            let text = bench
                .refusal("set_epp", scope(json!("100"), "", false))
                .await;
            assert_eq!(text, "invalid or unsupported EPP value");
            bench.unload().await;
        });
    }
}

#[test]
fn a_games_choice_ends_with_the_game() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.play("7");
        bench.pass_after(5).await;
        bench
            .call("set_cpu_boost", scope(json!(false), "7", false))
            .await;
        bench
            .call("set_epp", scope(json!("power"), "7", false))
            .await;
        assert_eq!(bench.cpu(), on_off("0", "power"));
        // what the system had became the global choice, or nothing could come back
        let file = bench.file();
        assert_eq!(file["settings"]["cpu_boost_enabled"], true);
        assert_eq!(file["settings"]["epp"], "balance_performance");
        assert_eq!(file["game_profiles"]["7"]["spl"], 16_000);
        // Global behind it is only saved
        bench.wrote();
        bench
            .call("set_epp", scope(json!("performance"), "", false))
            .await;
        assert_eq!(bench.wrote(), [""; 0]);
        for leave in ["exit", "off", "delete", "disable"] {
            match leave {
                "exit" => {
                    bench.play("");
                    bench.pass_after(5).await;
                }
                "off" => drop(
                    bench
                        .call("set_game_profile_active", json!(["7", false]))
                        .await,
                ),
                "delete" => drop(bench.call("delete_game_profile", json!(["7"])).await),
                _ => drop(bench.call("set_plugin_enabled", json!([false])).await),
            }
            assert_eq!(bench.cpu(), on_off("1", "performance"), "{leave}");
            if leave == "disable" {
                break;
            }
            bench.play("7");
            if leave == "off" {
                bench
                    .call("set_game_profile_active", json!(["7", true]))
                    .await;
            } else if leave == "delete" {
                bench
                    .call("set_cpu_boost", scope(json!(false), "7", false))
                    .await;
                bench
                    .call("set_epp", scope(json!("power"), "7", false))
                    .await;
            }
            bench.pass_after(5).await;
            assert_eq!(bench.cpu(), on_off("0", "power"), "before the next");
        }
        // with TDP off a game has no scope
        let text = bench
            .refusal("set_epp", scope(json!("power"), "7", false))
            .await;
        assert_eq!(text, "plugin disabled");
        bench.unload().await;
    });
}

/// A game that overrides a control nobody chose globally: its value is not what the system had.
#[test]
fn a_games_override_is_never_taken_for_the_global_value() {
    run(async {
        let mut game = values(SILENT, "silent");
        game["cpu_boost_enabled"] = json!(false);
        let bench = Bench::new("83N0").saved_as(json!({"game_profiles": {"7": game}}));
        bench.play("7");
        let bench = bench.started().await;
        assert_eq!(bench.cpu().0, "0");
        let text = bench
            .refusal("set_cpu_boost", scope(json!(true), "7", false))
            .await;
        let why = "cannot safely read the global CPU baseline; game setting was not saved";
        assert_eq!(text, why);
        bench.event("cpu_profile_failed");
        let ac = json!(["7", 20_000, 32_000, 35_000, true, "", false]);
        bench.call("set_game_ac_profile", ac).await;
        let settings = &bench.file()["settings"];
        assert!(settings["cpu_boost_enabled"].is_null(), "{settings}");
        assert_eq!(settings["epp"], "balance_performance");
        bench.uninstall().await.unwrap();
        assert_eq!(bench.cpu().0, "1", "what the system had is given back");
    });
}

#[test]
fn the_charger_half_has_choices_of_its_own() {
    run(async {
        let mut game = values(SILENT, "silent");
        game["epp"] = json!("power");
        let mut settings = values([16, 25, 30], "balanced");
        settings["epp"] = json!("balance_performance");
        settings["cpu_boost_enabled"] = json!(true);
        let bench = Bench::new("83N0")
            .saved_as(json!({"settings": settings, "game_profiles": {"7": game}}));
        bench.charger(false);
        bench.play("7");
        let bench = bench.started().await;
        let half = scope(json!("performance"), "7", true);
        assert_eq!(
            bench.refusal("set_epp", half.clone()).await,
            "separate AC profile is disabled"
        );
        let ac = json!(["7", 20_000, 32_000, 35_000, true, "performance", false]);
        bench.call("set_game_ac_profile", ac).await;
        // it starts with what the battery half has
        assert_eq!(bench.file()["game_profiles"]["7"]["ac_epp"], "power");
        bench.wrote();
        let state = bench.call("set_epp", half).await;
        assert_eq!(state["profile"]["active"], false);
        assert_eq!(bench.wrote(), [""; 0], "on battery");
        bench.charger(true);
        bench.pass_after(5).await;
        assert_eq!(bench.cpu().1, "performance");
        let state = bench
            .call("get_cpu_power_controls", json!(["7", true]))
            .await;
        assert_eq!(
            (&state["profile"]["active"], &state["profile"]["epp"]),
            (&json!(true), &json!("performance"))
        );
        bench.unload().await;
    });
    // an older profile's charger half had none and followed the battery one: it stays where it is
    run(async {
        let mut game = values(SILENT, "silent");
        for (key, value) in [("ac_spl", 20_000), ("ac_sppt", 32_000), ("ac_fppt", 35_000)] {
            game[key] = json!(value);
        }
        game["ac_separate"] = json!(true);
        game["epp"] = json!("power");
        let mut settings = values([16, 25, 30], "balanced");
        settings["epp"] = json!("performance");
        let bench = Bench::new("83N0")
            .saved_as(json!({"settings": settings, "game_profiles": {"7": game}}));
        bench.play("7");
        let bench = bench.started().await;
        assert_eq!(bench.cpu().1, "power");
        bench
            .call("set_epp", scope(json!("balance_power"), "7", false))
            .await;
        assert_eq!(bench.cpu().1, "power");
        assert_eq!(bench.file()["game_profiles"]["7"]["ac_epp"], "power");
        bench.unload().await;
    });
}

#[test]
fn a_choice_for_another_moment_is_refused() {
    run(async {
        let game = values(SILENT, "silent");
        let bench = Bench::new("83N0")
            .saved_as(json!({"game_profiles": {"7": game}}))
            .started()
            .await;
        bench.wrote();
        let epp = |app, ac, expected, stored| json!(["power", app, ac, expected, stored]);
        let invalid = "invalid CPU profile context";
        for (args, text) in [
            (
                epp("7", false, json!(null), false),
                "game is no longer active",
            ),
            (epp("", false, json!("7"), false), "foreground game changed"),
            (
                epp("8", false, json!(null), true),
                "this game has no profile in use",
            ),
            (epp("", true, json!(null), false), invalid),
            (epp("", false, json!(null), true), invalid),
            (epp("x y", false, json!(null), false), invalid),
            (epp("7", false, json!("x y"), false), invalid),
        ] {
            assert_eq!(bench.refusal("set_epp", args.clone()).await, text, "{args}");
        }
        assert_eq!(
            bench
                .refusal("get_cpu_power_controls", json!(["", true]))
                .await,
            invalid
        );
        // the profile of a game that does not run is only saved
        bench
            .call("set_epp", epp("7", false, json!(null), true))
            .await;
        assert_eq!(bench.wrote(), [""; 0]);
        assert_eq!(bench.file()["game_profiles"]["7"]["epp"], "power");
        bench.play("7");
        let text = "game is running; change its settings as the running game";
        assert_eq!(
            bench
                .refusal("set_epp", epp("7", false, json!(null), true))
                .await,
            text
        );
        bench.unload().await;
    });
}

#[test]
fn cpu_choices_follow_limits_the_firmware_refused_and_their_own_failure_is_told() {
    run(async {
        let mut settings = values([16, 25, 30], "balanced");
        settings["epp"] = json!("power");
        let bench = Bench::new("83N0").saved_as(json!({"settings": settings}));
        bench.state().refused = vec!["ppt"];
        let bench = bench.started().await;
        assert_eq!(bench.cpu().1, "power");
        bench.state().refused = vec!["epp"];
        bench.machine.put(&epp_path(1), "performance");
        let state = bench.call("reapply", json!([])).await;
        assert_eq!(state["skipped"], false);
        assert_eq!(state["cpu_power_errors"].as_array().unwrap().len(), 1);
        bench.event("cpu_power_restore_failed");
        assert_eq!(bench.firmware(), [16, 25, 30]);
        bench.unload().await;
    });
}
