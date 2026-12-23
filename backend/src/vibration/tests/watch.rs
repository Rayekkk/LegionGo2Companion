// SPDX-License-Identifier: GPL-3.0-or-later AND MIT
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The periodic check, a wake, and controllers that come late, move or are paused meanwhile.

use super::*;

/// [`drift_loop`] as a monitor has it: a pause does not outlive itself.
fn watch(
    rig: &Rig,
) -> (
    tokio::task::JoinHandle<Result<(), Error>>,
    crate::core::Stop,
) {
    let (op, stop) = rig.op(Kind::Start);
    let task = tokio::task::spawn_local(drift_loop(op, rig.module.worker()));
    (task, stop)
}

async fn seconds(n: u64) {
    tokio::time::sleep(Duration::from_secs(n)).await;
}

#[test]
fn a_pause_during_a_check_neither_ends_the_watch_nor_is_a_failure() {
    run(async {
        for wake in [true, false] {
            let rig = Rig::used();
            rig.module.worker().migrate(&rig.env).unwrap();
            let shared = rig.env.shared.clone();
            let pause = move || assert!(shared.pause());
            rig.hw.lock().unwrap().on_search = Some(Box::new(pause));
            let (task, stop) = watch(&rig);
            seconds(1).await;
            if wake {
                rig.env.clock.sleep_until(Some(Duration::from_secs(60)));
            }
            seconds(32).await;
            assert!(rig.env.shared.paused(), "it was looked for");
            assert!(!task.is_finished(), "after a wake: {wake}");
            assert!(rig.writes().is_empty());
            for failure in ["resume_reapply", "drift_verification"] {
                assert_eq!(rig.logged(failure), 0, "{failure}");
            }
            rig.env.shared.resume();
            seconds(36).await;
            assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "medium");
            stop.request();
            assert_eq!(task.await.unwrap().unwrap_err().name(), STOPPED);
        }
    });
}

#[test]
fn a_check_that_fails_is_logged_and_made_again_later() {
    run(async {
        for (wake, failure) in [(true, "resume_reapply"), (false, "drift_verification")] {
            let rig = Rig::go2();
            let files =
                ["", ".last-good"].map(|end| format!("settings/vibration_settings.json{end}"));
            for file in &files {
                rig._scratch.write(file, "{broken"); // the settings are lost
            }
            let (task, stop) = watch(&rig);
            seconds(1).await;
            if wake {
                rig.env.clock.sleep_until(Some(Duration::from_secs(60)));
            }
            seconds(32).await;
            assert!(!task.is_finished(), "after a wake: {wake}");
            assert_eq!(rig.logged(failure), 1);
            for file in &files {
                std::fs::remove_file(rig._scratch.0.join(file)).unwrap();
            }
            // Not at every look: an interval after it failed.
            if !wake {
                seconds(20).await;
                assert!(rig.writes().is_empty());
            }
            seconds(60).await;
            assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "medium");
            stop.request();
            assert_eq!(task.await.unwrap().unwrap_err().name(), STOPPED);
        }
    });
}

