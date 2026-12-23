// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The joystick rings: colours, what counts as confirmed, what is given back, and the checks after a start and a wake.

use super::*;

const EIO: i32 = 5;

/// The state the rings are in at first, as the panel would save it.
fn original() -> Value {
    json!({
        "profile": 1, "mode": "custom", "effect": "monocolor", "brightness": 80, "brightness_max": 100,
        "rgb": [128, 64, 32], "rgb_max": [255, 255, 255], "speed": 40, "enabled": true,
    })
}

#[test]
fn a_colour_taken_over_from_the_rings_comes_back_the_same() {
    for (rgb, hue, saturation, full) in [
        ([255, 128, 0], 30, 100, [255, 128, 0]),
        ([128, 255, 0], 90, 100, [128, 255, 0]),
        ([0, 255, 128], 150, 100, [0, 255, 128]),
        ([0, 128, 255], 210, 100, [0, 128, 255]),
        ([128, 0, 255], 270, 100, [128, 0, 255]),
        ([255, 0, 128], 330, 100, [255, 0, 128]),
        // Pale and dim: the brightness carries what is missing to the full value.
        ([96, 160, 32], 90, 80, [153, 255, 51]),
        ([32, 96, 160], 210, 80, [51, 153, 255]),
    ] {
        let mut raw = original();
        raw["rgb"] = json!(rgb);
        let mut state = RgbState::default();
        state.seed_from_snapshot(&RgbSnapshot::sanitize(&raw).unwrap());
        assert_eq!((state.hue, state.saturation), (hue, saturation), "{rgb:?}");
        let target = state.target_for_maxima([255; 3], 100);
        assert_eq!(target.rgb, full, "{rgb:?}");
    }
}

#[test]
fn only_a_whole_number_is_read() {
    for (text, number) in [
        ("1_2", None),
        (" -5\n", Some(-5)),
        ("+5", Some(5)),
        ("1__2", None),
        ("--5", None),
        ("+-5", None),
    ] {
        assert_eq!(parse_int(text), number, "{text}");
    }
}

#[test]
fn a_saved_original_takes_numbers_as_text_and_no_impossible_brightness() {
    let with = |key: &str, value: Value| {
        let mut raw = original();
        raw[key] = value;
        RgbSnapshot::sanitize(&raw)
    };
    let read = RgbSnapshot::sanitize(&original());
    assert!(read.is_some());
    assert_eq!(with("brightness", json!("80")), read);
    assert_eq!(with("rgb", json!(["128", 64, " 32 "])), read);
    assert_eq!(
        with("brightness", json!(true)),
        with("brightness", json!(1))
    );
    assert!(with("brightness", json!(true)).is_some());
    assert!(with("brightness", json!(0)).is_some());
    assert!(with("brightness", json!(100)).is_some());
    assert_eq!(with("brightness", json!(-1)), None);
    assert_eq!(with("brightness", json!(101)), None);
    assert_eq!(with("mode", json!("Custom")), read);
    for key in ["mode", "effect"] {
        assert_eq!(with(key, json!("disco")), None, "{key}");
    }
}

#[test]
fn rings_match_only_when_every_value_does_and_dark_ones_by_being_dark() {
    let mut state = RgbState {
        rings_enabled: true,
        ..RgbState::default()
    };
    let same = state.target_for_maxima([255; 3], 100);
    let matches = |state: &RgbState, now: &RgbSnapshot| state.matches_snapshot(now, [255; 3], 100);
    assert!(matches(&state, &same));
    let changes: [fn(&mut RgbSnapshot); 8] = [
        |s| s.profile = Some(1),
        |s| s.profile = None,
        |s| s.mode = "dynamic".into(),
        |s| s.effect = "rainbow".into(),
        |s| s.brightness += 1,
        |s| s.rgb[2] -= 1,
        |s| s.speed += 1,
        |s| s.enabled = false,
    ];
    let changed = changes.map(|change| {
        let mut now = same.clone();
        change(&mut now);
        now
    });
    for now in &changed {
        assert!(!matches(&state, now), "{now:?}");
    }
    state.rings_enabled = false;
    for now in &changed {
        assert_eq!(matches(&state, now), !now.enabled, "{now:?}");
    }
}

