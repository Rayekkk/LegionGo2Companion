// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The user's choice and its sessions, over a guardian that does what the test says. Waits take no time.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use dk::{Error, Map, Value, json};

use super::super::{Fan, Hardware, Watchdog, applicable};
use crate::core::testing::{Scratch, env, op, run};
use crate::core::work::{Kind, Stop};
use crate::core::{Device, Env, Module, Name, Op};
use crate::diag::{Diag, PANIC};
use crate::fan::GIVE_BACK;
use crate::fan::ec::{TIMED_OUT, fault, pause, retry};
use crate::fan::policy::{BALANCED, Curve};

const LOST: &str = "Fan watchdog connection lost; recovery is being checked.";

/// What the next sessions do, and what all of them did.
struct World {
    platform: Result<bool, Error>,
    last: Value,
    seen: Value,
    unproven: bool,
    /// A bug: the next step of this name panics.
    broken: Option<&'static str>,
    starts: VecDeque<Result<(), Error>>,
    /// Taken by the next look at the guardian: its state from then on.
    ending: Option<Value>,
    configures: VecDeque<Result<(), Error>>,
    closes: VecDeque<Result<(), Error>>,
    timeout: Option<Error>,
    gone: bool,
    /// The next call of a guardian tells here that it runs and waits for an answer.
    held: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    log: Vec<String>,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<World>>);

impl Fake {
    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }

    fn log(&self, what: impl Into<String>) {
        let what = what.into();
        let mut world = self.world();
        let breaks = world.broken.take_if(|step| what.starts_with(*step));
        world.log.push(what);
        drop(world);
        assert!(breaks.is_none(), "a bug");
    }
}

impl Hardware for Fake {
    fn now(&self) -> f64 {
        100.0
    }

    fn platform(&self) -> Result<bool, Error> {
        self.world().platform.clone()
    }

    fn last_session(&self) -> Map<String, Value> {
        self.world().last.as_object().cloned().unwrap_or_default()
    }

    fn unproven(&self) -> bool {
        self.world().unproven
    }

    fn read_automatic(&self, _diag: &Diag) -> Value {
        self.log("look");
        self.world().seen.clone()
    }

    fn watchdog(&self) -> Arc<dyn Watchdog> {
        Arc::new(Session {
            world: self.clone(),
            state: Mutex::default(),
            withdrawn: AtomicBool::new(false),
        })
    }
}

struct Session {
    world: Fake,
    state: Mutex<Map<String, Value>>,
    withdrawn: AtomicBool,
}

impl Session {
    fn set(&self, state: Value) {
        let state = state.as_object().unwrap().clone();
        self.state.lock().unwrap().extend(state);
    }

    fn check(&self) -> Result<(), Error> {
        let state = self.snapshot();
        match ["closed", "disconnected"].map(|kind| state.get("kind") == Some(&json!(kind))) {
            [false, false] => Ok(()),
            _ => Err(fault(state["error"].as_str().unwrap_or_default())),
        }
    }
}

impl Watchdog for Session {
    fn start(&self) -> Result<(), Error> {
        self.world.log("start");
        self.set(
            json!({"kind": "ready", "active": false, "automatic": true, "override": 0,
            "error": ""}),
        );
        let result = self.world.world().starts.pop_front();
        result.unwrap_or(Ok(()))
    }

    fn pump(&self) -> Result<(), Error> {
        if let Some(ending) = self.world.world().ending.take() {
            self.set(ending);
        }
        self.check()
    }

    fn configure(&self, enabled: bool, curve: &Curve) -> Result<(), Error> {
        self.world
            .log(format!("configure {enabled} {}", curve[0][1]));
        let held = self.world.world().held.take();
        if let Some((runs, answer)) = held {
            runs.send(()).unwrap();
            let _ = answer.recv();
        }
        self.check()?;
        let result = self.world.world().configures.pop_front();
        result.unwrap_or(Ok(()))?;
        self.set(
            json!({"kind": "configured", "active": enabled, "automatic": !enabled,
            "override": if enabled { 1800 } else { 0 }, "rpm": 1790, "sampled_at": 99.0,
            "temperatures": {"k10temp": 45.0, "amdgpu": 44.0}}),
        );
        Ok(())
    }

    fn snapshot(&self) -> Map<String, Value> {
        self.state.lock().unwrap().clone()
    }

    fn connected(&self) -> bool {
        self.check().is_ok()
    }

    fn timeout(&self) -> Option<Error> {
        self.world.world().timeout.take()
    }

    fn withdraw(&self) {
        if !self.withdrawn.swap(true, Ordering::Relaxed) {
            self.world.log("withdraw");
        }
    }

    fn close(&self) -> Result<(), Error> {
        self.world.log("close");
        let result = self.world.world().closes.pop_front();
        result.unwrap_or(Ok(()))?;
        self.set(json!({"kind": "closed", "active": false, "automatic": true, "override": 0}));
        Ok(())
    }

    fn gone(&self) -> bool {
        self.world.world().gone
    }

    fn returncode(&self) -> Option<i32> {
        None
    }
}

/// The module on a console at 45 °C, the firmware with its fan.
struct Test {
    scratch: Scratch,
    env: Env,
    fan: Fan,
    fake: Fake,
    stops: RefCell<Vec<Stop>>,
}

fn seen(state: &str, blocked: bool, reason: &str) -> Value {
    json!({"valid": true, "rpm": 1500, "apu_temperature": 45.0, "automatic": true, "error": "",
        "ownership": {"blocked": blocked, "state": state, "reason": reason}})
}

impl Test {
    fn new() -> Self {
        Self::over(Scratch::go2())
    }

    fn over(scratch: Scratch) -> Self {
        let env = env(&scratch);
        let fake = Fake(Arc::new(Mutex::new(World {
            platform: Ok(false),
            last: json!({}),
            seen: seen("firmware_auto", false, ""),
            unproven: false,
            broken: None,
            starts: VecDeque::new(),
            ending: None,
            configures: VecDeque::new(),
            closes: VecDeque::new(),
            timeout: None,
            gone: false,
            held: None,
            log: vec![],
        })));
        Self {
            fan: Fan::with(Arc::new(fake.clone())),
            scratch,
            env,
            fake,
            stops: RefCell::default(),
        }
    }

    /// With this much different in the saved settings.
    fn saved_as(change: Value) -> Self {
        let mut state = crate::fan::policy::Settings::default().to_json();
        let change = change.as_object().unwrap().clone();
        state.as_object_mut().unwrap().extend(change);
        let test = Self::new();
        let saved = json!({ "state": state }).to_string();
        test.scratch.write("settings/fan_settings.json", &saved);
        test
    }

    /// After a start with the fan on.
    async fn running() -> Self {
        let test = Self::saved_as(json!({"enabled": true}));
        test.start().await;
        test.wait(1.5).await;
        assert_eq!(test.did(), ["start", "configure true 1500"]);
        test
    }

    fn op(&self, kind: Kind) -> Op {
        let (op, stop) = op(&self.env, Name::Fan, kind);
        self.stops.borrow_mut().push(stop);
        op
    }

    async fn start(&self) {
        self.fan.start(self.op(Kind::Start)).await.unwrap();
    }

