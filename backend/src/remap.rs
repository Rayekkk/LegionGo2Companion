// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Mapping of the Desktop, Page, M1 and M2 buttons through InputPlumber. The kind of its virtual pad (`target.rs`)
//! belongs to the Controller module, but shares the file, the lock and the order of the work with the buttons: a profile
//! may bring its own kind of pad.
//!
//! `remap_settings.json` has two keys. `state` is as 3.0.0 wrote it, with the choices for Desktop and Page: 3.0.0
//! refuses one with more buttons, and keeps a key it does not know. `extras` has the rest: `buttons` (the action of
//! M1 and M2, absent for Default, and a macro of any button: an object with its keys, `default` in `state`), `games`
//! (by app id: `active`, and all four `buttons` of that game), `previous` (theirs before a change that is not confirmed
//! yet, and one of Desktop or Page that 3.0.0 does not know), `controller` (the chosen kind of virtual pad, absent for
//! Steam Deck) and `target_applied` (the kind we set, until it is given back).

mod macros;
mod profile;
mod target;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use dk::rpc::{fail, ok};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::core::active_app::{DEFAULT_APP, app_id_or_none, reported, scan_after};
use crate::core::clock::ResumeWatch;
use crate::core::device::{Console, Device};
use crate::core::root::Root;
use crate::core::store::Store;
use crate::core::work::{Monitor, Op};
use crate::core::{Env, Fut, Module};
use crate::diag::{Key, shown};
use crate::inputplumber::{self, INTERFACE, ProcessWatch, SERVICE};
use macros::{MacroPlayer, keys_json};
use profile::{
    Action, BUTTONS, MACRO, PROFILE_NAME, RemapState, actions_json, build_profile, button_id,
    expected_blocks, join_profile, mapping_blocks, mapping_matches, owned_actions,
    previous_actions, profile_matches, profile_name, remap_err, replace_name, restore_confirmed,
    source_button, source_for_block, valid_profile,
};
pub use target::PadType;

const SYSTEMCTL: &str = "/usr/bin/systemctl";
const EXPECTED_NAME: &str = "Lenovo Legion Go 2";
const REQUIRED_CAPABILITIES: [&str; 2] = ["Gamepad:Button:Keyboard", "Gamepad:Button:QuickAccess2"];
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const RESUME_CHECK: Duration = Duration::from_secs(5);
const SETTLE_WINDOW: Duration = Duration::from_secs(30);
/// How long a new profile waits for a pressed button; a stop has 4 s for all of its work.
const RELEASE_LIMIT: Duration = Duration::from_secs(2);
/// While a change waits for the release: how often the button is looked at, and for how long.
const HELD_CHECK: Duration = Duration::from_secs(1);
const HELD_LOOK: Duration = Duration::from_millis(250);
const BUSCTL_DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const BUSCTL_LOAD_TIMEOUT: Duration = Duration::from_secs(8);

const GAME_CHANGED: &str = "The running game changed. Check the buttons and try again.";

const RELEASE: &str = "Release the Desktop, Page, M1 and M2 buttons to finish the change.";
const RELEASE_FIRST: &str = "Release the Desktop, Page, M1 and M2 buttons, then try again.";

const ABSENT_PATTERNS: [&str; 5] = [
    "not activatable",
    "not provided by any .service files",
    "Unknown object",
    "Failed to connect to bus",
    "not managing a compatible Go 2 controller",
];

fn is_absent(msg: &str) -> bool {
    ABSENT_PATTERNS.iter().any(|p| msg.contains(p))
}

trait RemapHw: Send + Sync {
    fn busctl_text(&self, args: &[&str], timeout: Duration) -> Result<String, Error>;
    fn busctl_json(&self, args: &[&str]) -> Result<Value, Error>;
    /// Make udev read its rules again.
    fn reload_udev(&self) -> Result<(), Error>;
    fn system_stopping(&self) -> bool;
    /// Wait until the mapped buttons are released, at most `limit`; false when one is still pressed.
    fn wait_released(&self, root: &Root, limit: Duration) -> bool;
    /// Whether the switch on the right controller surely stands on FPS.
    fn fps_mode(&self, op: &Op) -> bool;
    /// What types the macros; nothing is made before its first `set`.
    fn player(&self, env: &Env) -> Result<Box<dyn MacroPlayer>, Error>;
}

struct RealHw;

impl RemapHw for RealHw {
    fn busctl_text(&self, args: &[&str], timeout: Duration) -> Result<String, Error> {
        inputplumber::run_busctl(args, timeout)
    }

    fn busctl_json(&self, args: &[&str]) -> Result<Value, Error> {
        inputplumber::json_value(args)
    }

    fn reload_udev(&self) -> Result<(), Error> {
        inputplumber::reload_udev()
    }

    fn system_stopping(&self) -> bool {
        match inputplumber::run_cmd(SYSTEMCTL, &["is-system-running"], Duration::from_secs(2)) {
            Ok(out) => out.stdout.trim() == "stopping",
            Err(_) => false,
        }
    }