#[test]
fn a_driver_that_errs_or_has_impossible_limits_is_not_controlled() {
    run(async {
        let rig = Rig::go2();
        let reason = || rig.module.worker().rgb_capability(&rig.env.root).1;
        assert_eq!(reason(), "");
        for most in ["0", "256"] {
            rig.set_attr("max_brightness", most);
            assert_eq!(
                reason(),
                "The joystick-ring driver ABI is not a supported layout.",
                "{most}"
            );
        }
        rig.set_attr("max_brightness", "100");
        rig.set_attr("speed_range", "0-50");
        assert_eq!(
            reason(),
            "The joystick-ring driver ABI is not a supported layout."
        );
        rig.set_attr("speed_range", "0-100");
        const UNREAD: &str = "The joystick-ring capability data could not be read.";
        for (limits, expected) in [
            ("0 255 255", UNREAD),
            ("255 256 255", UNREAD),
            ("100 1 255", ""),
        ] {
            rig.set_attr("multi_max_intensity", limits);
            assert_eq!(reason(), expected, "{limits}");
        }
        std::fs::remove_file(rig.led_real.join("speed")).unwrap();
        std::fs::create_dir(rig.led_real.join("speed")).unwrap();
        assert_eq!(reason(), "Unexpected joystick-ring attribute type: speed.");
        std::fs::remove_dir(rig.led_real.join("speed")).unwrap();
        rig.set_attr("speed", "40");
        // Only a missing file means the older interface, whose channels go to 255.
        let fail = |error: Option<i32>| {
            let mut hw = rig.hw.lock().unwrap();
            hw.read_errors = error
                .map(|error| ("multi_max_intensity".into(), error))
                .into_iter()
                .collect();
        };
        fail(Some(EIO));
        assert_eq!(reason(), UNREAD);
        fail(Some(dk::ENOENT));
        assert_eq!(reason(), "");
    });
}

#[test]
fn a_profile_the_firmware_lost_is_written_but_an_unreadable_value_is_not() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        rig.written();
        let worker = rig.module.worker();
        let op = rig.op(Kind::Work).0;
        rig.hw.lock().unwrap().out_of_range_profile = true;
        assert!(worker.reconcile(&op, false, false).unwrap());
        assert_eq!(rig.written(), ["profile"]);

        let mut hw = rig.hw.lock().unwrap();
        hw.read_errors.insert("speed".into(), EIO);
        drop(hw);
        assert!(!worker.reconcile(&op, false, false).unwrap());
        assert!(rig.written().is_empty());
    });
}

#[test]
fn a_write_is_confirmed_by_a_whole_write_and_a_readback_within_a_quarter_second() {
    let rig = Rig::go2();
    let worker = rig.module.worker();
    let op = rig.op(Kind::Work).0;
    let write = |speed: &str| {
        let before = rig.env.clock.now();
        let confirmed = worker.write_attr(&op, &rig.led_real, "speed", speed, true);
        assert_eq!(rig.written(), ["speed"], "never written twice");
        (confirmed, rig.env.clock.now() - before)
    };
    let stale = |reads: usize| {
        let mut hw = rig.hw.lock().unwrap();
        hw.stale_reads_left
            .insert("speed".into(), (reads, "40".into()));
    };
    assert_eq!(write("10"), (true, Duration::ZERO));
    stale(10);
    assert_eq!(write("20"), (true, Duration::from_millis(200)));
    stale(1000);
    let (confirmed, waited) = write("30");
    assert!(!confirmed);
    assert!((250..300).contains(&waited.as_millis()), "{waited:?}");
    stale(0);

    rig.hw.lock().unwrap().short_write = true;
    assert_eq!(write("50"), (false, Duration::ZERO));
    rig.hw.lock().unwrap().short_write = false;
    // An error is an answer: there is nothing to wait for.
    let mut hw = rig.hw.lock().unwrap();
    hw.read_errors.insert("speed".into(), EINVAL);
    drop(hw);
    assert_eq!(write("60"), (false, Duration::ZERO));
}

