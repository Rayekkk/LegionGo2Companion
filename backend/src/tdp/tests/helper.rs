// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Extras: how RyzenAdj is used, downloaded and checked.

use super::*;
use crate::tdp::io::{ARCHIVE_SHA256, ARCHIVE_URL, archive_options};
use crate::tdp::ryzenadj::BINARY_SHA256;
use dk::net::Redirects;

const FULL: &str = "ryzenadj --stapm-limit=35000 --slow-limit=50000 --fast-limit=50000";

#[test]
fn extras_run_after_the_firmware_took_its_nearest_limits_and_settled() {
    run(async {
        let bench = Bench::new("83N0").with_helper().started().await;
        bench.call("set_extras_unlocked", json!([true])).await;
        bench.set("", [20, 32, 35], "performance").await;
        bench.wrote();
        bench.set("", [35, 50, 50], "custom").await;
        assert_eq!(
            bench.wrote(),
            ["ppt_pl1_spl=35", "ppt_pl2_sppt=37", "ppt_pl3_fppt=45", FULL]
        );
        assert_eq!(bench.machine.smu(), [35.0, 50.0, 50.0], "not overwritten");
        assert_eq!(bench.call("get_extras_unlocked", json!([])).await, true);

        // the firmware has them: a write to it would only bring its own limits back
        bench.call("reapply", json!([])).await;
        assert_eq!(bench.wrote(), [FULL]);

        // it lost them: both again
        bench.machine.put(&format!("{PROFILE}/profile"), "balanced");
        bench.call("reapply", json!([])).await;
        assert_eq!(bench.wrote().len(), 6);
        assert_eq!(bench.machine.smu(), [35.0, 50.0, 50.0]);

        // SPPT alone beyond the firmware's range needs it too
        bench.set("", [35, 45, 45], "custom").await;
        let sppt = "ryzenadj --stapm-limit=35000 --slow-limit=45000 --fast-limit=45000";
        assert_eq!(bench.wrote(), [sppt]);

        // RyzenAdj never runs over a firmware mode that was not confirmed
        bench.machine.put(&format!("{PROFILE}/profile"), "balanced");
        bench.state().refused = vec!["profile=custom"];
        bench.refusal("reapply", json!([])).await;
        assert!(!bench.wrote().iter().any(|w| w.starts_with("ryzenadj")));
    });
}

/// The process before this one may have written the firmware's limits just before it was stopped.
#[test]
fn after_a_reload_ryzenadj_waits_until_the_firmware_has_settled() {
    let second = Duration::from_secs(1);
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]);
        bench.machine.put(&format!("{PROFILE}/profile"), "custom");
        for (name, watts) in PPT.iter().zip(["35", "37", "45"]) {
            let path = format!("{WMI}/{name}/current_value");
            bench.machine.put(&path, watts);
        }
        let began = bench.env.clock.now();
        bench.state().wmi_written = began;
        let bench = bench.started().await;
        assert_eq!(bench.wrote(), [FULL], "the firmware has its limits");
        // the question whether it knows the processor waits too, and what follows does not wait again
        assert_eq!(bench.state().ran_at, [began + second; 2]);
        assert_eq!(bench.machine.smu(), [35.0, 50.0, 50.0]);

        // the module turned off and on again: its stop may have written too
        bench.unload().await;
        bench.state().ran_at.clear();
        let again = bench.env.clock.now();
        let bench = bench.started().await;
        assert_eq!(bench.state().ran_at[0], again + second);

        // a start that took longer waits no more
        bench.unload().await;
        bench.state().ran_at.clear();
        let (clock, late) = (bench.env.clock.clone(), bench.env.clock.now() + second * 3);
        bench.state().on_read = Some(Box::new(move |_| {
            clock.advance(late.saturating_sub(clock.now()))
        }));
        let bench = bench.started().await;
        assert_eq!(bench.state().ran_at[0], late);
        bench.unload().await;
    });
    // a stop meanwhile: it never runs, and that is no failure
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]);
        bench.applies().await;
        let (start, stop) = bench.start();
        bench.state().on_read = Some(Box::new(move |path| {
            if path.ends_with("ppt_pl3_fppt/max_value") {
                stop.request();
            }
        }));
        assert_eq!(start.await.unwrap_err().name(), "StartStopped");
        assert_eq!(bench.state().ran_at, []);
        assert_eq!(bench.wrote(), [""; 0]);
        assert!(bench.env.diag.find("helper_ready").is_none());
    });
    // without RyzenAdj nothing waits
    run(async {
        let bench = Bench::new("83N0");
        let began = bench.env.clock.now();
        let bench = bench.started().await;
        assert!(bench.env.clock.now() < began + second);
        bench.unload().await;
    });
}