    /// As the core stops a module.
    async fn close(&self) -> Result<(), Error> {
        self.fan.closing();
        self.stops.borrow().iter().for_each(Stop::request);
        self.fan.unload(self.op(Kind::Cleanup)).await
    }

    async fn unload(&self) {
        self.close().await.unwrap();
    }

    async fn call(&self, rpc: &'static str, args: Value) -> Result<Value, Error> {
        let args = args.as_array().unwrap().clone();
        self.fan.call(self.op(Kind::Work), rpc, args).await
    }

    async fn state(&self) -> Value {
        self.call("fan_get_state", json!([])).await.unwrap()
    }

    async fn enable(&self) -> Result<Value, Error> {
        self.call("fan_set_enabled", json!([true])).await
    }

    async fn disable(&self) -> Result<Value, Error> {
        self.call("fan_set_enabled", json!([false])).await
    }

    async fn wait(&self, seconds: f64) {
        tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
    }

    fn did(&self) -> Vec<String> {
        std::mem::take(&mut self.fake.world().log)
    }

    /// The session ends like this, as the guardian reports it.
    fn end(&self, outcome: &str, error: &str) {
        self.fake.world().ending = Some(
            json!({"kind": "closed", "active": false, "automatic": true, "outcome": outcome, "error": error}),
        );
    }

    /// Guardian and backup are both killed: nothing is proven.
    fn kill(&self) {
        self.fake.world().ending = Some(
            json!({"kind": "disconnected", "active": false, "automatic": false, "error": LOST}),
        );
        self.fake.world().closes.push_back(Err(fault(LOST)));
    }

    fn saved(&self) -> Value {
        let text = self.scratch.read("settings/fan_settings.json");
        serde_json::from_str::<Value>(&text).unwrap()["state"].clone()
    }

    /// Nothing can be saved any more.
    fn fill_disk(&self) {
        let folder = self.env.settings.clone();
        std::fs::rename(&folder, folder.with_extension("old")).unwrap();
        std::fs::write(&folder, "").unwrap();
    }

    fn use_preset(&self, name: Option<&str>) {
        *self.env.power_preset.lock().unwrap() = name.map(str::to_owned);
    }
}

#[track_caller]
fn refused(answer: Result<Value, Error>, text: &str) {
    let error = answer.unwrap_err();
    assert_eq!(error.message(), text);
    assert!(error.is_refusal(), "{error:?}");
}

fn curve(first: i64) -> Value {
    let mut curve = BALANCED;
    for point in &mut curve {
        point[1] = point[1].max(first);
    }
    curve[0][1] = first;
    json!(curve)
}

// ---- the choice and its settings

#[test]
fn a_first_install_is_off_and_shows_everything() {
    run(async {
        let test = Test::new();
        test.start().await;
        let state = test.state().await;
        let keys: Vec<_> = state.as_object().unwrap().keys().cloned().collect();
        let expected = [
            "supported",
            "beta",
            "settings",
            "readings",
            "ownership",
            "needs_curve_review",
            "error",
            "active_curve",
            "telemetry",
            "limits",
            "presets",
            "templates",
        ];
        assert_eq!(keys, expected);
        assert_eq!(state["supported"], true);
        assert_eq!(state["beta"], false);
        assert_eq!(state["settings"]["enabled"], false);
        assert_eq!(state["settings"]["revision"], 0);
        assert_eq!(state["readings"]["rpm"], 1500);
        assert_eq!(state["ownership"]["state"], "firmware_auto");
        assert_eq!(state["telemetry"], Value::Null);
        assert_eq!(state["error"], "");
        assert_eq!(state["active_curve"], "global");
        let limits = json!({"min_rpm": 1500, "last_min_rpm": 2000, "max_rpm": 4800, "step": 1, "hard_max": 100.0});
        assert_eq!(state["limits"], limits);
        assert_eq!(test.did(), ["look", "look"]); // no guardian
    });
}

#[test]
fn a_beta_console_says_so_and_another_one_has_no_fan() {
    run(async {
        let test = Test::new();
        test.fake.world().platform = Ok(true);
        test.start().await;
        assert_eq!(test.state().await["beta"], true);

        let test = Test::saved_as(json!({"enabled": true}));
        test.fake.world().platform = Err(fault("Unsupported BIOS."));
        test.start().await;
        let state = test.state().await;
        assert_eq!(state["supported"], false);
        assert_eq!(state["error"], "Unsupported BIOS.");
        assert_eq!(state["ownership"]["blocked"], true);
        refused(test.enable().await, "Unsupported BIOS.");
        assert!(test.did().is_empty()); // the EC is never looked at
        assert_eq!(test.saved()["enabled"], false);

        // settings that cannot be read stay for the user to review, also there
        let test = Test::new();
        let broken = r#"{"state": {"schema": 99}}"#;
        test.scratch.write("settings/fan_settings.json", broken);
        test.fake.world().platform = Err(fault("Unsupported BIOS."));
        test.start().await;
        assert_eq!(test.state().await["error"], "Unsupported BIOS.");
        let file = test.scratch.read("settings/fan_settings.json");
        assert_eq!(file, broken);
    });
}

/// Only a damaged file has it: the next save must not end the plugin or the settings.
#[test]
fn the_last_revision_there_is_can_be_saved_over() {
    run(async {
        let test = Test::saved_as(json!({"revision": i64::MAX}));
        test.start().await;
        let unit = test.call("fan_save_unit", json!(["percent", i64::MAX]));
        assert_eq!(unit.await.unwrap()["settings"]["display_unit"], "percent");
        assert_eq!(test.saved()["revision"], i64::MAX);
    });
}

#[test]
fn saves_follow_the_revision_and_survive_a_restart() {
    run(async {
        let test = Test::new();
        test.start().await;
        let silent = json!(["silent", curve(1700), 0]);
        test.call("fan_save_curve", silent).await.unwrap();
        test.call("fan_save_curve", json!(["global", curve(1600), 1]))
            .await
            .unwrap();
        let stale = json!(["global", curve(1900), 1]);
        refused(
            test.call("fan_save_curve", stale).await,
            "The curve changed elsewhere. Reload before saving.",
        );
        test.call("fan_save_unit", json!(["percent", 2]))
            .await
            .unwrap();
        refused(
            test.call("fan_save_unit", json!(["rpm", 2])).await,
            "Fan settings changed elsewhere. Reload before changing units.",
        );
        let text = "Fan settings changed elsewhere. Reload before changing assignments.";
        let stale = json!([true, 2]);
        refused(test.call("fan_save_assignment_mode", stale).await, text);
        let state = test.call("fan_save_assignment_mode", json!([true, 3]));
        let settings = state.await.unwrap()["settings"].clone();
        assert_eq!(settings["revision"], 4);
        assert_eq!(settings["global_curve"], curve(1600));
        assert_eq!(settings["enabled"], false);
        assert_eq!(test.saved(), settings);
        assert!(!test.did().contains(&"start".to_owned()));
        let test = Test::over(test.scratch);
        assert_eq!(test.state().await["settings"], settings); // also before the module started
        // null takes a preset's own curve away again
        let state = test.call("fan_save_curve", json!(["silent", null, 4]));
        assert_ne!(
            state.await.unwrap()["settings"]["presets"],
            settings["presets"]
        );
    });
}