    fn wait_released(&self, root: &Root, limit: Duration) -> bool {
        crate::controller::wait_released(root, Console::Go2, limit)
    }

    fn fps_mode(&self, op: &Op) -> bool {
        crate::controller::fps_mode(op, Console::Go2)
    }

    #[cfg(target_os = "linux")]
    fn player(&self, env: &Env) -> Result<Box<dyn MacroPlayer>, Error> {
        Ok(Box::new(macros::Player::new(env)))
    }

    #[cfg(not(target_os = "linux"))]
    fn player(&self, _env: &Env) -> Result<Box<dyn MacroPlayer>, Error> {
        Err(remap_err("Macros are only supported on Linux."))
    }
}

struct Inner {
    store: Option<Store>,
    is_go2: bool,
    /// Whether the buttons are held, while the Remap module runs, and the kind of pad, while the Controller module does.
    mapping: bool,
    pad: bool,
    device_path: String,
    last_error: String,
    /// A pressed button holds the saved change back; the watch applies it after the release.
    waiting: bool,
    /// The plugin stops: the original profile comes back even with a button pressed.
    closing: bool,
    service_watch: ProcessWatch,
    /// The running game as the panel reported it, "" for none, and when.
    app: String,
    app_at: Option<Duration>,
    /// The game the buttons were last set for; `None` while no game has its own and there is no macro, which a change
    /// of the game ends.
    set_for: Option<String>,
    /// Only while a macro is in effect.
    player: Option<Box<dyn MacroPlayer>>,
    trial: Option<target::Trial>,
    /// The kind of ours before a change whose result could not be read: it may still be there.
    unsure: Option<&'static str>,
    /// A kind of pad could not be set: not again before the next choice, wake or controller event.
    refused: bool,
    /// The pad died: no other kind than Steam Deck before the next choice or wake.
    died: bool,
    target_error: String,
}

impl Inner {
    fn new() -> Self {
        Self {
            store: None,
            is_go2: false,
            mapping: false,
            pad: false,
            device_path: String::new(),
            last_error: String::new(),
            waiting: false,
            closing: false,
            service_watch: ProcessWatch::default(),
            app: String::new(),
            app_at: None,
            set_for: None,
            player: None,
            trial: None,
            unsure: None,
            refused: false,
            died: false,
            target_error: String::new(),
        }
    }
}

/// The keys of `extras` in the file, also those of a later version.
fn saved_extras(store: &Store) -> Result<Map<String, Value>, Error> {
    Ok(match store.get("extras")? {
        Some(Value::Object(saved)) => saved,
        _ => Map::new(),
    })
}

/// What wakes a watch.
#[derive(Default)]
struct Wake {
    notify: Notify,
    /// After a wake or a controller event, not only something to look at.
    fresh: AtomicBool,
}

impl Wake {
    fn fresh(&self) {
        self.fresh.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }
}

#[derive(Clone)]
struct Worker {
    inner: Arc<Mutex<Inner>>,
    op_lock: Arc<Mutex<()>>,
    hw: Arc<dyn RemapHw>,
    /// Of the watch of the buttons, and of the one that stands in for it while Button mapping is off.
    wake: Arc<Wake>,
    pad_wake: Arc<Wake>,
    /// Whether a kind of virtual pad may be chosen.
    offered: fn(&str) -> bool,
}

impl Worker {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open_store(&self, env: &Env) -> Result<Store, Error> {
        let mut g = self.lock();
        let reopen = g.store.as_ref().is_none_or(|s| s.lost().is_some());
        if reopen {
            g.store = Some(Store::open(&env.diag, &env.settings, "remap_settings"));
        }
        let store = g.store.as_ref().unwrap().clone();
        if let Some(err) = store.lost() {
            return Err(remap_err(format!(
                "Saved button ownership could not be recovered. {err}"
            )));
        }
        Ok(store)
    }

    fn load_state(&self, env: &Env) -> Result<RemapState, Error> {
        let store = self.open_store(env)?;
        let raw = store
            .get("state")?
            .unwrap_or_else(|| RemapState::default().to_json());
        let mut state = RemapState::sanitize(&raw, &store.get("extras")?.unwrap_or_default())?;
        state.game = self.running_game(env);
        Ok(state)
    }

    /// "" for none. Blocking when the panel does not say.
    fn running_game(&self, env: &Env) -> String {
        let (app, at) = {
            let inner = self.lock();
            (inner.app.clone(), inner.app_at)
        };
        reported(&app, at, env.clock.now()).unwrap_or_else(|| scan_after(&env.root, &app))
    }

    /// What the panel says; whether the buttons may have to change.
    fn report_game(&self, env: &Env, app: String) -> bool {
        let mut inner = self.lock();
        inner.app_at = Some(env.clock.now());
        // also when it is the one they were set for: a change to the game in between may be running
        let set_for = inner.set_for.as_ref();
        let news = set_for.is_some_and(|set_for| *set_for != app || inner.app != app);
        inner.app = app;
        news
    }