#[test]
fn inside_the_firmwares_range_ryzenadj_never_writes() {
    run(async {
        let bench = Bench::new("83N0").with_helper().started().await;
        // locked: 50 W is lowered to what the firmware takes
        bench.set("", [35, 50, 50], "custom").await;
        assert_eq!(bench.firmware(), [35, 37, 45]);
        assert_eq!(bench.file()["settings"]["fppt"], 45_000);
        bench.call("set_extras_unlocked", json!([true])).await;
        // the firmware refuses: no second way around it
        bench.state().refused = vec!["ppt"];
        bench
            .refusal("apply_tdp", limits("", [20, 32, 35], ""))
            .await;
        assert!(!bench.wrote().iter().any(|w| w.starts_with("ryzenadj")));
    });
    run(async {
        let bench = Bench::new("83E1").with_extras([30, 50, 50]).started().await;
        assert_eq!(bench.firmware(), [30, 32, 41]);
        let caps = bench.call("get_caps", json!([])).await;
        assert_eq!(caps["max"], json!({"spl": 30, "sppt": 50, "fppt": 50}));
        let go1 = "ryzenadj --stapm-limit=30000 --slow-limit=50000 --fast-limit=50000";
        assert_eq!(bench.wrote().last().unwrap(), go1);
    });
}

#[test]
fn a_start_without_the_helper_stays_inside_the_firmwares_range_and_keeps_the_choice() {
    run(async {
        let mut saved = values([35, 50, 50], "custom");
        saved["extras_unlocked"] = json!(true);
        let bench = Bench::new("83N0")
            .saved_as(json!({"settings": saved}))
            .started()
            .await;
        assert_eq!(bench.firmware(), [35, 37, 45]);
        assert_eq!(bench.file()["settings"]["fppt"], 50_000);
        assert_eq!(bench.state().downloads, 0, "not while it starts");
        // one try beside the loops
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(bench.state().downloads, 1);
        let event = bench.event("helper_ready");
        assert_eq!(event["context"]["outcome"], "deferred", "{event}");
        for _ in 0..3 {
            bench.pass_after(60).await;
        }
        assert_eq!(bench.state().downloads, 1);

        // online again, the user retries and the next pass applies what was chosen
        bench.state().archive = archive_of("pkg/ryzenadj", HELPER);
        bench.call("retry_extras", json!([])).await;
        bench.wrote();
        bench.pass().await;
        assert_eq!(bench.wrote(), [FULL]);
        bench.unload().await;
    });
}

#[test]
fn a_start_downloads_only_what_the_console_can_use() {
    let on = json!({"settings": {"extras_unlocked": true}});
    for (model, saved, firmware, downloads) in [
        ("83N0", json!({}), true, 0),
        ("83N6", on.clone(), true, 0),
        ("83E1", on.clone(), false, 0),
        ("83E1", on.clone(), true, 1),
        ("83N0", on, false, 1),
    ] {
        run(async {
            let bench = Bench::new(model).saved_as(saved);
            if !firmware {
                let path = bench.root.0.join("sys/class/firmware-attributes");
                std::fs::remove_dir_all(path).unwrap();
            }
            let bench = bench.started().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(bench.state().downloads, downloads, "{model} {firmware}");
            bench.unload().await;
        });
    }
}

