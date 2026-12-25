// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod games;
mod held;
mod macros;
mod random;
mod target;

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use serde_json::{Value, json};

use super::macros::{Macro, MacroPlayer, Macros};
use super::profile::{
    ACTION_LABELS, Action, BUTTONS, GameButtons, PROFILE_NAME, RemapState, action_events,
    build_profile, events_for_block, join_profile, mapping_blocks, previous_actions,
    profile_matches, profile_name, render_mapping, restore_confirmed, source_for_block,
    valid_profile,
};
use super::{RealHw, Remap, RemapHw, remap_err};
use crate::controller::Controller;
use crate::core::root::Root;
use crate::core::testing::{Scratch, env, op, run, vectors};
use crate::core::work::{Kind, Op};
use crate::core::{Env, Module, Name};
use crate::diag::shown;
use crate::inputplumber::Pad;

const BASELINE_YAML: &str = "\
version: 1
kind: DeviceProfile
name: Legion Go 2 Default
mapping:
- name: Desktop
  source_event:
    gamepad:
      button: Keyboard
  target_events:
  - gamepad:
      button: Guide
  - gamepad:
      button: North
- name: Page
  source_event:
    gamepad:
      button: QuickAccess2
  target_events:
  - gamepad:
      button: Screenshot
- name: Other
  source_event:
    gamepad:
      button: East
  target_events:
  - gamepad:
      button: East
";

struct FakeState {
    profile: String,
    tree: String,
    name: String,
    caps: Vec<String>,
    stopping: bool,
    load_calls: usize,
    fail_bus: Option<String>,
    /// Only the device does not answer.
    fail_device: Option<String>,
    /// How often the device was asked for its name, and the bus for its devices.
    names: usize,
    trees: usize,
    /// InputPlumber's process.
    pid: u32,
    /// InputPlumber takes a profile and keeps its own.
    stubborn: bool,
    /// It writes a name in its own way.
    requotes: bool,
    /// A mapped button stays pressed.
    held: bool,
    /// How many profiles had been loaded at each wait for the buttons.
    waits: Vec<usize>,
    /// The longest of these waits since the last look here.
    longest: Duration,
    pad: Pad,
    /// Each kind of pad that was asked for, and how many profiles had been loaded by then.
    sets: Vec<(String, usize)>,
    /// What becomes of the pad when another kind than Steam Deck is asked for; `None`: that kind.
    turns: Option<Pad>,
    /// How many more looks at the pad see the old one, and what a change made of it meanwhile.
    late: usize,
    coming: Option<Pad>,
    /// InputPlumber answers a change of the pad with this error.
    fail_set: Option<String>,
    /// It answers neither such a change nor what is asked about the pad from then on.
    mute: bool,
    /// How many kinds had been asked for each time udev read its rules again, and whether it refuses.
    reloads: Vec<usize>,
    fail_reload: bool,
    /// How often the pad was asked for, and the error of its answer.
    pad_reads: usize,
    fail_pad: Option<String>,
    fps: bool,
    /// What the player of macros was told, and how many profiles had been loaded by then.
    played: Vec<(String, usize)>,
    /// It ended by itself, or cannot be set.
    player_ended: bool,
    fail_player: bool,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            profile: BASELINE_YAML.to_owned(),
            tree: "/org/shadowblip/InputPlumber/CompositeDevice0\n".to_owned(),
            name: "Lenovo Legion Go 2".to_owned(),
            caps: vec![
                "Gamepad:Button:Keyboard".to_owned(),
                "Gamepad:Button:QuickAccess2".to_owned(),
            ],
            stopping: false,
            load_calls: 0,
            fail_bus: None,
            fail_device: None,
            names: 0,
            trees: 0,
            pid: 0,
            stubborn: false,
            requotes: false,
            held: false,
            waits: Vec::new(),
            longest: Duration::ZERO,
            pad: Pad::Kind("deck-uhid".to_owned()),
            sets: Vec::new(),
            turns: None,
            late: 0,
            coming: None,
            fail_set: None,
            mute: false,
            reloads: Vec::new(),
            fail_reload: false,
            pad_reads: 0,
            fail_pad: None,
            fps: false,
            played: Vec::new(),
            player_ended: false,
            fail_player: false,
        }
    }
}

struct FakeHw {
    state: Arc<Mutex<FakeState>>,
}

impl FakeHw {
    fn new() -> (Arc<Self>, Arc<Mutex<FakeState>>) {
        let state = Arc::new(Mutex::new(FakeState::default()));
        (
            Arc::new(Self {
                state: state.clone(),
            }),
            state,
        )
    }
}

impl RemapHw for FakeHw {
    fn busctl_text(&self, args: &[&str], _timeout: Duration) -> Result<String, Error> {
        let mut s = self.state.lock().unwrap();
        s.trees += usize::from(args.first() == Some(&"tree"));
        if let Some(err) = &s.fail_bus {
            return Err(remap_err(err.clone()));
        }
        match args.first().copied() {
            Some("tree") => Ok(s.tree.clone()),
            Some("call") if args.get(4) == Some(&"LoadProfileFromYaml") => {
                if !s.stubborn {
                    s.profile = args[6].to_owned();
                }
                if s.requotes {
                    s.profile = s
                        .profile
                        .replace("- name: Desktop\n", "- name: 'Desktop'\n");
                }
                s.load_calls += 1;
                Ok(String::new())
            }
            Some("call") if args.get(4) == Some(&"SetTargetDevices") => {
                assert_eq!(args[5..7], ["as", "3"]);
                assert_eq!(args[8..], ["keyboard", "mouse"]);
                let (kind, loaded) = (args[7].to_owned(), s.load_calls);
                s.sets.push((kind.clone(), loaded));
                if s.mute {
                    s.fail_pad = Some(STALLED.to_owned());
                    return Err(remap_err(STALLED));
                }
                if let Some(error) = &s.fail_set {
                    return Err(remap_err(error.clone()));
                }
                let turns = s.turns.clone().filter(|_| kind != "deck-uhid");
                // a dead one makes InputPlumber refuse every change, which it does not tell
                if s.pad != Pad::Dead {
                    let pad = turns.unwrap_or(Pad::Kind(kind));
                    match s.late {
                        0 => s.pad = pad,
                        _ => s.coming = Some(pad),
                    }
                }
                Ok(String::new())
            }
            _ => Err(remap_err(format!("unexpected busctl_text: {args:?}"))),
        }
    }