    /// Whether another game runs than the one the buttons were set for.
    fn game_changed(&self, env: &Env) -> bool {
        let set_for = self.lock().set_for.clone();
        set_for.is_some_and(|set_for| set_for != self.running_game(env))
    }

    fn save_state(&self, env: &Env, state: &RemapState) -> Result<(), Error> {
        let ours = state.extras_json();
        let sanitized = RemapState::sanitize(&state.to_json(), &Value::Object(ours.clone()))?;
        let store = self.open_store(env)?;
        let mut extras = saved_extras(&store)?;
        extras.extend(ours);
        store.set("state", sanitized.to_json())?;
        store.set("extras", extras)?;
        store.commit()?;
        Ok(())
    }

    fn get_property(&self, path: &str, name: &str) -> Result<Value, Error> {
        self.hw
            .busctl_json(&["get-property", SERVICE, path, INTERFACE, name])
    }

    fn compatible_name(&self, path: &str) -> Result<Option<String>, Error> {
        let name = self.get_property(path, "Name")?;
        if name.as_str() != Some(EXPECTED_NAME) {
            return Ok(None);
        }
        let caps = self.get_property(path, "Capabilities")?;
        let Some(arr) = caps.as_array() else {
            return Ok(None);
        };
        let has_all = REQUIRED_CAPABILITIES
            .iter()
            .all(|req| arr.iter().any(|v| v.as_str() == Some(*req)));
        if has_all {
            Ok(Some(EXPECTED_NAME.to_owned()))
        } else {
            Ok(None)
        }
    }

    fn find_device(&self) -> Result<(String, String), Error> {
        if !self.lock().is_go2 {
            return Err(remap_err(
                "Button remapping is limited to the Lenovo Legion Go 2.",
            ));
        }

        let cached = self.lock().device_path.clone();
        let mut failure: Option<Error> = None;
        let mut stalled = String::new();

        if !cached.is_empty() {
            match self.compatible_name(&cached) {
                Ok(Some(name)) => return Ok((cached, name)),
                Ok(None) => {}
                Err(exc) => {
                    if !is_absent(&shown(&exc)) {
                        failure = Some(exc);
                        stalled = cached;
                    }
                }
            }
            self.lock().device_path.clear();
        }

        let tree = self.hw.busctl_text(
            &["tree", SERVICE, "--list", "--no-pager"],
            BUSCTL_DEFAULT_TIMEOUT,
        )?;
        let mut candidates: Vec<String> = tree
            .lines()
            .map(str::trim)
            .filter(|l| inputplumber::is_composite_device_path(l))
            .map(str::to_owned)
            .collect();
        candidates.sort();
        candidates.dedup();

        for path in candidates {
            if path == stalled {
                continue;
            }
            match self.compatible_name(&path) {
                Ok(Some(name)) => {
                    self.lock().device_path = path.clone();
                    return Ok((path, name));
                }
                Ok(None) => {}
                Err(exc) => {
                    if !is_absent(&shown(&exc)) {
                        failure = Some(exc);
                    }
                }
            }
        }
        Err(failure.unwrap_or_else(|| {
            remap_err("InputPlumber is not managing a compatible Go 2 controller.")
        }))
    }

    fn device_reachable(&self) -> bool {
        match self.find_device() {
            Ok(_) => true,
            Err(exc) => !is_absent(&shown(&exc)),
        }
    }

    fn get_profile(&self, path: &str) -> Result<String, Error> {
        let value = self
            .hw
            .busctl_json(&["call", SERVICE, path, INTERFACE, "GetProfileYaml"])?;
        let Some(arr) = value.as_array() else {
            return Err(remap_err(
                "The active InputPlumber profile is invalid or unsupported.",
            ));
        };
        if arr.len() != 1 {
            return Err(remap_err(
                "The active InputPlumber profile is invalid or unsupported.",
            ));
        }
        let Some(yaml) = arr[0].as_str() else {
            return Err(remap_err(
                "The active InputPlumber profile is invalid or unsupported.",
            ));
        };
        if !valid_profile(yaml) {
            return Err(remap_err(
                "The active InputPlumber profile is invalid or unsupported.",
            ));
        }
        Ok(yaml.to_owned())
    }

    /// The profile as InputPlumber has it then. `None`: not loaded, as a mapped button is pressed; with `force` it is
    /// loaded all the same after the wait.
    fn load_profile(
        &self,
        env: &Env,
        path: &str,
        profile: &str,
        force: bool,
    ) -> Result<Option<String>, Error> {
        if !valid_profile(profile) {
            return Err(remap_err(
                "Refusing to load an invalid InputPlumber profile.",
            ));
        }
        // InputPlumber never releases the key of a button whose mapping changes while it is pressed
        let limit = match self.lock().waiting && !force {
            true => HELD_LOOK,
            false => RELEASE_LIMIT,
        };
        if !self.hw.wait_released(&env.root, limit) {
            let event = env.diag.event("remap", "button_held");
            if !force {
                event.with(Key::Outcome, "deferred").repeat().log();
                return Ok(None);
            }
            event.warning().with(Key::Outcome, "forced").log();
        }
        self.hw.busctl_text(
            &[
                "call",
                SERVICE,
                path,
                INTERFACE,
                "LoadProfileFromYaml",
                "s",
                profile,
            ],
            BUSCTL_LOAD_TIMEOUT,
        )?;
        self.get_profile(path).map(Some)
    }

