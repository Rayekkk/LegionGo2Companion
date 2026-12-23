// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What the panel reads and changes: each call's work in a thread, its arguments already checked.

use dk::Error;
use dk::rpc::{fail, ok};
use serde_json::{Value, json};

use super::control::{Control, Halt, INACTIVE, PROFILES, SETTINGS};
use super::cpu::{
    BoostCapture, EppCapture, capture_cpu_boost, capture_epp, compatible_saved_epp,
    cpu_status_shape, validated_epp_request,
};
use super::hw::Applied;
use super::limits::{
    CPU_FIELDS, Cpu, FIELD_CPU_BOOST, FIELD_EPP, Limits, Object, choose, flag, on_ac, profile_of,
    put, room_for_profile, scope_refusal, text,
};
use super::presets::{
    HARD_MIN_MW, Mw, NO_FIRMWARE_TDP, NOT_CONFIRMED, UNSUPPORTED_MODEL, extras_ceilings_mw,
    extras_supported, presets_json, watts_json,
};
use crate::core::device::Console;
use crate::core::work::Op;
use crate::diag::{Key, shown};

/// New limits for Global (`app` "") or a game.
pub(crate) struct NewLimits {
    pub target: Mw,
    pub app: String,
    /// The preset picked with them, "" when only a slider moved.
    pub preset: String,
    /// The game the panel showed; another one refuses the change.
    pub expected: Option<String>,
    /// For a saved profile that does not run.
    pub stored: bool,
}

/// Whose CPU Boost or EPP.
#[derive(Default)]
pub(crate) struct CpuScope {
    pub app: String,
    pub ac_profile: bool,
    pub expected: Option<String>,
    pub stored: bool,
    /// Whether the arguments fit together.
    pub valid: bool,
}

fn cpu_errors(applied: Applied) -> Object {
    Object::from_iter([("cpu_power_errors".to_owned(), json!(applied.cpu_errors))])
}

/// An answer in D2 from a CPU status with its `success`.
fn cpu_answer(mut status: Value) -> Value {
    let success = status.as_object_mut().and_then(|s| s.remove("success"));
    if success == Some(Value::Bool(true)) {
        return ok(Some(status));
    }
    let error = match status["error"].as_str() {
        None | Some("") => NOT_CONFIRMED.to_owned(),
        Some(error) => error.to_owned(),
    };
    fail(error, Some(status))
}

const NO_ANSWER: &str = "the firmware did not answer with its TDP limits; try again";

/// Saved limits are never lowered to a range that is only assumed.
fn certain(limits: &Limits) -> Result<(), Halt> {
    match limits.silent() {
        true => Err(Halt::Refused(NO_ANSWER.into())),
        false => Ok(()),
    }
}

impl Control {
    // ---- reads ----

    pub(crate) fn get_settings(&self, op: &Op) -> Result<Value, Error> {
        let mut state = self.settings(&op.env)?;
        let profiles = self.profiles(&op.env, PROFILES)?;
        let game = self.game(&op.env);
        let ac = self.ac_online(op)?;
        let limits = self.shown();
        let mut running = limits.running(&state, profile_of(&profiles, &game), ac);
        running["held"] = json!(self.held());
        for prefix in ["", "active_", "custom_"] {
            if let Some(values) = limits.values(&state, prefix) {
                put(&mut state, prefix, values);
            }
        }
        let battery = match running["battery"] == json!(true) {
            true => running["preset"].clone(),
            false => json!(""),
        };
        state.insert("running".into(), running);
        state.insert("battery_preset".into(), battery); // the panels read it before "running"
        Ok(ok(Some(Value::Object(state))))
    }

    /// Whether RyzenAdj may be used here, whether it is there, and whether anything can set the limits.
    fn providers(&self, op: &Op, limits: &Limits) -> (bool, bool, bool) {
        let wmi = limits.live.is_some();
        // only a Go 2 runs RyzenAdj without the firmware's attributes; a Go S never does
        let usable =
            extras_supported(limits.console) && (wmi || limits.console == Some(Console::Go2));
        let helper = usable && limits.helper && self.helper.path().is_file();
        (usable, helper, helper || (wmi && self.hw(op).has_profile()))
    }

    /// Whether anything here sets limits, so that a change of them has to work.
    pub(crate) fn sets_limits(&self, op: &Op, limits: &Limits) -> bool {
        limits.silent() || self.providers(op, limits).2
    }

