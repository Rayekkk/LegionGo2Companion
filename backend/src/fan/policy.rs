// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Curves, saved settings and how fast the fan may change: decisions only, no hardware.

use std::collections::{BTreeMap, VecDeque};

use dk::{Error, Value, json};

pub const MIN_RPM: i64 = 1500;
pub const MAX_RPM: i64 = 4800;
/// The 100 °C point never runs slower than this.
pub const LAST_MIN_RPM: i64 = 2000;
/// An override above zero but below every speed is a real stop; zero gives the fan back to the firmware.
pub const STOP_OVERRIDE: i64 = 256;
/// Full speed at once from here, whatever the curve says.
pub const HARD_MAX_C: f64 = 100.0;
pub const PRESETS: [&str; 5] = ["silent", "balanced", "performance", "max", "custom"];
/// A fan restarted from a stop runs at least this long and stops only this far below the temperature it started at;
/// without it a console that idles warmer than the curve's stop point restarts the fan every 35 s (issue #11).
const STOP_MIN_RUN_S: f64 = 60.0;
const STOP_HYSTERESIS_C: f64 = 5.0;

/// Eight `[°C, RPM]` points.
pub type Curve = [[i64; 2]; 8];

/// Starting points for editing, not firmware profiles.
pub const SILENT: Curve = [
    [0, 0],
    [35, 0],
    [45, 1500],
    [55, 1800],
    [65, 2400],
    [75, 3300],
    [85, 4200],
    [100, 4800],
];
pub const BALANCED: Curve = [
    [0, 1500],
    [35, 1500],
    [45, 1800],
    [55, 2400],
    [65, 3000],
    [75, 3700],
    [85, 4400],
    [100, 4800],
];
pub const AGGRESSIVE: Curve = [
    [0, 2000],
    [35, 2300],
    [45, 2800],
    [55, 3400],
    [65, 4000],
    [75, 4500],
    [85, 4800],
    [100, 4800],
];

fn invalid(text: impl Into<String>) -> Error {
    Error::new(dk::INVALID, text)
}

pub fn valid_rpm(rpm: i64) -> bool {
    rpm == 0 || (MIN_RPM..=MAX_RPM).contains(&rpm)
}

/// Whether a stop was asked for too long ago; a rotor coasting down from 4800 RPM can take more than 12 s.
pub fn stop_timed_out(rpm: i64, effective: i64, elapsed: f64, settle: f64) -> bool {
    elapsed > settle && (rpm != 0 || effective != 0)
}

/// The override that asks for a speed.
pub fn encode_target(rpm: i64) -> Result<i64, Error> {
    match rpm {
        0 => Ok(STOP_OVERRIDE),
        _ if valid_rpm(rpm) => Ok(rpm),
        _ => Err(invalid("Use stop or a supported positive fan target.")),
    }
}

pub fn validate_curve(value: &Value) -> Result<Curve, Error> {
    let points = value.as_array().filter(|points| points.len() == 8);
    let points = points.ok_or_else(|| invalid("A curve must contain exactly eight points."))?;
    let mut curve = [[0; 2]; 8];
    let (mut last_t, mut last_rpm) = (-1, 0);
    for (i, point) in points.iter().enumerate() {
        let Some([t, rpm]) = point.as_array().map(Vec::as_slice) else {
            return Err(invalid("Invalid curve point."));
        };
        let (Some(t), Some(rpm)) = (t.as_i64(), rpm.as_i64()) else {
            return Err(invalid("Temperature and RPM must be integers."));
        };
        if !(last_t < t && t <= 100) || !valid_rpm(rpm) || rpm < last_rpm {
            return Err(invalid(
                "Curve points must be ordered and inside the validated operating range.",
            ));
        }
        if i == 7 && (t != 100 || rpm < LAST_MIN_RPM) {
            return Err(invalid(format!(
                "The last point must be at 100°C and run at least {LAST_MIN_RPM} RPM."
            )));
        }
        curve[i] = [t, rpm];
        (last_t, last_rpm) = (t, rpm);
    }
    Ok(curve)
}

