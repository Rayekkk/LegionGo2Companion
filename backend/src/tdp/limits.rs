// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What should run: saved settings and profiles made valid, and the target and CPU choices they give for a game and a
//! power source. Nothing here reads the hardware.

use serde_json::{Map, Value, json};

use super::presets::{
    HARD_MIN_MW, MAX_GAME_PROFILES, Mw, PRESET_LADDER, Presets, WmiCaps, canonical_epp_syntax,
    ceilings_mw, clamp_triplet, extras_ceilings_mw, extras_supported, preset, presets_table,
    safe_label, saved_triplet,
};
use crate::core::active_app::app_id;
use crate::core::device::Console;

pub(crate) type Object = Map<String, Value>;

pub(crate) const FIELD_CPU_BOOST: &str = "cpu_boost_enabled";
pub(crate) const FIELD_EPP: &str = "epp";
pub(crate) const CPU_FIELDS: [&str; 2] = [FIELD_CPU_BOOST, FIELD_EPP];

/// CPU Boost and EPP to apply; `None` is not managed.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Cpu {
    pub boost: Option<bool>,
    pub epp: Option<String>,
}

impl Cpu {
    /// Of a scope: the global choice, the profile's, and on the charger its separate one.
    pub(crate) fn of(state: &Object, profile: Option<&Object>, ac_profile: bool) -> Self {
        let mut cpu = Self::default();
        cpu.take(state, "");
        if let Some(profile) = profile {
            cpu.take(profile, "");
            if ac_profile {
                cpu.take(profile, "ac_");
            }
        }
        cpu
    }

    fn take(&mut self, from: &Object, prefix: &str) {
        let get = |field| from.get(&format!("{prefix}{field}"));
        if let Some(on) = get(FIELD_CPU_BOOST).and_then(Value::as_bool) {
            self.boost = Some(on);
        }
        if let Some(epp) = get(FIELD_EPP).and_then(Value::as_str) {
            self.epp = Some(epp.to_owned());
        }
    }

    pub(crate) fn get(&self, field: &str) -> Value {
        match field {
            FIELD_CPU_BOOST => json!(self.boost),
            _ => json!(self.epp),
        }
    }
}

pub(crate) fn flag(from: &Object, key: &str) -> bool {
    from.get(key) == Some(&Value::Bool(true))
}

pub(crate) fn text<'a>(from: &'a Object, key: &str) -> &'a str {
    from.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Save a target under `<prefix>spl`, `<prefix>sppt` and `<prefix>fppt`.
pub(crate) fn put(into: &mut Object, prefix: &str, (spl, sppt, fppt): Mw) {
    for (key, value) in [("spl", spl), ("sppt", sppt), ("fppt", fppt)] {
        into.insert(format!("{prefix}{key}"), json!(value));
    }
}

/// Save the picked limits with their name under `label`. A preset leaves the user's own ones under `<prefix>custom_`,
/// to start from when Custom is picked again. The name decides, as the firmware's range can change the values of a
/// preset; without one, as a charger half that was split off, limits of no preset are own ones too.
pub(crate) fn choose(
    limits: &Limits,
    into: &mut Object,
    prefix: &str,
    label: &str,
    target: Mw,
    name: &str,
) {
    let own = |target, name: &str| match name {
        "" => limits.is_custom(target, name),
        _ => name == "custom",
    };
    let before = limits.values(into, prefix);
    if before.is_some_and(|before| own(before, text(into, label))) && !own(target, name) {
        for key in ["spl", "sppt", "fppt"] {
            let own = into.get(&format!("{prefix}{key}")).cloned();
            into.insert(format!("{prefix}custom_{key}"), own.unwrap_or_default());
        }
    }
    put(into, prefix, target);
    into.insert(label.into(), json!(name));
}

/// The profile of a game, `None` for no game too.
pub(crate) fn profile_of<'a>(profiles: &'a Object, app: &str) -> Option<&'a Object> {
    match app {
        "" => None,
        _ => profiles.get(app)?.as_object(),
    }
}