    /// The sliders' range in watts: `std` is what the firmware accepts, `max` with Extras, which RyzenAdj writes.
    pub(crate) fn get_caps(&self, op: &Op) -> Result<Value, Error> {
        let supported = self.supported();
        let limits = match supported {
            true => self.live(op)?,
            false => self.shown(),
        };
        let wmi = limits.live.is_some();
        let std = limits.std();
        let (usable, helper, available) = self.providers(op, &limits);
        let (why, unsupported) = {
            let inner = self.inner();
            (inner.helper_error.clone(), inner.helper_unsupported)
        };
        let error = if !supported {
            UNSUPPORTED_MODEL.to_owned()
        } else if available {
            String::new()
        } else if !usable {
            NO_FIRMWARE_TDP.to_owned()
        } else {
            let text = "Firmware TDP controls are unavailable and verified RyzenAdj is unavailable";
            match why.is_empty() {
                true => text.to_owned(),
                false => format!("{text}: {why}"),
            }
        };
        Ok(ok(Some(json!({
            "battery_presets": presets_json(&limits.presets(true)),
            "min": limits.live.map_or(HARD_MIN_MW / 1000, |caps| caps.min_w()),
            "std": watts_json(std),
            "max": watts_json(if helper { extras_ceilings_mw(std) } else { std }),
            "wmi": wmi,
            "extras": helper,
            "tdp_available": available,
            "tdp_error": error,
            "helper_retry_available": usable && !helper && !unsupported,
            "presets": presets_json(&limits.presets(false)),
        }))))
    }

    pub(crate) fn get_tdp_info(&self, op: &Op) -> Value {
        let inner = self.inner();
        if !inner.ready {
            return fail("not ready", None);
        }
        let now = op.env.clock.now();
        let age = inner.info_at.map(|at| now.saturating_sub(at).as_secs_f64());
        let values = match age {
            Some(age) if age <= 6.0 => inner.info.clone(),
            _ => Object::new(),
        };
        ok(Some(json!({"values": values, "sample_age_seconds": age})))
    }

    pub(crate) fn get_game_profile(&self, op: &Op, app: &str) -> Result<Value, Error> {
        let profiles = self.profiles(&op.env, PROFILES)?;
        let inactive = self.profiles(&op.env, INACTIVE)?;
        let active = profiles.contains_key(app);
        let Some(profile) = profile_of(&profiles, app).or_else(|| profile_of(&inactive, app))
        else {
            return Ok(ok(Some(json!({
                "exists": false,
                "active": false,
                "profile": {},
                "ac_separate": false,
                "ac_profile": {},
            }))));
        };
        let state = self.settings(&op.env)?;
        let limits = self.shown();
        let base = limits.base(profile);
        let half = |target: Mw, label: &str, ac| {
            let mut half = Object::new();
            put(&mut half, "", target);
            if let Some(own) = limits.values(profile, if ac { "ac_custom_" } else { "custom_" }) {
                put(&mut half, "custom_", own);
            }
            half.insert(label.into(), json!(text(profile, label)));
            let cpu = Cpu::of(&state, Some(profile), ac);
            half.extend(CPU_FIELDS.map(|field| (field.to_owned(), cpu.get(field))));
            half
        };
        let ac = limits.values(profile, "ac_").unwrap_or(base);
        Ok(ok(Some(json!({
            "exists": true,
            "active": active,
            "profile": half(base, "preset", false),
            "ac_separate": flag(profile, "ac_separate"),
            "ac_profile": half(ac, "ac_preset", true),
        }))))
    }

    /// Every saved profile, the ones turned off first.
    pub(crate) fn list_game_profiles(&self, op: &Op) -> Result<Value, Error> {
        let limits = self.shown();
        let mut rows = Object::new();
        for (key, active) in [(INACTIVE, false), (PROFILES, true)] {
            for (app, profile) in &self.profiles(&op.env, key)? {
                let Some(profile) = profile.as_object() else {
                    continue;
                };
                let spl = limits.base(profile).0;
                let row = json!({
                    "app_id": app,
                    "active": active,
                    "ac_separate": flag(profile, "ac_separate"),
                    "preset": text(profile, "preset"),
                    "spl": spl,
                    "ac_preset": text(profile, "ac_preset"),
                    "ac_spl": limits.values(profile, "ac_").map_or(spl, |ac| ac.0),
                });
                rows.insert(app.clone(), row);
            }
        }
        let rows: Vec<Value> = rows.into_iter().map(|(_, row)| row).collect();
        Ok(ok(Some(json!({"profiles": rows}))))
    }