#[test]
fn senseless_calls_change_nothing() {
    run(async {
        let test = Test::new();
        test.start().await;
        let mut low = BALANCED;
        low[7][1] = 1900;
        for (rpc, args, text) in [
            ("fan_set_enabled", json!([1]), "Enabled must be a boolean."),
            (
                "fan_set_enabled",
                json!([true, "x"]),
                "Enabled must be a boolean.",
            ),
            (
                "fan_save_unit",
                json!(["hz", 0]),
                "Unknown fan display unit.",
            ),
            (
                "fan_save_curve",
                json!(["turbo", BALANCED, 0]),
                "Unknown curve scope.",
            ),
            (
                "fan_save_assignment_mode",
                json!([1, 0]),
                "TDP curve assignments must be a boolean.",
            ),
        ] {
            refused(test.call(rpc, args).await, text);
        }
        for bad in [json!(null), json!([]), json!(low)] {
            let answer = test.call("fan_save_curve", json!(["global", bad, 0]));
            assert!(answer.await.unwrap_err().is_refusal());
        }
        assert_eq!(test.state().await["settings"]["revision"], 0);
    });
}

#[test]
fn unreadable_settings_stay_until_a_curve_is_saved() {
    run(async {
        for broken in [r#"{"state": {"schema": 99}}"#, "{", r#"{"state": 5}"#] {
            let test = Test::new();
            test.scratch.write("settings/fan_settings.json", broken);
            test.start().await;
            let state = test.state().await;
            assert_eq!(state["needs_curve_review"], true, "{broken}");
            assert_eq!(state["settings"]["enabled"], false);
            assert_ne!(state["error"], "");
            let text = "Review and save a valid curve before enabling Fan Control.";
            refused(test.enable().await, text);
            test.disable().await.unwrap();
            assert!(!test.did().contains(&"start".to_owned()));
            let revision = test.state().await["settings"]["revision"].clone();
            let unit = test.call("fan_save_unit", json!(["percent", revision]));
            assert!(unit.await.is_err());
            if broken != "{" {
                let file = test.scratch.read("settings/fan_settings.json");
                assert_eq!(file, broken);
            }
            let state = test.call("fan_save_curve", json!(["global", curve(1600), revision]));
            let state = state.await.unwrap();
            assert_eq!(state["needs_curve_review"], false);
            assert_eq!(state["error"], "");
            assert_eq!(test.saved()["global_curve"], curve(1600));
            test.enable().await.unwrap();
        }
    });
}

// ---- a session and its end

#[test]
fn a_saved_choice_starts_again() {
    run(async {
        let test = Test::saved_as(json!({"enabled": true}));
        test.start().await;
        let state = test.state().await;
        assert_eq!(state["error"], "Resuming Fan Control after startup.");
        assert_eq!(state["settings"]["enabled"], true);
        assert!(test.did().is_empty());
        test.wait(1.5).await;
        assert_eq!(test.did(), ["start", "configure true 1500"]);
        let state = test.state().await;
        assert_eq!(state["error"], "");
        assert_eq!(state["readings"]["rpm"], 1790);
        assert_eq!(state["readings"]["source"], "controller");
        assert_eq!(state["ownership"]["state"], "companion");
        test.unload().await;
        assert_eq!(test.did(), ["withdraw", "close"]);
        assert_eq!(test.saved()["enabled"], true);
    });
}

#[test]
fn a_fault_of_this_boot_counts_more_than_the_choice() {
    run(async {
        for (reason, shown) in [
            ("Invalid EC.", "Invalid EC."),
            ("", "Fan Control stopped after a fault."),
        ] {
            let test = Test::saved_as(json!({"enabled": true}));
            test.fake.world().last = json!({"outcome": "fault", "reason": reason});
            test.start().await;
            test.wait(30.0).await;
            assert_eq!(test.state().await["error"], shown);
            assert_eq!(test.saved()["enabled"], false);
            assert!(!test.did().contains(&"start".to_owned()));
        }
        let test = Test::saved_as(json!({"enabled": true}));
        test.fake.world().last = json!({"outcome": "retry", "reason": "EC owner died"});
        test.start().await;
        test.wait(1.5).await;
        assert_eq!(test.did(), ["start", "configure true 1500"]);
    });
}

#[test]
fn a_pause_starts_again_without_a_limit() {
    run(async {
        let test = Test::running().await;
        for _ in 0..10 {
            test.end("pause", "Suspend requested.");
            test.wait(0.6).await;
            let state = test.state().await;
            assert_eq!(
                state["error"],
                "Fan Control paused; resuming automatically. Suspend requested."
            );
            // the last readings of the ended session are no fresh ones
            let readings = &state["readings"];
            assert_eq!(readings["valid"], false);
            let text = "Waiting for fresh controller readings.";
            assert_eq!(readings["error"], text);
            test.wait(1.0).await;
            assert_eq!(
                test.did(),
                ["close", "close", "start", "configure true 1500"]
            );
        }
        assert_eq!(test.state().await["error"], "");
        assert_eq!(test.saved()["enabled"], true);
    });
}

#[test]
fn three_retries_in_ten_minutes_and_then_off() {
    run(async {
        let test = Test::running().await;
        for _ in 0..3 {
            test.end("retry", "EC owner died");
            test.wait(0.6).await;
            let text = "Fan controller restarted after an internal error. EC owner died";
            assert_eq!(test.state().await["error"], text);
            test.wait(1.0).await;
            assert_eq!(
                test.did(),
                ["close", "close", "start", "configure true 1500"]
            );
        }
        test.end("retry", "EC owner died");
        test.wait(60.0).await;
        assert_eq!(test.did(), ["close"]);
        let text = "Fan Control kept failing and was turned off: EC owner died";
        assert_eq!(test.state().await["error"], text);
        assert_eq!(test.saved()["enabled"], false);
        assert!(test.env.diag.find("control_fault").is_some());

        // the first one counts for ten minutes, not a moment longer
        for (apart, on) in [(595.5, false), (596.0, true)] {
            let test = Test::running().await;
            test.wait(0.25).await; // between two looks at the guardian
            for wait in [2.0, 2.0, apart, 1.0] {
                test.end("retry", "EC owner died");
                test.wait(wait).await;
            }
            assert_eq!(test.saved()["enabled"], on, "{apart}");
        }

        // far enough apart they never add up
        let test = Test::running().await;
        for _ in 0..8 {
            test.end("retry", "EC owner died");
            test.wait(250.0).await;
        }
        assert_eq!(test.saved()["enabled"], true);
        assert_eq!(test.state().await["error"], "");
    });
}

#[test]
fn a_fault_is_off_at_once() {
    run(async {
        for outcome in ["fault", ""] {
            let test = Test::running().await;
            test.end(outcome, "Fan override changed outside its owner.");
            test.wait(60.0).await;
            assert_eq!(test.did(), ["close"]);
            let state = test.state().await;
            assert_eq!(state["error"], "Fan override changed outside its owner.");
            assert_eq!(state["settings"]["enabled"], false);
            assert_eq!(test.saved()["enabled"], false);
            // and stays what the user sees, until it is turned on again
            test.disable().await.unwrap();
            let error = test.state().await["error"].clone();
            assert_eq!(error, "Fan override changed outside its owner.");
            test.enable().await.unwrap();
            assert_eq!(test.state().await["error"], "");
        }
    });
}