#[test]
fn a_download_is_installed_only_when_both_checksums_are_right() {
    let before = "RyzenAdj download failed: The server could not be reached.";
    for (archive, text) in [
        (Archive::Offline, before),
        (
            archive_of("pkg/readme", HELPER),
            "ryzenadj binary not found inside tarball",
        ),
        (archive_of("pkg/ryzenadj", b"other"), "checksum mismatch"),
        (Archive::Bytes(vec![b'x'; 600]), "Invalid argument"),
        (
            Archive::Bytes(vec![]),
            "ryzenadj binary not found inside tarball",
        ),
    ] {
        run(async {
            let bench = Bench::new("83N0").started().await;
            bench.state().archive = archive;
            let error = bench.refusal("retry_extras", json!([])).await;
            assert!(error.contains(text), "{error}");
            assert_eq!(bench.helper_files(), [""; 0]);
            assert!(
                !bench
                    .root
                    .0
                    .join("var/lib/legiongo2companion-tdp/.ryzenadj-new")
                    .exists()
            );
            let retry = |caps: &Value| caps["helper_retry_available"] == json!(true);
            assert!(retry(&bench.call("get_caps", json!([])).await));

            // the switch says what is missing
            let error = bench.refusal("set_extras_unlocked", json!([true])).await;
            let start = "Extras needs the verified RyzenAdj helper: ";
            assert!(error.starts_with(start) && error.contains(text), "{error}");
            assert_ne!(bench.file()["settings"]["extras_unlocked"], true);

            // and a later one installs it, over what a power cut left
            let left = bench.helper_folder().join(".ryzenadj-new");
            std::fs::write(left, "half").unwrap();
            bench.state().archive = archive_of("pkg/ryzenadj", HELPER);
            bench.call("set_extras_unlocked", json!([true])).await;
            assert_eq!(bench.helper_files(), ["ryzenadj"]);
            assert_eq!(bench.file()["settings"]["extras_unlocked"], true);
            let caps = bench.call("get_caps", json!([])).await;
            assert_eq!((&caps["extras"], retry(&caps)), (&json!(true), false));
            bench.event("helper_installed");
        });
    }
}

#[test]
fn the_pins_are_those_of_2_5_0() {
    assert_eq!(
        ARCHIVE_URL,
        "https://github.com/FlyGoat/RyzenAdj/releases/download/v0.19.0/ryzenadj-manylinux_2_28-x86_64.tar.gz"
    );
    let archive = "d04547f111c6af3e40d3f210468adb884561618ddade0b640d90e50c88d03444";
    let binary = "18a61170efec95d2366355b9dd5c75a961a9e8008d42e3471f4f414a6faec471";
    assert_eq!([ARCHIVE_SHA256, BINARY_SHA256], [archive, binary]);
    let options = archive_options(Cancel::new());
    let storage = [
        "objects.githubusercontent.com",
        "release-assets.githubusercontent.com",
    ];
    assert!(matches!(options.redirects, Redirects::To(hosts) if hosts == storage));
    assert_eq!(options.deadline, Duration::from_secs(120));
    assert_eq!(options.limit, 48 * 1024 * 1024);
    assert!(options.cancel.is_some());
}

#[test]
fn a_changed_helper_never_runs_and_is_replaced() {
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]).started().await;
        assert_eq!(bench.wrote().last().unwrap(), FULL);
        let binary = bench.helper_folder().join("ryzenadj");
        std::fs::write(&binary, "changed").unwrap();
        let error = bench.refusal("reapply", json!([])).await;
        assert_eq!(error, "verified ryzenadj is unavailable");
        assert_eq!(bench.wrote(), [""; 0]);
        let event = bench.event("limits_apply_failed");
        assert_eq!(event["context"]["returncode"], -1, "{event}");
        bench.unload().await;

        // the next start replaces it
        let bench = Bench::over(bench.root);
        bench.state().archive = archive_of("pkg/ryzenadj", HELPER);
        let bench = bench.started().await;
        assert!(!bench.wrote().iter().any(|w| w.starts_with("ryzenadj")));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(std::fs::read(binary).unwrap(), HELPER);
        bench.pass().await;
        assert_eq!(bench.wrote(), [FULL]);
        bench.unload().await;
    });
}

#[test]
fn a_helper_that_vanished_is_fetched_again_by_a_retry() {
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]).started().await;
        let binary = bench.helper_folder().join("ryzenadj");
        std::fs::remove_file(&binary).unwrap();
        let caps = bench.call("get_caps", json!([])).await;
        assert_eq!(caps["helper_retry_available"], true);
        bench.state().archive = archive_of("pkg/ryzenadj", HELPER);
        bench.wrote();
        bench.call("retry_extras", json!([])).await;
        assert_eq!(bench.state().downloads, 1);
        assert_eq!(std::fs::read(binary).unwrap(), HELPER);
        bench.pass().await;
        assert_eq!(bench.wrote().last().unwrap(), FULL);
        // a second press finds it there
        bench.call("retry_extras", json!([])).await;
        assert_eq!(bench.state().downloads, 1);
        bench.unload().await;
    });
}

#[test]
fn a_helper_that_cannot_be_taken_away_ends_before_the_download() {
    run(async {
        let bench = Bench::new("83N0").with_helper();
        let binary = bench.helper_folder().join("ryzenadj");
        std::fs::remove_file(&binary).unwrap();
        std::fs::create_dir(&binary).unwrap(); // no file, so it cannot be removed as one
        let bench = bench.started().await;
        bench.state().archive = archive_of("pkg/ryzenadj", HELPER);
        bench.refusal("retry_extras", json!([])).await;
        assert_eq!(bench.state().downloads, 0);
        assert_eq!(bench.helper_files(), ["ryzenadj"]);
        bench.unload().await;
    });
}