#[test]
fn after_a_wake_the_pad_is_tried_until_it_answers_but_not_for_ever() {
    run(async {
        let rig = Rig::go2();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let reapply = async || {
            let start = Instant::now();
            let limit = Duration::from_secs(60);
            let answer = tokio::time::timeout(limit, rig.call("vibe_reapply", vec![])).await;
            (answer.unwrap(), start.elapsed().as_secs_f64())
        };
        let (answer, took) = reapply().await;
        assert_eq!(answer["ok"], json!(true));
        assert!(took < 0.5, "{took}");

        let asleep = |asleep| rig.hw.lock().unwrap().fail_reads = asleep;
        asleep(true);
        let wakes = async {
            seconds(5).await;
            asleep(false);
        };
        let ((answer, took), ()) = tokio::join!(reapply(), wakes);
        assert_eq!(answer["ok"], json!(true));
        assert!((5.0..6.0).contains(&took), "{took}");

        asleep(true);
        let (answer, took) = reapply().await;
        assert_eq!(answer["error"], json!(NOT_CONFIRMED));
        assert!((12.0..13.0).contains(&took), "{took}");
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_pad_whose_driver_is_still_starting_is_waited_for() {
    run(async {
        let rig = Rig::go2().at_pad();
        let dir = rig.hw.lock().unwrap().dev_dir.take();
        let ready = async {
            tokio::time::sleep(Duration::from_millis(450)).await;
            rig.hw.lock().unwrap().dev_dir = dir;
        };
        tokio::join!(rig.hotplug(vec![event("bind", PAD)]), ready);
        assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "medium");
    });
}

#[test]
fn a_go_s_at_another_place_waits_for_its_drivers_setup() {
    run(async {
        let rig = Rig::go_s();
        let waited = async |level: i64| {
            let before = rig.env.clock.now();
            let answer = rig.call("vibe_set_intensity", vec![json!(level)]).await;
            assert_eq!(answer["ok"], json!(true), "{answer}");
            rig.env.clock.now() - before
        };
        assert_eq!(waited(3).await, GO_S_SETTLE);
        assert_eq!(waited(2).await, Duration::ZERO);
        rig.hw.lock().unwrap().go_s_dir = Some(rig._scratch.0.join("moved"));
        assert_eq!(waited(1).await, GO_S_SETTLE);
        rig.module.resumed();
        assert_eq!(waited(0).await, GO_S_SETTLE);
    });
}

#[test]
fn a_go_s_that_got_another_profile_meanwhile_gets_the_games_again() {
    run(async {
        let rig = Rig::go_s();
        let dir = rig.env.root.path(&format!("sys{PAD}"));
        rig.hw.lock().unwrap().go_s_dir = Some(dir);
        let strengths = || {
            let sent = std::mem::take(&mut rig.hw.lock().unwrap().go_s_frames);
            sent.iter().map(|frame| frame[2]).collect::<Vec<_>>()
        };
        let report = async || {
            let answer = rig.call("vibe_set_active_app", vec![json!("250900")]).await;
            answer["state"]["changed"].clone()
        };
        rig.call("vibe_set_intensity", vec![json!(3)]).await;
        let own = vec![json!("250900"), json!(true), json!("Game")];
        rig.call("vibe_set_profile_overwrite", own).await;
        report().await;
        rig.call("vibe_set_intensity", vec![json!(1)]).await;
        strengths();
        assert_eq!(report().await, json!(false));
        drift_for(&rig, 600).await;
        assert!(strengths().is_empty(), "it has the game's");

        // No report for a while and the game not seen yet: a rebind sends the profile for no game.
        rig.env.clock.advance(Duration::from_secs(13));
        rig.hotplug(vec![event("bind", PAD)]).await;
        assert_eq!(strengths(), [3]);
        rig._scratch.write("proc/7/environ", "SteamAppId=250900\0");
        assert_eq!(report().await, json!(false));
        drift_for(&rig, 600).await;
        assert_eq!(strengths(), [1]);
    });
}

#[test]
fn a_wake_ends_the_back_off_only_when_the_pad_answers() {
    run(async {
        for (silent, interval) in [(false, DRIFT_INTERVAL), (true, DRIFT_MAX_INTERVAL)] {
            let rig = Rig::go2();
            let worker = rig.module.worker();
            worker.migrate(&rig.env).unwrap();
            worker.lock().drift_interval = DRIFT_MAX_INTERVAL;
            rig.hw.lock().unwrap().fail_reads = silent;
            let (task, stop) = watch(&rig);
            seconds(1).await;
            rig.env.clock.sleep_until(Some(Duration::from_secs(60)));
            seconds(20).await;
            assert_eq!(worker.lock().drift_interval, interval, "silent: {silent}");
            stop.request();
            assert_eq!(task.await.unwrap().unwrap_err().name(), STOPPED);
        }
    });
}

#[test]
fn a_stop_after_a_wake_is_no_failure() {
    run(async {
        let rig = Rig::go2();
        rig.module.worker().migrate(&rig.env).unwrap();
        rig.hw.lock().unwrap().fail_reads = true;
        let (task, stop) = watch(&rig);
        seconds(1).await;
        rig.env.clock.sleep_until(Some(Duration::from_secs(60)));
        let stops = stop.clone();
        rig.hw.lock().unwrap().on_search = Some(Box::new(move || stops.request()));
        assert_eq!(task.await.unwrap().unwrap_err().name(), STOPPED);
        assert_eq!(rig.logged("resume_reapply"), 0);
    });
}

#[test]
fn events_the_kernel_says_were_lost_are_made_up_for() {
    run(async {
        let rig = Rig::go2().at_pad();
        rig.hotplug(vec![Ok(Uevent::lost())]).await;
        assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "medium");
        assert_eq!(rig.logged("hotplug_read_failed"), 1);
    });
}

/// The driver can still answer with the value from before: what was written then proves nothing now.
#[test]
fn a_pad_that_was_plugged_in_again_is_written_anew() {
    run(async {
        let rig = Rig::go2().at_pad();
        rig.hotplug(vec![event("bind", PAD)]).await;
        rig.hw.lock().unwrap().fail_reads = true;
        rig.hotplug(vec![event("bind", PAD)]).await;
        {
            let mut hw = rig.hw.lock().unwrap();
            hw.fail_reads = false;
            hw.writes.clear();
        }
        let answer = rig.call("vibe_set_intensity", vec![json!(2)]).await;
        assert_eq!(answer["ok"], json!(true), "{answer}");
        let medium = ("rumble_intensity".to_owned(), "medium".to_owned());
        assert!(rig.writes().contains(&medium), "{:?}", rig.writes());
    });
}