#[test]
fn why_the_fan_was_turned_off_is_still_known_after_a_restart() {
    run(async {
        let reason = "Fan override changed outside its owner.";
        let test = Test::running().await;
        test.end("fault", reason);
        test.wait(1.0).await;
        // a curve saved in the meantime does not take it away
        let save = json!(["global", curve(1600), test.saved()["revision"]]);
        test.call("fan_save_curve", save).await.unwrap();
        let again = Test::saved_as(test.saved());
        again.start().await;
        let state = again.state().await;
        assert_eq!(state["error"], reason);
        assert_eq!(state["settings"]["enabled"], false);
        // the user turns it on: it is over, also when they turn it off later
        again.enable().await.unwrap();
        assert_eq!(again.state().await["error"], "");
        again.disable().await.unwrap();
        assert!(again.saved().get("stopped").is_none());
        let last = Test::saved_as(again.saved());
        last.start().await;
        assert_eq!(last.state().await["error"], "");

        // the same for a start the user asked for
        last.fake.world().starts = [Err(fault("Unknown fan override."))].into();
        last.enable().await.unwrap_err();
        let last = Test::saved_as(last.saved());
        last.start().await;
        assert_eq!(last.state().await["error"], "Unknown fan override.");

        // a file that has the fan on has no reason why it is off
        let on = Test::saved_as(json!({"enabled": true, "stopped": reason}));
        on.start().await;
        on.disable().await.unwrap();
        let last = Test::saved_as(on.saved());
        last.start().await;
        assert_eq!(last.state().await["error"], "");
    });
}

#[test]
fn only_a_review_of_lost_settings_takes_an_error_away() {
    run(async {
        let test = Test::running().await;
        test.end("fault", "Fan override changed outside its owner.");
        test.wait(1.0).await;
        let save = json!(["global", curve(1600), test.saved()["revision"]]);
        let state = test.call("fan_save_curve", save).await.unwrap();
        assert_eq!(state["error"], "Fan override changed outside its owner.");
    });
}

#[test]
fn what_a_running_session_complains_about_is_shown() {
    run(async {
        let test = Test::running().await;
        test.fake.world().ending = Some(json!({"error": "EC busy"}));
        test.wait(0.6).await;
        assert_eq!(test.state().await["error"], "EC busy");
    });
}

#[test]
fn our_own_timeout_is_a_retry() {
    run(async {
        let test = Test::running().await;
        let text = "Timed out waiting for fan EC readback.";
        {
            let mut world = test.fake.world();
            world.timeout = Some(Error::new(TIMED_OUT, text));
            // all the guardian saw was a lost connection
            world.ending = Some(json!({"kind": "closed", "outcome": "pause", "error": ""}));
        }
        test.wait(0.6).await;
        let text = format!("Fan controller restarted after an internal error. {text}");
        assert_eq!(test.state().await["error"], text);
        assert_eq!(test.saved()["enabled"], true);
    });
}

#[test]
fn a_start_that_fails_waits_longer_each_time() {
    run(async {
        let test = Test::saved_as(json!({"enabled": true}));
        let busy = || Err(pause("Sleep is preparing; fan control remains off."));
        test.fake.world().starts = (0..7).map(|_| busy()).collect();
        test.start().await;
        let mut waits = vec![];
        let mut began = tokio::time::Instant::now();
        while waits.len() < 8 {
            test.wait(0.1).await;
            if test.did().contains(&"start".to_owned()) {
                waits.push(began.elapsed().as_secs_f64().round() as u64);
                began = tokio::time::Instant::now();
            }
        }
        assert_eq!(waits, [1, 2, 5, 10, 30, 30, 30, 30]);
        assert_eq!(test.state().await["error"], "");
        // the budget of retries counts here too
        let test = Test::saved_as(json!({"enabled": true}));
        test.fake.world().starts = (0..9).map(|_| Err(retry("busy"))).collect();
        test.start().await;
        test.wait(300.0).await;
        assert_eq!(test.did(), ["start", "start", "start", "start", "look"]);
        assert_eq!(test.saved()["enabled"], false);
        // and a fault ends it at once
        let test = Test::saved_as(json!({"enabled": true}));
        test.fake.world().starts = [Err(fault("Unknown fan override."))].into();
        test.start().await;
        test.wait(300.0).await;
        assert_eq!(test.did(), ["start", "look"]);
        assert_eq!(test.state().await["error"], "Unknown fan override.");
    });
}

#[test]
fn an_unproven_release_is_done_again_and_then_off() {
    run(async {
        let test = Test::running().await;
        test.kill();
        test.wait(60.0).await;
        assert_eq!(test.did(), ["close", "start", "close"]);
        let released = format!("{LOST} Firmware automatic restored by a release-only session.");
        assert_eq!(test.state().await["error"], released);
        assert_eq!(test.saved()["enabled"], false);

        let test = Test::running().await;
        test.kill();
        test.fake.world().starts = [Err(retry("busy"))].into();
        test.wait(1.0).await;
        let text = format!("{LOST} Leftover fan override release failed: busy");
        assert_eq!(test.state().await["error"], text);
        test.wait(60.0).await;
        // the backup did it after all
        assert_eq!(test.state().await["error"], released);
        assert_eq!(test.saved()["enabled"], false);
        assert!(test.env.diag.find("orphan_release_failed").is_some());
        // turning it off once more tries once more
        test.did();
        test.fake.world().closes = [Err(fault(LOST)), Err(fault(LOST))].into();
        test.disable().await.unwrap();
        assert_eq!(test.did(), ["close", "close", "start", "close", "look"]);
    });
}

/// The backup needed longer than the plugin waits, and its receipt came before the next question: nothing is owed any
/// more, whoever has the fan by then.
#[test]
fn a_late_proof_ends_what_is_owed() {
    run(async {
        for off in [true, false] {
            let test = Test::running().await;
            test.fake.world().seen = seen("foreign_owner", true, "Another app");
            test.kill();
            test.fake.world().starts = [Err(retry("busy"))].into();
            test.wait(1.5).await;
            let text = format!("{LOST} Leftover fan override release failed: busy");
            assert_eq!(test.state().await["error"], text);
            test.did();
            if off {
                test.disable().await.unwrap();
                assert_eq!(test.did()[0], "close");
                let text = format!("{LOST} Firmware automatic restored by a release-only session.");
                assert_eq!(test.state().await["error"], text);
            }
            test.unload().await;
            test.did();
            test.fan.uninstall(test.op(Kind::Cleanup)).await.unwrap();
            assert_eq!(test.did(), ["look"]);
        }
    });
}