    fn busctl_json(&self, args: &[&str]) -> Result<Value, Error> {
        let mut s = self.state.lock().unwrap();
        s.names += usize::from(args.get(4) == Some(&"Name"));
        let property = args.first() == Some(&"get-property");
        let device = s.fail_device.as_ref().filter(|_| property);
        if let Some(err) = s.fail_bus.as_ref().or(device) {
            return Err(remap_err(err.clone()));
        }
        match args.first().copied() {
            Some("get-property") => match args.get(4).copied() {
                Some("Name") => Ok(json!(s.name)),
                Some("Capabilities") => Ok(json!(s.caps)),
                Some("TargetDevices") => {
                    s.pad_reads += 1;
                    if s.late > 0 {
                        s.late -= 1;
                    } else if let Some(pad) = s.coming.take() {
                        s.pad = pad;
                    }
                    if let Some(error) = &s.fail_pad {
                        return Err(remap_err(error.clone()));
                    }
                    let mut paths = vec![KEYBOARD];
                    paths.extend((s.pad != Pad::None).then_some(GAMEPAD));
                    Ok(json!(paths))
                }
                Some("DeviceType") => match &s.pad {
                    Pad::Kind(kind) => Ok(json!(kind)),
                    _ => Err(remap_err(format!("Unknown object '{}'", args[2]))),
                },
                _ => Err(remap_err("unknown property")),
            },
            Some("call") if args.get(4) == Some(&"GetProfileYaml") => Ok(json!([s.profile])),
            Some("call") if args.get(4) == Some(&"GetNameOwner") => Ok(json!([":1.7"])),
            Some("call") if args.get(4) == Some(&"GetConnectionUnixProcessID") => {
                Ok(json!([s.pid]))
            }
            _ => Err(remap_err(format!("unexpected busctl_json: {args:?}"))),
        }
    }

    fn reload_udev(&self) -> Result<(), Error> {
        let mut s = self.state.lock().unwrap();
        let sets = s.sets.len();
        s.reloads.push(sets);
        match s.fail_reload {
            true => Err(remap_err("refused")),
            false => Ok(()),
        }
    }

    fn system_stopping(&self) -> bool {
        self.state.lock().unwrap().stopping
    }

    fn wait_released(&self, _root: &Root, limit: Duration) -> bool {
        let mut s = self.state.lock().unwrap();
        let loaded = s.load_calls;
        s.waits.push(loaded);
        s.longest = s.longest.max(limit);
        !s.held
    }

    fn fps_mode(&self, _op: &Op) -> bool {
        self.state.lock().unwrap().fps
    }

    fn player(&self, _env: &Env) -> Result<Box<dyn MacroPlayer>, Error> {
        let player = FakePlayer(self.state.clone());
        player.note("made".to_owned());
        Ok(Box::new(player))
    }
}

struct FakePlayer(Arc<Mutex<FakeState>>);

impl FakePlayer {
    fn note(&self, what: String) {
        let mut state = self.0.lock().unwrap();
        let loaded = state.load_calls;
        state.played.push((what, loaded));
    }
}

impl MacroPlayer for FakePlayer {
    fn set(&mut self, game: &str, macros: &Macros) -> Result<(), Error> {
        let keys =
            |(button, keys): (&&str, &Macro)| format!(" {button}={}", keys.to_json()["keys"]);
        self.note(format!(
            "{game}:{}",
            macros.iter().map(keys).collect::<String>()
        ));
        let mut state = self.0.lock().unwrap();
        state.player_ended = state.fail_player;
        match state.fail_player {
            true => Err(remap_err("no player")),
            false => Ok(()),
        }
    }

    fn works(&self) -> bool {
        !self.0.lock().unwrap().player_ended
    }
}

impl Drop for FakePlayer {
    fn drop(&mut self) {
        self.note("gone".to_owned());
    }
}

/// An action of the panel's list.
fn named(name: &str) -> Action {
    Action::Named(name.to_owned())
}

const KEYBOARD: &str = "/org/shadowblip/InputPlumber/devices/target/keyboard0";
const GAMEPAD: &str = "/org/shadowblip/InputPlumber/devices/target/gamepad0";
const ABSENT: &str = "Failed to introspect object / of service org.shadowblip.InputPlumber: The name is not activatable";
const STALLED: &str = "InputPlumber did not respond: command timed out";

struct Rig {
    scratch: Scratch,
    env: Env,
    module: Rc<Remap>,
    /// The module of the kind of pad; it runs only in the tests that start it.
    controller: Rc<Controller>,
    state: Arc<Mutex<FakeState>>,
}

impl Rig {
    fn new() -> Self {
        Self::over(Scratch::go2(), FakeHw::new())
    }

    fn over(scratch: Scratch, hw: (Arc<FakeHw>, Arc<Mutex<FakeState>>)) -> Self {
        Self::offering(|_| true, scratch, hw)
    }