#[test]
fn only_a_write_that_timed_out_is_settled_by_what_the_rings_report() {
    for (errno, dropped, read_error, kept) in [
        (110, false, None, true),
        (110, true, None, false),
        (110, false, Some(EIO), false),
        (EIO, false, None, false),
    ] {
        let rig = Rig::go2();
        {
            let mut hw = rig.hw.lock().unwrap();
            hw.write_errors.insert("speed".into(), errno);
            hw.ignore_write_attr = dropped.then(|| "speed".into());
            hw.read_errors
                .extend(read_error.map(|error| ("speed".into(), error)));
        }
        let op = rig.op(Kind::Work).0;
        let worker = rig.module.worker();
        let confirmed = worker.write_attr(&op, &rig.led_real, "speed", "10", true);
        let case = format!("errno {errno}, dropped {dropped}, read {read_error:?}");
        assert_eq!(confirmed, kept, "{case}");
        assert_eq!(rig.written(), ["speed"], "never written twice");
        let logged: Vec<Value> = rig.env.diag.records();
        let failed = logged
            .iter()
            .find(|r| r["event"] == json!("attribute_write"));
        let expected = if kept { Value::Null } else { json!(errno) };
        let actual = failed.map_or(Value::Null, |r| r["error"]["errno"].clone());
        assert_eq!(actual, expected, "{case}");
    }
}

/// hid-lenovo-go refuses to show a profile out of range, which the one before the write may still be.
#[test]
fn a_profile_is_waited_for_while_the_driver_refuses_to_show_it() {
    for (errno, waits) in [(EINVAL, true), (EIO, false)] {
        let rig = Rig::go2();
        let mut hw = rig.hw.lock().unwrap();
        hw.read_errors.insert("profile".into(), errno);
        drop(hw);
        let op = rig.op(Kind::Work).0;
        let before = rig.env.clock.now();
        let worker = rig.module.worker();
        assert!(!worker.write_attr(&op, &rig.led_real, "profile", "3", true));
        let waited = rig.env.clock.now() - before;
        assert_eq!(waited >= Duration::from_millis(250), waits, "{waited:?}");
        assert_eq!(rig.written(), ["profile"]);
    }
}

#[test]
fn an_unreadable_state_is_tried_three_times_with_a_pause_between() {
    let rig = Rig::go2();
    let mut hw = rig.hw.lock().unwrap();
    hw.read_errors.insert("speed".into(), EIO);
    drop(hw);
    let before = rig.env.clock.now();
    let op = rig.op(Kind::Work).0;
    let worker = rig.module.worker();
    assert_eq!(worker.read_rgb_snapshot(&op, &rig.led_real), None);
    let waited = rig.env.clock.now() - before;
    assert_eq!(waited, Duration::from_millis(40));
}

#[test]
fn an_original_without_a_profile_is_written_only_when_the_rings_differ() {
    let rig = Rig::go2();
    let op = rig.op(Kind::Work).0;
    let worker = rig.module.worker();
    let mut raw = original();
    raw["profile"] = json!(null);
    let given = RgbSnapshot::sanitize(&raw).unwrap();
    let apply = || worker.apply_rgb_snapshot(&op, &rig.led_real, &given, true);
    assert!(apply());
    assert!(rig.written().is_empty());
    for (attr, other) in [
        ("mode", "dynamic"),
        ("effect", "rainbow"),
        ("brightness", "81"),
        ("multi_intensity", "128 64 33"),
        ("speed", "41"),
        ("enabled", "false"),
    ] {
        let good = rig.attr(attr);
        rig.set_attr(attr, other);
        assert!(apply(), "{attr}");
        assert_eq!(rig.written(), PROFILE_WRITES, "{attr}");
        assert_eq!(rig.attr(attr), good);
    }
}

#[test]
fn rings_that_were_dark_go_dark_first_and_stay_so() {
    run(async {
        let rig = Rig::go2();
        rig.set_attr("enabled", "false");
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        let answer = rig.call("rgb_set_rings_enabled", vec![json!(true)]).await;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(rig.attr("enabled"), "true");
        rig.written();
        let answer = rig.call("rgb_restore_original", vec![]).await;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(rig.written()[0], "enabled");
        assert_eq!(rig.attr("enabled"), "false");
    });
}

#[test]
fn a_refused_change_puts_back_what_was_written_before_it() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        // Changed by something else: the new effect's write brings our colour with it.
        rig.set_attr("multi_intensity", "1 2 3");
        rig.hw.lock().unwrap().ignore_write_attr = Some("effect".into());
        let answer = rig.call("rgb_set_effect", vec![json!("rainbow")]).await;
        assert_eq!(answer["ok"], false);
        assert_eq!(
            answer["error"],
            "The hardware did not confirm the complete change."
        );
        assert_eq!(rig.attr("multi_intensity"), "1 2 3");
        assert_eq!(answer["state"]["recovery_required"], false);
    });
}