#[cfg(unix)]
#[test]
fn a_helper_others_could_change_never_runs() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    for (path, mode) in [("", 0o770), ("", 0o702), ("/ryzenadj", 0o775)] {
        run(async {
            let bench = Bench::new("83N0").with_extras([35, 50, 50]);
            let path = format!("{}{path}", bench.helper_folder().display());
            std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
            let bench = bench.started().await;
            assert_eq!(bench.call("get_caps", json!([])).await["extras"], false);
            assert!(!bench.wrote().iter().any(|w| w.starts_with("ryzenadj")));
            bench.unload().await;
        });
    }
    run(async {
        let bench = Bench::new("83N0").with_helper();
        let folder = bench.helper_folder();
        let elsewhere = bench.root.0.join("elsewhere");
        std::fs::rename(&folder, &elsewhere).unwrap();
        symlink(&elsewhere, &folder).unwrap();
        let bench = bench.started().await;
        let error = bench.refusal("retry_extras", json!([])).await;
        assert_eq!(
            error,
            "unsafe RyzenAdj directory /var/lib/legiongo2companion-tdp"
        );
        assert!(elsewhere.join("ryzenadj").exists(), "not through the link");
        assert_eq!(bench.state().downloads, 0);
    });
}

/// The short time of a stop is only for a stop: without one a slow RyzenAdj is not cut short.
#[test]
fn a_ryzenadj_without_a_stop_gets_its_whole_time() {
    run(async {
        let bench = Bench::new("83N0").with_helper().started().await;
        let (_, elsewhere) = op(&bench.env, Name::Tdp, Kind::Work);
        bench.state().hangs = Some(elsewhere);
        let helper = &bench.tdp.passes.control.helper;
        assert!(helper.info(&bench.op).is_ok());
        assert_eq!(bench.state().hung, [(Duration::from_secs(3), false)]);
        bench.state().hangs = None;
        bench.unload().await;
    });
}

#[test]
fn a_processor_ryzenadj_does_not_know_hides_extras_but_a_timeout_does_not() {
    let text = "RyzenAdj does not support this console's processor.";
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]);
        bench.state().info = Some((1, "unsupported family"));
        let bench = bench.started().await;
        let caps = bench.call("get_caps", json!([])).await;
        assert_eq!(caps["extras"], false);
        assert_eq!(caps["helper_retry_available"], false);
        assert_eq!(bench.firmware(), [35, 37, 45]);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(bench.state().downloads, 0);
        assert_eq!(bench.refusal("retry_extras", json!([])).await, text);
        bench.unload().await;
    });
    // nor does it run where the firmware offers no way of its own
    run(async {
        let bench = Bench::new("83N0").with_helper();
        for path in ["sys/class/firmware-attributes", PROFILE] {
            std::fs::remove_dir_all(bench.root.0.join(path)).unwrap();
        }
        bench.state().info = Some((1, "unsupported family"));
        let bench = bench.started().await;
        let performance = limits("", [20, 32, 35], "performance");
        let error = bench.refusal("apply_tdp", performance).await;
        let unavailable = "verified ryzenadj is unavailable";
        assert!(error.starts_with(unavailable), "{error}");
        let error = bench.uninstall().await.unwrap_err();
        assert_eq!(error.message(), format!("TDP: {unavailable}"));
        assert_eq!(bench.wrote(), [""; 0]);
    });
    for (code, info) in [
        (-1, ""),
        (1, "CPU Family: Strix\nUnable to read the power table"),
        (1, "| STAPM LIMIT | 25 |"),
        (0, ""),
    ] {
        run(async {
            let bench = Bench::new("83N0").with_extras([35, 50, 50]);
            bench.state().info = Some((code, info));
            let bench = bench.started().await;
            assert_eq!(bench.call("get_caps", json!([])).await["extras"], true);
            assert_eq!(bench.wrote().last().unwrap(), FULL, "{code} {info}");
            if code == -1 {
                bench.event("helper_timeout");
            }
        });
    }
}

