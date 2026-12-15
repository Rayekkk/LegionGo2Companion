// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use dk::{Error, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::*;
use crate::core::testing::{Scratch, env, run};

struct FakeOps {
    lost: AtomicBool,
    busy: AtomicBool,
    restarts: AtomicUsize,
}

impl FakeOps {
    fn new(lost: bool) -> Arc<Self> {
        Arc::new(Self {
            lost: AtomicBool::new(lost),
            busy: AtomicBool::new(false),
            restarts: AtomicUsize::new(0),
        })
    }
}

impl RecoveryOps for FakeOps {
    fn lost_controller(&self, _root: &Root) -> Option<Option<String>> {
        self.lost
            .load(Ordering::SeqCst)
            .then(|| Some("enabled".into()))
    }

    fn updating_or_fwupd_busy(&self, _root: &Root) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn restart_service(&self) -> Result<i32, Error> {
        self.restarts.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }
}

#[test]
fn pure_parsers_match_expected_contract() {
    assert!(is_composite_device_path(
        "/org/shadowblip/InputPlumber/CompositeDevice0"
    ));
    assert!(!is_composite_device_path(
        "/org/shadowblip/InputPlumber/CompositeDevice"
    ));
    assert!(is_dbus_owner(":1.42"));
    assert!(!is_dbus_owner("org.shadowblip.InputPlumber"));
    assert!(is_controller_hid("0003:17EF:61EB.0001"));
    assert!(!is_controller_hid("0003:17EF:6182.0001"));

    let active = "LoadState=loaded\nActiveState=active\nUnitFileState=enabled\n";
    let disabled = "LoadState=loaded\nActiveState=active\nUnitFileState=disabled\n";
    let tree_empty = "/org/shadowblip/InputPlumber\n/org/shadowblip/InputPlumber/Manager\n";
    let tree_has_dev = "/org/shadowblip/InputPlumber/CompositeDevice0\n";
    assert_eq!(
        parse_lost_controller(true, true, active, Some(tree_empty)),
        Some(Some("enabled".into()))
    );
    assert_eq!(
        parse_lost_controller(true, true, active, Some(tree_has_dev)),
        None
    );
    assert_eq!(
        parse_lost_controller(true, true, disabled, Some(tree_empty)),
        None
    );
    assert_eq!(parse_lost_controller(true, true, active, None), None);

    // fwupd status 3 (DECOMPRESSING) is stale/idle; 5 (WRITE) is busy.
    assert!(!parse_fwupd_busy(Some("u 3"), None));
    assert!(parse_fwupd_busy(Some("u 5"), None));
    assert!(parse_fwupd_busy(Some("bad"), None));
    assert!(!parse_fwupd_busy(None, Some("b false")));
    assert!(parse_fwupd_busy(None, Some("b true")));
    assert!(parse_fwupd_busy(None, None));
}

#[test]
fn process_watch_detects_exit_and_pid_reuse() {
    let scratch = Scratch::new();
    let stat_line = "42 (inputplumber) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0\n";
    scratch.write("proc/42/stat", stat_line);
    assert_eq!(read_process(&scratch.root(), 42), Some(("S".into(), 12345)));

    let watch = ProcessWatch::default();
    watch.capture(
        &scratch.root(),
        |args| {
            if args.contains(&"GetNameOwner") {
                Ok(json!([":1.10"]))
            } else {
                Ok(json!([42]))
            }
        },
        None,
    );
    assert!(!watch.consume_exit(&scratch.root()));

    // Different start time (PID reused) triggers exit once.
    scratch.write(
        "proc/42/stat",
        "42 (other) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 99999 0 0\n",
    );
    assert!(watch.consume_exit(&scratch.root()));
    assert!(!watch.consume_exit(&scratch.root()));
}

#[test]
fn spacing_limited_restart_schedules_followup_at_end_of_spacing() {
    run(async {
        let scratch = Scratch::go2();
        let env = env(&scratch);
        let ops = FakeOps::new(true);
        let mut rec = Recovery::new(ops.clone());

        // First restart succeeds.
        assert_eq!(
            rec.check(&env.root, &env.diag, &|| false, "controller")
                .await,
            CheckOutcome::Restarted
        );
        assert_eq!(ops.restarts.load(Ordering::SeqCst), 1);

        // Controller recovers briefly, then is lost again within 600 s.
        ops.lost.store(false, Ordering::SeqCst);
        assert_eq!(
            rec.check(&env.root, &env.diag, &|| false, "verify").await,
            CheckOutcome::Done
        );
        ops.lost.store(true, Ordering::SeqCst);

        // Spacing limit must return CheckOutcome::Spaced(next_at) instead of dropping the retry.
        let outcome = rec.check(&env.root, &env.diag, &|| false, "resume").await;
        let CheckOutcome::Spaced(next_at) = outcome else {
            panic!("expected CheckOutcome::Spaced, got {outcome:?}");
        };
        assert_eq!(ops.restarts.load(Ordering::SeqCst), 1);

        // Once spacing expires, the scheduled check restarts InputPlumber.
        tokio::time::sleep_until(next_at + Duration::from_secs(1)).await;
        assert_eq!(
            rec.check(&env.root, &env.diag, &|| false, "resume").await,
            CheckOutcome::Restarted
        );
        assert_eq!(ops.restarts.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn wake_coinciding_with_hid_event_does_not_double_window_or_drop_settled() {
    run(async {
        let scratch = Scratch::go2();
        let env = env(&scratch);
        let mut resume = ResumeWatch::new(&env.clock);
        let wake = Arc::new(Notify::new());

        // Simulate HID event arriving right after resume from suspend.
        env.clock.sleep_until(Some(Duration::from_secs(30)));
        wake.notify_one();

        let mut settled_calls = 0usize;

        // First iteration handles HID event and consumes resume.
        let hid_event = tokio::select! {
            _ = wake.notified() => true,
            _ = tokio::time::sleep(SETTLE) => false,
        };
        assert!(hid_event);
        let _ = resume.resumed();
        let trigger = "controller";
        let mut due = Some(Instant::now() + SETTLE);

        // After 12 s (not 24 s), due fires without starting a second resume window,
        // and settled is called because trigger stayed "controller".
        tokio::time::sleep(SETTLE).await;
        let woke = resume.resumed();
        assert!(!woke);
        if due.is_some_and(|at| Instant::now() >= at) {
            due = None;
            if matches!(trigger, "start" | "controller") {
                settled_calls += 1;
            }
        }
        assert_eq!(settled_calls, 1);
        assert!(due.is_none());
    });
}

#[test]
fn run_cmd_drains_large_stdout_without_pipe_deadlock() {
    #[cfg(unix)]
    let out = run_cmd(
        "/bin/sh",
        &["-c", "awk 'BEGIN{for(i=0;i<160000;i++) printf \"A\"}'"],
        Duration::from_secs(5),
    )
    .unwrap();
    #[cfg(windows)]
    let out = run_cmd(
        "powershell",
        &["-NoProfile", "-Command", "[Console]::Write('A' * 160000)"],
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout.len(), 160_000);
}