    fn capture_service(&self, env: &Env) {
        let hw = self.hw.clone();
        let watch = self.lock().service_watch.clone();
        watch.capture(&env.root, |args| hw.busctl_json(args), None);
    }

    /// False: a pressed button holds the profile back.
    fn apply_state(
        &self,
        env: &Env,
        state: &RemapState,
        adopt_external: bool,
    ) -> Result<bool, Error> {
        let own = state.games.values().any(|own| own.active) || !state.macros().is_empty();
        self.lock().set_for = own.then(|| state.game.clone());
        let (path, _) = self.find_device()?;
        let current = self.get_profile(&path)?;
        let mut working = state.clone();
        if adopt_external && profile_name(&current) != PROFILE_NAME {
            working.baseline_profile = Some(current.clone());
            self.save_state(env, &working)?;
        }
        if !working
            .baseline_profile
            .as_deref()
            .is_some_and(valid_profile)
        {
            return Err(remap_err(
                "The original InputPlumber profile is unavailable.",
            ));
        }
        // before the profile: the first press already counts. While the old one waits, its macro buttons type the new
        // macro of that button or nothing
        self.set_player(env, &working)?;
        if profile_matches(&current, &working) {
            if working.previous_actions.is_some() {
                working.previous_actions = None;
                self.save_state(env, &working)?;
            }
            return Ok(true);
        }
        let desired = build_profile(&current, &working)?;
        let Some(applied) = self.load_profile(env, &path, &desired, false)? else {
            return Ok(false);
        };
        if !profile_matches(&applied, &working) {
            return Err(remap_err(
                "InputPlumber did not confirm the requested mappings.",
            ));
        }
        if working.previous_actions.is_some() {
            working.previous_actions = None;
            self.save_state(env, &working)?;
        }
        Ok(true)
    }

    fn set_player(&self, env: &Env, state: &RemapState) -> Result<(), Error> {
        let macros = state.macros();
        let player = self.lock().player.take();
        if macros.is_empty() {
            // dropping it waits for its thread, and `inner` is not held meanwhile
            drop(player);
            return Ok(());
        }
        let mut player = match player {
            Some(player) => player,
            None => self.hw.player(env)?,
        };
        let set = player.set(&state.game, &macros);
        self.lock().player = Some(player);
        set
    }

    /// Before the profile is given back: no key is typed or stays pressed after it.
    fn stop_player(&self) {
        let player = self.lock().player.take();
        drop(player);
    }

    /// Nothing of ours is left in the profile after it. False: a pressed button holds that back.
    fn restore_if_owned_locked(&self, env: &Env, state: &RemapState) -> Result<bool, Error> {
        let Some(baseline) = state.baseline_profile.as_deref() else {
            return Ok(true);
        };
        if !valid_profile(baseline) {
            return Ok(true);
        }
        let (path, _) = self.find_device()?;
        let current = self.get_profile(&path)?;
        if profile_name(&current) != PROFILE_NAME {
            return Ok(true);
        }
        let (header, blocks) = mapping_blocks(&current)?;
        let (base_header, base_blocks) = mapping_blocks(baseline)?;
        let mut originals: HashMap<&'static str, Vec<String>> = HashMap::new();
        for block in base_blocks {
            if let Some(button) = source_for_block(&block).and_then(source_button) {
                originals.entry(button).or_default().push(block);
            }
        }
        let mut output = Vec::new();
        for block in blocks {
            let mut owned = None;
            if let Some(button) = source_for_block(&block).and_then(source_button) {
                for action in owned_actions(state, button) {
                    let ours = expected_blocks(state, button, action)?;
                    if ours.iter().any(|ours| mapping_matches(&block, ours)) {
                        owned = Some(button);
                        break;
                    }
                }
            }
            match owned {
                // all of them in the place of the first
                Some(button) => output.extend(originals.remove(button).unwrap_or_default()),
                None => output.push(block),
            }
        }
        let header = replace_name(&header, &base_header)?;
        let desired = join_profile(header, &output)?;
        if desired == current {
            return Ok(true);
        }
        let force = self.lock().closing;
        let Some(restored) = self.load_profile(env, &path, &desired, force)? else {
            return Ok(false);
        };
        if !restore_confirmed(&restored, &desired) {
            return Err(remap_err(
                "InputPlumber did not restore the original profile.",
            ));
        }
        Ok(true)
    }