    fn offering(
        offered: fn(&str) -> bool,
        scratch: Scratch,
        (hw, state): (Arc<FakeHw>, Arc<Mutex<FakeState>>),
    ) -> Self {
        let env = env(&scratch);
        let module = Rc::new(Remap::with_hw(hw, offered));
        module.worker().lock().is_go2 = true;
        let controller = Rc::new(Controller::new(&env, module.pad_type()));
        Self {
            scratch,
            env,
            module,
            controller,
            state,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap()
    }

    fn op(&self) -> Op {
        op(&self.env, Name::Remap, Kind::Work).0
    }

    async fn start(&self) {
        self.module.start(self.op()).await.unwrap();
    }

    /// The plugin stops.
    async fn unload(&self) {
        self.module.closing();
        let (op, _) = op(&self.env, Name::Remap, Kind::Cleanup);
        self.module.unload(op).await.unwrap();
    }

    async fn call(&self, rpc: &'static str, args: Vec<Value>) -> Value {
        self.module.call(self.op(), rpc, args).await.unwrap()
    }

    async fn enable(&self, on: bool) -> Value {
        self.call("remap_set_enabled", vec![json!(on)]).await
    }

    async fn set(&self, button: &str, action: &str) -> Value {
        self.call("remap_set_action", vec![json!(button), json!(action)])
            .await
    }

    async fn status(&self) -> Value {
        self.call("remap_get_status", vec![]).await
    }

    fn profile(&self) -> String {
        self.state().profile.clone()
    }

    fn down(&self, error: Option<&str>) {
        self.state().fail_bus = error.map(str::to_owned);
    }

    fn file(&self) -> Value {
        let text = self.scratch.read("settings/remap_settings.json");
        serde_json::from_str(&text).unwrap()
    }

    fn saved(&self) -> Value {
        self.file()["state"].clone()
    }

    /// The plugin starts again over the same files and the same InputPlumber.
    fn again(self) -> Self {
        let Self { scratch, state, .. } = self;
        let hw = Arc::new(FakeHw {
            state: state.clone(),
        });
        Self::over(scratch, (hw, state))
    }

    /// Let this much time pass for the watch.
    async fn seconds(&self, seconds: u64) {
        for _ in 0..seconds {
            tokio::time::sleep(Duration::from_secs(1)).await;
            for name in [Name::Remap, Name::Controller] {
                self.env.shared.drain(name).await;
            }
            tokio::task::yield_now().await;
        }
    }
}

#[test]
fn the_buttons_change_and_the_original_profile_comes_back() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        let reply = rig.enable(true).await;
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["state"]["active"], true);
        assert_eq!(profile_name(&rig.profile()), PROFILE_NAME);
        let reply = rig.set("desktop", "show_desktop").await;
        assert_eq!(reply["ok"], true);
        assert!(rig.profile().contains("KeyLeftMeta"));
        assert!(
            rig.profile().contains("button: East"),
            "another mapping stays"
        );
        let actions = reply["state"]["actions"].as_array().unwrap();
        assert_eq!(actions.len(), ACTION_LABELS.len());
        for (shown, (id, label)) in actions.iter().zip(ACTION_LABELS) {
            assert_eq!(shown, &json!({"id": id, "label": label}));
        }
        assert_eq!(rig.call("remap_get_status", vec![]).await, reply["state"]);
        let before = (rig.saved(), rig.profile());
        for (button, action) in [("up", "escape"), ("page", "jump"), ("m2", "jump")] {
            let bad = rig.set(button, action).await;
            assert_eq!(bad["ok"], false);
            assert_eq!(bad["error"], "Unsupported button or action.");
            assert_eq!(bad["state"]["supported"], true);
        }
        let bad = rig.call("remap_set_enabled", vec![json!("x")]).await;
        assert_eq!(bad["error"], "invalid remapper setting");
        assert_eq!((rig.saved(), rig.profile()), before);
        let reply = rig.call("remap_restore_defaults", vec![]).await;
        assert_eq!(reply["state"]["desktop_action"], "default");
        assert!(!rig.profile().contains("KeyLeftMeta"));
        let off = rig.enable(false).await;
        assert_eq!(off["ok"], true);
        assert_eq!(off["state"]["enabled"], false);
        assert_eq!(rig.profile(), BASELINE_YAML);
        rig.unload().await;
    });
}

#[test]
fn a_stop_gives_the_original_profile_back_and_the_next_start_takes_it_again() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.set("page", "f12").await;
        rig.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
        assert_eq!(rig.saved()["enabled"], true);
        let rig = rig.again();
        rig.start().await;
        assert!(rig.profile().contains("KeyF12"));
        rig.enable(false).await;
        assert_eq!(rig.profile(), BASELINE_YAML);
        rig.unload().await;
    });
}

#[test]
fn a_profile_with_any_name_or_without_mappings_comes_back_as_it_was() {
    run(async {
        let empty = "version: 1\nkind: DeviceProfile\nname: Empty\nmapping: []\n".to_owned();
        let names = [
            "name: |\n  User\n  Profile\n",
            "name: >-\n  User\n  Profile\n",
            "name: \"User\n  Profile\"\n",
        ];
        let named = |name| BASELINE_YAML.replace("name: Legion Go 2 Default\n", name);
        for original in names.map(named).into_iter().chain([empty]) {
            let rig = Rig::new();
            rig.state().profile = original.clone();
            rig.start().await;
            assert_eq!(rig.enable(true).await["ok"], true);
            rig.set("desktop", "escape").await;
            assert!(!rig.profile().contains("  User\n"));
            assert!(rig.profile().contains("KeyEsc"));
            rig.enable(false).await;
            assert_eq!(rig.profile(), original);
            rig.unload().await;
        }
    });
}

#[test]
fn a_mapping_changed_by_hand_stays() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.set("desktop", "f1").await;
        let ours = rig.profile();
        rig.state().profile = ours.replace("KeyF1", "KeyF5");
        assert_eq!(rig.enable(false).await["ok"], true);
        assert!(rig.profile().contains("KeyF5"));
        assert!(rig.profile().contains("- name: Page\n"));
        rig.unload().await;
    });
}