/// On was pressed while the backup still released, so there is no session left to ask: its receipt says it.
#[test]
fn a_receipt_from_after_the_debt_ends_it() {
    run(async {
        for (receipt, proves) in [
            (
                json!({"automatic": true, "outcome": "retry", "monotonic": 99.0}),
                false,
            ),
            (
                json!({"automatic": true, "outcome": "retry", "monotonic": 101.0}),
                true,
            ),
            // the end of a session that could not release, and one that had not ended
            (
                json!({"automatic": false, "outcome": "fault", "monotonic": 101.0}),
                false,
            ),
            (json!({"automatic": true, "monotonic": 101.0}), false),
        ] {
            let test = Test::running().await;
            test.fake.world().seen = seen("foreign_owner", true, "Another app");
            test.kill();
            test.fake.world().starts = [Err(retry("busy")), Err(retry("busy"))].into();
            test.wait(1.5).await;
            test.fake.world().closes = [Err(fault(LOST))].into();
            test.fake.world().gone = true;
            let on = test.call("fan_set_enabled", json!([true, true])).await;
            refused(on, "busy");
            test.fake.world().last = receipt.clone();
            test.unload().await;
            let end = test.fan.uninstall(test.op(Kind::Cleanup)).await;
            assert_eq!(end.is_ok(), proves, "{receipt} {end:?}");
        }
    });
}

/// Where the fan can never be looked at, nothing was ever written, and the module can be turned off.
#[test]
fn an_unsupported_console_has_nothing_to_look_at() {
    run(async {
        let test = Test::new();
        test.fake.world().platform = Err(fault("Unsupported fan platform."));
        test.fake.world().seen = seen("unavailable", true, "Unsupported fan platform.");
        test.start().await;
        test.fan.withdraw(test.op(Kind::Cleanup)).await.unwrap();
        test.fan.uninstall(test.op(Kind::Cleanup)).await.unwrap();
    });
}

/// 2.5.0 asked the dead session for its proof before every start, so Enable failed until the plugin was restarted.
#[test]
fn a_dead_session_without_a_proof_never_blocks_the_next_one() {
    run(async {
        let test = Test::running().await;
        test.kill();
        {
            let mut world = test.fake.world();
            world.starts = [Err(retry("busy"))].into();
            world.closes = [(); 9].map(|()| Err(fault(LOST))).into();
        }
        test.wait(60.0).await;
        test.did();
        // while its process may still live, nothing starts beside it
        refused(test.enable().await, LOST);
        assert!(!test.did().contains(&"start".to_owned()));
        test.fake.world().gone = true;
        let state = test.enable().await.unwrap();
        assert_eq!(state["settings"]["enabled"], true);
        assert_eq!(state["ownership"]["state"], "companion");
        assert_eq!(state["error"], "");
        let did = test.did();
        assert_eq!(did[did.len() - 2..], ["start", "configure true 1500"]);
        test.fake.world().closes.clear();
        test.disable().await.unwrap();
    });
}

#[test]
fn what_a_killed_session_left_is_released_once_at_the_start() {
    run(async {
        let test = Test::new();
        test.fake.world().seen = seen("external_override", false, "");
        test.start().await;
        assert_eq!(test.did(), ["look", "start", "close"]);
        assert_eq!(test.state().await["error"], "");

        let test = Test::new();
        test.fake.world().seen = seen("external_override", false, "");
        test.fake.world().starts = [Err(retry("busy"))].into();
        test.start().await;
        let text = "Leftover fan override release failed: busy";
        assert_eq!(test.state().await["error"], text);
        assert_eq!(test.did(), ["look", "start", "look"]);

        // someone else's fan is left alone
        let test = Test::new();
        test.fake.world().seen = seen("foreign_owner", true, "Another app (pid 7)");
        test.start().await;
        assert_eq!(test.did(), ["look"]);
    });
}

// ---- on and off

#[test]
fn on_and_off() {
    run(async {
        let test = Test::new();
        test.start().await;
        test.did();
        let state = test.enable().await.unwrap();
        assert_eq!(state["settings"]["enabled"], true);
        assert_eq!(test.did(), ["look", "start", "configure true 1500"]);
        test.wait(5.0).await;
        assert!(test.did().is_empty()); // nothing changed, nothing is sent
        test.enable().await.unwrap();
        assert!(test.did().is_empty()); // already on
        let state = test.disable().await.unwrap();
        assert_eq!(test.did(), ["configure false 1500", "close", "look"]);
        assert_eq!(state["settings"]["enabled"], false);
        assert_eq!(state["error"], "");
        assert_eq!(test.saved()["enabled"], false);
        test.disable().await.unwrap();
        test.wait(60.0).await;
        assert!(!test.did().contains(&"start".to_owned()));
    });
}

#[test]
fn someone_elses_fan_is_not_taken_without_asking() {
    run(async {
        let test = Test::new();
        test.start().await;
        test.did();
        let owner = "ryzen_smu (pid 7) is using the fan controller.";
        test.fake.world().seen = seen("foreign_owner", true, owner);
        refused(test.enable().await, owner);
        assert_eq!(test.did(), ["look"]);
        let revision = test.state().await["settings"]["revision"].clone();
        assert_eq!(revision, 0); // not even the choice was saved
        test.fake.world().seen = json!({"valid": false, "error": "EC busy"});
        let text = "Fresh exclusive fan ownership is required.";
        refused(test.enable().await, text);
        test.did();
        // taking over is one start, with all the checks of the guardian, which still says no to a living owner
        test.fake.world().starts = [Err(fault(owner))].into();
        let take_over = test.call("fan_set_enabled", json!([true, true]));
        refused(take_over.await, owner);
        assert_eq!(test.did(), ["start"]);
        assert_eq!(test.saved()["enabled"], false);
        test.wait(60.0).await;
        // looked at, as nobody knows what was there before, and never written
        assert_eq!(test.did(), ["look"; 5]);
        let take_over = test.call("fan_set_enabled", json!([true, true]));
        assert_eq!(take_over.await.unwrap()["settings"]["enabled"], true);
        assert!(test.env.diag.find("take_over").is_some());
    });
}

#[test]
fn turning_it_on_while_a_start_is_pending_starts_at_once() {
    run(async {
        let test = Test::saved_as(json!({"enabled": true}));
        test.start().await;
        let state = test.enable().await.unwrap();
        assert_eq!(state["settings"]["enabled"], true);
        assert_eq!(test.did(), ["look", "start", "configure true 1500"]);
        test.wait(60.0).await;
        assert!(test.did().is_empty()); // the pending one is gone
    });
}

#[test]
fn off_and_a_stop_end_a_pending_start() {
    run(async {
        let test = Test::running().await;
        test.end("pause", "Suspend requested.");
        test.wait(0.6).await;
        test.did();
        test.disable().await.unwrap();
        assert_eq!(test.did(), ["close", "look"]); // the fan is proven to be back already
        test.wait(60.0).await;
        assert!(!test.did().contains(&"start".to_owned()));
        assert_eq!(test.state().await["error"], "");

        let test = Test::running().await;
        let before = test.saved();
        test.end("pause", "Suspend requested.");
        test.wait(0.6).await;
        test.did();
        test.unload().await;
        test.wait(60.0).await;
        assert!(!test.did().contains(&"start".to_owned()));
        assert_eq!(test.saved(), before);
    });
}