/// Whether the charger's half of the profile runs.
pub(crate) fn on_ac(profile: &Object, ac_online: bool) -> bool {
    ac_online && flag(profile, "ac_separate")
}

/// The console's range now: pure data, so every target is computed from one reading of the firmware.
#[derive(Clone, Debug, Default)]
pub(crate) struct Limits {
    pub console: Option<Console>,
    pub model: Option<String>,
    /// The last good answer of the firmware: presets, minimums and what saved values read as.
    pub caps: Option<WmiCaps>,
    /// This moment's, `None` when the firmware did not answer: what is applied stays inside it.
    pub live: Option<WmiCaps>,
    /// The verified RyzenAdj is there.
    pub helper: bool,
}

impl Limits {
    pub(crate) fn presets(&self, battery: bool) -> Presets {
        presets_table(self.console, self.model.as_deref(), self.caps, battery)
    }

    /// Where a fresh install starts, off until it is turned on. A 2.5.0 that only saved game profiles was on.
    pub(crate) fn defaults(&self, fresh: bool) -> Object {
        let mut defaults = Object::new();
        put(&mut defaults, "", self.default_target());
        defaults.insert("enabled".into(), json!(!fresh));
        defaults.insert(FIELD_CPU_BOOST.into(), Value::Null);
        defaults.insert(FIELD_EPP.into(), Value::Null);
        defaults
    }

    pub(crate) fn default_target(&self) -> Mw {
        preset(&self.presets(false), "balanced").unwrap_or((16_000, 25_000, 30_000))
    }

    /// The firmware gave its range before and not now: a failed read, not a console without one.
    pub(crate) fn silent(&self) -> bool {
        self.live.is_none() && self.caps.is_some()
    }

    pub(crate) fn std(&self) -> Mw {
        ceilings_mw(self.live)
    }

    pub(crate) fn extras(&self, state: &Object) -> bool {
        flag(state, "extras_unlocked") && self.helper && extras_supported(self.console)
    }

    /// The range unlocked and available now.
    pub(crate) fn ceilings(&self, state: &Object) -> Mw {
        match self.extras(state) {
            true => extras_ceilings_mw(self.std()),
            false => self.std(),
        }
    }

    pub(crate) fn clamp(&self, target: Mw, ceilings: Mw) -> Mw {
        let mins = self
            .caps
            .map_or((HARD_MIN_MW, HARD_MIN_MW, HARD_MIN_MW), |c| c.mins_mw());
        clamp_triplet(target, mins, ceilings)
    }

    /// Saved values as they read on this console: no mode runs SPL above the firmware's ceiling. For showing and
    /// computing, never for saving back: the ceiling may be a passing one.
    pub(crate) fn values(&self, from: &Object, prefix: &str) -> Option<Mw> {
        let get = |key| from.get(&format!("{prefix}{key}")).and_then(Value::as_i64);
        let spl = get("spl")?;
        let saved = (spl, get("sppt").unwrap_or(spl), get("fppt").unwrap_or(spl));
        let std = ceilings_mw(self.caps);
        Some(self.clamp(
            saved,
            match extras_supported(self.console) {
                true => extras_ceilings_mw(std),
                false => std,
            },
        ))
    }

    /// The values of the settings or a profile.
    pub(crate) fn base(&self, from: &Object) -> Mw {
        self.values(from, "")
            .unwrap_or_else(|| self.default_target())
    }

    pub(crate) fn is_custom(&self, target: Mw, name: &str) -> bool {
        name == "custom"
            || !self
                .presets(false)
                .iter()
                .any(|(_, values)| *values == target)
    }

    /// In simplified Custom mode the boosts follow the single TDP dial.
    pub(crate) fn target(&self, state: &Object, target: Mw, name: &str) -> Mw {
        let ceilings = self.ceilings(state);
        if state.get("advanced_tdp_control") != Some(&Value::Bool(false))
            || !self.is_custom(target, name)
        {
            return self.clamp(target, ceilings);
        }
        let spl = self.clamp((target.0, target.0, target.0), ceilings).0;
        self.clamp((spl, spl + 10_000, spl + 15_000), ceilings)
    }