/// Before 2.2.1 the 100 °C point could go down to [`MIN_RPM`]; such a saved curve keeps its shape on the new floor.
fn saved_curve(value: Option<&Value>) -> Result<Curve, Error> {
    let mut value = value.cloned().unwrap_or_default();
    if value.as_array().is_some_and(|points| points.len() == 8)
        && value[7].as_array().is_some_and(|point| point.len() == 2)
        && let Some(rpm) = value[7][1].as_i64()
        && (MIN_RPM..LAST_MIN_RPM).contains(&rpm)
    {
        value[7][1] = json!(LAST_MIN_RPM);
    }
    validate_curve(&value)
}

/// What the user chose, as saved under `state` in fan_settings.json.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub revision: i64,
    pub unit: String,
    pub global: Curve,
    /// Curves for power presets, used when `assign` is on.
    pub presets: BTreeMap<String, Curve>,
    pub assign: bool,
    /// Why an error turned the fan off, until the user turns it on again.
    pub stopped: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            revision: 0,
            unit: "rpm".into(),
            global: BALANCED,
            presets: BTreeMap::new(),
            assign: false,
            stopped: String::new(),
        }
    }
}

impl Settings {
    /// Schema 4 only (the first one released): anything else waits for the user. Unknown keys are dropped.
    pub fn parse(value: &Value) -> Result<Self, Error> {
        if value.get("schema").and_then(Value::as_i64) != Some(4) {
            return Err(invalid(
                "Unsupported fan settings schema; review before enabling.",
            ));
        }
        let revision = value.get("revision").and_then(Value::as_i64);
        let (Some(enabled), Some(revision)) = (
            value.get("enabled").and_then(Value::as_bool),
            revision.filter(|r| *r >= 0),
        ) else {
            return Err(invalid("Invalid fan settings intent."));
        };
        let saved = value.get("presets").and_then(Value::as_object);
        let saved = saved.filter(|p| p.keys().all(|name| PRESETS.contains(&name.as_str())));
        let saved = saved.ok_or_else(|| invalid("Unknown Companion preset assignment."))?;
        let unit = match value.get("display_unit") {
            None => Some("rpm"),
            Some(unit) => unit.as_str().filter(|u| ["rpm", "percent"].contains(u)),
        };
        let unit = unit.ok_or_else(|| invalid("Unknown fan speed display unit."))?;
        let assign = match value.get("assign_tdp_presets") {
            None => Some(false),
            Some(assign) => assign.as_bool(),
        };
        let assign = assign.ok_or_else(|| invalid("TDP curve assignments must be a boolean."))?;
        let global = saved_curve(value.get("global_curve"))?;
        let mut presets = BTreeMap::new();
        for (name, curve) in saved {
            presets.insert(name.clone(), saved_curve(Some(curve))?);
        }
        Ok(Self {
            enabled,
            revision,
            unit: unit.into(),
            global,
            presets,
            assign,
            stopped: match value.get("stopped").and_then(Value::as_str) {
                Some(reason) if !enabled => reason.into(),
                _ => String::new(),
            },
        })
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({"schema": 4, "enabled": self.enabled, "revision": self.revision,
            "display_unit": self.unit, "global_curve": self.global, "presets": self.presets,
            "assign_tdp_presets": self.assign});
        if !self.stopped.is_empty() {
            value["stopped"] = json!(self.stopped);
        }
        value
    }
}

/// The speed a curve asks for at this temperature.
pub fn target_for(curve: &Curve, temperature: f64) -> i64 {
    if temperature >= HARD_MAX_C {
        return MAX_RPM;
    }
    if temperature <= curve[0][0] as f64 {
        return curve[0][1];
    }
    for pair in curve.windows(2) {
        let ([a, r1], [b, r2]) = (pair[0], pair[1]);
        if temperature <= b as f64 {
            let raw = r1 as f64 + (r2 - r1) as f64 * (temperature - a as f64) / (b - a) as f64;
            return match raw > 0.0 {
                true => MIN_RPM.max(raw.ceil() as i64),
                false => 0,
            };
        }
    }
    curve[7][1]
}