#[test]
fn turning_off_without_inputplumber_works_unless_it_only_stalls() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.down(Some(STALLED));
        let reply = rig.enable(false).await;
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"], STALLED);
        assert_eq!(rig.saved()["enabled"], true);
        assert!(rig.saved()["baseline_profile"].is_string());
        rig.down(Some(ABSENT));
        assert_eq!(rig.enable(false).await["ok"], true);
        assert_eq!(rig.saved()["enabled"], false);
        assert!(rig.saved()["baseline_profile"].is_null());
        // it returns with its own profile, which the watch leaves alone
        rig.down(None);
        rig.state().profile = BASELINE_YAML.to_owned();
        rig.seconds(120).await;
        assert_eq!(rig.profile(), BASELINE_YAML);
        rig.unload().await;
    });
}

#[test]
fn the_module_turned_off_gives_the_buttons_back_and_on_again_takes_them() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        assert_eq!(rig.module.resume(rig.op()).await.unwrap()["enabled"], false);
        rig.enable(true).await;
        rig.set("page", "f12").await;
        let saved = rig.module.resume(rig.op()).await.unwrap();
        assert_eq!(saved["enabled"], true);

        rig.down(Some(STALLED));
        let refused = rig.module.withdraw(rig.op()).await.unwrap_err();
        assert_eq!(refused.message(), STALLED);
        rig.down(None);
        rig.module.withdraw(rig.op()).await.unwrap();
        assert_eq!(rig.profile(), BASELINE_YAML);

        rig.down(Some(STALLED));
        assert!(rig.module.restore(rig.op(), saved.clone()).await.is_err());
        rig.down(None);
        rig.module.restore(rig.op(), saved).await.unwrap();
        assert!(rig.profile().contains("KeyF12"));
        rig.enable(false).await;
        rig.unload().await;
    });
}

#[test]
fn turning_off_needs_the_profile_confirmed_not_the_same_bytes() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.state().stubborn = true;
        let reply = rig.enable(false).await;
        let text = "InputPlumber did not restore the original profile.";
        assert_eq!(reply["error"], text);
        assert_eq!(rig.saved()["enabled"], true);
        {
            let mut state = rig.state();
            (state.stubborn, state.requotes) = (false, true);
        }
        assert_eq!(rig.enable(false).await["ok"], true);
        assert!(rig.profile().contains("- name: 'Desktop'\n"));
        rig.unload().await;
    });
}

/// Until the new mapping is confirmed, the one before it is still known as ours.
#[test]
fn a_change_that_failed_can_still_be_undone() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.set("desktop", "f1").await;
        rig.state().stubborn = true;
        let reply = rig.set("desktop", "f2").await;
        let text = "InputPlumber did not confirm the requested mappings.";
        assert_eq!(reply["error"], text);
        assert_eq!(rig.saved()["previous_actions"]["desktop"], "f1");
        assert!(rig.profile().contains("KeyF1"));
        rig.state().stubborn = false;
        assert_eq!(rig.enable(false).await["ok"], true);
        assert_eq!(rig.profile(), BASELINE_YAML);
        rig.unload().await;
    });
}

#[test]
fn two_mappings_of_one_button_are_refused() {
    run(async {
        let rig = Rig::new();
        let (header, blocks) = mapping_blocks(BASELINE_YAML).unwrap();
        let twice = format!("{header}{}{}", blocks[0], blocks[0]);
        rig.state().profile = twice.clone();
        rig.start().await;
        assert_eq!(rig.enable(true).await["ok"], false);
        assert_eq!(rig.profile(), twice);
        rig.unload().await;
    });
}

#[test]
fn lost_settings_fail_the_start_and_turning_off() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.unload().await;
        let saved = rig.scratch.read("settings/remap_settings.json");
        let file = "settings/remap_settings.json";
        for copy in std::fs::read_dir(&rig.env.settings).unwrap() {
            std::fs::write(copy.unwrap().path(), "{\"state\":").unwrap();
        }
        let rig = rig.again();
        let error = rig.module.start(rig.op()).await.unwrap_err();
        let text = "Saved button ownership could not be recovered.";
        assert!(error.message().starts_with(text), "{error:?}");
        assert!(rig.module.monitor.borrow().is_none());
        assert_eq!(rig.enable(false).await["ok"], false);
        assert_eq!(rig.profile(), BASELINE_YAML);
        rig.scratch.write(file, &saved);
        rig.start().await;
        assert_eq!(profile_name(&rig.profile()), PROFILE_NAME);
        rig.unload().await;
    });
}

#[test]
fn another_number_of_the_device_is_found_but_no_other_device() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.state().tree = "/org/shadowblip/InputPlumber/CompositeDevice3\n".into();
        rig.module.worker().lock().device_path.clear();
        assert_eq!(rig.set("page", "f3").await["ok"], true);
        let path = rig.module.worker().lock().device_path.clone();
        assert!(path.ends_with("CompositeDevice3"));
        rig.state().name = "Lenovo Legion Go".into();
        let reply = rig.set("page", "f4").await;
        let text = "InputPlumber is not managing a compatible Go 2 controller.";
        assert_eq!(reply["error"], text);
        rig.state().name = "Lenovo Legion Go 2".into();
        rig.state().caps.pop();
        assert_eq!(rig.set("page", "f4").await["error"], text);
        rig.state().caps = ["Guide", "North"]
            .map(|button| format!("Gamepad:Button:{button}"))
            .into();
        assert_eq!(rig.set("page", "f4").await["error"], text);
        assert!(!rig.profile().contains("KeyF4"));
        rig.unload().await;
    });
}