#[test]
fn off_is_off_also_when_it_cannot_be_saved() {
    run(async {
        let test = Test::running().await;
        test.fill_disk();
        assert!(test.disable().await.is_err());
        let state = test.state().await;
        assert_eq!(state["settings"]["enabled"], false);
        assert_ne!(state["error"], "");
        let did = test.did();
        assert_eq!(did[..2], ["configure false 1500", "close"]);
        test.wait(60.0).await;
        assert!(!test.did().contains(&"start".to_owned()));

        // and a fan that cannot be saved as on does not run
        let test = Test::new();
        test.start().await;
        test.call("fan_save_unit", json!(["rpm", 0])).await.unwrap();
        test.fill_disk();
        assert!(test.enable().await.is_err());
        assert_eq!(test.state().await["settings"]["enabled"], false);
        assert!(!test.did().contains(&"start".to_owned()));
    });
}

#[test]
fn off_is_proven_by_whatever_it_takes() {
    run(async {
        // a guardian that answers no more
        let test = Test::running().await;
        test.fake.world().configures = [Err(Error::new(TIMED_OUT, "too slow"))].into();
        let state = test.disable().await.unwrap();
        assert_eq!(state["settings"]["enabled"], false);
        assert_eq!(state["error"], "too slow");
        assert_eq!(
            test.did(),
            ["configure false 1500", "close", "close", "look"]
        );
        // nobody left to answer
        let test = Test::running().await;
        {
            let mut world = test.fake.world();
            world.configures = [Err(fault(LOST))].into();
            world.closes = [Err(fault(LOST))].into();
        }
        test.disable().await.unwrap();
        let released = ["configure false 1500", "close", "start", "close"];
        assert_eq!(test.did()[..4], released);
        // not even that: still off, also after a restart
        let test = Test::running().await;
        {
            let mut world = test.fake.world();
            world.configures = [Err(fault(LOST))].into();
            world.closes = [Err(fault(LOST))].into();
            world.starts = [Err(retry("busy"))].into();
        }
        let text = format!("{LOST} Leftover fan override release failed: busy");
        refused(test.disable().await, &text);
        assert_eq!(test.saved()["enabled"], false);
    });
}

// ---- curves

#[test]
fn a_power_preset_brings_its_own_curve() {
    run(async {
        let test = Test::saved_as(json!({"enabled": true, "assign_tdp_presets": true}));
        test.use_preset(Some("silent"));
        test.start().await;
        test.wait(1.5).await;
        assert_eq!(test.did(), ["start", "configure true 1500"]);
        let save = json!(["silent", curve(1700), 0]);
        let state = test.call("fan_save_curve", save).await.unwrap();
        assert_eq!(state["active_curve"], "silent");
        assert_eq!(test.did(), ["configure true 1700"]);
        // followed while it runs
        test.use_preset(Some("custom")); // has no curve
        test.wait(0.6).await;
        assert_eq!(test.state().await["active_curve"], "global");
        test.use_preset(Some("silent"));
        test.wait(0.6).await;
        assert_eq!(test.state().await["active_curve"], "silent");
        test.use_preset(None); // TDP control is off
        test.wait(0.6).await;
        assert_eq!(test.state().await["active_curve"], "global");
        test.use_preset(Some("silent"));
        test.wait(0.6).await;
        test.did();
        // without the assignment it is the one curve for all
        let off = test.call("fan_save_assignment_mode", json!([false, 1]));
        assert_eq!(off.await.unwrap()["active_curve"], "global");
        assert_eq!(test.did(), ["configure true 1500"]);
    });
}

#[test]
fn an_assignment_that_does_not_arrive_turns_the_fan_off() {
    run(async {
        let test = Test::saved_as(json!({"enabled": true, "assign_tdp_presets": true}));
        test.use_preset(Some("silent"));
        test.start().await;
        test.wait(1.5).await;
        let save = json!(["silent", curve(1700), 0]);
        test.call("fan_save_curve", save).await.unwrap();
        test.did();
        test.fake.world().configures = [Err(fault("EC refused"))].into();
        let off = test.call("fan_save_assignment_mode", json!([false, 1]));
        refused(off.await, "EC refused");
        let state = test.state().await;
        assert_eq!(state["error"], "EC refused");
        assert_eq!(state["settings"]["enabled"], false);
        assert_eq!(state["settings"]["assign_tdp_presets"], false);
        assert_eq!(test.saved()["enabled"], false);
        assert_eq!(test.did()[..2], ["configure true 1500", "close"]);
        // the session proved its release: nobody looks at the fan again
        test.wait(60.0).await;
        assert!(test.did().is_empty());
    });
}

#[test]
fn the_panel_does_not_wait_for_a_release() {
    run(async {
        let test = Test::running().await;
        let (runs, started) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        test.fake.world().held = Some((runs, answers));
        let (off, state) = tokio::join!(test.disable(), async {
            while started.try_recv().is_err() {
                tokio::task::yield_now().await;
            }
            let state = test.state().await;
            answer.send(()).unwrap();
            state
        });
        off.unwrap();
        let text = "Fan control is changing; waiting for fresh readings.";
        assert_eq!(state["readings"]["error"], text);
        assert_eq!(state["ownership"]["blocked"], true);
    });
}

// ---- the end of the plugin

#[test]
fn a_stop_releases_beside_a_running_call() {
    run(async {
        let test = Test::running().await;
        let (runs, started) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        test.fake.world().held = Some((runs, answers));
        let save = test.call("fan_save_curve", json!(["global", curve(1800), 0]));
        let (_, ()) = tokio::join!(save, async {
            while started.try_recv().is_err() {
                tokio::task::yield_now().await;
            }
            test.did();
            test.fan.closing(); // returns at once
            assert_eq!(test.did(), ["withdraw"]);
            answer.send(()).unwrap();
        });
        test.unload().await;
        assert_eq!(test.did(), ["close"]);
        assert_eq!(test.saved()["enabled"], true);
        assert_eq!(test.saved()["global_curve"], curve(1800));
        refused(test.enable().await, "Fan Control is shutting down.");
        assert!(!test.did().contains(&"start".to_owned()));
    });
}

/// The session ends by the withdrawal; the monitor does not take it for a failed one.
#[test]
fn a_closing_plugin_leaves_its_session_alone() {
    run(async {
        let test = Test::running().await;
        test.fan.closing();
        test.wait(5.0).await;
        assert_eq!(test.did(), ["withdraw"]);
        test.unload().await;

        // nor does it begin another release: the next start of the plugin does
        let test = owing().await;
        test.fan.closing();
        test.wait(60.0).await;
        assert!(test.did().is_empty());
        test.unload().await;
    });
}

#[test]
fn a_start_into_a_stop_looks_at_nothing() {
    run(async {
        let test = Test::new();
        let op = test.op(Kind::Start);
        test.stops.borrow().iter().for_each(Stop::request);
        let _ = test.fan.start(op).await;
        assert!(test.did().is_empty());
    });
}

#[test]
fn a_stop_without_a_proof_is_quick_and_changes_no_choice() {
    run(async {
        let test = Test::running().await;
        test.fake.world().closes = [Err(fault(LOST))].into();
        assert_eq!(test.close().await.unwrap_err().message(), LOST);
        assert_eq!(test.did(), ["withdraw", "close"]); // the next start releases what is left
        assert_eq!(test.saved()["enabled"], true);
    });
}