    fn restore_current_if_owned(&self, env: &Env) -> Result<(), Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.stop_player();
        let state = self.load_state(env)?;
        let done = self.restore_if_owned_locked(env, &state)?;
        self.lock().waiting = !done;
        Ok(())
    }

    /// Give the profile back and save `off`. False: a pressed button holds that back, and `off` is saved with what the
    /// watch needs to finish it.
    fn turn_off(&self, env: &Env, before: &RemapState, mut off: RemapState) -> Result<bool, Error> {
        self.stop_player();
        let done = match self.restore_if_owned_locked(env, before) {
            Err(exc) if self.device_reachable() => return Err(exc),
            restored => restored.unwrap_or(true),
        };
        if done {
            off.baseline_profile = None;
            off.previous_actions = None;
        } else {
            let (path, _) = self.find_device()?;
            off.previous_actions = Some(previous_actions(&self.get_profile(&path)?, before)?);
        }
        if done || off != *before {
            self.save_state(env, &off)?;
        }
        Ok(done)
    }

    /// After a change or a check without an error.
    fn settled(&self, env: &Env, enabled: bool, done: bool) {
        if enabled {
            self.capture_service(env);
        }
        let mut inner = self.lock();
        if !enabled {
            inner.service_watch.clear();
            inner.set_for = None;
        }
        inner.last_error.clear();
        inner.waiting = !done;
    }

    /// The buttons are no longer held, whether or not they could be given back; the kind of pad goes on by itself.
    fn give_back(&self, env: &Env) -> Result<(), Error> {
        let given = self.restore_current_if_owned(env);
        self.lock().mapping = false;
        self.pad_wake.notify.notify_one();
        given
    }

    /// `give_back` at a stop, and what is logged when that fails: nothing answers any more while the system stops.
    async fn restore_at_unload(
        &self,
        op: &Op,
        module: &'static str,
        give_back: fn(&Self, &Env) -> Result<(), Error>,
    ) {
        let w = self.clone();
        let restore = move |op: &Op| match give_back(&w, &op.env) {
            Err(_) if w.hw.system_stopping() => Ok(false),
            given => given.map(|()| true),
        };
        match op.blocking_virtual(restore).await {
            Ok(true) => {}
            Ok(false) => op
                .env
                .diag
                .event(module, "restore")
                .with(Key::Outcome, "deferred")
                .with(Key::Reason, "system_stopping")
                .with(Key::Stage, "unload")
                .with(Key::Pending, true)
                .log(),
            Err(exc) => op
                .env
                .diag
                .event(module, "restore_failed")
                .warning()
                .error(&exc)
                .with(Key::Stage, "unload")
                .with(Key::Pending, true)
                .with(Key::Restored, false)
                .log(),
        }
    }

    fn status(&self, env: &Env) -> Result<Value, Error> {
        let state = self.load_state(env)?;
        let (last_error, waiting) = {
            let inner = self.lock();
            (inner.last_error.clone(), inner.waiting)
        };
        let mut out = Map::new();
        out.insert("supported".into(), json!(false));
        out.insert("enabled".into(), json!(state.enabled));
        out.insert("active".into(), json!(false));
        out.insert("drift".into(), json!(false));
        out.insert("waiting".into(), json!(waiting));
        let macros = state.macros();
        for (button, ..) in BUTTONS {
            out.insert(format!("{button}_action"), json!(state.action(button)));
            let keys = macros.get(button).map(macros::Macro::to_json);
            out.insert(format!("{button}_macro"), json!(keys));
        }
        out.insert("macro_keys".into(), keys_json());
        out.insert("app_id".into(), json!(state.game));
        out.insert("per_game".into(), json!(!state.scope().is_empty()));
        out.insert("actions".into(), actions_json());
        out.insert("profile_name".into(), json!(""));
        out.insert("reason".into(), json!(""));
        out.insert("error".into(), json!(last_error));

        match self
            .find_device()
            .and_then(|(path, _)| self.get_profile(&path))
        {
            Ok(current) => {
                out.insert("supported".into(), json!(true));
                out.insert("profile_name".into(), json!(profile_name(&current)));
                if waiting {
                    out.insert("reason".into(), json!(RELEASE));
                } else if !state.enabled {
                    out.insert(
                        "reason".into(),
                        json!("Enable remapping to choose new actions for the buttons."),
                    );
                } else if profile_matches(&current, &state) {
                    out.insert("active".into(), json!(true));
                    out.insert("reason".into(), json!("The button mappings are active."));
                } else {
                    out.insert("drift".into(), json!(true));
                    out.insert(
                        "reason".into(),
                        json!("InputPlumber changed profile; Companion will restore the mappings."),
                    );
                }
            }
            Err(exc) => {
                out.insert("reason".into(), json!(shown(&exc)));
            }
        }
        Ok(Value::Object(out))
    }

    /// `scope` is the game whose own buttons the user saw, "" for the global ones; `None` when it does not matter.
    fn mutate(
        &self,
        env: &Env,
        scope: Option<&Value>,
        change: impl FnOnce(&mut RemapState) -> Result<(), Error>,
    ) -> Result<Value, Error> {
        {
            let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            let before = self.load_state(env)?;
            if scope.is_some_and(|scope| !scope.is_null() && scope != before.scope()) {
                return Err(Error::refusal(GAME_CHANGED));
            }
            let mut desired = before.clone();
            change(&mut desired)?;

            let on = desired.enabled;
            let result = if on {
                let (path, _) = self.find_device()?;
                let current = self.get_profile(&path)?;
                if before.baseline_profile.is_none() || profile_name(&current) != PROFILE_NAME {
                    desired.baseline_profile = Some(current.clone());
                }
                desired.previous_actions = Some(previous_actions(&current, &before)?);
                self.save_state(env, &desired)?;
                self.apply_state(env, &desired, false)
            } else {
                self.turn_off(env, &before, desired)
            };
            match result {
                Ok(done) => self.settled(env, on, done),
                Err(exc) => {
                    let mut inner = self.lock();
                    inner.last_error = shown(&exc);
                    inner.waiting = false;
                    return Err(exc);
                }
            }
        }
        self.status(env)
    }

    /// False when something is to be tried again.
    fn repair(&self, env: &Env) -> bool {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (mapping, pad) = {
            let inner = self.lock();
            (inner.mapping, inner.pad)
        };
        let mapped = !mapping || self.keep_mapping(env);
        // after the profile, which may bring its own kind of pad
        let target = !pad || self.repair_target(env);
        mapped && target
    }

    fn keep_mapping(&self, env: &Env) -> bool {
        let state = match self.load_state(env) {
            Ok(s) => s,
            Err(exc) => {
                self.lock().last_error = shown(&exc);
                env.diag
                    .transition("remap", "managed_profile", "deferred")
                    .warning()
                    .error(&exc)
                    .with(Key::Outcome, "deferred")
                    .with(Key::Retryable, true)
                    .log();
                return false;
            }
        };
        let result = if state.enabled {
            self.apply_state(env, &state, true)
        } else if state.baseline_profile.is_some() {
            self.turn_off(env, &state, state.clone())
        } else {
            self.stop_player();
            Ok(true)
        };
        match result {
            Ok(done) => {
                self.settled(env, state.enabled, done);
                let outcome = match (done, state.enabled) {
                    (false, _) => "waiting",
                    (true, true) => "confirmed",
                    (true, false) => "unmanaged",
                };
                env.diag
                    .transition("remap", "managed_profile", outcome)
                    .with(Key::Outcome, outcome)
                    .log();
                true
            }
            Err(exc) => {
                {
                    let mut inner = self.lock();
                    inner.last_error = shown(&exc);
                    inner.waiting = false;
                }
                env.diag
                    .transition("remap", "managed_profile", "deferred")
                    .warning()
                    .error(&exc)
                    .with(Key::Outcome, "deferred")
                    .with(Key::Retryable, true)
                    .log();
                false
            }
        }
    }
}