    // ---- limits ----

    /// Apply again what is saved, as after a wake.
    pub(crate) fn reapply(&self, op: &Op) -> Result<Value, Error> {
        let _changes = self.changes();
        let state = self.settings(&op.env)?;
        if !flag(&state, "enabled") {
            let errors = self.apply_cpu(op, &state, None)?;
            let state = json!({"skipped": true, "cpu_power_errors": errors});
            return Ok(ok(Some(state)));
        }
        let (_, target) = self.wanted_now(op, &state)?;
        let applied = self.apply_and_keep(op, state, target, None)?;
        if !applied.success {
            let why = match applied.error.as_str() {
                "" => NOT_CONFIRMED,
                why => why,
            };
            return Ok(fail(why, None));
        }
        self.end_rounds();
        let state = json!({"skipped": false, "cpu_power_errors": applied.cpu_errors});
        Ok(ok(Some(state)))
    }

    pub(crate) fn set_enabled(&self, op: &Op, on: bool) -> Result<Value, Error> {
        let _changes = self.changes();
        self.change(op, |op, mut state| {
            state.insert("enabled".into(), json!(on));
            let applied = if on {
                let (_, target) = self.wanted_now(op, &state)?;
                put(&mut state, "active_", target);
                self.apply(op, &state, target, None, None)?
            } else {
                let mut applied = self.give_back_limits(op)?;
                if applied.success {
                    applied.cpu_errors = self.apply_cpu(op, &state, None)?;
                }
                applied
            };
            if !applied.success {
                return Err(Halt::Hardware(applied));
            }
            self.save(&op.env, &[(SETTINGS, &state)])?;
            self.end_rounds();
            Ok(cpu_errors(applied))
        })
    }

    /// Whether Custom shows three sliders, or one that sets the boosts too.
    pub(crate) fn set_advanced(&self, op: &Op, on: bool) -> Result<Value, Error> {
        let _changes = self.changes();
        self.change(op, |op, mut state| {
            state.insert("advanced_tdp_control".into(), json!(on));
            if flag(&state, "enabled") {
                let game = self.game(&op.env);
                let profiles = self.profiles(&op.env, PROFILES)?;
                let profile = profile_of(&profiles, &game);
                let ac = self.ac_online(op)?;
                let limits = self.live(op)?;
                let (values, name) = limits.chosen(&state, profile, ac);
                if limits.is_custom(values, name) {
                    let target = limits.wanted(&state, profile, ac);
                    let cpu = self.cpu_for(op, &state, &profiles, &game)?;
                    self.apply_active(op, &mut state, target, cpu)?;
                }
            }
            self.save(&op.env, &[(SETTINGS, &state)])?;
            Ok(Object::new())
        })
    }

    /// Whether Silent, Balanced and Performance run the firmware's battery values on battery.
    pub(crate) fn set_battery_presets(&self, op: &Op, on: bool) -> Result<Value, Error> {
        let _changes = self.changes();
        self.change(op, |op, mut state| {
            state.insert("separate_battery_presets".into(), json!(on));
            if flag(&state, "enabled") {
                let (game, target) = self.wanted_now(op, &state)?;
                if target != self.live(op)?.active(&state) {
                    let profiles = self.profiles(&op.env, PROFILES)?;
                    let cpu = self.cpu_for(op, &state, &profiles, &game)?;
                    self.apply_active(op, &mut state, target, cpu)?;
                }
            }
            self.save(&op.env, &[(SETTINGS, &state)])?;
            Ok(Object::new())
        })
    }