/// As the core does it: the fan goes back first, then the module ends.
async fn module_off(test: &Test) {
    test.call(GIVE_BACK, json!([])).await.unwrap();
    test.unload().await;
    test.fan.withdraw(test.op(Kind::Cleanup)).await.unwrap();
}

#[test]
fn a_module_turned_on_again_goes_on_with_the_fan_as_it_was() {
    let starts = |did: Vec<String>| did.iter().filter(|what| *what == "start").count();
    run(async {
        let test = Test::running().await;
        let saved = test.call("fan_save_curve", json!(["global", curve(1800), 0]));
        let before = saved.await.unwrap()["settings"].clone();
        test.did();
        let given = test.call(GIVE_BACK, json!([])).await.unwrap();
        assert_eq!(given["settings"]["enabled"], false);
        // the panel would ignore an older one afterwards
        assert_eq!(given["settings"]["revision"], before["revision"]);
        assert_eq!(test.did()[..2], ["configure false 1800", "close"]);
        test.wait(60.0).await;
        assert_eq!(starts(test.did()), 0);
        test.unload().await;
        test.fan.withdraw(test.op(Kind::Cleanup)).await.unwrap();
        test.wait(60.0).await;
        assert_eq!(starts(test.did()), 0);
        assert_eq!(test.saved(), before);

        test.start().await;
        test.wait(1.5).await;
        assert!(
            test.did()
                .ends_with(&["start".into(), "configure true 1800".into()])
        );
        assert_eq!(test.state().await["settings"], before);

        // off by the user before that, it stays off
        test.disable().await.unwrap();
        module_off(&test).await;
        test.did();
        test.start().await;
        test.wait(60.0).await;
        assert_eq!(starts(test.did()), 0);
        assert_eq!(test.saved()["enabled"], false);
    });
}

#[test]
fn a_module_turned_on_again_leaves_a_fan_whose_off_could_not_be_saved_at_first() {
    run(async {
        let test = Test::running().await;
        test.fill_disk();
        test.disable().await.unwrap_err();
        let folder = test.env.settings.clone();
        std::fs::remove_file(&folder).unwrap();
        std::fs::rename(folder.with_extension("old"), &folder).unwrap();
        assert_eq!(test.saved()["enabled"], true);
        module_off(&test).await;
        assert_eq!(test.saved()["enabled"], false);
        test.did();
        test.start().await;
        test.wait(60.0).await;
        assert!(!test.did().contains(&"start".to_owned()));

        // nor one that could not be given back
        let test = Test::running().await;
        {
            let mut world = test.fake.world();
            world.configures = [Err(fault(LOST))].into();
            world.closes = [(); 9].map(|()| Err(fault(LOST))).into();
            world.starts = [Err(retry("busy"))].into();
        }
        test.kill();
        test.call(GIVE_BACK, json!([])).await.unwrap_err();
        assert_eq!(test.saved()["enabled"], false);
    });
}

#[test]
fn a_module_turned_on_again_leaves_a_fan_that_an_error_turned_off() {
    run(async {
        let test = Test::running().await;
        test.fake.world().ending = Some(
            json!({"kind": "closed", "active": false, "automatic": true,
                "error": "The sensor is gone.", "outcome": "fault", "reason": "The sensor is gone."}),
        );
        test.wait(2.0).await;
        assert_eq!(test.saved()["enabled"], false);
        module_off(&test).await;
        test.did();
        test.start().await;
        test.wait(60.0).await;
        assert!(!test.did().contains(&"start".to_owned()));
        assert_eq!(test.saved()["enabled"], false);
    });
}

/// Whatever failed, the fan is off then and must not stay at the old speed.
#[test]
fn a_refused_release_is_tried_a_few_more_times() {
    let released = "Firmware automatic restored by a release-only session.";
    let busy = |count| (0..count).map(|_| Err(fault("EC busy"))).collect();
    let starts = |did: Vec<String>| did.iter().filter(|what| *what == "start").count();
    run(async {
        // at the start of the plugin
        let test = Test::new();
        test.fake.world().seen = seen("unavailable", true, "Implausible EC fan telemetry.");
        test.start().await;
        assert_eq!(test.did(), ["look"], "no record of ours, no session");
        test.fake.world().unproven = true;
        test.fake.world().starts = busy(3);
        test.start().await;
        test.fake.world().unproven = false; // a new session removes that record
        test.wait(60.0).await;
        assert_eq!(starts(test.did()), 4);
        assert_eq!(test.state().await["error"], "");

        // when it was to be turned on
        let test = Test::new();
        test.start().await;
        test.fake.world().unproven = true;
        test.fake.world().starts = busy(1);
        test.enable().await.unwrap_err();
        test.fake.world().seen = seen("external_override", false, "");
        test.wait(60.0).await;
        assert_eq!(starts(test.did()), 2);
        let error = format!("EC busy {released}");
        assert_eq!(test.state().await["error"], error);
        assert_eq!(test.saved()["enabled"], false);

        // and never for ever, nor beside a fan that is on again
        let test = Test::saved_as(json!({"enabled": true}));
        test.fake.world().unproven = true;
        test.fake.world().seen = seen("external_override", false, "");
        test.fake.world().starts = busy(99);
        test.start().await;
        test.wait(3600.0).await;
        assert_eq!(starts(test.did()), 6);
        assert_eq!(test.state().await["error"], "EC busy");
        test.enable().await.unwrap_err();
        test.fake.world().starts.clear();
        test.enable().await.unwrap();
        test.did();
        test.wait(60.0).await;
        assert_eq!(starts(test.did()), 0);
        test.unload().await;
    });
}

/// A module whose first release the EC refused, and which goes on trying.
async fn owing() -> Test {
    let test = Test::new();
    test.fake.world().seen = seen("external_override", false, "");
    test.fake.world().unproven = true;
    test.fake.world().starts = [Err(fault("EC busy"))].into();
    test.start().await;
    test.fake.world().unproven = false; // the new session removed that record
    assert_eq!(test.did(), ["look", "start"]);
    let error = "Leftover fan override release failed: EC busy";
    assert_eq!(test.state().await["error"], error);
    test.did();
    test
}

/// It is written nothing while another program has the ports, and freed once that is gone.
#[test]
fn another_program_on_the_ports_does_not_end_the_tries() {
    run(async {
        let test = owing().await;
        test.fake.world().seen = seen("foreign_owner", true, "Another app");
        test.wait(1.5).await;
        assert_eq!(test.did(), ["look"]);
        assert_ne!(test.state().await["error"], "");
        test.fake.world().seen = seen("external_override", false, "");
        test.did();
        test.wait(60.0).await;
        assert_eq!(test.did(), ["look", "start", "close"]);
        assert_eq!(test.state().await["error"], "");

        // the firmware has it: nothing is left to do
        let test = owing().await;
        test.fake.world().seen = seen("firmware_auto", false, "");
        test.wait(60.0).await;
        assert_eq!(test.did(), ["look"]);
        assert_eq!(test.state().await["error"], "");
    });
}