/// A device that only stalls is still there: taken for a missing one, its buttons would never be given back.
#[test]
fn a_device_that_stalls_is_not_a_missing_one() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        let found = || {
            let error = rig.module.worker().find_device().unwrap_err();
            error.message().to_owned()
        };
        rig.state().fail_device = Some(STALLED.into());
        rig.state().names = 0;
        assert_eq!(found(), STALLED);
        assert_eq!(rig.state().names, 1, "each question may take seconds");
        let reply = rig.enable(false).await;
        assert_eq!(reply["error"], STALLED);
        assert_eq!(rig.saved()["enabled"], true);

        rig.state().fail_device = Some(ABSENT.into());
        let path = "/org/shadowblip/InputPlumber/CompositeDevice0";
        for known in [path, ""] {
            rig.module.worker().lock().device_path = known.into();
            let text = "InputPlumber is not managing a compatible Go 2 controller.";
            assert_eq!(found(), text, "{known}");
        }
        rig.state().fail_device = None;
        assert_eq!(rig.enable(false).await["ok"], true);
        assert_eq!(rig.profile(), BASELINE_YAML);
        rig.unload().await;
    });
}

#[test]
fn a_profile_that_replaced_ours_is_the_one_that_comes_back() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        let other = BASELINE_YAML
            .replace("Legion Go 2 Default", "Steam")
            .replace("button: Screenshot", "button: QuickAccess");
        rig.state().profile = other.clone();
        assert_eq!(rig.set("page", "f3").await["ok"], true);
        assert!(rig.profile().contains("KeyF3"));
        rig.enable(false).await;
        assert_eq!(rig.profile(), other);
        rig.unload().await;
    });
}

/// With what busctl answers without a bus.
#[test]
fn the_bus_is_asked_through_busctl() {
    let long = Duration::from_secs(20);
    let text = |answer: Result<String, Error>| answer.map_err(|e| e.message().to_owned());
    let version = RealHw.busctl_text(&["--version"], long);
    let wanted = crate::inputplumber::run_busctl(&["--version"], long);
    assert_eq!(text(version), text(wanted));
    // no D-Bus answer is an error, never an empty value
    let wanted = crate::inputplumber::json_value(&["--version"]).unwrap_err();
    let answer = RealHw.busctl_json(&["--version"]).unwrap_err();
    assert_eq!(answer.message(), wanted.message());
}

#[test]
fn a_running_system_is_not_shutting_down() {
    assert!(!RealHw.system_stopping());
}

/// Else no change of the buttons and no other kind of pad would ever be let through.
#[test]
fn without_a_controller_no_button_is_pressed_and_the_fps_switch_is_not_on() {
    let rig = Rig::new();
    assert!(RealHw.wait_released(&rig.env.root, Duration::ZERO));
    assert!(!RealHw.fps_mode(&rig.op()));
}

/// Only then may they be replaced when the buttons are given back.
#[test]
fn mappings_are_ours_only_in_our_profile_until_it_is_given_back() {
    let on = RemapState {
        enabled: true,
        baseline_profile: Some(BASELINE_YAML.into()),
        ..RemapState::default()
    };
    let waits = RemapState {
        enabled: false,
        ..on.clone()
    };
    let off = RemapState::default();
    let ours = build_profile(BASELINE_YAML, &on).unwrap();
    let defaults =
        BTreeMap::from(["desktop", "page", "m1", "m2"].map(|b| (b, "default".to_owned())));
    for (profile, state, wanted) in [
        (ours.as_str(), &on, defaults.clone()),
        (&ours, &waits, defaults),
        (BASELINE_YAML, &on, BTreeMap::new()),
        (&ours, &off, BTreeMap::new()),
    ] {
        assert_eq!(
            previous_actions(profile, state).unwrap(),
            wanted,
            "{state:?}"
        );
    }
}

#[test]
fn a_stop_during_the_shutdown_of_the_system_is_no_failure() {
    run(async {
        for (stopping, event) in [(true, "restore"), (false, "restore_failed")] {
            let rig = Rig::new();
            rig.start().await;
            rig.enable(true).await;
            rig.down(Some("Failed to connect to bus"));
            rig.state().stopping = stopping;
            rig.unload().await;
            assert!(rig.env.diag.find(event).is_some(), "{event}");
        }
    });
}

#[test]
fn the_watch_repairs_fast_after_an_event_and_slowly_otherwise() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.set("page", "f12").await;
        let lose = || rig.state().profile = BASELINE_YAML.to_owned();
        let ours = || profile_name(&rig.profile()) == PROFILE_NAME;
        lose();
        rig.seconds(6).await;
        assert!(ours(), "just started");
        rig.seconds(40).await;
        lose();
        rig.seconds(10).await;
        assert!(!ours());
        rig.seconds(60).await;
        assert!(ours());
        // a pad that came back resets InputPlumber
        lose();
        rig.module.controller_event();
        rig.seconds(1).await;
        assert!(ours());
        assert!(rig.profile().contains("KeyF12"));
        lose();
        rig.seconds(6).await;
        assert!(ours(), "within the first 30 s");
        rig.seconds(40).await;
        lose();
        rig.module.resumed();
        rig.seconds(1).await;
        assert!(ours(), "told of a wake");
        rig.seconds(40).await;
        lose();
        rig.module.virtual_pad();
        rig.seconds(1).await;
        assert!(ours(), "a new virtual pad, with the Controller module off");
        rig.seconds(40).await;
        lose();
        rig.env.clock.sleep_until(Some(Duration::from_secs(900)));
        rig.seconds(6).await;
        assert!(ours(), "after a wake");
        rig.unload().await;
    });
}

