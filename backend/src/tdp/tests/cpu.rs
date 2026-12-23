// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! CPU Boost and EPP: global, per game, and for a game's charger half.

use super::super::cpu::cpufreq_control_dirs;
use super::*;
use crate::diag::shown;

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
        bench.state().unreadable = vec![("policy1/energy_performance_preference", 16)];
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

/// The text of a read that fails although the CPU runs.
fn broken() -> String {
    shown(&Error::from(io::Error::from_raw_os_error(5)))
}

#[test]
fn an_offline_policy_is_left_out_but_one_that_fails_makes_the_control_unavailable() {
    for (file, control, name) in [
        ("policy1/boost", "cpu_boost", "CPU Boost"),
        ("policy1/energy_performance_preference", "epp", "EPP"),
    ] {
        run(async {
            let bench = Bench::new("83N0").started().await;
            let status = async |errno| {
                bench.state().unreadable = vec![(file, errno)];
                let answer = bench.answer("get_cpu_power_controls", json!(["", false]));
                answer.await.unwrap()["state"][control].clone()
            };
            assert_eq!(status(16).await["available"], true, "{name}");
            let failed = status(5).await;
            assert_eq!(failed["available"], false, "{name}");
            let text = format!("{name} state unavailable: {}", broken());
            assert_eq!(failed["error"], text);
            bench.unload().await;
        });
    }
}

#[test]
fn a_cpu_that_goes_offline_during_a_change_does_not_undo_it() {
    // when its own write is read back, and at the last look at all of them
    for path in ["policy1/boost", "policy0/boost"] {
        run(async {
            let bench = Bench::new("83N0").started().await;
            bench.state().breaks = vec![("boost1=0", path, 16)];
            bench
                .call("set_cpu_boost", scope(json!(false), "", false))
                .await;
            for policy in 0..2 {
                assert_eq!(bench.machine.get(&format!("{POLICY}{policy}/boost")), "0");
            }
            assert_eq!(bench.file()["settings"]["cpu_boost_enabled"], false);
            bench.unload().await;
        });
    }
    // and before its own write, which it refuses then
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.state().refused = vec!["epp1=power"];
        bench.state().breaks = vec![("epp1=power", "policy1/energy_performance_preference", 16)];
        bench
            .call("set_epp", scope(json!("power"), "", false))
            .await;
        assert_eq!(bench.machine.get(&epp_path(0)), "power");
        assert_eq!(bench.file()["settings"]["epp"], "power");
        bench.unload().await;
    });
}

/// One policy refuses a change: what becomes of the other, which has it already.
#[test]
fn only_a_policy_that_runs_and_was_not_put_back_leaves_the_rollback_incomplete() {
    let policy0 = "cpufreq/policy0/boost rollback";
    let failed = format!("{policy0} failed: {}", broken());
    let mismatch = format!("{policy0} readback mismatch");
    let file = "policy0/boost";
    for (breaks, ignored, left) in [
        // its CPU goes offline before and after it is put back
        (vec![("boost1=0", file, 16)], vec![], None),
        (vec![("boost0=1", file, 16)], vec![], None),
        // nobody knows whether it was
        (vec![("boost0=1", file, 5)], vec![], Some(failed)),
        // it says yes and does nothing
        (vec![], vec!["boost0=1"], Some(mismatch)),
    ] {
        run(async {
            let bench = Bench::new("83N0").started().await;
            let before = bench.file()["settings"].clone();
            bench.state().refused = vec!["boost1=0"];
            bench.state().breaks = breaks;
            bench.state().ignored = ignored;
            let text = bench
                .refusal("set_cpu_boost", scope(json!(false), "", false))
                .await
                .replace('\\', "/");
            let after = bench.file()["settings"].clone();
            match left {
                None => {
                    assert!(text.ends_with("; previous state restored"), "{text}");
                    assert_eq!(after, before);
                }
                Some(left) => {
                    let end = format!("; rollback incomplete: {left}");
                    assert!(text.ends_with(&end), "{text}");
                    assert_eq!(after["cpu_boost_enabled"], false, "{text}");
                }
            }
            bench.unload().await;
        });
    }
}

