// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Power limits (firmware attributes, RyzenAdj), CPU boost and energy preference, game profiles.

mod cpu;
pub(crate) mod hw;
mod presets;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use dk::rpc::{fail, ok};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::core::active_app::{app_id, app_id_or_none, reported, scan};
use crate::core::clock::ResumeWatch;
use crate::core::device::{Console, Device};
use crate::core::store::Store;
use crate::core::work::{Monitor, Op};
use crate::core::{Env, Fut, Module};
use crate::diag::{Key, shown};
use cpu::{
    apply_cpu_boost_hw, apply_epp_hw, capture_cpu_boost, capture_epp, compatible_saved_epp,
    cpu_status_shape, validated_epp_request,
};
use hw::{ApplyResult, RaplTracker, RealHw, TdpHw};
use presets::{
    DRIFT_TOLERANCE_WMI_W, EXTRAS_UNAVAILABLE, HARD_MAX_MW, HARD_MIN_MW, MAX_GAME_PROFILES,
    NO_FIRMWARE_TDP, NOT_CONFIRMED, PRESET_LADDER, UNSUPPORTED_MODEL, WMI_KEYS, WmiCaps,
    canonical_epp_str, canonical_epp_syntax, ceilings_mw, clamp_triplet, extras_ceilings_mw,
    extras_supported, limits_match_target, presets_json, presets_table, safe_label,
};

const SETTINGS_KEY_SETTINGS: &str = "settings";
const SETTINGS_KEY_GAME_PROFILES: &str = "game_profiles";
const SETTINGS_KEY_INACTIVE_PROFILES: &str = "inactive_game_profiles";
const SETTINGS_KEY_BASELINE: &str = "baseline";
const FIELD_CPU_BOOST: &str = "cpu_boost_enabled";
const FIELD_EPP: &str = "epp";

const PANEL_ACTIVE_TTL: Duration = Duration::from_secs(90);
const CPU_POWER_DRIFT_CHECK: Duration = Duration::from_secs(60);
const LIMITS_CACHE_TTL: Duration = Duration::from_secs(15);
const WMI_VERIFY_EVERY: Duration = Duration::from_secs(30);
const EXTRAS_FIRMWARE_SETTLE: Duration = Duration::from_secs(1);
const ENFORCE_INTERVAL: Duration = Duration::from_secs(5);
const INFO_INTERVAL: Duration = Duration::from_secs(2);
const AC_SETTLE_GAPS: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(1500),
    Duration::from_millis(3000),
];
const DRIFT_MAX_ATTEMPTS: u32 = 3;

fn tdp_err(msg: impl Into<String>) -> Error {
    Error::new("TdpError", msg)
}

fn answer(res: &ApplyResult, extra: Option<Map<String, Value>>) -> Value {
    if !res.success {
        let msg = if res.stderr.is_empty() {
            NOT_CONFIRMED
        } else {
            &res.stderr
        };
        return fail(msg, None);
    }
    match extra {
        Some(m) if !m.is_empty() => ok(Some(Value::Object(m))),
        _ => ok(None),
    }
}