#[test]
fn a_new_process_of_inputplumber_gets_the_buttons_at_once() {
    run(async {
        let rig = Rig::new();
        let stat = "42 (inputplumber) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0\n";
        rig.scratch.write("proc/42/stat", stat);
        rig.state().pid = 42;
        rig.start().await;
        rig.enable(true).await;
        rig.seconds(40).await;
        rig.state().profile = BASELINE_YAML.to_owned();
        std::fs::remove_dir_all(rig.scratch.0.join("proc/42")).unwrap();
        rig.seconds(6).await;
        assert_eq!(profile_name(&rig.profile()), PROFILE_NAME);
        rig.unload().await;
    });
}

/// 5, 10, 20, 40 and then 60 s after each failure.
#[test]
fn an_inputplumber_that_stays_away_is_asked_less_and_less_often() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.seconds(40).await;
        rig.down(Some(ABSENT));
        rig.module.controller_event();
        rig.state().trees = 0;
        rig.seconds(300).await;
        let asked = rig.state().trees;
        assert!((7..=9).contains(&asked), "{asked}");
        rig.down(None);
        rig.state().profile = BASELINE_YAML.to_owned();
        rig.seconds(65).await;
        assert_eq!(profile_name(&rig.profile()), PROFILE_NAME);
        rig.unload().await;
    });
}

#[test]
fn the_buttons_come_back_after_controller_maintenance() {
    run(async {
        let rig = Rig::new();
        let module = rig.module.clone();
        let core = crate::inputplumber::tests::core_of(&rig.env, Name::Remap, module);
        core.start().await;
        rig.enable(true).await;
        rig.set("page", "f12").await;
        for pause in [1, 300] {
            let maintenance = core.maintenance().await.unwrap();
            rig.state().profile = BASELINE_YAML.to_owned();
            rig.seconds(pause).await;
            assert_eq!(rig.profile(), BASELINE_YAML, "nothing is written meanwhile");
            drop(maintenance);
            rig.seconds(6).await;
            assert!(rig.profile().contains("KeyF12"));
        }
        assert!(rig.env.diag.find("monitor_failed").is_none());
        core.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
    });
}

/// The watch is woken while it may write nothing; what woke it still counts afterwards.
#[test]
fn a_pad_that_came_back_during_maintenance_gets_its_buttons_after_it() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.seconds(40).await;
        assert!(rig.env.shared.pause());
        rig.module.controller_event();
        rig.state().profile = BASELINE_YAML.to_owned();
        rig.seconds(6).await;
        assert_eq!(rig.profile(), BASELINE_YAML);
        rig.env.shared.resume();
        rig.seconds(6).await;
        assert_eq!(profile_name(&rig.profile()), PROFILE_NAME);
        rig.unload().await;
    });
}

#[test]
fn what_is_not_understood_is_refused() {
    assert!(valid_profile(BASELINE_YAML));
    assert!(!valid_profile(&format!("{BASELINE_YAML}\0")));
    for (button, action) in [("desktop", "jump"), ("up", "escape")] {
        assert!(action_events(button, action).is_err(), "{button} {action}");
    }
    let mapping = render_mapping("desktop", "disabled").unwrap();
    for event in [
        "  - mouse:\n",
        "  - mouse:\n      button:\n",
        "  - gamepad:\n      button: Left Bumper\n",
    ] {
        assert_eq!(events_for_block(&format!("{mapping}{event}")), None);
    }
    let with = |events| mapping.replace("target_events:", events);
    assert_eq!(events_for_block(&with("target_events: []")), Some(vec![]));
    assert_eq!(events_for_block(&with("target_events: x")), None);
    let spaced = format!("{mapping}\n  - keyboard: KeyEsc\n");
    let escape = ("keyboard".to_owned(), "KeyEsc".to_owned());
    assert_eq!(events_for_block(&spaced), Some(vec![escape]));
    let readable = |previous: Value| {
        let saved = json!({"enabled": true, "baseline_profile": BASELINE_YAML, "previous_actions": previous});
        RemapState::sanitize(&saved, &Value::Null).is_ok()
    };
    assert!(readable(json!({"desktop": "escape", "page": null})));
    assert!(!readable(json!({"desktop": "jump", "page": null})));
    assert!(!readable(json!({"desktop": "escape"})));
    assert!(!readable(
        json!({"desktop": "escape", "page": null, "up": null})
    ));
}

#[test]
fn a_profile_left_without_mappings_says_so() {
    for (header, whole) in [
        ("mapping:\n", "mapping: []\n"),
        ("mapping: \t\r\n", "mapping: []\r\n"),
    ] {
        assert_eq!(join_profile(header.into(), &[]).unwrap(), whole);
    }
}

#[test]
fn a_restored_profile_needs_every_mapping() {
    let (header, blocks) = mapping_blocks(BASELINE_YAML).unwrap();
    let without_last = format!("{header}{}{}", blocks[0], blocks[1]);
    let changed = BASELINE_YAML.replace("button: Screenshot", "button: QuickAccess");
    for restored in [without_last, changed] {
        assert!(!restore_confirmed(&restored, BASELINE_YAML), "{restored}");
    }
}

#[test]
fn profiles_are_read_and_built_as_in_2_5_0() {
    let answer = |result: Result<Value, Error>| match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({ "error": error.message() }),
    };
    for case in vectors("remap_profiles") {
        let profile = case["profile"].as_str().unwrap();
        assert_eq!(json!(valid_profile(profile)), case["valid"], "{profile}");
        assert_eq!(json!(profile_name(profile)), case["name"], "{profile}");
        let blocks = mapping_blocks(profile);
        if let Ok((_, blocks)) = &blocks {
            let sources: Vec<_> = blocks.iter().map(|b| source_for_block(b)).collect();
            assert_eq!(json!(sources), case["sources"], "{profile}");
            let events: Vec<_> = blocks.iter().map(|b| events_for_block(b)).collect();
            assert_eq!(json!(events), case["events"], "{profile}");
        }
        let blocks = blocks.map(|blocks| json!(blocks));
        assert_eq!(answer(blocks), case["blocks"], "{profile}");
        for built in case["built"].as_array().unwrap() {
            let state = RemapState {
                enabled: true,
                actions: ["desktop", "page"]
                    .into_iter()
                    .zip(built["actions"].as_array().unwrap())
                    .map(|(button, action)| (button, named(action.as_str().unwrap())))
                    .collect(),
                baseline_profile: Some(profile.into()),
                ..RemapState::default()
            };
            let result = build_profile(profile, &state);
            if let Ok(text) = &result {
                assert_eq!(json!(profile_matches(text, &state)), built["matches"]);
            }
            let result = result.map(|text| json!(text));
            assert_eq!(answer(result), built["built"], "{profile}");
        }
    }
}