#[test]
fn nothing_is_called_given_back_while_the_controller_is_away() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        let worker = rig.module.worker();
        let op = rig.op(Kind::Work).0;
        let previous = worker.load_state(&rig.env).unwrap();
        let mut staged = previous.clone();
        staged.pending = Some(PendingTx {
            previous: Box::new(previous.clone()),
            before_rgb: RgbSnapshot::sanitize(&original()),
            before_power: Some(true),
        });
        worker.save_state(&rig.env, &staged).unwrap();
        rig.hw.lock().unwrap().gone = true;
        assert!(!worker.reconcile(&op, false, false).unwrap());
        assert_eq!(worker.load_state(&rig.env).unwrap(), staged);

        worker.save_state(&rig.env, &previous).unwrap();
        assert!(!worker.uninstall_restore(&op).unwrap());
        rig.hw.lock().unwrap().gone = false;
        assert!(worker.uninstall_restore(&op).unwrap());
        assert_eq!(rig.attr("profile"), "1");
    });
}

#[test]
fn the_status_tells_a_drift_and_drops_the_error_once_the_rings_are_right() {
    run(async {
        let rig = Rig::go2();
        let answer = rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        assert_eq!(answer["state"]["rgb"]["drift"], false);
        rig.set_attr("effect", "rainbow");
        rig.hw.lock().unwrap().ignore_write_attr = Some("effect".into());
        let op = rig.op(Kind::Work).0;
        assert!(!rig.module.worker().reconcile(&op, false, false).unwrap());
        for (effect, drift, error) in [
            (
                "rainbow",
                true,
                "The joystick-ring settings could not be applied.",
            ),
            ("monocolor", false, ""),
        ] {
            rig.set_attr("effect", effect);
            let status = rig.call("rgb_get_status", vec![]).await;
            assert_eq!(status["rgb"]["drift"], drift);
            assert_eq!(status["error"], error);
        }
    });
}

async fn seconds(seconds: u64) {
    tokio::time::sleep(Duration::from_secs(seconds)).await;
}

/// Started with controlled rings, and past the first checks.
async fn settled() -> Rig {
    let rig = Rig::go2();
    rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
    rig.module.start(rig.op(Kind::Start).0).await.unwrap();
    seconds(STARTUP_SETTLE.as_secs() + 11).await;
    rig.written();
    rig
}

#[test]
fn a_start_saves_the_settings_and_checks_the_rings_often_at_first() {
    run(async {
        let rig = Rig::go2();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let file = rig._scratch.read("settings/rgb_settings.json");
        assert!(file.contains("\"control_enabled\""), "{file}");
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        seconds(1).await;
        rig.set_attr("effect", "rainbow");
        seconds(6).await;
        assert_eq!(rig.attr("effect"), "monocolor");
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_wake_writes_the_rings_at_once_and_once_more_when_they_settled() {
    run(async {
        let rig = settled().await;
        rig.env.clock.sleep_until(Some(Duration::from_secs(60)));
        seconds(5).await;
        assert_eq!(rig.written(), PROFILE_WRITES);
        rig.set_attr("effect", "rainbow");
        seconds(6).await;
        assert_eq!(rig.written(), ["effect"]);
        seconds(10).await;
        assert!(rig.written().is_empty());
        seconds(120).await;
        assert_eq!(rig.written(), PROFILE_WRITES);
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn after_a_wake_the_controller_has_twelve_seconds_to_come_back() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        rig.written();
        rig.hw.lock().unwrap().gone = true;
        let op = rig.op(Kind::Work).0;
        let worker = rig.module.worker();
        let asleep = Instant::now();
        assert!(!reapply(&op, &worker).await.unwrap());
        let waited = asleep.elapsed().as_secs();
        assert!((12..14).contains(&waited), "{waited}");

        let back = async {
            seconds(3).await;
            rig.hw.lock().unwrap().gone = false;
        };
        let asleep = Instant::now();
        let (done, ()) = tokio::join!(reapply(&op, &worker), back);
        assert!(done.unwrap());
        assert!(asleep.elapsed() < Duration::from_secs(4));
        assert_eq!(rig.written(), PROFILE_WRITES);
    });
}

#[test]
fn a_stop_during_a_wake_is_no_failure() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        rig.hw.lock().unwrap().gone = true;
        let sleeps = async {
            seconds(1).await;
            rig.env.clock.sleep_until(Some(Duration::from_secs(60)));
        };
        // stopped while the wake waits for the controller
        tokio::join!(rig.drift_for(8), sleeps);
        assert!(rig.env.diag.find("resume_reapply").is_none());
    });
}