    /// Unlock the range above the firmware's, or lock it again with every saved target lowered to it.
    pub(crate) fn set_extras(&self, op: &Op, on: bool) -> Result<Value, Error> {
        let _changes = self.changes();
        self.change(op, |op, mut state| {
            let limits = self.live(op)?;
            if on {
                if !limits.helper {
                    let text = "Extras is unavailable because ryzenadj is not ready";
                    return Err(Halt::Refused(text.into()));
                }
                state.insert("extras_unlocked".into(), json!(true));
                self.save(&op.env, &[(SETTINGS, &state)])?;
                return Ok(Object::new());
            }
            certain(&limits)?;
            let mut profiles = self.profiles(&op.env, PROFILES)?;
            let before = limits.base(&state);
            let after = limits.clamp(before, limits.std());
            put(&mut state, "", after);
            if after != before {
                state.insert("active_preset".into(), json!("custom"));
            }
            for profile in profiles.values_mut().filter_map(Value::as_object_mut) {
                limits.lower_profile(profile, limits.std());
            }
            state.insert("extras_unlocked".into(), json!(false));
            let game = self.game(&op.env);
            let target = self.wanted(op, &state, profile_of(&profiles, &game))?;
            if flag(&state, "enabled") {
                let cpu = self.cpu_for(op, &state, &profiles, &game)?;
                self.apply_active(op, &mut state, target, cpu)?;
            }
            put(&mut state, "active_", target);
            self.save(&op.env, &[(SETTINGS, &state), (PROFILES, &profiles)])?;
            self.end_rounds();
            Ok(Object::new())
        })
    }

    pub(crate) fn apply_tdp(&self, op: &Op, new: NewLimits) -> Result<Value, Error> {
        let _changes = self.changes();
        let state = self.settings(&op.env)?;
        if !flag(&state, "enabled") {
            return Ok(fail("plugin disabled", None));
        }
        let current = self.game(&op.env);
        let profiles = self.profiles(&op.env, PROFILES)?;
        let expected = new.expected.as_deref();
        if let Some(why) = scope_refusal(&new.app, &current, expected, new.stored, &profiles) {
            return Ok(fail(why, None));
        }
        if new.stored {
            return self.save_stored(op, &state, profiles, new);
        }
        if new.app.is_empty() && profile_of(&profiles, &current).is_some() {
            return self.save_global(op, state, new);
        }
        self.change(op, |op, mut state| {
            let mut profiles = profiles;
            let limits = self.live(op)?;
            let ac = self.ac_online(op)?;
            let (requested, name) = if new.app.is_empty() {
                let name = picked(&new.preset, text(&state, "active_preset"));
                let values = limits.target(&state, new.target, &name);
                choose(&limits, &mut state, "", "active_preset", values, &name);
                (values, name)
            } else {
                let profile =
                    self.prepare_profile(op, &mut state, &mut profiles, &new.app, None, false)?;
                let name = picked(&new.preset, text(profile, "preset"));
                let values = limits.target(&state, new.target, &name);
                choose(&limits, profile, "", "preset", values, &name);
                (values, name)
            };
            // on the charger a separate charger profile runs, whatever its battery half now says
            let target = match profile_of(&profiles, &new.app) {
                Some(profile) if on_ac(profile, ac) && limits.values(profile, "ac_").is_some() => {
                    limits.wanted(&state, Some(profile), true)
                }
                _ => limits.battery_target(&state, requested, &name, ac),
            };
            let cpu = self.cpu_for(op, &state, &profiles, &new.app)?;
            let applied = self.apply_active(op, &mut state, target, cpu)?;
            if new.app.is_empty() {
                self.save(&op.env, &[(SETTINGS, &state)])?;
            } else {
                self.save(&op.env, &[(SETTINGS, &state), (PROFILES, &profiles)])?;
                saved_event(op, "confirmed");
            }
            let mut answer = cpu_errors(applied);
            answer.insert("applied".into(), json!(true));
            answer.insert("saved_only".into(), json!(false));
            Ok(answer)
        })
    }

    /// Change the profile of a game that does not run: nothing is applied.
    fn save_stored(
        &self,
        op: &Op,
        state: &Object,
        mut profiles: Object,
        new: NewLimits,
    ) -> Result<Value, Error> {
        let limits = self.live(op)?;
        if limits.silent() {
            return Ok(fail(NO_ANSWER, None));
        }
        if let Some(profile) = profiles.get_mut(&new.app).and_then(Value::as_object_mut) {
            let name = picked(&new.preset, text(profile, "preset"));
            let values = limits.target(state, new.target, &name);
            choose(&limits, profile, "", "preset", values, &name);
        }
        self.save(&op.env, &[(PROFILES, &profiles)])?;
        saved_event(op, "saved");
        let state = json!({"applied": false, "saved_only": true, "stored": true});
        Ok(ok(Some(state)))
    }