fn cpu_answer(mut status: Value) -> Value {
    let success = status
        .as_object_mut()
        .and_then(|o| o.remove("success"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if success {
        ok(Some(status))
    } else {
        let msg = status
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(NOT_CONFIRMED)
            .to_owned();
        fail(msg, Some(status))
    }
}

struct Inner {
    store: Option<Store>,
    console: Option<Console>,
    model: Option<String>,
    ready: bool,
    setup_error: String,
    firmware_caps: Option<WmiCaps>,
    ryzenadj_available: bool,
    ryzenadj_unsupported: bool,
    helper_error: String,
    last_source: String,
    applied_mw: Option<(i64, i64, i64)>,
    applied_at: Option<Duration>,
    limits_cache: BTreeMap<String, f64>,
    limits_cache_at: Option<Duration>,
    info_cache: Map<String, Value>,
    info_cache_at: Option<Duration>,
    wmi_verified_at: Option<Duration>,
    wmi_live_limits: Option<(f64, f64)>,
    rapl: RaplTracker,
    current_game_id: String,
    current_ac_online: bool,
    last_cpu_check: Duration,
    panel_active: bool,
    panel_active_at: Option<Duration>,
    frontend_appid: String,
    frontend_appid_at: Option<Duration>,
    drift_target: Option<(i64, i64, i64)>,
    drift_settled: Option<(f64, f64, f64)>,
    drift_attempts: u32,
    drift_profile_lost: bool,
    drift_live: Option<(f64, f64)>,
    transition_key: Option<(String, bool, (i64, i64, i64))>,
    transition_failures: u32,
    transition_retry_at: Duration,
}

impl Inner {
    fn new() -> Self {
        Self {
            store: None,
            console: None,
            model: None,
            ready: false,
            setup_error: String::new(),
            firmware_caps: None,
            ryzenadj_available: false,
            ryzenadj_unsupported: false,
            helper_error: String::new(),
            last_source: String::new(),
            applied_mw: None,
            applied_at: None,
            limits_cache: BTreeMap::new(),
            limits_cache_at: None,
            info_cache: Map::new(),
            info_cache_at: None,
            wmi_verified_at: None,
            wmi_live_limits: None,
            rapl: RaplTracker::new(),
            current_game_id: String::new(),
            current_ac_online: false,
            last_cpu_check: Duration::ZERO,
            panel_active: false,
            panel_active_at: None,
            frontend_appid: String::new(),
            frontend_appid_at: None,
            drift_target: None,
            drift_settled: None,
            drift_attempts: 0,
            drift_profile_lost: false,
            drift_live: None,
            transition_key: None,
            transition_failures: 0,
            transition_retry_at: Duration::ZERO,
        }
    }

    fn supported_model(&self) -> bool {
        self.console.is_some()
    }

    fn is_go2(&self) -> bool {
        self.console == Some(Console::Go2)
    }

    fn extras_allowed(&self, state: &Map<String, Value>) -> bool {
        state.get("extras_unlocked") == Some(&Value::Bool(true))
            && self.ryzenadj_available
            && extras_supported(self.console)
    }

    fn presets(&self, battery: bool) -> BTreeMap<&'static str, (i64, i64, i64)> {
        presets_table(
            self.console,
            self.model.as_deref(),
            self.firmware_caps,
            battery,
        )
    }

    fn defaults(&self) -> Map<String, Value> {
        let balanced = self.presets(false)["balanced"];
        let mut m = Map::new();
        m.insert("spl".into(), json!(balanced.0 * 1000));
        m.insert("sppt".into(), json!(balanced.1 * 1000));
        m.insert("fppt".into(), json!(balanced.2 * 1000));
        m.insert("enabled".into(), json!(true));
        m.insert(FIELD_CPU_BOOST.into(), Value::Null);
        m.insert(FIELD_EPP.into(), Value::Null);
        m
    }

    fn invalidate_limits_cache(&mut self) {
        self.limits_cache.clear();
        self.limits_cache_at = None;
    }

    fn reset_drift(&mut self, want: Option<(i64, i64, i64)>) {
        self.drift_target = want;
        self.drift_settled = None;
        self.drift_attempts = 0;
        self.drift_profile_lost = false;
        self.drift_live = None;
    }

    fn panel_is_active(&self, now: Duration) -> bool {
        self.panel_active
            && self
                .panel_active_at
                .is_some_and(|at| now.saturating_sub(at) < PANEL_ACTIVE_TTL)
    }
}

#[derive(Clone)]
struct Worker {
    inner: Arc<Mutex<Inner>>,
    mutation_lock: Arc<Mutex<()>>,
    apply_lock: Arc<Mutex<()>>,
    hw: Arc<dyn TdpHw>,
}

impl Worker {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open_store(&self, env: &Env) -> Result<Store, Error> {
        let mut g = self.lock();
        let reopen = g.store.as_ref().is_none_or(|s| s.lost().is_some());
        if reopen {
            g.store = Some(Store::open(&env.diag, &env.settings, "tdp_settings"));
        }
        let store = g.store.as_ref().unwrap().clone();
        if let Some(err) = store.lost() {
            return Err(tdp_err(format!(
                "TDP settings recovery failed; saved power controls were left untouched. {err}"
            )));
        }
        Ok(store)
    }

    fn read_map(
        &self,
        env: &Env,
        key: &str,
        default: Map<String, Value>,
    ) -> Result<Map<String, Value>, Error> {
        let store = self.open_store(env)?;
        match store.get(key)? {
            Some(Value::Object(m)) => Ok(m),
            _ => Ok(default),
        }
    }

    fn write_keys_or_rollback(
        &self,
        op: &Op,
        pairs: &[(&str, Value)],
        prev_state: &Map<String, Value>,
        prev_applied: Option<(i64, i64, i64)>,
    ) -> Result<(), Error> {
        match self.write_keys(&op.env, pairs) {
            Ok(()) => Ok(()),
            Err(exc) => {
                if let Some((spl, sppt, fppt)) = prev_applied {
                    let _ = self.apply_limits_with_cpu(op, prev_state, spl, sppt, fppt, None);
                } else {
                    let _ = self.restore_defaults_locked(op);
                }
                Err(exc)
            }
        }
    }

    fn write_keys(&self, env: &Env, pairs: &[(&str, Value)]) -> Result<(), Error> {
        let store = self.open_store(env)?;
        for (k, v) in pairs {
            store.set(k, v.clone())?;
        }
        store.commit()?;
        Ok(())
    }

    fn refresh_caps(&self, op: &Op) -> Option<WmiCaps> {
        let caps = self.hw.wmi_caps(op);
        if caps.is_some() {
            self.lock().firmware_caps = caps;
        }
        caps
    }

    fn allowed_ceilings_mw(&self, op: &Op, state: &Map<String, Value>) -> (i64, i64, i64) {
        let std = ceilings_mw(self.refresh_caps(op));
        if self.lock().extras_allowed(state) {
            extras_ceilings_mw(std)
        } else {
            std
        }
    }

    fn shown_ceilings_mw(&self, state: &Map<String, Value>) -> (i64, i64, i64) {
        let g = self.lock();
        let std = ceilings_mw(g.firmware_caps);
        if g.extras_allowed(state) {
            extras_ceilings_mw(std)
        } else {
            std
        }
    }

    fn clamp_with_caps(
        &self,
        spl: i64,
        sppt: i64,
        fppt: i64,
        ceilings: (i64, i64, i64),
    ) -> (i64, i64, i64) {
        let mins = self
            .lock()
            .firmware_caps
            .map_or((HARD_MIN_MW, HARD_MIN_MW, HARD_MIN_MW), |c| c.mins_mw());
        clamp_triplet(spl, sppt, fppt, mins, ceilings)
    }

    /// TDP 1: loading settings and profiles clamps ONLY to hard safety bounds (5–50 W)
    /// and ordering (spl <= sppt <= fppt), NEVER to a transient firmware ceiling.
    /// Live ceiling clamping happens only when applying to hardware or locking Extras off.
    fn load_settings(&self, env: &Env) -> Result<Map<String, Value>, Error> {
        let defaults = self.lock().defaults();
        let mut s = self.read_map(env, SETTINGS_KEY_SETTINGS, defaults.clone())?;
        for (k, def) in [
            ("enabled", Value::Bool(true)),
            ("extras_unlocked", Value::Bool(false)),
            ("advanced_tdp_control", Value::Bool(true)),
            ("separate_battery_presets", Value::Bool(false)),
            (FIELD_CPU_BOOST, Value::Null),
        ] {
            if !s.get(k).is_some_and(Value::is_boolean) {
                s.insert(k.into(), def);
            }
        }
        let epp = canonical_epp_syntax(s.get(FIELD_EPP));
        s.insert(
            FIELD_EPP.into(),
            epp.map(Value::String).unwrap_or(Value::Null),
        );

        let hard = (HARD_MAX_MW, HARD_MAX_MW, HARD_MAX_MW);
        let mins = (HARD_MIN_MW, HARD_MIN_MW, HARD_MIN_MW);
        let d_spl = defaults["spl"].as_i64().unwrap_or(16_000);
        let d_sppt = defaults["sppt"].as_i64().unwrap_or(25_000);
        let d_fppt = defaults["fppt"].as_i64().unwrap_or(30_000);
        let (spl, sppt, fppt) = clamp_triplet(
            s.get("spl").and_then(Value::as_i64).unwrap_or(d_spl),
            s.get("sppt").and_then(Value::as_i64).unwrap_or(d_sppt),
            s.get("fppt").and_then(Value::as_i64).unwrap_or(d_fppt),
            mins,
            hard,
        );
        s.insert("spl".into(), json!(spl));
        s.insert("sppt".into(), json!(sppt));
        s.insert("fppt".into(), json!(fppt));

        if s.contains_key("active_spl")
            || s.contains_key("active_sppt")
            || s.contains_key("active_fppt")
        {
            let (aspl, asppt, afppt) = clamp_triplet(
                s.get("active_spl").and_then(Value::as_i64).unwrap_or(spl),
                s.get("active_sppt").and_then(Value::as_i64).unwrap_or(sppt),
                s.get("active_fppt").and_then(Value::as_i64).unwrap_or(fppt),
                mins,
                hard,
            );
            s.insert("active_spl".into(), json!(aspl));
            s.insert("active_sppt".into(), json!(asppt));
            s.insert("active_fppt".into(), json!(afppt));
        }
        let preset = safe_label(s.get("active_preset"));
        s.insert("active_preset".into(), json!(preset));
        Ok(s)
    }

    fn normalise_profiles(&self, raw: Map<String, Value>) -> Map<String, Value> {
        let hard = (HARD_MAX_MW, HARD_MAX_MW, HARD_MAX_MW);
        let mins = (HARD_MIN_MW, HARD_MIN_MW, HARD_MIN_MW);
        let mut out = Map::new();
        for (raw_id, val) in raw {
            let Some(id) = app_id(&Value::String(raw_id)) else {
                continue;
            };
            let Some(obj) = val.as_object() else {
                continue;
            };
            let mut p = obj.clone();
            let ac_sep = p.get("ac_separate") == Some(&Value::Bool(true));
            p.insert("ac_separate".into(), json!(ac_sep));
            let preset = safe_label(p.get("preset"));
            let ac_preset = safe_label(p.get("ac_preset"));
            p.insert("preset".into(), json!(preset));
            p.insert("ac_preset".into(), json!(ac_preset));
            for prefix in ["", "ac_"] {
                let bk = format!("{prefix}{FIELD_CPU_BOOST}");
                if p.contains_key(&bk) && !p.get(&bk).is_some_and(Value::is_boolean) {
                    p.insert(bk, Value::Null);
                }
                let ek = format!("{prefix}{FIELD_EPP}");
                if p.contains_key(&ek) {
                    let norm = canonical_epp_syntax(p.get(&ek));
                    p.insert(ek, norm.map(Value::String).unwrap_or(Value::Null));
                }
            }
            clamp_profile_triplets(&mut p, mins, hard, false);
            out.insert(id, Value::Object(p));
        }
        out
    }

    fn load_profiles(&self, env: &Env) -> Result<Map<String, Value>, Error> {
        let raw = self.read_map(env, SETTINGS_KEY_GAME_PROFILES, Map::new())?;
        Ok(self.normalise_profiles(raw))
    }

    fn load_inactive_profiles(&self, env: &Env) -> Result<Map<String, Value>, Error> {
        let raw = self.read_map(env, SETTINGS_KEY_INACTIVE_PROFILES, Map::new())?;
        Ok(self.normalise_profiles(raw))
    }

    fn running_appid(&self, env: &Env) -> String {
        let (app, at) = {
            let g = self.lock();
            (g.frontend_appid.clone(), g.frontend_appid_at)
        };
        reported(&app, at, env.clock.now()).unwrap_or_else(|| scan(&env.root))
    }

    fn is_custom_preset(&self, spl: i64, sppt: i64, fppt: i64, preset: &str) -> bool {
        if preset == "custom" {
            return true;
        }
        let table = self.lock().presets(false);
        !table
            .values()
            .any(|&(a, b, c)| (a * 1000, b * 1000, c * 1000) == (spl, sppt, fppt))
    }

    fn target_for_preset(
        &self,
        state: &Map<String, Value>,
        spl: i64,
        sppt: i64,
        fppt: i64,
        preset: &str,
        ceilings: (i64, i64, i64),
    ) -> (i64, i64, i64) {
        let adv = state
            .get("advanced_tdp_control")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if adv || !self.is_custom_preset(spl, sppt, fppt, preset) {
            return self.clamp_with_caps(spl, sppt, fppt, ceilings);
        }
        let s = self.clamp_with_caps(spl, spl, spl, ceilings).0;
        self.clamp_with_caps(s, s + 10_000, s + 15_000, ceilings)
    }

    fn battery_target(
        &self,
        state: &Map<String, Value>,
        target: (i64, i64, i64),
        preset: &str,
        ac_online: bool,
        ceilings: (i64, i64, i64),
    ) -> (i64, i64, i64) {
        if state.get("separate_battery_presets") != Some(&Value::Bool(true))
            || preset == "custom"
            || ac_online
        {
            return target;
        }
        let ladder = self.lock().presets(false);
        let matched = if ladder
            .get(preset)
            .is_some_and(|&(a, b, c)| (a * 1000, b * 1000, c * 1000) == target)
        {
            Some(preset)
        } else {
            ladder
                .iter()
                .find(|&(_, &(a, b, c))| (a * 1000, b * 1000, c * 1000) == target)
                .map(|(k, _)| *k)
        };
        let Some(name) = matched.filter(|n| PRESET_LADDER.contains(n)) else {
            return target;
        };
        let bat = self.lock().presets(true)[name];
        self.clamp_with_caps(bat.0 * 1000, bat.1 * 1000, bat.2 * 1000, ceilings)
    }

    fn pick_profile_values(&self, p: &Map<String, Value>, ac_online: bool) -> (i64, i64, i64) {
        let def = self.lock().defaults();
        let d_spl = def["spl"].as_i64().unwrap_or(16_000);
        let d_sppt = def["sppt"].as_i64().unwrap_or(25_000);
        let d_fppt = def["fppt"].as_i64().unwrap_or(30_000);
        if ac_online
            && p.get("ac_separate") == Some(&Value::Bool(true))
            && let Some(ac_spl) = p.get("ac_spl").and_then(Value::as_i64)
        {
            return (
                ac_spl,
                p.get("ac_sppt")
                    .and_then(Value::as_i64)
                    .or_else(|| p.get("sppt").and_then(Value::as_i64))
                    .unwrap_or(d_sppt),
                p.get("ac_fppt")
                    .and_then(Value::as_i64)
                    .or_else(|| p.get("fppt").and_then(Value::as_i64))
                    .unwrap_or(d_fppt),
            );
        }
        (
            p.get("spl").and_then(Value::as_i64).unwrap_or(d_spl),
            p.get("sppt").and_then(Value::as_i64).unwrap_or(d_sppt),
            p.get("fppt").and_then(Value::as_i64).unwrap_or(d_fppt),
        )
    }

    fn profile_target(
        &self,
        op: &Op,
        state: &Map<String, Value>,
        p: &Map<String, Value>,
        ac_online: bool,
    ) -> (i64, i64, i64) {
        let preset_key = if ac_online && p.get("ac_separate") == Some(&Value::Bool(true)) {
            "ac_preset"
        } else {
            "preset"
        };
        let preset = p.get(preset_key).and_then(Value::as_str).unwrap_or("");
        let (spl, sppt, fppt) = self.pick_profile_values(p, ac_online);
        let ceilings = self.allowed_ceilings_mw(op, state);
        let t = self.target_for_preset(state, spl, sppt, fppt, preset, ceilings);
        self.battery_target(state, t, preset, ac_online, ceilings)
    }

    fn global_triplet(
        &self,
        op: &Op,
        state: &Map<String, Value>,
        ac_online: bool,
    ) -> (i64, i64, i64) {
        let preset = state
            .get("active_preset")
            .and_then(Value::as_str)
            .unwrap_or("");
        let spl = state.get("spl").and_then(Value::as_i64).unwrap_or(16_000);
        let sppt = state.get("sppt").and_then(Value::as_i64).unwrap_or(25_000);
        let fppt = state.get("fppt").and_then(Value::as_i64).unwrap_or(30_000);
        let ceilings = self.allowed_ceilings_mw(op, state);
        let t = self.target_for_preset(state, spl, sppt, fppt, preset, ceilings);
        self.battery_target(state, t, preset, ac_online, ceilings)
    }

    fn active_triplet(
        &self,
        state: &Map<String, Value>,
        ceilings: (i64, i64, i64),
    ) -> (i64, i64, i64) {
        let spl = state
            .get("active_spl")
            .or_else(|| state.get("spl"))
            .and_then(Value::as_i64)
            .unwrap_or(16_000);
        let sppt = state
            .get("active_sppt")
            .or_else(|| state.get("sppt"))
            .and_then(Value::as_i64)
            .unwrap_or(25_000);
        let fppt = state
            .get("active_fppt")
            .or_else(|| state.get("fppt"))
            .and_then(Value::as_i64)
            .unwrap_or(30_000);
        self.clamp_with_caps(spl, sppt, fppt, ceilings)
    }

    fn running_info(&self, env: &Env, state: &Map<String, Value>) -> Value {
        let ceilings = self.shown_ceilings_mw(state);
        let active = self.active_triplet(state, ceilings);
        let app = self.running_appid(env);
        let profiles = self.load_profiles(env).unwrap_or_default();
        let profile = (!app.is_empty())
            .then(|| profiles.get(&app).and_then(Value::as_object))
            .flatten();
        let ac_online = self.lock().current_ac_online;
        let (preset, vals) = if let Some(p) = profile {
            let pk = if ac_online && p.get("ac_separate") == Some(&Value::Bool(true)) {
                "ac_preset"
            } else {
                "preset"
            };
            (
                p.get(pk).and_then(Value::as_str).unwrap_or("").to_owned(),
                self.pick_profile_values(p, ac_online),
            )
        } else {
            (
                state
                    .get("active_preset")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                (
                    state.get("spl").and_then(Value::as_i64).unwrap_or(16_000),
                    state.get("sppt").and_then(Value::as_i64).unwrap_or(25_000),
                    state.get("fppt").and_then(Value::as_i64).unwrap_or(30_000),
                ),
            )
        };
        let requested = self.target_for_preset(state, vals.0, vals.1, vals.2, &preset, ceilings);
        let bat_target = self.battery_target(state, requested, &preset, ac_online, ceilings);
        let mut battery_name = "";
        if bat_target == active && active != requested {
            let btable = self.lock().presets(true);
            for k in PRESET_LADDER {
                let b = btable[k];
                if self.clamp_with_caps(b.0 * 1000, b.1 * 1000, b.2 * 1000, ceilings) == active {
                    battery_name = k;
                    break;
                }
            }
        }
        let mut name = battery_name.to_owned();
        if name.is_empty() && preset != "custom" {
            let ladder = self.lock().presets(false);
            if ladder
                .get(preset.as_str())
                .is_some_and(|&(a, b, c)| (a * 1000, b * 1000, c * 1000) == active)
            {
                name = preset;
            } else if let Some((k, _)) = ladder
                .iter()
                .find(|&(_, &(a, b, c))| (a * 1000, b * 1000, c * 1000) == active)
            {
                name = (*k).to_owned();
            }
        }
        json!({
            "spl": (active.0 as f64 / 1000.0).round() as i64,
            "sppt": (active.1 as f64 / 1000.0).round() as i64,
            "fppt": (active.2 as f64 / 1000.0).round() as i64,
            "preset": if name.is_empty() { "custom" } else { &name },
            "battery": !battery_name.is_empty(),
            "game": profile.is_some(),
        })
    }

    fn capture_baseline(&self, op: &Op) {
        let Ok(store) = self.open_store(&op.env) else {
            return;
        };
        let Ok(Some(Value::Object(marker))) = store.get(SETTINGS_KEY_BASELINE) else {
            return;
        };
        if marker.get("pending") != Some(&Value::Bool(true)) {
            return;
        }
        if let Some(after_boot) = marker.get("after_boot").and_then(Value::as_str) {
            let boot_id =
                std::fs::read_to_string(op.env.root.path("proc/sys/kernel/random/boot_id"))
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .unwrap_or_default();
            if after_boot.is_empty() || boot_id.is_empty() || boot_id == after_boot {
                return;
            }
        }
        let profile = self
            .hw
            .profile_read(op)
            .filter(|p| !p.is_empty() && p != "custom");
        let boost = self.read_cpu_baseline(&op.env, FIELD_CPU_BOOST);
        let epp = self.read_cpu_baseline(&op.env, FIELD_EPP);
        let _ = store.set(
            SETTINGS_KEY_BASELINE,
            json!({
                "platform_profile": profile,
                FIELD_CPU_BOOST: boost,
                FIELD_EPP: epp,
            }),
        );
        let _ = store.commit();
    }

    fn migrate(&self, env: &Env) -> Result<(), Error> {
        let store = self.open_store(env)?;
        if store.get(SETTINGS_KEY_BASELINE)?.is_none() {
            let fresh = store.get(SETTINGS_KEY_SETTINGS)?.is_none()
                && store.get(SETTINGS_KEY_GAME_PROFILES)?.is_none();
            let marker = if fresh {
                json!({"pending": true})
            } else {
                let boot_id =
                    std::fs::read_to_string(env.root.path("proc/sys/kernel/random/boot_id"))
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .unwrap_or_default();
                json!({"pending": true, "after_boot": boot_id})
            };
            store.set(SETTINGS_KEY_BASELINE, marker)?;
            store.commit()?;
        }
        Ok(())
    }

    fn read_cpu_baseline(&self, env: &Env, field: &str) -> Value {
        let supported = self.lock().supported_model();
        if field == FIELD_CPU_BOOST {
            let cap = capture_cpu_boost(&env.root, self.hw.cpu_io(), supported);
            if cap.can_set
                && let Some(en) = cap.enabled
            {
                return Value::Bool(en);
            }
        } else {
            let cap = capture_epp(&env.root, self.hw.cpu_io(), supported);
            if cap.can_set
                && let Some(val) = cap.value
                && canonical_epp_str(&val).is_some()
            {
                return Value::String(val);
            }
        }
        Value::Null
    }

    fn apply_limits(
        &self,
        op: &Op,
        spl_mw: i64,
        sppt_mw: i64,
        fppt_mw: i64,
        extras: bool,
    ) -> ApplyResult {
        if !self.lock().supported_model() {
            return ApplyResult::fail(UNSUPPORTED_MODEL);
        }
        self.capture_baseline(op);
        let _guard = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        let caps = self.refresh_caps(op);
        let std = ceilings_mw(caps);
        let (console, ryzenadj_avail) = {
            let g = self.lock();
            (g.console, g.ryzenadj_available)
        };
        let ceil = if extras && extras_supported(console) {
            extras_ceilings_mw(std)
        } else {
            std
        };
        let (spl_mw, sppt_mw, fppt_mw) = self.clamp_with_caps(spl_mw, sppt_mw, fppt_mw, ceil);
        let (spl_w, sppt_w, fppt_w) = (spl_mw / 1000, sppt_mw / 1000, fppt_mw / 1000);

        let (source, result) = if let Some(c) = caps {
            if c.contains_w(spl_w, sppt_w, fppt_w) {
                ("wmi", self.hw.apply_wmi(op, spl_w, sppt_w, fppt_w))
            } else if !ryzenadj_avail {
                (
                    "ryzenadj",
                    ApplyResult::fail("verified ryzenadj is unavailable"),
                )
            } else {
                let wmi_w = (
                    spl_w.min(c.spl.1),
                    sppt_w.min(c.sppt.1),
                    fppt_w.min(c.fppt.1),
                );
                let pre = if self.hw.profile_read(op).as_deref() == Some("custom")
                    && self.hw.wmi_read_current(op) == Some(wmi_w)
                {
                    ApplyResult::ok()
                } else {
                    let r = self.hw.apply_wmi(op, wmi_w.0, wmi_w.1, wmi_w.2);
                    if r.success {
                        let _ = op.pause(EXTRAS_FIRMWARE_SETTLE);
                    }
                    r
                };
                if pre.success {
                    (
                        "ryzenadj",
                        self.hw.ryzenadj_apply(op, spl_mw, sppt_mw, fppt_mw),
                    )
                } else {
                    ("ryzenadj", pre)
                }
            }
        } else if console == Some(Console::Go2) {
            (
                "ryzenadj",
                self.hw.ryzenadj_apply(op, spl_mw, sppt_mw, fppt_mw),
            )
        } else {
            ("", ApplyResult::fail(NO_FIRMWARE_TDP))
        };

        if result.success {
            let mut g = self.lock();
            g.last_source = source.to_owned();
            g.applied_mw = Some((spl_mw, sppt_mw, fppt_mw));
            g.applied_at = Some(op.env.clock.now());
            g.invalidate_limits_cache();
        }
        result
    }

    fn read_limits(&self, op: &Op) -> BTreeMap<String, f64> {
        let last_src = self.lock().last_source.clone();
        if last_src == "wmi"
            && let Some((a, b, c)) = self.hw.wmi_read_current(op)
        {
            let mut m = BTreeMap::new();
            m.insert("spl_limit".into(), a as f64);
            m.insert("sppt_limit".into(), b as f64);
            m.insert("fppt_limit".into(), c as f64);
            return m;
        }
        let now = op.env.clock.now();
        {
            let g = self.lock();
            if !g.limits_cache.is_empty()
                && g.limits_cache_at
                    .is_some_and(|at| now.saturating_sub(at) < LIMITS_CACHE_TTL)
            {
                return g.limits_cache.clone();
            }
        }
        let parsed = self.hw.ryzenadj_info(op);
        if !parsed.is_empty() {
            let mut g = self.lock();
            g.limits_cache = parsed.clone();
            g.limits_cache_at = Some(now);
        }
        parsed
    }

    fn refresh_info_cache(&self, op: &Op) {
        let values = self.read_limits(op);
        let now = op.env.clock.now();
        let watts = self
            .hw
            .rapl_energy(&op.env.root)
            .and_then(|(e, max_r)| self.lock().rapl.sample(e, max_r, now));
        let mut g = self.lock();
        g.info_cache_at = Some(now);
        g.info_cache.clear();
        for (k, v) in values {
            g.info_cache.insert(k, json!(v));
        }
        if let Some(w) = watts {
            g.info_cache
                .insert("package_draw".into(), json!((w * 10.0).round() / 10.0));
        }
        let src = if g.last_source.is_empty() {
            "wmi".to_owned()
        } else {
            g.last_source.clone()
        };
        g.info_cache.insert("source".into(), json!(src));
    }

    fn apply_saved_cpu_power(&self, op: &Op, state: &Map<String, Value>) -> Vec<String> {
        let supported = self.lock().supported_model();
        let (boost, epp) = self.effective_cpu_for_running(op, state);
        if boost.is_some() || epp.is_some() {
            self.capture_baseline(op);
        }
        let mut errors = Vec::new();
        if let Some(b) = boost {
            let out =
                apply_cpu_boost_hw(&op.env.root, self.hw.cpu_io(), &op.env.diag, supported, b);
            if !out.success {
                errors.push(out.error);
            }
        }
        if let Some(e) = epp {
            let out = apply_epp_hw(&op.env.root, self.hw.cpu_io(), &op.env.diag, supported, &e);
            if !out.success {
                errors.push(out.error);
            }
        }
        errors
    }

    fn effective_cpu_for_running(
        &self,
        op: &Op,
        state: &Map<String, Value>,
    ) -> (Option<bool>, Option<String>) {
        let env = &op.env;
        let mut boost = state.get(FIELD_CPU_BOOST).and_then(Value::as_bool);
        let mut epp = canonical_epp_syntax(state.get(FIELD_EPP));
        if state
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            let app = self.running_appid(env);
            if !app.is_empty()
                && let Ok(profiles) = self.load_profiles(env)
                && let Some(p) = profiles.get(&app).and_then(Value::as_object)
            {
                let ac_online = self.hw.read_ac_online(op);
                self.lock().current_ac_online = ac_online;
                let ac = p.get("ac_separate") == Some(&Value::Bool(true)) && ac_online;
                let (pb, pe) = effective_cpu_values(state, Some(p), ac);
                boost = pb;
                epp = pe;
            }
        }
        (boost, epp)
    }

    fn apply_limits_with_cpu(
        &self,
        op: &Op,
        state: &Map<String, Value>,
        spl: i64,
        sppt: i64,
        fppt: i64,
        reason: Option<&str>,
    ) -> (ApplyResult, Vec<String>) {
        let extras = self.lock().extras_allowed(state);
        let res = self.apply_limits(op, spl, sppt, fppt, extras);
        if res.success {
            let (src, applied) = {
                let g = self.lock();
                (
                    g.last_source.clone(),
                    g.applied_mw.unwrap_or((spl, sppt, fppt)),
                )
            };
            let mut ev = op
                .env
                .diag
                .event("tdp", "limits_applied")
                .with(Key::Source, src)
                .with(Key::Spl, applied.0 / 1000)
                .with(Key::Sppt, applied.1 / 1000)
                .with(Key::Fppt, applied.2 / 1000);
            if let Some(r) = reason {
                ev = ev.with(Key::Reason, r);
            }
            ev.log();
        }
        let cpu_errs = self.apply_saved_cpu_power(op, state);
        (res, cpu_errs)
    }

    fn enforce_target(&self, op: &Op, want: (i64, i64, i64)) {
        {
            let mut g = self.lock();
            if g.drift_target != Some(want) {
                g.reset_drift(Some(want));
            }
        }
        let now = op.env.clock.now();
        let cached_info = {
            let g = self.lock();
            if g.panel_is_active(now)
                && g.info_cache_at
                    .zip(g.applied_at)
                    .is_some_and(|(i, a)| i > a)
            {
                let mut m = BTreeMap::new();
                for k in ["spl_limit", "sppt_limit", "fppt_limit"] {
                    if let Some(v) = g.info_cache.get(k).and_then(Value::as_f64) {
                        m.insert(k.to_owned(), v);
                    }
                }
                m
            } else {
                BTreeMap::new()
            }
        };
        let parsed = if cached_info.len() == 3 {
            cached_info
        } else {
            self.read_limits(op)
        };
        let (Some(&cur_spl), Some(&cur_sppt), Some(&cur_fppt)) = (
            parsed.get("spl_limit"),
            parsed.get("sppt_limit"),
            parsed.get("fppt_limit"),
        ) else {
            return;
        };
        let cur = (cur_spl, cur_sppt, cur_fppt);
        let want_w = (
            want.0 as f64 / 1000.0,
            want.1 as f64 / 1000.0,
            want.2 as f64 / 1000.0,
        );
        let last_src = self.lock().last_source.clone();

        let profile_lost = last_src == "wmi"
            && self.hw.profile_exists(&op.env.root)
            && self.hw.profile_read(op).as_deref() != Some("custom");

        let overridden = if last_src == "wmi" && self.lock().ryzenadj_available {
            let should_check = self
                .lock()
                .wmi_verified_at
                .is_none_or(|at| now.saturating_sub(at) >= WMI_VERIFY_EVERY);
            if should_check {
                self.lock().wmi_verified_at = Some(now);
                let live = self.hw.ryzenadj_info(op);
                if let (Some(&sp), Some(&fp)) = (live.get("sppt_limit"), live.get("fppt_limit")) {
                    self.lock().wmi_live_limits = Some((sp, fp));
                    Some(
                        (sp - want_w.1).abs() > DRIFT_TOLERANCE_WMI_W
                            || (fp - want_w.2).abs() > DRIFT_TOLERANCE_WMI_W,
                    )
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            Some(false)
        };

        let live = match overridden {
            Some(true) => self.lock().wmi_live_limits,
            None => self.lock().drift_live,
            Some(false) => None,
        };

        {
            let mut g = self.lock();
            if let Some(settled) = g.drift_settled {
                let same_limits = limits_match_target(cur, settled, &last_src);
                let same_live = match (live, g.drift_live) {
                    (None, None) => true,
                    (Some(a), Some(b)) => {
                        (a.0 - b.0).abs() <= DRIFT_TOLERANCE_WMI_W
                            && (a.1 - b.1).abs() <= DRIFT_TOLERANCE_WMI_W
                    }
                    _ => false,
                };
                if same_limits && profile_lost == g.drift_profile_lost && same_live {
                    return;
                }
                g.drift_settled = None;
                g.drift_attempts = 0;
            }
            if !profile_lost
                && overridden != Some(true)
                && limits_match_target(cur, want_w, &last_src)
            {
                if last_src != "wmi" || overridden == Some(false) || g.drift_live.is_none() {
                    g.drift_attempts = 0;
                    g.drift_profile_lost = false;
                    g.drift_live = None;
                }
                return;
            }
            g.drift_profile_lost = profile_lost;
            g.drift_live = live;
            if g.drift_attempts >= DRIFT_MAX_ATTEMPTS {
                g.drift_settled = Some(cur);
                return;
            }
            g.drift_attempts += 1;
        }

        if let Ok(state) = self.load_settings(&op.env) {
            let (res, _) =
                self.apply_limits_with_cpu(op, &state, want.0, want.1, want.2, Some("drift"));
            if !res.success {
                let attempts = self.lock().drift_attempts;
                let mut ev = op
                    .env
                    .diag
                    .event("tdp", "drift_apply_failed")
                    .with(Key::Reason, "hardware_unconfirmed")
                    .with(Key::Count, attempts as i64)
                    .repeat();
                if attempts > 1 {
                    ev = ev.warning();
                }
                ev.log();
            }
        }
    }

    fn restore_defaults_locked(&self, op: &Op) -> ApplyResult {
        if !self.lock().supported_model() {
            return ApplyResult::ok();
        }
        self.capture_baseline(op);
        let saved = self
            .read_map(&op.env, SETTINGS_KEY_BASELINE, Map::new())
            .ok()
            .filter(|b| b.get("pending") != Some(&Value::Bool(true)))
            .and_then(|b| {
                b.get("platform_profile")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let _guard = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.lock().reset_drift(None);
        if self.hw.profile_exists(&op.env.root) {
            let choices = self.hw.profile_choices(&op.env.root);
            let target = saved
                .as_deref()
                .filter(|s| *s != "custom" && choices.iter().any(|c| c == s))
                .unwrap_or("balanced");
            if !self.hw.profile_write(op, target)
                || self.hw.profile_read(op).as_deref() != Some(target)
            {
                return ApplyResult::fail(format!(
                    "{} firmware profile was not confirmed",
                    capitalize(target)
                ));
            }
            let mut g = self.lock();
            g.last_source.clear();
            g.applied_mw = None;
            g.applied_at = None;
            g.invalidate_limits_cache();
            return ApplyResult::ok();
        }
        if !self.lock().is_go2() {
            return ApplyResult::ok();
        }
        let res = self.hw.ryzenadj_max_performance(op);
        if res.success {
            let mut g = self.lock();
            g.last_source.clear();
            g.applied_mw = None;
            g.applied_at = None;
            g.invalidate_limits_cache();
        }
        res
    }

    fn release_controls_locked(&self, op: &Op) -> Result<(), Error> {
        if !self.lock().supported_model() {
            return Ok(());
        }
        let state = self.load_settings(&op.env)?;
        let profiles = self.load_profiles(&op.env)?;
        self.capture_baseline(op);
        let baseline = self
            .read_map(&op.env, SETTINGS_KEY_BASELINE, Map::new())
            .ok()
            .filter(|b| b.get("pending") != Some(&Value::Bool(true)))
            .unwrap_or_default();
        let boost_base = baseline
            .get(FIELD_CPU_BOOST)
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let epp_base = canonical_epp_syntax(baseline.get(FIELD_EPP))
            .unwrap_or_else(|| "balance_performance".into());
        let supported = self.lock().supported_model();

        let mut errors = Vec::new();
        if state
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            let r = self.restore_defaults_locked(op);
            if !r.success {
                errors.push(format!("TDP: {}", r.stderr));
            }
        }
        let any_key = |keys: &[&str]| -> bool {
            let check = |m: &Map<String, Value>| {
                keys.iter().any(|k| m.get(*k).is_some_and(|v| !v.is_null()))
            };
            check(&state) || profiles.values().filter_map(Value::as_object).any(check)
        };
        if any_key(&["cpu_boost_enabled", "ac_cpu_boost_enabled"]) {
            let r = apply_cpu_boost_hw(
                &op.env.root,
                self.hw.cpu_io(),
                &op.env.diag,
                supported,
                boost_base,
            );
            if !r.success {
                errors.push(format!("CPU Boost: {}", r.error));
            }
        }
        if any_key(&["epp", "ac_epp"]) {
            let r = apply_epp_hw(
                &op.env.root,
                self.hw.cpu_io(),
                &op.env.diag,
                supported,
                &epp_base,
            );
            if !r.success {
                errors.push(format!("EPP: {}", r.error));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(tdp_err(errors.join("; ")))
        }
    }

    fn enforce_pass_sync(&self, op: &Op, resumed: bool) -> Result<Option<bool>, Error> {
        let _guard = self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
        let state = self.load_settings(&op.env)?;
        let now = op.env.clock.now();
        if resumed {
            let mut g = self.lock();
            g.transition_key = None;
            g.invalidate_limits_cache();
            g.rapl.reset();
            g.current_game_id = "\x00".into();
        }
        let need_cpu_check =
            resumed || now.saturating_sub(self.lock().last_cpu_check) >= CPU_POWER_DRIFT_CHECK;
        if need_cpu_check {
            let _ = self.apply_saved_cpu_power(op, &state);
            self.lock().last_cpu_check = now;
        }
        if state.get("enabled") != Some(&Value::Bool(true)) {
            return Ok(None);
        }

        let app = self.running_appid(&op.env);
        let ac_now = self.hw.read_ac_online(op);
        let (prev_game, prev_ac) = {
            let mut g = self.lock();
            let prev_g = g.current_game_id.clone();
            let prev_a = g.current_ac_online;
            g.current_ac_online = ac_now;
            (prev_g, prev_a)
        };
        let ac_changed = ac_now != prev_ac;
        let game_changed = app != prev_game;

        if game_changed || ac_changed {
            let profiles = self.load_profiles(&op.env)?;
            let target = if !app.is_empty()
                && let Some(p) = profiles.get(&app).and_then(Value::as_object)
            {
                self.profile_target(op, &state, p, ac_now)
            } else {
                self.global_triplet(op, &state, ac_now)
            };
            let key = (app.clone(), ac_now, target);
            let skip = {
                let mut g = self.lock();
                if g.transition_key.as_ref() != Some(&key) {
                    g.transition_key = Some(key);
                    g.transition_failures = 0;
                    g.transition_retry_at = Duration::ZERO;
                }
                now < g.transition_retry_at
            };
            if !skip {
                let (res, _) = self.apply_limits_with_cpu(
                    op,
                    &state,
                    target.0,
                    target.1,
                    target.2,
                    Some(if ac_changed && !game_changed {
                        "ac"
                    } else if !app.is_empty() {
                        "game"
                    } else {
                        "global"
                    }),
                );
                if res.success {
                    let mut updated = state;
                    updated.insert("active_spl".into(), json!(target.0));
                    updated.insert("active_sppt".into(), json!(target.1));
                    updated.insert("active_fppt".into(), json!(target.2));
                    let _ = self
                        .write_keys(&op.env, &[(SETTINGS_KEY_SETTINGS, Value::Object(updated))]);
                    let mut g = self.lock();
                    g.transition_failures = 0;
                    g.transition_retry_at = Duration::ZERO;
                    g.current_game_id = app;
                } else {
                    let mut g = self.lock();
                    g.transition_failures += 1;
                    let delay = if g.transition_failures >= 3 {
                        Duration::from_secs(60)
                    } else {
                        Duration::from_secs(5)
                    };
                    g.transition_retry_at = now + delay;
                    g.current_game_id = "\x00".into();
                }
            }
            return Ok(ac_changed.then_some(ac_now));
        }

        let ceilings = self.allowed_ceilings_mw(op, &state);
        let active = self.active_triplet(&state, ceilings);
        self.enforce_target(op, active);
        Ok(None)
    }

    fn cpu_scoped_status(
        &self,
        env: &Env,
        app: &str,
        ac_profile: bool,
        op_success: Option<bool>,
        op_error: &str,
    ) -> Result<Value, Error> {
        let supported = self.lock().supported_model();
        let boost = capture_cpu_boost(&env.root, self.hw.cpu_io(), supported);
        let epp = capture_epp(&env.root, self.hw.cpu_io(), supported);
        let mut status = cpu_status_shape(&boost, &epp, op_success, op_error);
        let state = self.load_settings(env)?;
        let profiles = self.load_profiles(env)?;
        let selected = (!app.is_empty())
            .then(|| profiles.get(app).and_then(Value::as_object))
            .flatten();
        let current_app = self.running_appid(env);
        let ac_online = self.lock().current_ac_online;
        let enabled = state
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let active = if !app.is_empty() {
            let sep = selected.is_some_and(|p| p.get("ac_separate") == Some(&Value::Bool(true)));
            enabled
                && current_app == app
                && ((ac_profile && sep && ac_online) || (!ac_profile && !(sep && ac_online)))
        } else {
            !enabled || !profiles.contains_key(&current_app)
        };
        let (eff_boost, eff_epp) = effective_cpu_values(&state, selected, ac_profile);
        if let Some(obj) = status.as_object_mut() {
            obj.insert(
                "profile".into(),
                json!({
                    "app_id": app,
                    "ac_profile": ac_profile,
                    "active": active,
                    FIELD_CPU_BOOST: eff_boost,
                    FIELD_EPP: eff_epp,
                }),
            );
            if let Some(ref saved) = eff_epp
                && let Some(effective) = compatible_saved_epp(&epp, saved)
                && &effective != saved
                && let Some(epp_obj) = obj.get_mut("epp").and_then(Value::as_object_mut)
            {
                epp_obj.insert(
                    "compatibility_note".into(),
                    json!(format!(
                        "This kernel supports EPP presets only. Saved EPP {saved} uses {} when this profile is active. The exact saved value is retained for newer kernels.",
                        effective.replace('_', " ")
                    )),
                );
            }
        }
        Ok(status)
    }

    #[allow(clippy::too_many_arguments)]
    fn set_cpu_control(
        &self,
        op: &Op,
        field: &str,
        value: &Value,
        app: &str,
        ac_profile: bool,
        expected: Option<&str>,
        stored: bool,
    ) -> Result<Value, Error> {
        let _guard = self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.running_appid(&op.env);
        let mut profiles = self.load_profiles(&op.env)?;
        if let Some(refusal) = scope_refusal(app, &current, expected, stored, &profiles) {
            return self.cpu_scoped_status(&op.env, app, ac_profile, Some(false), refusal);
        }
        let mut state = self.load_settings(&op.env)?;
        if !app.is_empty() && state.get("enabled") != Some(&Value::Bool(true)) {
            return self.cpu_scoped_status(
                &op.env,
                app,
                ac_profile,
                Some(false),
                "plugin disabled",
            );
        }
        if ac_profile
            && !profiles
                .get(app)
                .and_then(Value::as_object)
                .is_some_and(|p| p.get("ac_separate") == Some(&Value::Bool(true)))
        {
            return self.cpu_scoped_status(
                &op.env,
                app,
                ac_profile,
                Some(false),
                "separate AC profile is disabled",
            );
        }

        let supported = self.lock().supported_model();
        let canonical_val = if field == FIELD_CPU_BOOST {
            let Some(b) = value.as_bool() else {
                return self.cpu_scoped_status(
                    &op.env,
                    app,
                    ac_profile,
                    Some(false),
                    "invalid CPU Boost value",
                );
            };
            let cap = capture_cpu_boost(&op.env.root, self.hw.cpu_io(), supported);
            if !cap.can_set {
                let err = if cap.error.is_empty() {
                    "CPU control is unsupported"
                } else {
                    &cap.error
                };
                return self.cpu_scoped_status(&op.env, app, ac_profile, Some(false), err);
            }
            Value::Bool(b)
        } else {
            let cap = capture_epp(&op.env.root, self.hw.cpu_io(), supported);
            let Some(s) = value.as_str() else {
                return self.cpu_scoped_status(
                    &op.env,
                    app,
                    ac_profile,
                    Some(false),
                    "invalid or unsupported EPP value",
                );
            };
            let Some(canon) = validated_epp_request(&cap, s) else {
                return self.cpu_scoped_status(
                    &op.env,
                    app,
                    ac_profile,
                    Some(false),
                    "invalid or unsupported EPP value",
                );
            };
            if !cap.can_set {
                let err = if cap.error.is_empty() {
                    "CPU control is unsupported"
                } else {
                    &cap.error
                };
                return self.cpu_scoped_status(&op.env, app, ac_profile, Some(false), err);
            }
            Value::String(canon)
        };

        let prev_state = state.clone();
        let prev_profiles = profiles.clone();

        let ac_online = self.hw.read_ac_online(op);
        self.lock().current_ac_online = ac_online;

        if !app.is_empty() {
            if let Err(exc) =
                self.prepare_cpu_profile(op, &mut state, &mut profiles, app, Some(field))
            {
                return self.cpu_scoped_status(&op.env, app, ac_profile, Some(false), &shown(&exc));
            }
            let p = profiles
                .get_mut(app)
                .and_then(Value::as_object_mut)
                .unwrap();
            let key = if ac_profile {
                format!("ac_{field}")
            } else {
                field.to_owned()
            };
            p.insert(key, canonical_val.clone());
        } else {
            state.insert(field.to_owned(), canonical_val.clone());
        }

        let enabled = state
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let active = !stored
            && if !app.is_empty() {
                let sep = profiles
                    .get(app)
                    .and_then(Value::as_object)
                    .is_some_and(|p| p.get("ac_separate") == Some(&Value::Bool(true)));
                enabled
                    && current == app
                    && ((ac_profile && sep && ac_online) || (!ac_profile && !(sep && ac_online)))
            } else {
                !enabled || !profiles.contains_key(&current)
            };

        let mut writes = vec![(SETTINGS_KEY_SETTINGS, Value::Object(state.clone()))];
        if !app.is_empty() {
            writes.push((SETTINGS_KEY_GAME_PROFILES, Value::Object(profiles.clone())));
        }
        if let Err(exc) = self.write_keys(&op.env, &writes) {
            return self.cpu_scoped_status(&op.env, app, ac_profile, Some(false), &shown(&exc));
        }

        if active {
            self.capture_baseline(op);
            let outcome = if field == FIELD_CPU_BOOST {
                apply_cpu_boost_hw(
                    &op.env.root,
                    self.hw.cpu_io(),
                    &op.env.diag,
                    supported,
                    canonical_val.as_bool().unwrap(),
                )
            } else {
                apply_epp_hw(
                    &op.env.root,
                    self.hw.cpu_io(),
                    &op.env.diag,
                    supported,
                    canonical_val.as_str().unwrap(),
                )
            };
            if !outcome.success {
                if outcome.restored {
                    let mut reverts = vec![(SETTINGS_KEY_SETTINGS, Value::Object(prev_state))];
                    if !app.is_empty() {
                        reverts.push((SETTINGS_KEY_GAME_PROFILES, Value::Object(prev_profiles)));
                    }
                    let _ = self.write_keys(&op.env, &reverts);
                }
                return self.cpu_scoped_status(
                    &op.env,
                    app,
                    ac_profile,
                    Some(false),
                    &outcome.error,
                );
            }
        }
        self.cpu_scoped_status(&op.env, app, ac_profile, Some(true), "")
    }

    fn prepare_cpu_profile(
        &self,
        op: &Op,
        state: &mut Map<String, Value>,
        profiles: &mut Map<String, Value>,
        app: &str,
        required_field: Option<&str>,
    ) -> Result<(), Error> {
        let creating = !profiles.contains_key(app);
        if creating {
            let inactive = self.load_inactive_profiles(&op.env)?;
            if profiles.len() + inactive.len() >= MAX_GAME_PROFILES {
                return Err(Error::refusal("maximum number of game profiles reached"));
            }
        }
        for field in [FIELD_CPU_BOOST, FIELD_EPP] {
            if state.get(field).is_some_and(|v| !v.is_null())
                || (!creating && required_field != Some(field))
            {
                continue;
            }
            let base = self.read_cpu_baseline(&op.env, field);
            if !base.is_null() {
                state.insert(field.into(), base);
            } else if required_field == Some(field) {
                return Err(Error::refusal(
                    "cannot safely read the global CPU baseline; game setting was not saved",
                ));
            }
        }
        if creating {
            let ceilings = self.allowed_ceilings_mw(op, state);
            let preset = state
                .get("active_preset")
                .and_then(Value::as_str)
                .unwrap_or("");
            let (spl, sppt, fppt) = self.target_for_preset(
                state,
                state.get("spl").and_then(Value::as_i64).unwrap_or(16_000),
                state.get("sppt").and_then(Value::as_i64).unwrap_or(25_000),
                state.get("fppt").and_then(Value::as_i64).unwrap_or(30_000),
                preset,
                ceilings,
            );
            let mut p = Map::new();
            p.insert("spl".into(), json!(spl));
            p.insert("sppt".into(), json!(sppt));
            p.insert("fppt".into(), json!(fppt));
            p.insert("preset".into(), json!(preset));
            p.insert(
                FIELD_CPU_BOOST.into(),
                state.get(FIELD_CPU_BOOST).cloned().unwrap_or(Value::Null),
            );
            p.insert(
                FIELD_EPP.into(),
                state.get(FIELD_EPP).cloned().unwrap_or(Value::Null),
            );
            profiles.insert(app.to_owned(), Value::Object(p));
        }
        Ok(())
    }

    fn get_caps(&self, op: &Op) -> Value {
        let supported = self.lock().supported_model();
        let caps = if supported {
            self.refresh_caps(op)
        } else {
            None
        };
        let std_mw = ceilings_mw(caps);
        let std = json!({
            "spl": std_mw.0 / 1000,
            "sppt": std_mw.1 / 1000,
            "fppt": std_mw.2 / 1000,
        });
        let firmware_available = caps.is_some() && self.hw.profile_exists(&op.env.root);
        let (console, ryzenadj_avail, ryzenadj_unsup, helper_err) = {
            let g = self.lock();
            (
                g.console,
                g.ryzenadj_available,
                g.ryzenadj_unsupported,
                g.helper_error.clone(),
            )
        };
        let helper_usable = supported
            && extras_supported(console)
            && (caps.is_some() || console == Some(Console::Go2));
        let helper_available = helper_usable && ryzenadj_avail;
        let available = firmware_available || helper_available;
        let error = if !supported {
            UNSUPPORTED_MODEL.to_owned()
        } else if !available && !helper_usable {
            NO_FIRMWARE_TDP.to_owned()
        } else if !available {
            if helper_err.is_empty() {
                "Firmware TDP controls are unavailable and verified RyzenAdj is unavailable"
                    .to_owned()
            } else {
                format!(
                    "Firmware TDP controls are unavailable and verified RyzenAdj is unavailable: {helper_err}"
                )
            }
        } else {
            String::new()
        };
        let ext_mw = extras_ceilings_mw(std_mw);
        let max_obj = if helper_available {
            json!({
                "spl": ext_mw.0 / 1000,
                "sppt": ext_mw.1 / 1000,
                "fppt": ext_mw.2 / 1000,
            })
        } else {
            std.clone()
        };
        let (presets_ac, presets_bat) = {
            let g = self.lock();
            (
                presets_json(&g.presets(false)),
                presets_json(&g.presets(true)),
            )
        };
        json!({
            "battery_presets": presets_bat,
            "min": caps.map_or(HARD_MIN_MW / 1000, |c| c.min_w()),
            "std": std,
            "max": max_obj,
            "wmi": caps.is_some(),
            "extras": helper_available,
            "tdp_available": available,
            "tdp_error": error,
            "helper_retry_available": helper_usable && !helper_available && !ryzenadj_unsup,
            "presets": presets_ac,
        })
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

fn clamp_profile_triplets(
    p: &mut Map<String, Value>,
    mins: (i64, i64, i64),
    ceilings: (i64, i64, i64),
    mark_custom: bool,
) {
    for prefix in ["", "ac_"] {
        let k_spl = format!("{prefix}spl");
        let Some(spl) = p.get(&k_spl).and_then(Value::as_i64) else {
            continue;
        };
        let k_sppt = format!("{prefix}sppt");
        let k_fppt = format!("{prefix}fppt");
        let sppt = p.get(&k_sppt).and_then(Value::as_i64).unwrap_or(spl);
        let fppt = p.get(&k_fppt).and_then(Value::as_i64).unwrap_or(spl);
        let after = clamp_triplet(spl, sppt, fppt, mins, ceilings);
        p.insert(k_spl, json!(after.0));
        p.insert(k_sppt, json!(after.1));
        p.insert(k_fppt, json!(after.2));
        if mark_custom && after != (spl, sppt, fppt) {
            p.insert(format!("{prefix}preset"), json!("custom"));
        }
    }
}

fn effective_cpu_values(
    state: &Map<String, Value>,
    profile: Option<&Map<String, Value>>,
    ac_profile: bool,
) -> (Option<bool>, Option<String>) {
    let mut boost = state.get(FIELD_CPU_BOOST).and_then(Value::as_bool);
    let mut epp = canonical_epp_syntax(state.get(FIELD_EPP));
    if let Some(p) = profile {
        let prefixes: &[&str] = if ac_profile { &["", "ac_"] } else { &[""] };
        for prefix in prefixes {
            if let Some(b) = p
                .get(&format!("{prefix}{FIELD_CPU_BOOST}"))
                .and_then(Value::as_bool)
            {
                boost = Some(b);
            }
            if let Some(e) = canonical_epp_syntax(p.get(&format!("{prefix}{FIELD_EPP}"))) {
                epp = Some(e);
            }
        }
    }
    (boost, epp)
}

fn scope_refusal(
    app: &str,
    current: &str,
    expected: Option<&str>,
    stored: bool,
    profiles: &Map<String, Value>,
) -> Option<&'static str> {
    if let Some(exp) = expected
        && current != exp
    {
        return Some("foreground game changed");
    }
    if stored {
        if app.is_empty() {
            return Some("invalid profile request");
        }
        if current == app {
            return Some("game is running; change its settings as the running game");
        }
        if !profiles.contains_key(app) {
            return Some("this game has no profile in use");
        }
        return None;
    }
    if !app.is_empty() && current != app {
        return Some("game is no longer active");
    }
    None
}

async fn enforce_loop(op: Op, worker: Worker) -> Result<(), Error> {
    let mut resume = ResumeWatch::new(&op.env.clock);
    loop {
        op.sleep(ENFORCE_INTERVAL).await?;
        let resumed = resume.resumed();
        let w = worker.clone();
        match op
            .blocking(move |op| w.enforce_pass_sync(op, resumed))
            .await
        {
            Ok(Some(ac)) => {
                (op.env.emit)("power_source", json!({"ac": ac}));
                // Re-check drift across the firmware's AC-plug settle window (0.5, 1.5, 3.0, 6.0 s)
                // without forcing redundant WMI bounces or dropping subsequent AC transitions.
                for gap in AC_SETTLE_GAPS {
                    op.sleep(gap).await?;
                    let w = worker.clone();
                    if let Ok(Some(next_ac)) =
                        op.blocking(move |op| w.enforce_pass_sync(op, false)).await
                    {
                        (op.env.emit)("power_source", json!({"ac": next_ac}));
                    }
                }
            }
            Ok(None) => {}
            Err(exc) => {
                op.env
                    .diag
                    .transition("tdp", "enforcement_loop", "unavailable")
                    .warning()
                    .error(&exc)
                    .with(Key::Outcome, "unavailable")
                    .log();
            }
        }
    }
}

async fn info_loop(op: Op, worker: Worker) -> Result<(), Error> {
    loop {
        op.sleep(INFO_INTERVAL).await?;
        if !worker.lock().panel_is_active(op.env.clock.now()) {
            continue;
        }
        let w = worker.clone();
        let res = op
            .blocking(move |op| {
                w.refresh_info_cache(op);
                Ok(Value::Object(w.lock().info_cache.clone()))
            })
            .await;
        if let Ok(values) = res {
            (op.env.emit)("tdp_info", json!({"values": values}));
        }
    }
}

/// TDP, CPU Boost, EPP and per-game power profiles module.
pub struct Tdp {
    inner: Arc<Mutex<Inner>>,
    mutation_lock: Arc<Mutex<()>>,
    apply_lock: Arc<Mutex<()>>,
    hw: Arc<dyn TdpHw>,
    monitors: RefCell<Vec<Monitor>>,
}

impl Tdp {
    /// Create the module.
    pub fn new(_env: &Env) -> Self {
        Self::with_hw(Arc::new(RealHw::new()))
    }

    fn with_hw(hw: Arc<dyn TdpHw>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new())),
            mutation_lock: Arc::new(Mutex::new(())),
            apply_lock: Arc::new(Mutex::new(())),
            hw,
            monitors: RefCell::new(Vec::new()),
        }
    }

    fn worker(&self) -> Worker {
        Worker {
            inner: self.inner.clone(),
            mutation_lock: self.mutation_lock.clone(),
            apply_lock: self.apply_lock.clone(),
            hw: self.hw.clone(),
        }
    }
}

impl Module for Tdp {
    fn applicable<'a>(&'a self, _env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        let supported = device.console.is_some();
        let w = self.worker();
        {
            let mut g = w.lock();
            g.console = device.console;
            g.model = (!device.model.is_empty()).then(|| device.model.clone());
        }
        Box::pin(async move { Ok(supported) })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let w = worker.clone();
            op.blocking(move |op| {
                w.migrate(&op.env)?;
                if !w.lock().supported_model() {
                    w.lock().setup_error = UNSUPPORTED_MODEL.into();
                    return Ok(());
                }
                let ac = w.hw.read_ac_online(op);
                w.lock().current_ac_online = ac;
                let _ = w.refresh_caps(op);
                let console = w.lock().console;
                if extras_supported(console) {
                    match w.hw.ensure_ryzenadj(false) {
                        Ok(avail) => w.lock().ryzenadj_available = avail,
                        Err(exc) => {
                            let mut g = w.lock();
                            g.ryzenadj_available = false;
                            g.helper_error = shown(&exc);
                        }
                    }
                }
                let _guard = w.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                let state = w.load_settings(&op.env)?;
                let app = w.running_appid(&op.env);
                if state
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
                {
                    let profiles = w.load_profiles(&op.env)?;
                    let target = if !app.is_empty()
                        && let Some(p) = profiles.get(&app).and_then(Value::as_object)
                    {
                        w.profile_target(op, &state, p, ac)
                    } else {
                        w.global_triplet(op, &state, ac)
                    };
                    let (res, _) = w.apply_limits_with_cpu(
                        op,
                        &state,
                        target.0,
                        target.1,
                        target.2,
                        Some("startup"),
                    );
                    if res.success {
                        let mut updated = state;
                        updated.insert("active_spl".into(), json!(target.0));
                        updated.insert("active_sppt".into(), json!(target.1));
                        updated.insert("active_fppt".into(), json!(target.2));
                        let _ = w.write_keys(
                            &op.env,
                            &[(SETTINGS_KEY_SETTINGS, Value::Object(updated))],
                        );
                        w.lock().current_game_id = app;
                    }
                } else {
                    let _ = w.apply_saved_cpu_power(op, &state);
                }
                w.lock().last_cpu_check = op.env.clock.now();
                w.lock().ready = true;
                Ok(())
            })
            .await?;

            if self.monitors.borrow().is_empty() && worker.lock().ready {
                let w1 = worker.clone();
                let w2 = worker.clone();
                let m1 = op.monitor(move |op| enforce_loop(op, w1));
                let m2 = op.monitor(move |op| info_loop(op, w2));
                self.monitors.borrow_mut().extend([m1, m2]);
            }
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        let worker = self.worker();
        Box::pin(async move {
            match rpc {
                "is_ready" => {
                    let g = worker.lock();
                    Ok(ok(Some(json!({ "ready": g.ready, "error": g.setup_error }))))
                }
                "get_settings" => {
                    op.blocking(move |op| {
                        let mut state = worker.load_settings(&op.env)?;
                        let running = worker.running_info(&op.env, &state);
                        let bat_preset = if running["battery"] == json!(true) {
                            running["preset"].as_str().unwrap_or("").to_owned()
                        } else {
                            String::new()
                        };
                        state.insert("running".into(), running);
                        state.insert("battery_preset".into(), json!(bat_preset));
                        Ok(ok(Some(Value::Object(state))))
                    })
                    .await
                }
                "get_power_source" => {
                    op.blocking(move |op| Ok(ok(Some(json!({"ac": worker.hw.read_ac_online(op)})))))
                        .await
                }
                "get_caps" => {
                    op.blocking(move |op| Ok(ok(Some(worker.get_caps(op))))).await
                }
                "get_extras_unlocked" => {
                    op.blocking(move |op| {
                        let s = worker.load_settings(&op.env)?;
                        let unlocked = s.get("extras_unlocked") == Some(&Value::Bool(true))
                            && extras_supported(worker.lock().console);
                        Ok(ok(Some(json!(unlocked))))
                    })
                    .await
                }
                "retry_extras" => {
                    op.blocking(move |_op| {
                        let console = worker.lock().console;
                        if console.is_none() {
                            return Ok(fail(UNSUPPORTED_MODEL, None));
                        }
                        if !extras_supported(console) {
                            return Ok(fail(EXTRAS_UNAVAILABLE, None));
                        }
                        if worker.lock().ryzenadj_available {
                            return Ok(ok(None));
                        }
                        match worker.hw.ensure_ryzenadj(true) {
                            Ok(true) => {
                                let mut g = worker.lock();
                                g.ryzenadj_available = true;
                                g.helper_error.clear();
                                g.current_game_id = "\x00".into();
                                g.transition_key = None;
                                Ok(ok(None))
                            }
                            Ok(false) => Ok(fail("Verified RyzenAdj is unavailable", None)),
                            Err(exc) => {
                                let msg = shown(&exc);
                                let mut g = worker.lock();
                                g.helper_error = msg.clone();
                                if msg.contains(presets::RYZENADJ_UNSUPPORTED_CPU) {
                                    g.ryzenadj_unsupported = true;
                                }
                                Ok(fail(msg, None))
                            }
                        }
                    })
                    .await
                }
                "set_extras_unlocked" => {
                    let Some(Value::Bool(enabled)) = args.first() else {
                        return Ok(fail("enabled must be a boolean", None));
                    };
                    let enabled = *enabled;
                    op.blocking(move |op| {
                        let _guard = worker.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let console = worker.lock().console;
                        if enabled && !extras_supported(console) {
                            return Ok(fail(EXTRAS_UNAVAILABLE, None));
                        }
                        if enabled && !worker.lock().ryzenadj_available {
                            match worker.hw.ensure_ryzenadj(true) {
                                Ok(true) => worker.lock().ryzenadj_available = true,
                                Ok(false) => {
                                    return Ok(fail(
                                        "Extras needs the verified RyzenAdj helper: Verified RyzenAdj is unavailable",
                                        None,
                                    ));
                                }
                                Err(exc) => {
                                    let msg = shown(&exc);
                                    if msg.contains(presets::RYZENADJ_UNSUPPORTED_CPU) {
                                        worker.lock().ryzenadj_unsupported = true;
                                    }
                                    return Ok(fail(
                                        format!("Extras needs the verified RyzenAdj helper: {msg}"),
                                        None,
                                    ));
                                }
                            }
                        }
                        let mut s = worker.load_settings(&op.env)?;
                        let prev_state = s.clone();
                        let mut profiles = worker.load_profiles(&op.env)?;
                        if enabled {
                            s.insert("extras_unlocked".into(), json!(true));
                            worker.write_keys(&op.env, &[(SETTINGS_KEY_SETTINGS, Value::Object(s))])?;
                            return Ok(ok(None));
                        }
                        let std = ceilings_mw(worker.refresh_caps(op));
                        let mins = worker
                            .lock()
                            .firmware_caps
                            .map_or((HARD_MIN_MW, HARD_MIN_MW, HARD_MIN_MW), |c| c.mins_mw());
                        let before = (
                            s["spl"].as_i64().unwrap_or(16_000),
                            s["sppt"].as_i64().unwrap_or(25_000),
                            s["fppt"].as_i64().unwrap_or(30_000),
                        );
                        let after = clamp_triplet(before.0, before.1, before.2, mins, std);
                        s.insert("spl".into(), json!(after.0));
                        s.insert("sppt".into(), json!(after.1));
                        s.insert("fppt".into(), json!(after.2));
                        if after != before {
                            s.insert("active_preset".into(), json!("custom"));
                        }
                        for v in profiles.values_mut() {
                            if let Some(p) = v.as_object_mut() {
                                clamp_profile_triplets(p, mins, std, true);
                            }
                        }
                        s.insert("extras_unlocked".into(), json!(false));
                        let app = worker.running_appid(&op.env);
                        let ac = worker.hw.read_ac_online(op);
                        let target = if !app.is_empty()
                            && let Some(p) = profiles.get(&app).and_then(Value::as_object)
                        {
                            worker.profile_target(op, &s, p, ac)
                        } else {
                            worker.global_triplet(op, &s, ac)
                        };
                        let prev_applied = worker.lock().applied_mw;
                        if s.get("enabled") == Some(&Value::Bool(true)) {
                            let (res, _) = worker.apply_limits_with_cpu(op, &s, target.0, target.1, target.2, None);
                            if !res.success {
                                return Ok(answer(&res, None));
                            }
                        }
                        s.insert("active_spl".into(), json!(target.0));
                        s.insert("active_sppt".into(), json!(target.1));
                        s.insert("active_fppt".into(), json!(target.2));
                        worker.write_keys_or_rollback(
                            op,
                            &[
                                (SETTINGS_KEY_SETTINGS, Value::Object(s)),
                                (SETTINGS_KEY_GAME_PROFILES, Value::Object(profiles)),
                            ],
                            &prev_state,
                            prev_applied,
                        )?;
                        Ok(ok(None))
                    })
                    .await
                }
                "set_advanced_tdp_control" => {
                    let Some(Value::Bool(enabled)) = args.first() else {
                        return Ok(fail("enabled must be a boolean", None));
                    };
                    let enabled = *enabled;
                    op.blocking(move |op| {
                        let _guard = worker.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut state = worker.load_settings(&op.env)?;
                        let profiles = worker.load_profiles(&op.env)?;
                        let prev_state = state.clone();
                        let prev_applied = worker.lock().applied_mw;
                        state.insert("advanced_tdp_control".into(), json!(enabled));
                        if state.get("enabled") == Some(&Value::Bool(true)) {
                            let app = worker.running_appid(&op.env);
                            let ac = worker.hw.read_ac_online(op);
                            let target = if !app.is_empty()
                                && let Some(p) = profiles.get(&app).and_then(Value::as_object)
                            {
                                worker.profile_target(op, &state, p, ac)
                            } else {
                                worker.global_triplet(op, &state, ac)
                            };
                            let (res, _) = worker.apply_limits_with_cpu(
                                op, &state, target.0, target.1, target.2, None,
                            );
                            if !res.success {
                                return Ok(answer(&res, None));
                            }
                            state.insert("active_spl".into(), json!(target.0));
                            state.insert("active_sppt".into(), json!(target.1));
                            state.insert("active_fppt".into(), json!(target.2));
                        }
                        worker.write_keys_or_rollback(
                            op,
                            &[(SETTINGS_KEY_SETTINGS, Value::Object(state))],
                            &prev_state,
                            prev_applied,
                        )?;
                        Ok(ok(None))
                    })
                    .await
                }
                "set_separate_battery_presets" => {
                    let Some(Value::Bool(enabled)) = args.first() else {
                        return Ok(fail("enabled must be a boolean", None));
                    };
                    let enabled = *enabled;
                    op.blocking(move |op| {
                        let _guard = worker.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut state = worker.load_settings(&op.env)?;
                        let prev_state = state.clone();
                        let prev_applied = worker.lock().applied_mw;
                        state.insert("separate_battery_presets".into(), json!(enabled));
                        if state.get("enabled") == Some(&Value::Bool(true)) {
                            let app = worker.running_appid(&op.env);
                            let profiles = worker.load_profiles(&op.env)?;
                            let ac = worker.hw.read_ac_online(op);
                            let target = if !app.is_empty()
                                && let Some(p) = profiles.get(&app).and_then(Value::as_object)
                            {
                                worker.profile_target(op, &state, p, ac)
                            } else {
                                worker.global_triplet(op, &state, ac)
                            };
                            let (res, _) = worker.apply_limits_with_cpu(op, &state, target.0, target.1, target.2, None);
                            if !res.success {
                                return Ok(answer(&res, None));
                            }
                            state.insert("active_spl".into(), json!(target.0));
                            state.insert("active_sppt".into(), json!(target.1));
                            state.insert("active_fppt".into(), json!(target.2));
                        }
                        worker.write_keys_or_rollback(
                            op,
                            &[(SETTINGS_KEY_SETTINGS, Value::Object(state))],
                            &prev_state,
                            prev_applied,
                        )?;
                        Ok(ok(None))
                    })
                    .await
                }
                "set_plugin_enabled" => {
                    let Some(Value::Bool(enabled)) = args.first() else {
                        return Ok(fail("enabled must be a boolean", None));
                    };
                    let enabled = *enabled;
                    op.blocking(move |op| {
                        let _guard = worker.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut state = worker.load_settings(&op.env)?;
                        let prev_state = state.clone();
                        let prev_applied = worker.lock().applied_mw;
                        state.insert("enabled".into(), json!(enabled));
                        let (res, cpu_errs) = if enabled {
                            let app = worker.running_appid(&op.env);
                            let profiles = worker.load_profiles(&op.env)?;
                            let ac = worker.hw.read_ac_online(op);
                            let target = if !app.is_empty()
                                && let Some(p) = profiles.get(&app).and_then(Value::as_object)
                            {
                                worker.profile_target(op, &state, p, ac)
                            } else {
                                worker.global_triplet(op, &state, ac)
                            };
                            state.insert("active_spl".into(), json!(target.0));
                            state.insert("active_sppt".into(), json!(target.1));
                            state.insert("active_fppt".into(), json!(target.2));
                            worker.apply_limits_with_cpu(op, &state, target.0, target.1, target.2, None)
                        } else {
                            let r = worker.restore_defaults_locked(op);
                            let errs = if r.success {
                                worker.apply_saved_cpu_power(op, &state)
                            } else {
                                Vec::new()
                            };
                            (r, errs)
                        };
                        if !res.success {
                            return Ok(answer(&res, None));
                        }
                        worker.write_keys_or_rollback(
                            op,
                            &[(SETTINGS_KEY_SETTINGS, Value::Object(state))],
                            &prev_state,
                            prev_applied,
                        )?;
                        let mut extra = Map::new();
                        extra.insert("cpu_power_errors".into(), json!(cpu_errs));
                        Ok(answer(&res, Some(extra)))
                    })
                    .await
                }
                "set_panel_active" => {
                    let Some(Value::Bool(active)) = args.first() else {
                        return Err(Error::refusal("active must be a boolean"));
                    };
                    let mut g = worker.lock();
                    g.panel_active = *active;
                    g.panel_active_at = active.then(|| op.env.clock.now());
                    Ok(ok(None))
                }
                "set_active_app" => {
                    let Some(norm) = args.first().and_then(app_id_or_none) else {
                        return Err(Error::refusal("invalid app id"));
                    };
                    let need_pass = {
                        let mut g = worker.lock();
                        g.frontend_appid = norm.clone();
                        g.frontend_appid_at = Some(op.env.clock.now());
                        let effective = if norm == "0" { "" } else { norm.as_str() };
                        g.ready && effective != g.current_game_id
                    };
                    if need_pass
                        && let Ok(Some(ac)) = op
                            .blocking(move |op| worker.enforce_pass_sync(op, false))
                            .await
                    {
                        (op.env.emit)("power_source", json!({"ac": ac}));
                    }
                    Ok(ok(None))
                }
                "get_tdp_info" => {
                    let g = worker.lock();
                    if !g.ready {
                        return Ok(fail("not ready", None));
                    }
                    let now = op.env.clock.now();
                    let age = g.info_cache_at.map(|at| now.saturating_sub(at).as_secs_f64());
                    let values = if age.is_some_and(|a| (0.0..=6.0).contains(&a)) {
                        Value::Object(g.info_cache.clone())
                    } else {
                        json!({})
                    };
                    Ok(ok(Some(json!({ "values": values, "sample_age_seconds": age }))))
                }
                "reapply" => {
                    op.blocking(move |op| {
                        let _guard = worker.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut state = worker.load_settings(&op.env)?;
                        if state.get("enabled") != Some(&Value::Bool(true)) {
                            let errs = worker.apply_saved_cpu_power(op, &state);
                            return Ok(ok(Some(json!({ "skipped": true, "cpu_power_errors": errs }))));
                        }
                        worker.lock().invalidate_limits_cache();
                        worker.lock().rapl.reset();
                        let app = worker.running_appid(&op.env);
                        let profiles = worker.load_profiles(&op.env)?;
                        let ac = worker.hw.read_ac_online(op);
                        let target = if !app.is_empty()
                            && let Some(p) = profiles.get(&app).and_then(Value::as_object)
                        {
                            worker.profile_target(op, &state, p, ac)
                        } else {
                            worker.global_triplet(op, &state, ac)
                        };
                        let (res, errs) = worker.apply_limits_with_cpu(op, &state, target.0, target.1, target.2, None);
                        if res.success {
                            state.insert("active_spl".into(), json!(target.0));
                            state.insert("active_sppt".into(), json!(target.1));
                            state.insert("active_fppt".into(), json!(target.2));
                            let _ = worker.write_keys(&op.env, &[(SETTINGS_KEY_SETTINGS, Value::Object(state))]);
                        }
                        let mut extra = Map::new();
                        extra.insert("skipped".into(), json!(false));
                        extra.insert("cpu_power_errors".into(), json!(errs));
                        Ok(answer(&res, Some(extra)))
                    })
                    .await
                }
                "apply_tdp" => {
                    if !worker.lock().ready {
                        return Ok(fail("not ready", None));
                    }
                    let (Some(spl), Some(sppt), Some(fppt)) = (
                        args.first().and_then(Value::as_i64),
                        args.get(1).and_then(Value::as_i64),
                        args.get(2).and_then(Value::as_i64),
                    ) else {
                        return Ok(fail("invalid TDP request", None));
                    };
                    let Some(app) = args.get(3).and_then(app_id_or_none) else {
                        return Ok(fail("invalid TDP request", None));
                    };
                    let preset_name = safe_label(args.get(4));
                    let expected_raw = args.get(5);
                    let expected = match expected_raw {
                        None | Some(Value::Null) => None,
                        Some(v) => match app_id_or_none(v) {
                            Some(s) => Some(s),
                            None => return Ok(fail("invalid TDP request", None)),
                        },
                    };
                    let Some(stored) = args.get(6).and_then(Value::as_bool) else {
                        return Ok(fail("invalid TDP request", None));
                    };
                    if stored && app.is_empty() {
                        return Ok(fail("invalid TDP request", None));
                    }
                    op.blocking(move |op| {
                        let _guard = worker.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut s = worker.load_settings(&op.env)?;
                        if s.get("enabled") != Some(&Value::Bool(true)) {
                            return Ok(fail("plugin disabled", None));
                        }
                        let current = worker.running_appid(&op.env);
                        let mut profiles = worker.load_profiles(&op.env)?;
                        if let Some(refusal) = scope_refusal(&app, &current, expected.as_deref(), stored, &profiles) {
                            return Ok(fail(refusal, None));
                        }
                        let ceilings = worker.allowed_ceilings_mw(op, &s);
                        if stored {
                            let p = profiles.get_mut(&app).and_then(Value::as_object_mut).unwrap();
                            let eff_preset = if preset_name.is_empty() {
                                p.get("preset").and_then(Value::as_str).unwrap_or("").to_owned()
                            } else {
                                preset_name.clone()
                            };
                            let req = worker.target_for_preset(&s, spl, sppt, fppt, &eff_preset, ceilings);
                            p.insert("spl".into(), json!(req.0));
                            p.insert("sppt".into(), json!(req.1));
                            p.insert("fppt".into(), json!(req.2));
                            if !preset_name.is_empty() {
                                p.insert("preset".into(), json!(preset_name));
                            }
                            worker.write_keys(&op.env, &[(SETTINGS_KEY_GAME_PROFILES, Value::Object(profiles))])?;
                            return Ok(ok(Some(json!({"applied": false, "saved_only": true, "stored": true}))));
                        }
                        if app.is_empty() && !current.is_empty() && profiles.contains_key(&current) {
                            let eff_preset = if preset_name.is_empty() {
                                s.get("active_preset").and_then(Value::as_str).unwrap_or("").to_owned()
                            } else {
                                preset_name
                            };
                            let req = worker.target_for_preset(&s, spl, sppt, fppt, &eff_preset, ceilings);
                            s.insert("spl".into(), json!(req.0));
                            s.insert("sppt".into(), json!(req.1));
                            s.insert("fppt".into(), json!(req.2));
                            s.insert("active_preset".into(), json!(eff_preset));
                            worker.write_keys(&op.env, &[(SETTINGS_KEY_SETTINGS, Value::Object(s))])?;
                            return Ok(ok(Some(json!({
                                "applied": false,
                                "saved_only": true,
                                "message": "Global TDP settings saved. They will apply when no game profile is active.",
                            }))));
                        }
                        if !app.is_empty() {
                            worker.prepare_cpu_profile(op, &mut s, &mut profiles, &app, None)?;
                        }
                        let eff_preset = if !preset_name.is_empty() {
                            preset_name.clone()
                        } else if !app.is_empty() {
                            profiles
                                .get(&app)
                                .and_then(Value::as_object)
                                .and_then(|p| p.get("preset"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned()
                        } else {
                            s.get("active_preset")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned()
                        };
                        let req = worker.target_for_preset(&s, spl, sppt, fppt, &eff_preset, ceilings);
                        let ac = worker.hw.read_ac_online(op);
                        let want = if !app.is_empty()
                            && ac
                            && let Some(p) = profiles.get(&app).and_then(Value::as_object)
                            && p.get("ac_separate") == Some(&Value::Bool(true))
                            && p.get("ac_spl").is_some_and(Value::is_i64)
                        {
                            worker.profile_target(op, &s, p, true)
                        } else {
                            worker.battery_target(&s, req, &eff_preset, ac, ceilings)
                        };
                        let prev_state = s.clone();
                        let prev_applied = worker.lock().applied_mw;
                        let (res, errs) = worker.apply_limits_with_cpu(op, &s, want.0, want.1, want.2, None);
                        if !res.success {
                            return Ok(answer(&res, None));
                        }
                        if !app.is_empty() {
                            let p = profiles.get_mut(&app).and_then(Value::as_object_mut).unwrap();
                            p.insert("spl".into(), json!(req.0));
                            p.insert("sppt".into(), json!(req.1));
                            p.insert("fppt".into(), json!(req.2));
                            if !preset_name.is_empty() {
                                p.insert("preset".into(), json!(preset_name));
                            }
                        } else {
                            s.insert("spl".into(), json!(req.0));
                            s.insert("sppt".into(), json!(req.1));
                            s.insert("fppt".into(), json!(req.2));
                            s.insert("active_preset".into(), json!(eff_preset));
                        }
                        s.insert("active_spl".into(), json!(want.0));
                        s.insert("active_sppt".into(), json!(want.1));
                        s.insert("active_fppt".into(), json!(want.2));
                        let mut writes = vec![(SETTINGS_KEY_SETTINGS, Value::Object(s))];
                        if !app.is_empty() {
                            writes.push((SETTINGS_KEY_GAME_PROFILES, Value::Object(profiles)));
                        }
                        worker.write_keys_or_rollback(op, &writes, &prev_state, prev_applied)?;
                        let mut extra = Map::new();
                        extra.insert("applied".into(), json!(true));
                        extra.insert("saved_only".into(), json!(false));
                        extra.insert("cpu_power_errors".into(), json!(errs));
                        Ok(answer(&res, Some(extra)))
                    })
                    .await
                }
                "get_game_profile" => {
                    let Some(id) = args.first().and_then(app_id) else {
                        return Ok(fail("invalid app id", None));
                    };
                    op.blocking(move |op| {
                        let active_map = worker.load_profiles(&op.env)?;
                        let (active, p_opt) = if let Some(p) = active_map.get(&id).and_then(Value::as_object) {
                            (true, Some(p.clone()))
                        } else {
                            let inactive = worker.load_inactive_profiles(&op.env)?;
                            (false, inactive.get(&id).and_then(Value::as_object).cloned())
                        };
                        let Some(p) = p_opt else {
                            return Ok(ok(Some(json!({
                                "exists": false,
                                "active": false,
                                "profile": {},
                                "ac_separate": false,
                                "ac_profile": {},
                            }))));
                        };
                        let state = worker.load_settings(&op.env)?;
                        let def = worker.lock().defaults();
                        let spl = p.get("spl").and_then(Value::as_i64).unwrap_or(def["spl"].as_i64().unwrap_or(16_000));
                        let sppt = p.get("sppt").and_then(Value::as_i64).unwrap_or(def["sppt"].as_i64().unwrap_or(25_000));
                        let fppt = p.get("fppt").and_then(Value::as_i64).unwrap_or(def["fppt"].as_i64().unwrap_or(30_000));
                        let (b_bat, e_bat) = effective_cpu_values(&state, Some(&p), false);
                        let (b_ac, e_ac) = effective_cpu_values(&state, Some(&p), true);
                        Ok(ok(Some(json!({
                            "exists": true,
                            "active": active,
                            "profile": {
                                "spl": spl,
                                "sppt": sppt,
                                "fppt": fppt,
                                "preset": p.get("preset").and_then(Value::as_str).unwrap_or(""),
                                FIELD_CPU_BOOST: b_bat,
                                FIELD_EPP: e_bat,
                            },
                            "ac_separate": p.get("ac_separate") == Some(&Value::Bool(true)),
                            "ac_profile": {
                                "spl": p.get("ac_spl").and_then(Value::as_i64).unwrap_or(spl),
                                "sppt": p.get("ac_sppt").and_then(Value::as_i64).unwrap_or(sppt),
                                "fppt": p.get("ac_fppt").and_then(Value::as_i64).unwrap_or(fppt),
                                "ac_preset": p.get("ac_preset").and_then(Value::as_str).unwrap_or(""),
                                FIELD_CPU_BOOST: b_ac,
                                FIELD_EPP: e_ac,
                            },
                        }))))
                    })
                    .await
                }
                "list_game_profiles" => {
                    op.blocking(move |op| {
                        let def_spl = worker.lock().defaults()["spl"].as_i64().unwrap_or(16_000);
                        let mut rows: BTreeMap<String, Value> = BTreeMap::new();
                        for (active, map) in [
                            (false, worker.load_inactive_profiles(&op.env)?),
                            (true, worker.load_profiles(&op.env)?),
                        ] {
                            for (id, v) in map {
                                let Some(p) = v.as_object() else { continue };
                                let spl = p.get("spl").and_then(Value::as_i64).unwrap_or(def_spl);
                                rows.insert(
                                    id.clone(),
                                    json!({
                                        "app_id": id,
                                        "active": active,
                                        "ac_separate": p.get("ac_separate") == Some(&Value::Bool(true)),
                                        "preset": p.get("preset").and_then(Value::as_str).unwrap_or(""),
                                        "spl": spl,
                                        "ac_preset": p.get("ac_preset").and_then(Value::as_str).unwrap_or(""),
                                        "ac_spl": p.get("ac_spl").and_then(Value::as_i64).unwrap_or(spl),
                                    }),
                                );
                            }
                        }
                        Ok(ok(Some(json!({ "profiles": rows.into_values().collect::<Vec<_>>() }))))
                    })
                    .await
                }
                "set_game_ac_profile" => {
                    let (Some(id), Some(spl), Some(sppt), Some(fppt), Some(ac_sep)) = (
                        args.first().and_then(app_id),
                        args.get(1).and_then(Value::as_i64),
                        args.get(2).and_then(Value::as_i64),
                        args.get(3).and_then(Value::as_i64),
                        args.get(4).and_then(Value::as_bool),
                    ) else {
                        return Ok(fail("invalid profile request", None));
                    };
                    let preset_name = safe_label(args.get(5));
                    let Some(stored) = args.get(6).and_then(Value::as_bool) else {
                        return Ok(fail("invalid profile request", None));
                    };
                    op.blocking(move |op| {
                        let _guard = worker.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let current = worker.running_appid(&op.env);
                        let mut profiles = worker.load_profiles(&op.env)?;
                        if let Some(refusal) = scope_refusal(&id, &current, None, stored, &profiles) {
                            return Ok(fail(refusal, None));
                        }
                        let mut state = worker.load_settings(&op.env)?;
                        if state.get("enabled") != Some(&Value::Bool(true)) {
                            return Ok(fail("plugin disabled", None));
                        }
                        worker.prepare_cpu_profile(op, &mut state, &mut profiles, &id, None)?;
                        let ceilings = worker.allowed_ceilings_mw(op, &state);
                        let p = profiles.get_mut(&id).and_then(Value::as_object_mut).unwrap();
                        let eff_preset = if preset_name.is_empty() {
                            p.get("ac_preset").and_then(Value::as_str).unwrap_or("").to_owned()
                        } else {
                            preset_name.clone()
                        };
                        let ac = worker.target_for_preset(&state, spl, sppt, fppt, &eff_preset, ceilings);
                        p.insert("ac_separate".into(), json!(ac_sep));
                        p.insert("ac_spl".into(), json!(ac.0));
                        p.insert("ac_sppt".into(), json!(ac.1));
                        p.insert("ac_fppt".into(), json!(ac.2));
                        if !preset_name.is_empty() {
                            p.insert("ac_preset".into(), json!(preset_name));
                        }
                        let prev_state = state.clone();
                        let prev_applied = worker.lock().applied_mw;
                        if !stored && worker.hw.read_ac_online(op) {
                            let want = if ac_sep {
                                ac
                            } else {
                                let p_spl = p.get("spl").and_then(Value::as_i64).unwrap_or(16_000);
                                let p_sppt = p.get("sppt").and_then(Value::as_i64).unwrap_or(25_000);
                                let p_fppt = p.get("fppt").and_then(Value::as_i64).unwrap_or(30_000);
                                let p_preset = p.get("preset").and_then(Value::as_str).unwrap_or("");
                                worker.target_for_preset(
                                    &state, p_spl, p_sppt, p_fppt, p_preset, ceilings,
                                )
                            };
                            let (res, _) = worker.apply_limits_with_cpu(op, &state, want.0, want.1, want.2, None);
                            if !res.success {
                                return Ok(answer(&res, None));
                            }
                            state.insert("active_spl".into(), json!(want.0));
                            state.insert("active_sppt".into(), json!(want.1));
                            state.insert("active_fppt".into(), json!(want.2));
                        }
                        worker.write_keys_or_rollback(
                            op,
                            &[
                                (SETTINGS_KEY_SETTINGS, Value::Object(state)),
                                (SETTINGS_KEY_GAME_PROFILES, Value::Object(profiles)),
                            ],
                            &prev_state,
                            prev_applied,
                        )?;
                        Ok(ok(None))
                    })
                    .await
                }
                "delete_game_profile" => {
                    let Some(id) = args.first().and_then(app_id) else {
                        return Ok(fail("invalid app id", None));
                    };
                    op.blocking(move |op| {
                        let _guard = worker.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut profiles = worker.load_profiles(&op.env)?;
                        let mut inactive = worker.load_inactive_profiles(&op.env)?;
                        profiles.remove(&id);
                        inactive.remove(&id);
                        let mut state = worker.load_settings(&op.env)?;
                        let prev_state = state.clone();
                        let prev_applied = worker.lock().applied_mw;
                        if state.get("enabled") == Some(&Value::Bool(true))
                            && worker.running_appid(&op.env) == id
                        {
                            let ac = worker.hw.read_ac_online(op);
                            let target = worker.global_triplet(op, &state, ac);
                            let (res, _) = worker.apply_limits_with_cpu(op, &state, target.0, target.1, target.2, None);
                            if !res.success {
                                return Ok(answer(&res, None));
                            }
                            state.insert("active_spl".into(), json!(target.0));
                            state.insert("active_sppt".into(), json!(target.1));
                            state.insert("active_fppt".into(), json!(target.2));
                        }
                        worker.write_keys_or_rollback(
                            op,
                            &[
                                (SETTINGS_KEY_SETTINGS, Value::Object(state)),
                                (SETTINGS_KEY_GAME_PROFILES, Value::Object(profiles)),
                                (SETTINGS_KEY_INACTIVE_PROFILES, Value::Object(inactive)),
                            ],
                            &prev_state,
                            prev_applied,
                        )?;
                        Ok(ok(None))
                    })
                    .await
                }
                "set_game_profile_active" => {
                    let (Some(id), Some(active)) = (
                        args.first().and_then(app_id),
                        args.get(1).and_then(Value::as_bool),
                    ) else {
                        return Ok(fail("invalid profile request", None));
                    };
                    op.blocking(move |op| {
                        let _guard = worker.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut state = worker.load_settings(&op.env)?;
                        let prev_state = state.clone();
                        let prev_applied = worker.lock().applied_mw;
                        let mut profiles = worker.load_profiles(&op.env)?;
                        let mut inactive = worker.load_inactive_profiles(&op.env)?;
                        if !active {
                            if let Some(p) = profiles.remove(&id) {
                                inactive.insert(id.clone(), p);
                            }
                        } else if let Some(mut p) = inactive.remove(&id) {
                            if !profiles.contains_key(&id) {
                                if state.get("extras_unlocked") != Some(&Value::Bool(true))
                                    && let Some(obj) = p.as_object_mut()
                                {
                                    let std = ceilings_mw(worker.refresh_caps(op));
                                    let mins = worker
                                        .lock()
                                        .firmware_caps
                                        .map_or((HARD_MIN_MW, HARD_MIN_MW, HARD_MIN_MW), |c| c.mins_mw());
                                    clamp_profile_triplets(obj, mins, std, true);
                                }
                                profiles.insert(id.clone(), p);
                            }
                        } else {
                            worker.prepare_cpu_profile(op, &mut state, &mut profiles, &id, None)?;
                        }
                        if state.get("enabled") == Some(&Value::Bool(true))
                            && worker.running_appid(&op.env) == id
                        {
                            let ac = worker.hw.read_ac_online(op);
                            let target = if let Some(p) = profiles.get(&id).and_then(Value::as_object) {
                                worker.profile_target(op, &state, p, ac)
                            } else {
                                worker.global_triplet(op, &state, ac)
                            };
                            let (res, _) = worker.apply_limits_with_cpu(op, &state, target.0, target.1, target.2, None);
                            if !res.success {
                                return Ok(answer(&res, None));
                            }
                            state.insert("active_spl".into(), json!(target.0));
                            state.insert("active_sppt".into(), json!(target.1));
                            state.insert("active_fppt".into(), json!(target.2));
                        }
                        worker.write_keys_or_rollback(
                            op,
                            &[
                                (SETTINGS_KEY_SETTINGS, Value::Object(state)),
                                (SETTINGS_KEY_GAME_PROFILES, Value::Object(profiles)),
                                (SETTINGS_KEY_INACTIVE_PROFILES, Value::Object(inactive)),
                            ],
                            &prev_state,
                            prev_applied,
                        )?;
                        Ok(ok(None))
                    })
                    .await
                }
                "get_cpu_power_controls" => {
                    let app_raw = args.first();
                    let ac_raw = args.get(1);
                    let app = app_raw.and_then(app_id_or_none);
                    let ac = ac_raw.and_then(Value::as_bool);
                    op.blocking(move |op| {
                        let _guard = worker.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let (Some(selected), Some(ac_profile)) = (app, ac) else {
                            let s = worker.cpu_scoped_status(
                                &op.env,
                                "",
                                false,
                                Some(false),
                                "invalid CPU profile context",
                            )?;
                            return Ok(cpu_answer(s));
                        };
                        if ac_profile && selected.is_empty() {
                            let s = worker.cpu_scoped_status(
                                &op.env,
                                "",
                                false,
                                Some(false),
                                "invalid CPU profile context",
                            )?;
                            return Ok(cpu_answer(s));
                        }
                        let s = worker.cpu_scoped_status(&op.env, &selected, ac_profile, None, "")?;
                        Ok(cpu_answer(s))
                    })
                    .await
                }
                "set_cpu_boost" | "set_epp" => {
                    let field = if rpc == "set_cpu_boost" {
                        FIELD_CPU_BOOST
                    } else {
                        FIELD_EPP
                    };
                    let val = args.first().cloned().unwrap_or(Value::Null);
                    let app = args.get(1).and_then(app_id_or_none);
                    let ac = args.get(2).and_then(Value::as_bool);
                    let exp_raw = args.get(3);
                    let exp_ok = match exp_raw {
                        None | Some(Value::Null) => Ok(None),
                        Some(v) => app_id_or_none(v).map(Some).ok_or(()),
                    };
                    let stored = args.get(4).and_then(Value::as_bool);
                    op.blocking(move |op| {
                        let (Some(selected), Some(ac_profile), Ok(expected), Some(stored)) =
                            (app, ac, exp_ok, stored)
                        else {
                            let s = worker.cpu_scoped_status(
                                &op.env,
                                "",
                                false,
                                Some(false),
                                "invalid CPU profile context",
                            )?;
                            return Ok(cpu_answer(s));
                        };
                        if (ac_profile && selected.is_empty()) || (stored && selected.is_empty()) {
                            let s = worker.cpu_scoped_status(
                                &op.env,
                                &selected,
                                ac_profile,
                                Some(false),
                                "invalid CPU profile context",
                            )?;
                            return Ok(cpu_answer(s));
                        }
                        let s = worker.set_cpu_control(
                            op,
                            field,
                            &val,
                            &selected,
                            ac_profile,
                            expected.as_deref(),
                            stored,
                        )?;
                        Ok(cpu_answer(s))
                    })
                    .await
                }
                _ => Err(Error::refusal(format!("Unknown tdp call: {rpc}"))),
            }
        })
    }

    fn unload(&self, _op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            worker.lock().ready = false;
            let monitors: Vec<Monitor> = self.monitors.borrow_mut().drain(..).collect();
            for m in monitors {
                m.stop().await;
            }
            Ok(())
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            worker.lock().ready = false;
            let monitors: Vec<Monitor> = self.monitors.borrow_mut().drain(..).collect();
            for m in monitors {
                m.stop().await;
            }
            op.blocking(move |op| {
                let _guard = worker
                    .mutation_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                worker.release_controls_locked(op)
            })
            .await
        })
    }

    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        self.uninstall(op)
    }

    fn resumed(&self) {
        let w = self.worker();
        let mut g = w.lock();
        g.invalidate_limits_cache();
        g.rapl.reset();
    }
}