#[test]
fn every_action_is_the_one_of_2_5_0() {
    let new = ["tab", "middle_click", "macro"];
    let actions = vectors("remap_actions");
    assert_eq!(actions.len(), 2 * (ACTION_LABELS.len() - new.len()));
    for case in actions {
        let (button, action) = (&case["button"], case["action"].as_str().unwrap());
        let mapping = render_mapping(button.as_str().unwrap(), action).unwrap();
        assert_eq!(json!(mapping), case["mapping"]);
        assert_eq!(json!(events_for_block(&mapping)), case["events"]);
        let label = ACTION_LABELS.iter().find(|(id, _)| *id == action);
        assert_eq!(json!(label.unwrap().1), case["label"]);
    }
}

#[test]
fn tab_and_the_middle_mouse_button_are_actions() {
    for (action, target) in [
        ("tab", "  - keyboard: KeyTab\n"),
        ("middle_click", "  - mouse:\n      button: Middle\n"),
    ] {
        let mapping = render_mapping("page", action).unwrap();
        assert!(
            mapping.ends_with(&format!("  target_events:\n{target}")),
            "{mapping}"
        );
    }
}

/// The mappings of M1 and M2 in the profile.
fn extra_blocks(profile: &str) -> Vec<String> {
    let mut blocks = mapping_blocks(profile).unwrap().1;
    blocks.retain(|b| b.contains("StickTouch"));
    blocks
}

const FOREIGN_M1: &str = "- name: Mine\n  source_event:\n    gamepad:\n      button: LeftStickTouch\n  target_events:\n  - keyboard: KeyA\n";

#[test]
fn m1_and_m2_get_their_own_action_and_default_leaves_no_mapping() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        let on = rig.enable(true).await;
        assert_eq!(on["state"]["m1_action"], "default");
        assert!(extra_blocks(&rig.profile()).is_empty());
        rig.set("m1", "tab").await;
        let reply = rig.set("m2", "f5").await;
        assert_eq!(reply["state"]["active"], true);
        assert_eq!(reply["state"]["m1_action"], "tab");
        assert_eq!(reply["state"]["m2_action"], "f5");
        assert_eq!(reply["state"]["page_action"], "default");
        let both = ["m1", "m2"].map(|b| render_mapping(b, if b == "m1" { "tab" } else { "f5" }));
        assert_eq!(extra_blocks(&rig.profile()), both.map(Result::unwrap));

        rig.set("m1", "default").await;
        assert_eq!(
            extra_blocks(&rig.profile()),
            [render_mapping("m2", "f5").unwrap()]
        );
        rig.call("remap_restore_defaults", vec![]).await;
        assert!(extra_blocks(&rig.profile()).is_empty());
        rig.set("m1", "f6").await;
        rig.enable(false).await;
        assert_eq!(rig.profile(), BASELINE_YAML);
        rig.unload().await;
    });
}

#[test]
fn a_lost_mapping_of_m1_alone_is_repaired() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.set("m1", "f1").await;
        let ours = rig.profile();
        for lost in [
            ours.replace("KeyF1", "KeyF5"),
            ours.replace(&extra_blocks(&ours)[0], ""),
        ] {
            assert_ne!(lost, ours);
            rig.state().profile = lost;
            assert_eq!(rig.call("remap_get_status", vec![]).await["drift"], true);
            rig.module.controller_event();
            rig.seconds(1).await;
            assert_eq!(rig.profile(), ours);
        }
        rig.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
    });
}

/// Two mappings of M1 made by someone else say nothing about Desktop and Page, and stay until M1 has an action.
#[test]
fn foreign_mappings_of_m1_do_not_stop_the_other_buttons() {
    run(async {
        let rig = Rig::new();
        let twice = format!(
            "{BASELINE_YAML}{FOREIGN_M1}{}",
            FOREIGN_M1.replace("KeyA", "KeyB")
        );
        rig.state().profile = twice.clone();
        rig.start().await;
        assert_eq!(rig.enable(true).await["state"]["active"], true);
        assert_eq!(rig.set("page", "f12").await["ok"], true);
        assert_eq!(extra_blocks(&rig.profile()), extra_blocks(&twice));
        rig.set("m1", "f1").await;
        assert_eq!(
            extra_blocks(&rig.profile()),
            [render_mapping("m1", "f1").unwrap()]
        );
        rig.set("m1", "default").await;
        assert_eq!(extra_blocks(&rig.profile()), extra_blocks(&twice));
        // one that appeared in our profile stays too
        let more = rig.profile() + &FOREIGN_M1.replace("Left", "Right");
        rig.state().profile = more.clone();
        rig.module.controller_event();
        rig.seconds(1).await;
        assert_eq!(rig.profile(), more);
        rig.state().profile = more.replace(&FOREIGN_M1.replace("Left", "Right"), "");
        rig.set("m1", "f1").await;
        rig.enable(false).await;
        assert_eq!(rig.profile(), twice);
        rig.unload().await;
    });
}