    /// Change Global while a game's profile runs: what is applied stays.
    fn save_global(&self, op: &Op, mut state: Object, new: NewLimits) -> Result<Value, Error> {
        let limits = self.live(op)?;
        if limits.silent() {
            return Ok(fail(NO_ANSWER, None));
        }
        let name = picked(&new.preset, text(&state, "active_preset"));
        let values = limits.target(&state, new.target, &name);
        choose(&limits, &mut state, "", "active_preset", values, &name);
        let (message, saved) = match self.save(&op.env, &[(SETTINGS, &state)]) {
            Ok(()) => (
                "Global TDP settings saved. They will apply when no game profile is active.".into(),
                true,
            ),
            Err(error) => (
                format!("Could not save global TDP settings: {}", shown(&error)),
                false,
            ),
        };
        let mut state = json!({"applied": false, "saved_only": saved});
        if !saved {
            return Ok(fail(message, Some(state)));
        }
        state["message"] = json!(message);
        Ok(ok(Some(state)))
    }

    // ---- profiles ----

    /// The profile of a game, a new one made from Global. Before the first profile that manages a CPU control its
    /// current value becomes the global choice, else nothing could be put back when the game ends. `required`: the
    /// control this change is about; `snapshot`: take both also when the profile exists.
    fn prepare_profile<'a>(
        &self,
        op: &Op,
        state: &mut Object,
        profiles: &'a mut Object,
        app: &str,
        required: Option<&str>,
        snapshot: bool,
    ) -> Result<&'a mut Object, Error> {
        let existing = profile_of(profiles, app);
        let creating = existing.is_none();
        if creating {
            let inactive = self.profiles(&op.env, INACTIVE)?;
            if inactive.contains_key(app) {
                // a second, active copy would replace the tuned one when that is turned on again
                return Err(Error::refusal(
                    "this game's profile is turned off; turn it on to change its settings",
                ));
            }
            if !room_for_profile(profiles, &inactive) {
                return Err(Error::refusal("maximum number of game profiles reached"));
            }
        }
        let overrides = Cpu::of(&Object::new(), existing, true);
        for field in CPU_FIELDS {
            let set = state.get(field).is_some_and(|value| !value.is_null());
            if set || (!creating && !snapshot && required != Some(field)) {
                continue;
            }
            // what the hardware has while this game's own value runs is not the global one
            let now = match overrides.get(field) {
                Value::Null => self.cpu_now(&op.env, field),
                _ => Value::Null,
            };
            if !now.is_null() {
                state.insert(field.into(), now);
            } else if required == Some(field) {
                return Err(Error::refusal(
                    "cannot safely read the global CPU baseline; game setting was not saved",
                ));
            }
        }
        if creating {
            let limits = self.live(op)?;
            let name = text(state, "active_preset");
            let mut profile = Object::new();
            let saved = ["spl", "sppt", "fppt"].map(|key| (key, state.get(key)));
            match limits.silent() {
                // as they are: a CPU setting needs no range
                true => profile.extend(
                    saved.map(|(key, watts)| (key.into(), watts.cloned().unwrap_or_default())),
                ),
                false => put(
                    &mut profile,
                    "",
                    limits.target(state, limits.base(state), name),
                ),
            }
            profile.insert("preset".into(), json!(name));
            let cpu = Cpu::of(state, None, false);
            profile.extend(CPU_FIELDS.map(|field| (field.to_owned(), cpu.get(field))));
            profiles.insert(app.into(), Value::Object(profile));
        }
        let profile = profiles.get_mut(app).and_then(Value::as_object_mut);
        profile.ok_or_else(|| Error::refusal("invalid profile request"))
    }

    /// Apply what `app` runs after an edit of its profile, when it is in front.
    fn follow(
        &self,
        op: &Op,
        state: &mut Object,
        profiles: &Object,
        app: &str,
    ) -> Result<(), Halt> {
        if flag(state, "enabled") && self.game(&op.env) == app {
            let limits = self.live(op)?;
            certain(&limits)?;
            let cpu = self.cpu_for(op, state, profiles, app)?;
            if !self.sets_limits(op, &limits) {
                // a profile has CPU settings too; what fails is only logged
                self.apply_cpu(op, state, Some(cpu))?;
                return Ok(());
            }
            let target = self.wanted(op, state, profile_of(profiles, app))?;
            self.apply_active(op, state, target, cpu)?;
        }
        Ok(())
    }

    /// The charger half of a game's profile, and whether it is used.
    pub(crate) fn set_ac_profile(
        &self,
        op: &Op,
        new: NewLimits,
        separate: bool,
    ) -> Result<Value, Error> {
        let _changes = self.changes();
        let app = new.app.as_str();
        self.change(op, |op, mut state| {
            let mut profiles = self.profiles(&op.env, PROFILES)?;
            let current = self.game(&op.env);
            if let Some(why) = scope_refusal(app, &current, None, new.stored, &profiles) {
                return Err(Halt::Refused(why.into()));
            }
            if !flag(&state, "enabled") {
                return Err(Halt::Refused("plugin disabled".into()));
            }
            let limits = self.live(op)?;
            certain(&limits)?;
            let was = profile_of(&profiles, app).is_some_and(|p| flag(p, "ac_separate"));
            let starts = separate && !was;
            let profile = self.prepare_profile(op, &mut state, &mut profiles, app, None, starts)?;
            // limits copied from the game's come without a name: the one before is not theirs
            let before = match limits.values(profile, "ac_") == Some(new.target) {
                true => text(profile, "ac_preset"),
                false => "",
            };
            let name = picked(&new.preset, before);
            let target = limits.target(&state, new.target, &name);
            if starts {
                let cpu = Cpu::of(&state, Some(profile), false);
                for field in CPU_FIELDS {
                    let own = profile.entry(format!("ac_{field}")).or_insert(Value::Null);
                    if own.is_null() {
                        *own = cpu.get(field);
                    }
                }
            }
            profile.insert("ac_separate".into(), json!(separate));
            choose(&limits, profile, "ac_", "ac_preset", target, &name);
            let want = match separate {
                true => Some(target),
                false => limits
                    .values(profile, "")
                    .map(|values| limits.target(&state, values, text(profile, "preset"))),
            };
            if let Some(want) = want
                && !new.stored
                && self.ac_online(op)?
            {
                let cpu = self.cpu_for(op, &state, &profiles, app)?;
                self.apply_active(op, &mut state, want, cpu)?;
            }
            self.save(&op.env, &[(SETTINGS, &state), (PROFILES, &profiles)])?;
            op.event("ac_profile_saved")
                .with(Key::Scope, "game_ac")
                .with(Key::Enabled, separate)
                .log();
            Ok(Object::new())
        })
    }

    pub(crate) fn delete_profile(&self, op: &Op, app: &str) -> Result<Value, Error> {
        let _changes = self.changes();
        let answer = self.change(op, |op, mut state| {
            let mut profiles = self.profiles(&op.env, PROFILES)?;
            let mut inactive = self.profiles(&op.env, INACTIVE)?;
            profiles.remove(app);
            inactive.remove(app);
            self.follow(op, &mut state, &profiles, app)?;
            self.save_all(op, &state, &profiles, &inactive)
        })?;
        done_event(op, "profile_deleted", &answer);
        Ok(answer)
    }

    /// Use a game's own profile, or keep it for later so that the game follows Global.
    pub(crate) fn use_profile(&self, op: &Op, app: &str, on: bool) -> Result<Value, Error> {
        let _changes = self.changes();
        let answer = self.change(op, |op, mut state| {
            let mut profiles = self.profiles(&op.env, PROFILES)?;
            let mut inactive = self.profiles(&op.env, INACTIVE)?;
            if !on {
                if let Some(profile) = profiles.remove(app) {
                    inactive.insert(app.into(), profile);
                }
            } else if let Some(mut profile) = inactive.remove(app) {
                if !profiles.contains_key(app) {
                    // 50 W may have been locked while it was not used
                    if !flag(&state, "extras_unlocked")
                        && let Some(profile) = profile.as_object_mut()
                    {
                        let limits = self.live(op)?;
                        certain(&limits)?;
                        limits.lower_profile(profile, limits.std());
                    }
                    profiles.insert(app.into(), profile);
                }
            } else {
                self.prepare_profile(op, &mut state, &mut profiles, app, None, false)?;
            }
            self.follow(op, &mut state, &profiles, app)?;
            self.save_all(op, &state, &profiles, &inactive)
        })?;
        let event = match on {
            true => "profile_active",
            false => "profile_inactive",
        };
        done_event(op, event, &answer);
        Ok(answer)
    }

    fn save_all(
        &self,
        op: &Op,
        state: &Object,
        profiles: &Object,
        inactive: &Object,
    ) -> Result<Object, Halt> {
        let keys = [
            (SETTINGS, state),
            (PROFILES, profiles),
            (INACTIVE, inactive),
        ];
        self.save(&op.env, &keys)?;
        Ok(Object::new())
    }

    // ---- CPU Boost and EPP ----

    /// Whether the scope's choice is the one that runs.
    fn cpu_scope_runs(
        &self,
        op: &Op,
        state: &Object,
        profiles: &Object,
        scope: &CpuScope,
    ) -> Result<bool, Error> {
        let current = self.game(&op.env);
        if scope.app.is_empty() {
            return Ok(!flag(state, "enabled") || profile_of(profiles, &current).is_none());
        }
        let separate = profile_of(profiles, &scope.app).is_some_and(|p| flag(p, "ac_separate"));
        let on_ac = separate && self.ac_online(op)?;
        Ok(flag(state, "enabled") && current == scope.app && scope.ac_profile == on_ac)
    }

    /// Both controls, what the scope saved, and how the last change went (`None`: there was none).
    fn cpu_status(
        &self,
        op: &Op,
        scope: &CpuScope,
        done: Option<Result<(), String>>,
    ) -> Result<Value, Error> {
        let (root, supported) = (&op.env.root, self.supported());
        let boost = capture_cpu_boost(root, &*self.io, supported);
        let epp = capture_epp(root, &*self.io, supported);
        let error = done.as_ref().and_then(|done| done.as_ref().err());
        let error = error.map_or("", String::as_str);
        let mut status = cpu_status_shape(&boost, &epp, done.as_ref().map(Result::is_ok), error);
        let state = self.settings(&op.env)?;
        let profiles = self.profiles(&op.env, PROFILES)?;
        let active = self.cpu_scope_runs(op, &state, &profiles, scope)?;
        let cpu = Cpu::of(&state, profile_of(&profiles, &scope.app), scope.ac_profile);
        status["profile"] = cpu_profile(scope, active, &cpu);
        if let Some(saved) = &cpu.epp
            && let Some(used) = compatible_saved_epp(&epp, saved).filter(|used| used != saved)
        {
            status["epp"]["compatibility_note"] = json!(format!(
                "This kernel supports EPP presets only. Saved EPP {saved} uses {} when this profile is active. The \
                 exact saved value is retained for newer kernels.",
                used.replace('_', " ")
            ));
        }
        Ok(status)
    }

    pub(crate) fn get_cpu(&self, op: &Op, scope: &CpuScope) -> Value {
        let _changes = self.changes();
        let done = (!scope.valid).then(|| Err("invalid CPU profile context".to_owned()));
        let status = self.cpu_status(op, scope, done).unwrap_or_else(|error| {
            op.event("cpu_status_failed")
                .warning()
                .error(&error)
                .repeat()
                .log();
            no_cpu_status(scope, "CPU power controls unavailable")
        });
        cpu_answer(status)
    }

    pub(crate) fn set_cpu(&self, op: &Op, field: &str, value: &Value, scope: &CpuScope) -> Value {
        let _changes = self.changes();
        let done = match scope.valid {
            false => Err("invalid CPU profile context".to_owned()),
            true => self
                .change_cpu(op, field, value, scope)
                .unwrap_or_else(|error| {
                    op.event("cpu_profile_failed")
                        .warning()
                        .error(&error)
                        .with(Key::Attribute, field)
                        .log();
                    Err(error.message().to_owned())
                }),
        };
        let status = self.cpu_status(op, scope, Some(done));
        cpu_answer(status.unwrap_or_else(|_| no_cpu_status(scope, "CPU power operation failed")))
    }

    /// Save one CPU choice, then apply it when it is the one that runs. The inner `Err` is a refusal.
    fn change_cpu(
        &self,
        op: &Op,
        field: &str,
        value: &Value,
        scope: &CpuScope,
    ) -> Result<Result<(), String>, Error> {
        let refused = |text: &str| Ok(Err(text.to_owned()));
        let app = scope.app.as_str();
        let mut profiles = self.profiles(&op.env, PROFILES)?;
        let (current, expected) = (self.game(&op.env), scope.expected.as_deref());
        if let Some(why) = scope_refusal(app, &current, expected, scope.stored, &profiles) {
            return refused(why);
        }
        let mut state = self.settings(&op.env)?;
        if !app.is_empty() && !flag(&state, "enabled") {
            return refused("plugin disabled");
        }
        let separate = profile_of(&profiles, app).is_some_and(|p| flag(p, "ac_separate"));
        if scope.ac_profile && !separate {
            return refused("separate AC profile is disabled");
        }
        let (root, supported) = (&op.env.root, self.supported());
        let (can_set, why, value) = if field == FIELD_CPU_BOOST {
            if !value.is_boolean() {
                return refused("invalid CPU Boost value");
            }
            let boost = capture_cpu_boost(root, &*self.io, supported);
            (boost.can_set, boost.error, value.clone())
        } else {
            let epp = capture_epp(root, &*self.io, supported);
            let wanted = value.as_str().unwrap_or_default();
            let Some(value) = validated_epp_request(&epp, wanted) else {
                return refused("invalid or unsupported EPP value");
            };
            (epp.can_set, epp.error, json!(value))
        };
        if !can_set {
            return refused(match why.as_str() {
                "" => "CPU control is unsupported",
                why => why,
            });
        }
        if app.is_empty() {
            state.insert(field.into(), value.clone());
        } else {
            let profile =
                self.prepare_profile(op, &mut state, &mut profiles, app, Some(field), false)?;
            let ac_field = format!("ac_{field}");
            // a charger half without its own value follows the battery half: keep it where it is
            if !scope.ac_profile
                && flag(profile, "ac_separate")
                && profile.get(&ac_field).is_none_or(Value::is_null)
            {
                let now = Cpu::of(&state, Some(profile), true).get(field);
                profile.insert(ac_field.clone(), now);
            }
            let key = match scope.ac_profile {
                true => ac_field,
                false => field.to_owned(),
            };
            profile.insert(key, value.clone());
        }
        let runs = !scope.stored && self.cpu_scope_runs(op, &state, &profiles, scope)?;
        let before = (self.raw(&op.env, SETTINGS)?, self.raw(&op.env, PROFILES)?);
        let save = |state, profiles| match app.is_empty() {
            true => self.save(&op.env, &[(SETTINGS, state)]),
            false => self.save(&op.env, &[(SETTINGS, state), (PROFILES, profiles)]),
        };
        // saved before the write: the choice is what makes release put the control back, so a crash between the two
        // leaves nothing changed for good
        if let Err(error) = save(&state, &profiles) {
            return Ok(Err(format!("settings persist failed: {}", shown(&error))));
        }
        if runs {
            let written = self.write_cpu(op, field, &value)?;
            if !written.success {
                // when not everything was put back the choice stays, and with it the release
                if written.restored
                    && let Err(error) = save(&before.0, &before.1)
                {
                    return Ok(Err(format!(
                        "{}; settings revert failed: {}",
                        written.error,
                        shown(&error)
                    )));
                }
                return Ok(Err(written.error));
            }
        }
        let name = match scope.ac_profile {
            true => "game_ac",
            false if app.is_empty() => "global",
            false => "game",
        };
        op.event("cpu_profile_saved")
            .with(Key::Attribute, field)
            .with(Key::Scope, name)
            .with(Key::Outcome, if runs { "applied" } else { "saved" })
            .log();
        Ok(Ok(()))
    }
}