/// The choice stays when not everything could be put back, and with it the giving back.
#[test]
fn a_policy_that_cannot_be_put_back_keeps_the_choice() {
    // it fails when its own write is read back, and at the last look at all of them
    for (path, other) in [("policy1/boost", 0), ("policy0/boost", 1)] {
        run(async {
            let bench = Bench::new("83N0").started().await;
            bench.state().breaks = vec![("boost1=0", path, 5)];
            let text = bench
                .refusal("set_cpu_boost", scope(json!(false), "", false))
                .await;
            let why = broken();
            let wanted = format!(
                "CPU Boost write failed: {why}; rollback incomplete: cpufreq/{path} rollback failed: {why}"
            );
            assert_eq!(text.replace('\\', "/"), wanted);
            assert_eq!(bench.machine.get(&format!("{POLICY}{other}/boost")), "1");
            assert_eq!(bench.file()["settings"]["cpu_boost_enabled"], false);
            bench.unload().await;
        });
    }
    // EBUSY of a CPU that runs is a refusal, not an offline CPU
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.state().refused = vec!["epp1=power", "epp0=balance_performance"];
        let text = bench
            .refusal("set_epp", scope(json!("power"), "", false))
            .await;
        assert!(text.contains("; rollback incomplete: "), "{text}");
        assert_eq!(bench.file()["settings"]["epp"], "power");
        bench.unload().await;
    });
}

/// "default" can stand for any name, so a value nobody knows may be what it did.
#[test]
fn an_unknown_value_after_a_change_is_someone_elses_unless_default_was_written() {
    for (value, stays) in [("power", json!(null)), ("default", json!("default"))] {
        run(async {
            let bench = Bench::new("83N0").started().await;
            let path = bench.root.0.join(epp_path(1));
            bench.state().ignored = vec!["epp1"];
            bench.state().on_write = Some(Box::new(move |write| {
                if write.starts_with("epp1") {
                    std::fs::write(&path, "turbo").unwrap();
                }
            }));
            let text = bench
                .refusal("set_epp", scope(json!(value), "", false))
                .await;
            assert!(text.contains("changed externally"), "{text}");
            assert_eq!(bench.file()["settings"]["epp"], stays, "{value}");
            bench.unload().await;
        });
    }
}

#[test]
fn policies_come_in_the_order_of_their_numbers() {
    let root = Scratch::new();
    let cpu = root.0.join("sys/devices/system/cpu");
    let make = |names: [&str; 3]| {
        for name in names {
            std::fs::create_dir_all(cpu.join(name)).unwrap();
        }
        let found = cpufreq_control_dirs(&root.root()).into_iter();
        let name = |path: PathBuf| {
            let name = path.strip_prefix(&cpu).unwrap().to_string_lossy();
            name.replace('\\', "/")
        };
        Vec::from_iter(found.map(name))
    };
    // a kernel without policies has a folder in each CPU
    let found = make(["cpu10/cpufreq", "cpu2/cpufreq", "cpuidle/cpufreq"]);
    assert_eq!(found, ["cpu2/cpufreq", "cpu10/cpufreq"]);
    let found = make(["cpufreq/policy10", "cpufreq/policy2", "cpufreq/policyx"]);
    assert_eq!(found, ["cpufreq/policy2", "cpufreq/policy10"]);
}