#[test]
fn turning_the_fan_off_frees_it_when_no_session_did() {
    let starts = |did: Vec<String>| did.iter().filter(|what| *what == "start").count();
    run(async {
        for module_off in [false, true] {
            // before the first session, which would have freed it
            for refused in [0, 1] {
                let test = Test::saved_as(json!({"enabled": true}));
                test.fake.world().unproven = true;
                test.fake.world().seen = seen("external_override", false, "");
                test.start().await;
                test.fake.world().starts = (0..refused).map(|_| Err(fault("EC busy"))).collect();
                test.disable().await.unwrap();
                test.fake.world().unproven = false;
                assert_eq!(test.did()[..2], ["look", "start"]);
                let error = test.state().await["error"].clone();
                assert_eq!(error != "", refused > 0, "{error}");
                if module_off && refused > 0 {
                    // the core waits for this, and tries again after an error
                    test.fake.world().starts = [Err(fault("EC busy"))].into();
                    let off = test.fan.withdraw(test.op(Kind::Cleanup)).await;
                    assert_eq!(off.unwrap_err().message(), "EC busy");
                    test.fake.world().starts.clear();
                    test.did();
                    test.fan.withdraw(test.op(Kind::Cleanup)).await.unwrap();
                    assert_eq!(starts(test.did()), 1);
                    continue;
                }
                test.did();
                test.wait(60.0).await;
                assert_eq!(starts(test.did()), refused);
                assert_eq!(test.state().await["error"], "");
            }
        }

        // while the tries go on
        let test = owing().await;
        test.fake.world().starts = [Err(fault("EC busy"))].into();
        test.disable().await.unwrap();
        assert_eq!(starts(test.did()), 1);
        test.wait(60.0).await;
        assert_eq!(starts(test.did()), 1);
        assert_eq!(test.state().await["error"], "");
    });
}

#[test]
fn a_failed_change_does_not_forget_a_release_that_is_owed() {
    let starts = |did: Vec<String>| did.iter().filter(|what| *what == "start").count();
    run(async {
        // taken over during the tries
        let test = owing().await;
        test.fake.world().starts = [Err(fault("EC busy"))].into();
        let taken = test.call("fan_set_enabled", json!([true, true])).await;
        refused(taken, "EC busy");
        assert_eq!(starts(test.did()), 1);
        test.wait(60.0).await;
        assert_eq!(starts(test.did()), 1);
        assert_eq!(test.saved()["enabled"], false);
        // and with a session that works nothing is owed any more
        test.enable().await.unwrap();
        test.disable().await.unwrap();
        test.did();
        test.wait(60.0).await;
        assert!(test.did().is_empty());

        // an assignment that did not arrive, and nobody is left who could prove the release
        let test = Test::saved_as(json!({"enabled": true, "assign_tdp_presets": true}));
        test.use_preset(Some("silent"));
        test.start().await;
        test.wait(1.5).await;
        let save = json!(["silent", curve(1700), 0]);
        test.call("fan_save_curve", save).await.unwrap();
        test.fake.world().unproven = true;
        test.fake.world().seen = seen("external_override", false, "");
        test.fake.world().configures = [Err(fault(LOST))].into();
        test.fake.world().closes = [Err(fault(LOST))].into();
        let off = test.call("fan_save_assignment_mode", json!([false, 1]));
        refused(off.await, LOST);
        test.did();
        test.wait(60.0).await;
        assert_eq!(test.did(), ["look", "start", "close"]);
        assert_eq!(test.saved()["enabled"], false);
    });
}

/// The step that gives the fan back is done after a panic too, and nothing stays half done until a restart.
#[test]
fn a_bug_in_any_step_leaves_the_fan_with_the_firmware_and_usable() {
    run(async {
        for (on, step) in [
            (true, "look"),
            (true, "start"),
            (true, "configure"),
            (false, "configure"),
            (false, "close"),
        ] {
            let test = match on {
                true => {
                    let test = Test::saved_as(json!({}));
                    test.start().await;
                    test
                }
                false => Test::running().await,
            };
            test.did();
            test.fake.world().broken = Some(step);
            let _ = test
                .call("fan_set_enabled", json!([on]))
                .await
                .map_err(|e| assert_eq!(e.name(), PANIC, "{on} {step}"));
            assert!(test.fake.world().broken.is_none(), "{on} {step}: never");
            test.wait(60.0).await;
            let did = test.did();
            // a session that did not get ready ends with its connection
            if !["look", "start"].contains(&step) {
                let last = did.iter().rfind(|what| *what != "look");
                assert_eq!(last.unwrap(), "close", "{on} {step}: {did:?}");
            }
            let state = test.state().await;
            assert_eq!(state["settings"]["enabled"], false, "{on} {step}: {state}");
            assert_eq!(test.saved()["enabled"], false, "{on} {step}");
            let state = test.enable().await.unwrap();
            assert_eq!(state["ownership"]["state"], "companion", "{on} {step}");
            assert_eq!(state["error"], "", "{on} {step}");
            test.unload().await;
        }
    });
}

/// Nothing is left to give the fan back once the plugin is removed.
#[test]
fn an_uninstall_frees_what_two_killed_processes_left() {
    run(async {
        for (state, did) in [
            ("external_override", &["look", "start", "close"][..]),
            ("firmware_auto", &["look"]),
        ] {
            let test = Test::running().await;
            test.unload().await;
            test.did();
            test.fake.world().seen = seen(state, false, "");
            let end = test.op(Kind::Cleanup);
            test.fan.uninstall(end).await.unwrap();
            assert_eq!(test.did(), did);
            assert_eq!(test.saved()["enabled"], true);
        }
    });
}

// ---- the rest

#[test]
fn hidden_only_where_it_is_surely_another_machine() {
    let scratch = Scratch::go2();
    assert!(applicable(&scratch.root()));
    for (product, shown) in [
        ("83N1", true),
        ("83N6", true),
        ("83L3", true),
        ("83E1", false),
        ("83Q2", false),
    ] {
        scratch.write("sys/class/dmi/id/product_name", product);
        assert_eq!(applicable(&scratch.root()), shown, "{product}");
    }
    let device = Device::detect(&scratch.root());
    run(async {
        let env = env(&scratch);
        let fan = Fan::new(&env);
        assert!(!fan.applicable(&env, &device).await.unwrap());
    });
    std::fs::remove_file(scratch.0.join("sys/class/dmi/id/product_name")).unwrap();
    assert!(!applicable(&scratch.root()));
    // unreadable is not absent
    std::fs::create_dir(scratch.0.join("sys/class/dmi/id/product_name")).unwrap();
    assert!(applicable(&scratch.root()));
}

#[test]
fn only_texts_for_the_user_are_shown() {
    run(async {
        for (error, shown) in [
            (fault("a"), true),
            (pause("b"), true),
            (retry("c"), true),
            (Error::new(dk::INVALID, "d"), true),
            (Error::new(TIMED_OUT, "e"), false),
            (Error::os(Some(5), "/dev/port"), false),
        ] {
            let test = Test::new();
            test.start().await;
            test.fake.world().starts = [Err(error.clone())].into();
            let ours = test.enable().await.unwrap_err();
            assert_eq!(ours.is_refusal(), shown, "{error:?}");
        }
    });
}