/// Holds the buttons and the kind of pad. The one of the Controller module (`stand_in`) does nothing while that of the
/// Remap module runs.
async fn watch(op: Op, worker: Worker, stand_in: bool) -> Result<(), Error> {
    let (module, wake) = match stand_in {
        true => ("controller", worker.pad_wake.clone()),
        false => ("remap", worker.wake.clone()),
    };
    let mut resume = ResumeWatch::new(&op.env.clock);
    let mut last_check = Instant::now();
    let mut settle_until = last_check + SETTLE_WINDOW;
    let mut retry_at: Option<Instant> = None;
    let mut retry_delay = RESUME_CHECK;

    loop {
        // a trial that is over while nothing may be changed waits like the rest
        let left = worker.trial_left().filter(|left| !left.is_zero());
        let held = !stand_in && worker.lock().waiting;
        let wait = if held { HELD_CHECK } else { RESUME_CHECK };
        let wait = left.map_or(wait, |left| left.min(wait));
        let woken = tokio::select! {
            waited = op.wait_stop(wait) => {
                waited?;
                false
            }
            _ = wake.notify.notified() => true,
        };
        if op.env.shared.installing() {
            continue;
        }
        let now = Instant::now();
        let resumed = resume.resumed();
        let controller_event = wake.fresh.swap(false, Ordering::SeqCst);
        if stand_in && worker.lock().mapping {
            continue;
        }
        if resumed {
            worker.forget_target();
        }
        if resumed || controller_event {
            worker.forget_failure();
            settle_until = now + SETTLE_WINDOW;
            retry_at = None;
            retry_delay = RESUME_CHECK;
            if resumed {
                op.env.diag.event(module, "resume_detected").log();
            }
        }
        if worker.lock().service_watch.consume_exit(&op.env.root) {
            retry_at = Some(now);
            retry_delay = RESUME_CHECK;
        }
        let due = match retry_at {
            Some(at) => now >= at,
            None => {
                let every = match now < settle_until {
                    true => RESUME_CHECK,
                    false => CHECK_INTERVAL,
                };
                now.saturating_duration_since(last_check) >= every
            }
        };
        let trial_over = worker.trial_left().is_some_and(|left| left.is_zero());
        let mut check = due || woken || trial_over;
        if !check && !stand_in && retry_at.is_none() {
            let inner = worker.lock();
            check = inner.player.as_ref().is_some_and(|player| !player.works());
        }
        if !check && !stand_in && worker.lock().waiting {
            let hw = worker.hw.clone();
            // not under `op_lock`: a change or a stop does not wait for it
            let look = move |op: &Op| Ok(hw.wait_released(&op.env.root, HELD_LOOK));
            check = matches!(op.blocking_virtual(look).await, Ok(true));
        }
        let per_game = !stand_in && worker.lock().set_for.is_some();
        if !check && per_game {
            // the panel may have stopped reporting
            let w = worker.clone();
            let changed = op
                .blocking_virtual(move |op| Ok(w.game_changed(&op.env)))
                .await;
            check = matches!(changed, Ok(true));
        }
        if check {
            let w = worker.clone();
            let repaired = op.blocking_virtual(move |op| Ok(w.repair(&op.env))).await;
            last_check = Instant::now();
            // an error is a stop or a pause that came in between; its end checks again
            if matches!(repaired, Ok(false)) {
                retry_at = Some(last_check + retry_delay);
                retry_delay = (retry_delay * 2).min(CHECK_INTERVAL);
            } else {
                retry_at = None;
                retry_delay = RESUME_CHECK;
            }
        }
    }
}