    /// With "Separate battery presets" Silent, Balanced and Performance run the firmware's battery values on battery.
    /// The preset is named as both panels name it: the saved name while its values match, else whose values they are.
    pub(crate) fn battery_target(&self, state: &Object, target: Mw, name: &str, ac: bool) -> Mw {
        if ac || name == "custom" || !flag(state, "separate_battery_presets") {
            return target;
        }
        let name = self.preset_of(target, name);
        match preset(&self.presets(true), name).filter(|_| PRESET_LADDER.contains(&name)) {
            Some(battery) => self.clamp(battery, self.ceilings(state)),
            None => target,
        }
    }

    /// The preset these values are, the named one first; "" for none.
    fn preset_of<'a>(&self, target: Mw, name: &'a str) -> &'a str {
        let ladder = self.presets(false);
        if preset(&ladder, name) == Some(target) {
            return name;
        }
        let found = ladder.iter().find(|(_, values)| *values == target);
        found.map_or("", |(key, _)| *key)
    }

    /// The values and preset name in use: the profile's (its charger half on the charger), else the global ones.
    pub(crate) fn chosen<'a>(
        &self,
        state: &'a Object,
        profile: Option<&'a Object>,
        ac: bool,
    ) -> (Mw, &'a str) {
        let Some(profile) = profile else {
            return (self.base(state), text(state, "active_preset"));
        };
        match on_ac(profile, ac) {
            true => (
                self.values(profile, "ac_")
                    .unwrap_or_else(|| self.base(profile)),
                text(profile, "ac_preset"),
            ),
            false => (self.base(profile), text(profile, "preset")),
        }
    }

    /// What should run for a game (its profile) or without one.
    pub(crate) fn wanted(&self, state: &Object, profile: Option<&Object>, ac: bool) -> Mw {
        let (values, name) = self.chosen(state, profile, ac);
        self.battery_target(state, self.target(state, values, name), name, ac)
    }

    /// The last applied target.
    pub(crate) fn active(&self, state: &Object) -> Mw {
        let saved = self
            .values(state, "active_")
            .unwrap_or_else(|| self.base(state));
        self.clamp(saved, self.ceilings(state))
    }

    /// What runs, named once for both panels: the applied limits in watts, the preset whose values they are ("custom"
    /// for none), whether those are its battery values, and whether a game's profile runs.
    pub(crate) fn running(&self, state: &Object, profile: Option<&Object>, ac: bool) -> Value {
        let active = self.active(state);
        let (values, name) = self.chosen(state, profile, ac);
        let requested = self.target(state, values, name);
        let mut battery = "";
        if active != requested && self.battery_target(state, requested, name, ac) == active {
            let found = self.presets(true).into_iter().find(|(key, values)| {
                PRESET_LADDER.contains(key) && self.clamp(*values, self.ceilings(state)) == active
            });
            battery = found.map_or("", |(key, _)| key);
        }
        let shown = match battery {
            "" if name != "custom" => self.preset_of(active, name),
            _ => battery,
        };
        let watts = |mw: i64| (mw as f64 / 1000.0).round_ties_even() as i64;
        json!({
            "spl": watts(active.0),
            "sppt": watts(active.1),
            "fppt": watts(active.2),
            "preset": if shown.is_empty() { "custom" } else { shown },
            "battery": !battery.is_empty(),
            "game": profile.is_some(),
        })
    }

    /// Put a profile's two targets inside `ceilings` for good; a changed one is no preset any more.
    pub(crate) fn lower_profile(&self, profile: &mut Object, ceilings: Mw) {
        for prefix in ["", "ac_"] {
            let Some(before) = self.values(profile, prefix) else {
                continue;
            };
            let after = self.clamp(before, ceilings);
            put(profile, prefix, after);
            if after != before {
                profile.insert(format!("{prefix}preset"), json!("custom"));
            }
        }
    }

    /// The settings key with every field valid. The limits keep what the user chose: see [`Limits::values`].
    pub(crate) fn settings(&self, mut state: Object) -> Object {
        for (key, default) in [
            ("enabled", json!(true)),
            ("extras_unlocked", json!(false)),
            ("advanced_tdp_control", json!(true)),
            ("separate_battery_presets", json!(false)),
            (FIELD_CPU_BOOST, Value::Null),
        ] {
            if !state.get(key).is_some_and(Value::is_boolean) {
                state.insert(key.into(), default);
            }
        }
        let epp = canonical_epp_syntax(state.get(FIELD_EPP));
        state.insert(FIELD_EPP.into(), json!(epp));
        let defaults = self.default_target();
        let get =
            |prefix: &str| ["spl", "sppt", "fppt"].map(|key| state.get(&format!("{prefix}{key}")));
        let saved = saved_triplet(get(""), defaults, defaults);
        let active = get("active_");
        let active =
            (active.iter().any(Option::is_some)).then(|| saved_triplet(active, saved, defaults));
        put(&mut state, "", saved);
        if let Some(active) = active {
            put(&mut state, "active_", active);
        }
        let name = safe_label(state.get("active_preset"));
        state.insert("active_preset".into(), json!(name));
        state
    }

    /// The valid profiles. [`MAX_GAME_PROFILES`] limits only new ones: a file above it keeps all of them.
    pub(crate) fn profiles(&self, raw: Object) -> Object {
        let valid = raw.into_iter().filter_map(|(id, profile)| {
            let (id, Value::Object(profile)) = (app_id(&Value::String(id))?, profile) else {
                return None;
            };
            Some((id, Value::Object(self.profile(profile))))
        });
        valid.collect()
    }

    fn profile(&self, mut profile: Object) -> Object {
        let separate = flag(&profile, "ac_separate");
        profile.insert("ac_separate".into(), json!(separate));
        for key in ["preset", "ac_preset"] {
            let name = safe_label(profile.get(key));
            profile.insert(key.into(), json!(name));
        }
        for prefix in ["", "ac_"] {
            if let Some(boost) = profile.get_mut(&format!("{prefix}{FIELD_CPU_BOOST}"))
                && !boost.is_boolean()
            {
                *boost = Value::Null;
            }
            if let Some(epp) = profile.get_mut(&format!("{prefix}{FIELD_EPP}")) {
                *epp = json!(canonical_epp_syntax(Some(epp)));
            }
            let [spl, sppt, fppt] =
                ["spl", "sppt", "fppt"].map(|key| profile.get(&format!("{prefix}{key}")));
            if let Some(spl) = spl.filter(|spl| !spl.is_null()) {
                let [spl, sppt, fppt] = [spl, sppt.unwrap_or(spl), fppt.unwrap_or(spl)];
                let target = saved_triplet(
                    [Some(spl), Some(sppt), Some(fppt)],
                    Mw::default(),
                    self.default_target(),
                );
                put(&mut profile, prefix, target);
            }
        }
        profile
    }
}

/// Why an edit for `app` ("" = Global) no longer fits the game in front.
pub(crate) fn scope_refusal(
    app: &str,
    current: &str,
    expected: Option<&str>,
    stored: bool,
    profiles: &Object,
) -> Option<&'static str> {
    if expected.is_some_and(|expected| expected != current) {
        return Some("foreground game changed");
    }
    if !stored {
        return (!app.is_empty() && app != current).then_some("game is no longer active");
    }
    // a saved profile is edited without hardware writes, so never the running game's
    if app.is_empty() {
        Some("invalid profile request")
    } else if app == current {
        Some("game is running; change its settings as the running game")
    } else if !profiles.contains_key(app) {
        Some("this game has no profile in use")
    } else {
        None
    }
}

/// Whether one more profile may be made.
pub(crate) fn room_for_profile(profiles: &Object, inactive: &Object) -> bool {
    profiles.len() + inactive.len() < MAX_GAME_PROFILES
}