/// The commanded speed over time. It rises within two samples; it falls after 2 °C of cooling and 5 s, by 300 RPM every
/// 2 s. Zero is a real stop. At 100 °C full speed skips every wait.
pub struct CurveControl {
    pub target: i64,
    started: f64,
    spun_at: f64,
    spun_temperature: f64,
    peak: f64,
    cool_since: Option<f64>,
    last_down: f64,
    /// After a change of the curve it goes down without waiting for the temperature to fall.
    settling: bool,
    history: VecDeque<(f64, i64)>,
}

impl CurveControl {
    pub fn new(now: f64, temperature: f64, curve: &Curve) -> Self {
        let target = target_for(curve, temperature);
        Self {
            target,
            started: now,
            // a fan that already ran was not restarted by us: only the temperature margin applies
            spun_at: now - STOP_MIN_RUN_S,
            spun_temperature: temperature,
            peak: temperature,
            cool_since: None,
            last_down: now,
            settling: false,
            history: VecDeque::from([(now, target)]),
        }
    }

    /// The curve changed.
    pub fn retarget(&mut self, temperature: f64, now: f64) {
        self.settling = true;
        self.peak = temperature;
        self.cool_since = Some(now);
        self.last_down = now;
    }

    fn remember(&mut self, now: f64) {
        if self.history.back().is_none_or(|last| last.1 != self.target) {
            self.history.push_back((now, self.target));
        }
        while self.history.len() > 1 && self.history[1].0 <= now - 12.0 {
            self.history.pop_front();
        }
    }

    fn spin_up(&mut self, now: f64, temperature: f64) {
        self.started = now;
        self.history.clear();
        (self.spun_at, self.spun_temperature) = (now, temperature);
    }

    /// Full speed now. A healthy rotor still gets its time to accelerate, and repeated hot samples do not renew it.
    pub fn force_max(&mut self, now: f64, temperature: f64) {
        if self.target == 0 {
            self.spin_up(now, temperature);
        }
        self.target = MAX_RPM;
        self.peak = temperature;
        self.cool_since = None;
        self.settling = false;
        self.remember(now);
    }

    pub fn step(&mut self, curve: &Curve, temperature: f64, now: f64) -> i64 {
        let desired = target_for(curve, temperature);
        if temperature >= HARD_MAX_C {
            self.force_max(now, temperature);
            return self.target;
        }
        if self.target == 0 && desired > 0 {
            self.spin_up(now, temperature);
            self.target = desired;
            self.peak = temperature;
            self.settling = false;
            self.history.push_back((now, desired));
        }
        if desired > self.target {
            self.target = desired.min(self.target + 2000);
            self.peak = temperature;
            self.cool_since = None;
            self.settling = false;
        } else if desired < self.target {
            if temperature > self.peak + 2.0 && desired > target_for(curve, self.peak) {
                self.settling = false;
            }
            if temperature <= self.peak - 2.0 || self.settling {
                let since = *self.cool_since.get_or_insert(now);
                if now - since >= 5.0 && now - self.last_down >= 2.0 {
                    let next = desired.max(self.target - 300);
                    let may_stop = now - self.spun_at >= STOP_MIN_RUN_S
                        && (self.settling
                            || temperature <= self.spun_temperature - STOP_HYSTERESIS_C);
                    self.target = match (next < MIN_RPM, may_stop) {
                        (false, _) => next,
                        (true, true) => 0,
                        (true, false) => MIN_RPM,
                    };
                    self.last_down = now;
                    if self.target == desired {
                        self.settling = false;
                        self.peak = temperature;
                    }
                }
            } else {
                self.cool_since = None;
                self.peak = self.peak.max(temperature);
            }
        } else {
            self.cool_since = None;
            self.peak = self.peak.max(temperature);
        }
        self.remember(now);
        self.target
    }

    /// Whether the fan turns far slower than the lowest speed asked of it within the last 12 s, so a rising target gets
    /// its time and repeated edits hide nothing.
    pub fn is_stalled(&self, rpm: i64, now: f64, grace: f64) -> bool {
        let lowest = self.history.iter().map(|(_, target)| *target).min();
        let required = MIN_RPM.max(lowest.unwrap_or(MIN_RPM));
        self.target > 0 && now - self.started > grace && (rpm as f64) < 0.6 * required as f64
    }
}