/// Button remapping module for the Legion Go 2.
pub struct Remap {
    worker: Worker,
    monitor: RefCell<Option<Monitor>>,
}

impl Remap {
    /// Create the module.
    pub fn new(_env: &Env) -> Self {
        Self::with_hw(Arc::new(RealHw), target::offered)
    }

    fn with_hw(hw: Arc<dyn RemapHw>, offered: fn(&str) -> bool) -> Self {
        Self {
            worker: Worker {
                inner: Arc::new(Mutex::new(Inner::new())),
                op_lock: Arc::new(Mutex::new(())),
                hw,
                wake: Arc::default(),
                pad_wake: Arc::default(),
                offered,
            },
            monitor: RefCell::new(None),
        }
    }

    fn worker(&self) -> Worker {
        self.worker.clone()
    }

    /// The kind of virtual pad, for the Controller module.
    pub fn pad_type(&self) -> PadType {
        PadType(self.worker())
    }

    async fn mutate_reply(
        &self,
        op: &Op,
        scope: Option<Value>,
        change: impl FnOnce(&mut RemapState) -> Result<(), Error> + Send + 'static,
    ) -> Result<Value, Error> {
        let w = self.worker();
        let mutate = move |op: &Op| w.mutate(&op.env, scope.as_ref(), change);
        let res = op.blocking(mutate).await;
        if self.worker().lock().waiting {
            self.worker.wake.notify.notify_one(); // the watch looks for the release from now on
        }
        self.reply(op, res).await
    }

    async fn set_enabled(&self, op: &Op, enabled: Value) -> Result<Value, Error> {
        let change = move |state: &mut RemapState| {
            let enabled = enabled.as_bool();
            state.enabled = enabled.ok_or_else(|| Error::refusal("invalid remapper setting"))?;
            Ok(())
        };
        self.mutate_reply(op, None, change).await
    }

    /// The new status, also with a refusal.
    async fn reply(&self, op: &Op, res: Result<Value, Error>) -> Result<Value, Error> {
        match res {
            Ok(status) => Ok(ok(Some(status))),
            Err(exc) => {
                op.env
                    .diag
                    .event("remap", "change_failed")
                    .warning()
                    .error(&exc)
                    .log();
                let msg = shown(&exc);
                let w = self.worker();
                let state = op.blocking(move |op| w.status(&op.env)).await.ok();
                Ok(fail(msg, state))
            }
        }
    }
}