/// However long everything was right before.
#[test]
fn after_a_failed_check_the_next_one_comes_soon() {
    run(async {
        let rig = settled().await;
        seconds(300).await;
        rig.hw.lock().unwrap().gone = true;
        rig.hw.lock().unwrap().looks = 0;
        while rig.hw.lock().unwrap().looks == 0 {
            seconds(1).await;
        }
        rig.hw.lock().unwrap().gone = false;
        rig.set_attr("effect", "rainbow");
        seconds(16).await;
        assert_eq!(rig.attr("effect"), "monocolor");
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn maintenance_that_begins_during_a_wake_or_a_check_does_not_end_the_checks() {
    run(async {
        let rig = settled().await;
        let shared = &rig.env.shared;
        let fixed = async || {
            rig.set_attr("effect", "rainbow");
            shared.resume();
            seconds(70).await;
            assert_eq!(rig.attr("effect"), "monocolor");
        };
        // While the wake still waits for the controller.
        rig.hw.lock().unwrap().gone = true;
        rig.env.clock.sleep_until(Some(Duration::from_secs(60)));
        seconds(6).await;
        assert!(shared.pause());
        seconds(20).await;
        assert!(rig.env.diag.find("resume_reapply").is_none());
        rig.hw.lock().unwrap().gone = false;
        fixed().await;

        // A check that finds a firmware updater.
        rig.env.clock.advance(Duration::from_secs(3));
        rig._scratch.write("proc/77/comm", "fwupdmgr\n");
        seconds(70).await;
        assert!(shared.paused());
        std::fs::remove_dir_all(rig._scratch.0.join("proc/77")).unwrap();
        rig.env.clock.advance(Duration::from_secs(3));
        fixed().await;
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_check_cut_short_by_maintenance_is_no_failure_and_is_made_up_for_at_once() {
    run(async {
        let maintained = async |rig: &Rig| {
            rig.env.clock.advance(Duration::from_secs(3));
            rig._scratch.write("proc/77/comm", "fwupdmgr\n");
            seconds(5).await;
            assert!(rig.env.shared.paused());
            std::fs::remove_dir_all(rig._scratch.0.join("proc/77")).unwrap();
            rig.env.clock.advance(Duration::from_secs(3));
            seconds(30).await;
            rig.set_attr("effect", "rainbow");
            assert!(rig.written().is_empty());
            rig.env.shared.resume();
            seconds(6).await;
            assert!(rig.env.diag.find("drift_verification_failed").is_none());
        };
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.written();
        // One of the frequent checks after the start.
        seconds(7).await;
        maintained(&rig).await;
        assert_eq!(rig.written(), ["effect"]);

        // The forced pass once a returned controller has settled.
        rig.module.controller_event();
        seconds(STARTUP_SETTLE.as_secs()).await;
        assert!(rig.written().is_empty());
        maintained(&rig).await;
        assert_eq!(rig.written(), PROFILE_WRITES);
        seconds(120).await;
        assert!(rig.written().is_empty());
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[cfg(unix)]
#[test]
fn an_attribute_is_read_and_written_whole_and_never_through_a_link() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let scratch = Scratch::go2();
    scratch.write("speed", "100\n");
    let speed = scratch.0.join("speed");
    assert_eq!(RealHw.read_attr(&speed).unwrap(), "100");
    assert_eq!(RealHw.write_raw(&speed, b"7\n").unwrap(), 2);
    assert_eq!(scratch.read("speed"), "7\n");

    let link = scratch.0.join("link");
    symlink(&speed, &link).unwrap();
    assert!(RealHw.write_raw(&link, b"9\n").is_err());
    assert_eq!(scratch.read("speed"), "7\n");

    for (mode, writable) in [(0o644, true), (0o200, true), (0o444, false)] {
        std::fs::set_permissions(&speed, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(RealHw.is_writable(&speed), writable, "{mode:o}");
    }
    assert!(!RealHw.is_writable(&scratch.0.join("missing")));
}