/// What 3.0.0 saved, with nothing changed before and with a change of both its buttons.
#[test]
fn settings_of_3_0_0_are_read() {
    run(async {
        for previous in [
            Value::Null,
            json!({"desktop": null, "page": null}),
            json!({"desktop": "f1", "page": "default"}),
        ] {
            let rig = Rig::new();
            let state = json!({"enabled": true, "desktop_action": "f2", "page_action": "steam",
                "baseline_profile": BASELINE_YAML, "previous_actions": previous});
            let file = json!({"state": state}).to_string();
            rig.scratch.write("settings/remap_settings.json", &file);
            rig.start().await;
            let status = rig.call("remap_get_status", vec![]).await;
            let shown = [
                "active",
                "desktop_action",
                "page_action",
                "m1_action",
                "m2_action",
            ];
            let wanted = [
                json!(true),
                json!("f2"),
                json!("steam"),
                json!("default"),
                json!("default"),
            ];
            assert_eq!(shown.map(|key| status[key].clone()), wanted);
            rig.unload().await;
            assert_eq!(rig.profile(), BASELINE_YAML);
        }
    });
}

/// 3.0.0 refuses `previous_actions` with other than its two buttons, and keeps `extras` as it is.
#[test]
fn the_settings_stay_readable_for_3_0_0_and_come_back_from_it() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.set("m1", "f1").await;
        rig.state().stubborn = true;
        assert_eq!(rig.set("m1", "f2").await["ok"], false);
        let mut file = rig.file();
        let state = file["state"].as_object().unwrap();
        let mut keys = Vec::from_iter(state.keys());
        keys.sort();
        let of_3_0_0 = [
            "baseline_profile",
            "desktop_action",
            "enabled",
            "page_action",
            "previous_actions",
        ];
        assert_eq!(keys, of_3_0_0);
        let previous = json!({"desktop": "default", "page": "default"});
        assert_eq!(state["previous_actions"], previous);
        assert_eq!(
            file["extras"],
            json!({"buttons": {"m1": "f2"}, "games": {}, "previous": {"m1": "f1", "m2": "default"}})
        );

        // 3.0.0 confirmed its own buttons and changed one; what it left of a change of M1 is only one more of ours
        rig.state().stubborn = false;
        file["state"]["previous_actions"] = Value::Null;
        file["state"]["page_action"] = json!("f9");
        let path = "settings/remap_settings.json";
        rig.scratch.write(path, &file.to_string());
        let rig = rig.again();
        rig.start().await;
        assert!(rig.profile().contains("KeyF9"));
        assert_eq!(
            extra_blocks(&rig.profile()),
            [render_mapping("m1", "f2").unwrap()]
        );
        assert_eq!(
            rig.file()["extras"],
            json!({"buttons": {"m1": "f2"}, "games": {}, "previous": {}})
        );
        rig.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
    });
}

/// 3.0.0 refuses all of `state` for an action in `previous_actions` that it does not know.
#[test]
fn an_unfinished_change_from_a_new_action_is_readable_for_3_0_0_and_is_finished() {
    run(async {
        for (button, action) in [("desktop", "tab"), ("page", "middle_click")] {
            let rig = Rig::new();
            rig.start().await;
            rig.enable(true).await;
            rig.set(button, action).await;
            rig.state().stubborn = true;
            assert_eq!(rig.set(button, "f2").await["ok"], false);
            let mut previous = json!({"desktop": "default", "page": "default"});
            previous[button] = Value::Null;
            assert_eq!(rig.saved()["previous_actions"], previous);
            let extras = &rig.file()["extras"];
            assert_eq!(extras["previous"][button], action);
            // the mapping is still known as ours after a restart
            let read = RemapState::sanitize(&rig.saved(), extras).unwrap();
            assert_eq!(
                previous_actions(&rig.profile(), &read).unwrap()[button],
                action
            );
            rig.state().stubborn = false;
            let rig = rig.again();
            rig.start().await;
            let status = rig.call("remap_get_status", vec![]).await;
            assert_eq!(status["active"], true);
            assert_eq!(status[format!("{button}_action")], "f2");
            assert_eq!(rig.saved()["previous_actions"], Value::Null);
            assert_eq!(rig.file()["extras"]["previous"], json!({}));
            rig.unload().await;
            assert_eq!(rig.profile(), BASELINE_YAML);
        }
    });
}

/// Also after a stop in the middle of the change back to Default.
#[test]
fn an_unfinished_change_of_m1_to_default_is_finished() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.set("m1", "f1").await;
        rig.state().stubborn = true;
        assert_eq!(rig.set("m1", "default").await["ok"], false);
        rig.state().stubborn = false;
        let rig = rig.again();
        rig.start().await;
        assert!(extra_blocks(&rig.profile()).is_empty());
        rig.unload().await;
    });
}

#[test]
fn a_bad_entry_in_extras_is_left_out_alone() {
    run(async {
        let read = |extras: Value| RemapState::sanitize(&json!({}), &extras).unwrap().actions;
        let m2 = BTreeMap::from([("m2", named("f3"))]);
        for bad in [
            json!("jump"),
            json!(7),
            json!({"keys": ["KeyA"]}),
            Value::Null,
        ] {
            let extras = json!({"buttons": {"m1": bad, "m2": "f3", "up": "f1", "page": "f1"}, "previous": bad});
            assert_eq!(read(extras), m2, "{bad}");
            assert!(read(bad).is_empty());
        }
        // an entry of a later version stays in the file
        let rig = Rig::new();
        let file = json!({"extras": {"later": [1], "buttons": 5}}).to_string();
        rig.scratch.write("settings/remap_settings.json", &file);
        rig.start().await;
        rig.enable(true).await;
        assert_eq!(rig.set("m2", "f3").await["ok"], true);
        let extras = json!({"later": [1], "buttons": {"m2": "f3"}, "games": {}, "previous": {}});
        assert_eq!(rig.file()["extras"], extras);
        rig.unload().await;
    });
}