/// The picked preset's name, else the one before.
fn picked(new: &str, before: &str) -> String {
    match new {
        "" => before.to_owned(),
        new => new.to_owned(),
    }
}

fn saved_event(op: &Op, outcome: &str) {
    op.event("profile_saved")
        .with(Key::Scope, "game")
        .with(Key::Outcome, outcome)
        .log();
}

fn done_event(op: &Op, action: &str, answer: &Value) {
    let event = op.event(action).with(Key::Scope, "game");
    match answer["ok"] == json!(true) {
        true => event.with(Key::Outcome, "confirmed").log(),
        false => event.warning().with(Key::Outcome, "failed").log(),
    }
}

fn cpu_profile(scope: &CpuScope, active: bool, cpu: &Cpu) -> Value {
    json!({
        "app_id": scope.app,
        "ac_profile": scope.ac_profile,
        "active": active,
        FIELD_CPU_BOOST: cpu.get(FIELD_CPU_BOOST),
        FIELD_EPP: cpu.get(FIELD_EPP),
    })
}

/// The same shape when nothing can be read.
fn no_cpu_status(scope: &CpuScope, error: &str) -> Value {
    let boost = BoostCapture {
        error: error.into(),
        ..BoostCapture::default()
    };
    let epp = EppCapture {
        error: error.into(),
        ..EppCapture::default()
    };
    let mut status = cpu_status_shape(&boost, &epp, Some(false), error);
    status["profile"] = cpu_profile(scope, false, &Cpu::default());
    status
}