#[test]
fn settings_that_cannot_be_read_still_give_the_panel_a_status() {
    run(async {
        let bench = Bench::new("83N0");
        bench.root.write("settings/tdp_settings.json", "{broken");
        bench.applies().await;
        let answer = bench.answer("get_cpu_power_controls", json!(["7", false]));
        let answer = answer.await.unwrap();
        assert_eq!(answer["error"], "CPU power controls unavailable");
        let state = &answer["state"];
        assert_eq!(state["cpu_boost"]["available"], false);
        for control in ["cpu_boost", "epp"] {
            assert_eq!(state[control]["error"], answer["error"], "{control}");
        }
        assert_eq!(state["epp"]["profiles"], json!([]));
        let profile = json!({"app_id": "7", "ac_profile": false, "active": false, "cpu_boost_enabled": null, "epp": null});
        assert_eq!(state["profile"], profile);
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
fn epp_is_offered_only_with_a_choice_every_policy_understands() {
    for (lists, error) in [
        (["custom", "custom"], ""),
        (
            ["power", "performance"],
            "no EPP preference is supported by every CPU policy",
        ),
        (
            ["power 128", "power 128"],
            "EPP state unavailable: invalid EPP preference '128'",
        ),
    ] {
        run(async {
            let bench = Bench::new("83N0");
            for (policy, list) in lists.iter().enumerate() {
                let path = format!("{POLICY}{policy}/energy_performance_available_preferences");
                bench.root.write(&path, list);
            }
            let bench = bench.started().await;
            let answer = bench.answer("get_cpu_power_controls", json!(["", false]));
            let epp = answer.await.unwrap()["state"]["epp"].clone();
            assert_eq!(epp["available"], error.is_empty(), "{epp}");
            assert_eq!(epp["error"], error);
            bench.unload().await;
        });
    }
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
        // a charger half begins with what the game has then, so nothing is kept for it now
        assert!(file["game_profiles"]["7"]["ac_epp"].is_null());
        let event = bench.events("cpu_profile_saved").pop().unwrap();
        assert_eq!(event["context"]["scope"], "game");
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
        // turned off it keeps its choices, which no longer count
        let off = json!(["7", 20_000, 32_000, 35_000, false, "performance", false]);
        bench.call("set_game_ac_profile", off).await;
        assert_eq!(bench.file()["game_profiles"]["7"]["ac_epp"], "performance");
        assert_eq!(bench.cpu().1, "power");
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
        // new limits for it are no choice of CPU Boost or EPP
        let ac = json!(["7", 25_000, 32_000, 35_000, true, "", false]);
        bench.call("set_game_ac_profile", ac).await;
        let file = bench.file();
        assert!(file["game_profiles"]["7"]["ac_epp"].is_null(), "{file}");
        assert!(file["settings"]["cpu_boost_enabled"].is_null(), "{file}");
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

#[test]
fn a_choice_that_cannot_be_applied_says_why() {
    for (boost, text) in [
        (
            Some("maybe"),
            "CPU Boost state unavailable: unexpected CPU Boost value 'maybe'",
        ),
        (None, "CPU Boost is unsupported"),
    ] {
        run(async {
            let mut settings = values([16, 25, 30], "balanced");
            settings["cpu_boost_enabled"] = json!(false);
            let saved = json!({"settings": settings, "baseline": {"pending": true}});
            let bench = Bench::new("83N0").saved_as(saved);
            for policy in 0..2 {
                let path = format!("{POLICY}{policy}/boost");
                match boost {
                    Some(boost) => bench.root.write(&path, boost),
                    None => std::fs::remove_file(bench.root.0.join(path)).unwrap(),
                }
            }
            let bench = bench.started().await;
            let state = bench.call("reapply", json!([])).await;
            assert_eq!(state["cpu_power_errors"], json!([text]));
            bench.unload().await;
        });
    }
}

/// What an uninstall gives back is the system's own value, also of a control that could not be read at first.
#[test]
fn a_cpu_control_that_could_not_be_read_at_first_is_read_before_it_is_written() {
    for (file, own, choice) in [
        (
            "/boost",
            on_off("0", "balance_performance"),
            ("set_cpu_boost", json!(true)),
        ),
        (
            "/energy_performance_preference",
            on_off("1", "power"),
            ("set_epp", json!("performance")),
        ),
    ] {
        run(async {
            // without the limits: a power mode brings its own EPP
            let off = json!({"settings": {"enabled": false}, "baseline": {"pending": true}});
            let bench = Bench::new("83N0").saved_as(off);
            for policy in [0, 1] {
                let folder = format!("{POLICY}{policy}");
                bench.machine.put(&format!("{folder}/boost"), &own.0);
                bench.machine.put(&epp_path(policy), &own.1);
            }
            bench.state().unreadable = vec![(file, 5)];
            let bench = bench.started().await;
            // the other control takes the baseline
            let (rpc, value) = match choice.0 {
                "set_epp" => ("set_cpu_boost", json!(own.0 == "1")),
                _ => ("set_epp", json!(own.1)),
            };
            bench.call(rpc, scope(value, "", false)).await;
            assert_eq!(bench.file()["baseline"]["platform_profile"], "balanced");
            bench.state().unreadable.clear();
            bench.call(choice.0, scope(choice.1, "", false)).await;
            assert_ne!(bench.cpu(), own, "{file}");
            bench.uninstall().await.unwrap();
            assert_eq!(bench.cpu(), own, "{file}");
        });
    }
}

/// The next read of the baseline would take the plugin's own value for the system's.
#[test]
fn a_cpu_control_that_could_not_be_read_just_before_the_write_is_not_overwritten() {
    run(async {
        let mut settings = values([20, 32, 35], "performance");
        settings["enabled"] = json!(true);
        settings["cpu_boost_enabled"] = json!(false);
        let saved = json!({"settings": settings, "baseline": {"pending": true}});
        let bench = Bench::new("83N0").saved_as(saved);
        bench.applies().await;
        // before the limits and before CPU Boost; the write itself would read it again
        (bench.state().unreadable, bench.state().heals) = (vec![("/boost", 5)], Some(2));
        bench.start().0.await.unwrap();
        assert_eq!(bench.state().heals, Some(0));
        assert_eq!(bench.firmware(), [20, 32, 35], "the limits do not wait");
        assert_eq!(bench.cpu().0, "1");
        bench.pass_after(61).await;
        assert_eq!(bench.cpu().0, "0");
        assert_eq!(bench.file()["baseline"]["cpu_boost_enabled"], true);
        bench.uninstall().await.unwrap();
        assert_eq!(bench.cpu().0, "1");
    });
}

/// A control that is read only in the middle of an uninstall was never written, so nothing is given back.
#[test]
fn an_uninstall_leaves_a_cpu_control_that_was_never_read() {
    run(async {
        let settings = json!({"enabled": false, "cpu_boost_enabled": true});
        let baseline = json!({"platform_profile": "balanced", "epp": "balance_performance"});
        let bench =
            Bench::new("83N0").saved_as(json!({"settings": settings, "baseline": baseline}));
        for policy in [0, 1] {
            bench.machine.put(&format!("{POLICY}{policy}/boost"), "0");
        }
        bench.state().unreadable = vec![("/boost", 5)];
        let bench = bench.started().await;
        bench.state().heals = Some(1);
        bench.uninstall().await.unwrap();
        assert_eq!(bench.cpu().0, "0");
    });
}

/// Without the system's own values saved nothing is written, and the module starts all the same.
#[test]
fn a_start_that_cannot_save_the_systems_values_leaves_the_cpu_alone() {
    run(async {
        let mut settings = values([16, 25, 30], "balanced");
        settings["enabled"] = json!(false);
        settings["epp"] = json!("power");
        let saved = json!({"settings": settings, "baseline": {"pending": true}});
        let bench = Bench::new("83N0").saved_as(saved);
        let (file, away) = (
            bench.root.0.join("settings/tdp_settings.json"),
            bench.root.0.join("away"),
        );
        // the disk is full by the time they were read
        bench.state().on_read = Some(Box::new(move |path| {
            if path.ends_with("platform-profile-0/profile") && std::fs::rename(&file, &away).is_ok()
            {
                std::fs::create_dir(&file).unwrap();
            }
        }));
        let bench = bench.started().await;
        assert_eq!(bench.wrote(), [""; 0]);
        bench.event("cpu_power_restore_failed");
        bench.event("startup_cpu_unconfirmed");
        bench.unload().await;
    });
}

/// Where nothing was saved yet there are no settings to go back to but those of a fresh install.
#[test]
fn a_first_choice_the_hardware_refuses_leaves_the_settings_of_a_fresh_install() {
    run(async {
        let bench = Bench::new("83N0").fresh();
        bench.state().refused = vec!["boost"];
        let bench = bench.started().await;
        assert!(bench.file()["settings"].is_null());
        let choice = scope(json!(false), "", false);
        bench.refusal("set_cpu_boost", choice).await;
        let saved = bench.file()["settings"].take();
        let watts = ["spl", "sppt", "fppt"].map(|key| saved[key].as_i64());
        assert_eq!(watts, [16_000, 25_000, 30_000].map(Some));
        assert_eq!(saved["enabled"], false);
        assert_eq!(saved["cpu_boost_enabled"], json!(null));
        bench.unload().await;
    });
}