#[test]
fn taps_on_the_switch_count_in_their_order_and_share_a_download() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.state().archive = archive_of("pkg/ryzenadj", HELPER);
        let tap = |on| bench.call("set_extras_unlocked", json!([on]));
        let retry = bench.call("retry_extras", json!([]));
        tokio::join!(retry, tap(true), tap(true), tap(false));
        assert_eq!(bench.state().downloads, 1);
        assert_eq!(bench.file()["settings"]["extras_unlocked"], false);
        tokio::join!(tap(false), tap(true));
        assert_eq!(bench.file()["settings"]["extras_unlocked"], true);
    });
}

#[test]
fn turning_extras_off_ends_the_download_of_the_start() {
    run(async {
        let bench = Bench::new("83N0").saved_as(json!({"settings": {"extras_unlocked": true}}));
        bench.state().archive = Archive::Endless;
        let bench = bench.started().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(bench.state().downloads, 1);
        bench.call("set_extras_unlocked", json!([false])).await;
        let event = bench.event("helper_job");
        assert_eq!(event["context"]["reason"], "extras_off", "{event}");
        assert!(bench.env.diag.find("helper_ready").is_none());
        assert_eq!(bench.file()["settings"]["extras_unlocked"], false);
        assert_eq!(bench.helper_files(), [""; 0]);
        bench.unload().await;
    });
}

#[test]
fn a_stop_ends_a_download_and_the_switch_behind_it_writes_nothing() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.state().archive = Archive::Endless;
        let saved = bench.file();
        let switch = bench.refusal("set_extras_unlocked", json!([true]));
        let stop = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            bench.tdp.closing();
        };
        let (error, ()) = tokio::join!(switch, stop);
        assert!(
            error.ends_with("RyzenAdj download was cancelled"),
            "{error}"
        );
        let event = bench.event("helper_job");
        assert_eq!(event["context"]["reason"], "module_shutdown", "{event}");
        bench.uninstall().await.unwrap();
        bench.wrote();
        // a tap that came beside the stop
        let error = bench.refusal("set_extras_unlocked", json!([false])).await;
        assert_eq!(error, "not ready");
        assert_eq!(bench.wrote(), [""; 0]);
        assert_eq!(bench.file(), saved);
    });
}

#[test]
fn locking_extras_lowers_every_saved_target() {
    run(async {
        let mut global = values([20, 50, 50], "custom");
        global["extras_unlocked"] = json!(true);
        let mut game = values([30, 45, 50], "custom");
        game["ac_separate"] = json!(true);
        game["ac_spl"] = json!(35_000);
        game["ac_sppt"] = json!(50_000);
        game["ac_fppt"] = json!(50_000);
        game["ac_preset"] = json!("own");
        let bench = Bench::new("83N0").with_helper().saved_as(json!({
            "settings": global,
            "game_profiles": {"7": game, "8": values([8, 15, 20], "silent")},
            "inactive_game_profiles": {"9": values([20, 40, 50], "own")},
        }));
        bench.play("7");
        let bench = bench.started().await;
        assert_eq!(bench.wrote().last().unwrap(), FULL);
        bench.call("set_extras_unlocked", json!([false])).await;
        assert_eq!(bench.firmware(), [35, 37, 45], "the game's charger half");
        assert_eq!(bench.machine.smu(), [35.0, 37.0, 45.0]);
        let file = bench.file();
        assert_eq!(file["settings"]["sppt"], 37_000);
        assert_eq!(file["settings"]["active_preset"], "custom");
        assert_eq!(file["settings"]["active_fppt"], 45_000);
        let profiles = &file["game_profiles"];
        assert_eq!(profiles["7"]["sppt"], 37_000);
        assert_eq!(profiles["7"]["ac_preset"], "custom");
        assert_eq!(profiles["8"]["preset"], "silent");
        // one that is not used is lowered when it is used again
        assert_eq!(file["inactive_game_profiles"]["9"]["fppt"], 50_000);
        bench
            .call("set_game_profile_active", json!(["9", true]))
            .await;
        let nine = &bench.file()["game_profiles"]["9"];
        assert_eq!(
            (&nine["fppt"], &nine["preset"]),
            (&json!(45_000), &json!("custom"))
        );
    });
    // a preset inside the firmware's range keeps its name
    run(async {
        let mut global = values([16, 25, 30], "balanced");
        global["extras_unlocked"] = json!(true);
        let bench = Bench::new("83N0").with_helper();
        let bench = bench.saved_as(json!({"settings": global})).started().await;
        bench.call("set_extras_unlocked", json!([false])).await;
        assert_eq!(bench.file()["settings"]["active_preset"], "balanced");
    });
}