impl Module for Remap {
    fn applicable<'a>(&'a self, _env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        let go2 = device.console == Some(Console::Go2);
        self.worker().lock().is_go2 = go2;
        Box::pin(async move { Ok(go2) })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        worker.lock().closing = false;
        Box::pin(async move {
            worker.lock().service_watch.clear();
            let w = worker.clone();
            op.blocking(move |op| {
                w.load_state(&op.env)?;
                w.lock().mapping = true;
                w.repair(&op.env);
                Ok(())
            })
            .await?;
            if self.monitor.borrow().is_none() {
                let handle = op.monitor(move |op| watch(op, worker, false));
                *self.monitor.borrow_mut() = Some(handle);
            }
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        Box::pin(async move {
            match rpc {
                "remap_get_status" => {
                    let w = self.worker();
                    op.blocking(move |op| w.status(&op.env)).await
                }
                "remap_set_enabled" => {
                    let enabled = args.into_iter().next().unwrap_or(Value::Null);
                    self.set_enabled(&op, enabled).await
                }
                "remap_set_active_app" => {
                    let Some(mut app) = args.first().and_then(app_id_or_none) else {
                        return Ok(fail("invalid app id", None));
                    };
                    if app == DEFAULT_APP {
                        app.clear();
                    }
                    // the watch sets the buttons: of several changes in a row only the last one counts
                    if self.worker().report_game(&op.env, app) {
                        self.worker.wake.notify.notify_one();
                    }
                    Ok(ok(None))
                }
                "remap_set_per_game" => {
                    let mut it = args.into_iter();
                    let app = it.next().unwrap_or_default();
                    let on = it.next().and_then(|on| on.as_bool());
                    let change = move |state: &mut RemapState| {
                        let on = on.ok_or_else(|| Error::refusal("invalid remapper setting"))?;
                        if state.game.is_empty() || app != state.game.as_str() {
                            return Err(Error::refusal(GAME_CHANGED));
                        }
                        state.set_per_game(on)
                    };
                    self.mutate_reply(&op, None, change).await
                }
                "remap_set_action" => {
                    let mut it = args.into_iter();
                    let button = it.next().and_then(|v| v.as_str().map(str::to_owned));
                    let button = button.and_then(|button| button_id(&button));
                    let button = button.ok_or_else(|| remap_err("Unsupported button or action."));
                    let choice = button.and_then(|button| {
                        Ok(match it.next().unwrap_or_default() {
                            // the one it has, or one to start with
                            Value::String(name) if name == MACRO => (button, None),
                            action => (button, Some(Action::read(&action)?)),
                        })
                    });
                    let (button, action) = match choice {
                        Ok(choice) => choice,
                        Err(exc) => {
                            let w = self.worker();
                            let state = op.blocking(move |op| w.status(&op.env)).await.ok();
                            return Ok(fail(shown(&exc), state));
                        }
                    };
                    let change = move |state: &mut RemapState| {
                        let started = || state.macros().remove(button).unwrap_or_default();
                        let action = action.unwrap_or_else(|| Action::Macro(started()));
                        state.set_action(button, action);
                        Ok(())
                    };
                    self.mutate_reply(&op, it.next(), change).await
                }
                "remap_restore_defaults" => {
                    let change = |state: &mut RemapState| {
                        for (button, ..) in BUTTONS {
                            state.set_action(button, Action::Named("default".to_owned()));
                        }
                        Ok(())
                    };
                    self.mutate_reply(&op, args.into_iter().next(), change)
                        .await
                }
                _ => Err(Error::refusal(format!("Unknown remap call: {rpc}"))),
            }
        })
    }

    fn closing(&self) {
        self.worker().lock().closing = true;
    }

    fn unload(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let monitor = self.monitor.borrow_mut().take();
            if let Some(m) = monitor {
                m.stop().await;
            }
            worker
                .restore_at_unload(&op, "remap", Worker::give_back)
                .await;
            worker.lock().service_watch.clear();
            Ok(())
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        self.closing();
        let worker = self.worker();
        Box::pin(async move {
            let monitor = self.monitor.borrow_mut().take();
            if let Some(m) = monitor {
                m.stop().await;
            }
            let w = worker.clone();
            let res = op.blocking_virtual(move |op| w.give_back(&op.env)).await;
            worker.lock().service_watch.clear();
            if let Err(exc) = res {
                op.env
                    .diag
                    .event("remap", "restore_failed")
                    .warning()
                    .error(&exc)
                    .with(Key::Stage, "uninstall")
                    .with(Key::Pending, true)
                    .with(Key::Restored, false)
                    .log();
                return Err(exc);
            }
            Ok(())
        })
    }

    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            let reply = self.set_enabled(&op, Value::Bool(false)).await?;
            crate::core::require_ok(&reply)?;
            if self.worker().lock().waiting {
                return Err(remap_err(RELEASE_FIRST)); // nothing watches the button any more
            }
            Ok(())
        })
    }

    fn resume(&self, op: Op) -> Fut<'_, Map<String, Value>> {
        let worker = self.worker();
        Box::pin(async move {
            let state = op.blocking(move |op| worker.load_state(&op.env)).await?;
            let mut out = Map::new();
            out.insert("enabled".into(), Value::Bool(state.enabled));
            Ok(out)
        })
    }

    fn restore(&self, op: Op, resume: Map<String, Value>) -> Fut<'_, ()> {
        Box::pin(async move {
            if resume.get("enabled") == Some(&Value::Bool(true)) {
                let reply = self.set_enabled(&op, Value::Bool(true)).await?;
                crate::core::require_ok(&reply)?;
            }
            Ok(())
        })
    }

    fn controller_event(&self) {
        self.worker.wake.fresh();
    }

    fn virtual_pad(&self) {
        self.worker.wake.notify.notify_one();
    }

    fn resumed(&self) {
        self.worker.wake.fresh();
    }
}
