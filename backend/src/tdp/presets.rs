// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Pure TDP preset tables, clamping, EPP validation, RyzenAdj output parsing and drift math.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::core::device::Console;

/// SPL, SPPT and FPPT in milliwatts.
pub(crate) type Mw = (i64, i64, i64);
/// Each preset and what it runs, in the order both panels show them.
pub(crate) type Presets = [(&'static str, Mw); 4];

pub(crate) const HARD_MIN_MW: i64 = 5_000;
pub(crate) const HARD_MAX_MW: i64 = 50_000;
/// The largest limit a settings file may hold: above every firmware's own ceiling (53 W on a Go S).
pub(crate) const SAVED_MAX_MW: i64 = 100_000;
pub(crate) const FALLBACK_STD_MW: Mw = (35_000, 37_000, 45_000);
pub(crate) const MAX_GAME_PROFILES: usize = 512;
pub(crate) const MAX_LABEL_LENGTH: usize = 96;
pub(crate) const EPP_MIN: i64 = 0;
pub(crate) const EPP_MAX: i64 = 255;

pub(crate) const DRIFT_TOLERANCE_WMI_W: f64 = 1.0;
pub(crate) const DRIFT_TOLERANCE_RYZENADJ_SPL_W: f64 = 6.0;

pub(crate) const UNSUPPORTED_MODEL: &str =
    "TDP control is available only on Lenovo Legion Go consoles.";
pub(crate) const EXTRAS_UNAVAILABLE: &str = "Allow up to 50 W is not available on this console.";
pub(crate) const NO_FIRMWARE_TDP: &str = "This console's firmware does not expose TDP controls.";
pub(crate) const NOT_CONFIRMED: &str = "The change wasn't confirmed. Check the current value.";
pub(crate) const RYZENADJ_UNSUPPORTED_CPU: &str =
    "RyzenAdj does not support this console's processor.";

pub(crate) const PRESET_LADDER: [&str; 3] = ["silent", "balanced", "performance"];
/// The firmware attributes of SPL, SPPT and FPPT.
pub(crate) const WMI_ATTRS: [&str; 3] = ["ppt_pl1_spl", "ppt_pl2_sppt", "ppt_pl3_fppt"];

pub(crate) const EPP_NAMED_VALUES: [(&str, i64); 4] = [
    ("performance", 0),
    ("balance_performance", 128),
    ("balance_power", 191),
    ("power", 255),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WmiCaps {
    pub spl: (i64, i64),
    pub sppt: (i64, i64),
    pub fppt: (i64, i64),
}

impl WmiCaps {
    pub(crate) fn mins_mw(&self) -> Mw {
        (self.spl.0 * 1000, self.sppt.0 * 1000, self.fppt.0 * 1000)
    }

    pub(crate) fn maxs_mw(&self) -> Mw {
        (self.spl.1 * 1000, self.sppt.1 * 1000, self.fppt.1 * 1000)
    }

    pub(crate) fn min_w(&self) -> i64 {
        self.spl.0.min(self.sppt.0).min(self.fppt.0)
    }

    pub(crate) fn contains_w(&self, spl: i64, sppt: i64, fppt: i64) -> bool {
        (self.spl.0..=self.spl.1).contains(&spl)
            && (self.sppt.0..=self.sppt.1).contains(&sppt)
            && (self.fppt.0..=self.fppt.1).contains(&fppt)
    }
}

pub(crate) fn ceilings_mw(caps: Option<WmiCaps>) -> Mw {
    caps.map_or(FALLBACK_STD_MW, |c| c.maxs_mw())
}

pub(crate) fn extras_ceilings_mw(std: Mw) -> Mw {
    (std.0, HARD_MAX_MW, HARD_MAX_MW)
}

pub(crate) fn extras_supported(console: Option<Console>) -> bool {
    matches!(console, Some(Console::Go1 | Console::Go2))
}

/// SPL never above SPPT, SPPT never above FPPT, each inside its range; the minimums win over the ceilings.
pub(crate) fn clamp_triplet((spl, sppt, fppt): Mw, mins: Mw, ceilings: Mw) -> Mw {
    let spl = spl.min(ceilings.0).max(mins.0);
    let fppt = fppt.min(ceilings.2).max(spl).max(mins.1).max(mins.2);
    let sppt = sppt.min(ceilings.1).min(fppt).max(spl).max(mins.1);
    (spl, sppt, fppt)
}

/// A saved number as 2.5.0 read it: numbers and text with a whole number.
fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(on) => Some(i64::from(*on)),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Three saved values inside the hard bounds; a missing one is its `missing`, and one that is no number makes all
/// three `defaults`. Firmware ceilings do not belong here: they change (charger, temperature) and what is read is
/// saved again.
pub(crate) fn saved_triplet(values: [Option<&Value>; 3], missing: Mw, defaults: Mw) -> Mw {
    let pick = |value: Option<&Value>, missing| value.map_or(Some(missing), whole);
    let [spl, sppt, fppt] = values;
    match (
        pick(spl, missing.0),
        pick(sppt, missing.1),
        pick(fppt, missing.2),
    ) {
        (Some(spl), Some(sppt), Some(fppt)) => {
            let all = |value| (value, value, value);
            clamp_triplet((spl, sppt, fppt), all(HARD_MIN_MW), all(SAVED_MAX_MW))
        }
        _ => defaults,
    }
}

fn preset_row(
    console: Option<Console>,
    model: Option<&str>,
    battery: bool,
) -> [(i64, i64, i64); 3] {
    let key = match model {
        Some(m @ ("83N0" | "83N1" | "83L3" | "83N6" | "83E1")) => m,
        _ => match console {
            Some(Console::Go1) => "83E1",
            Some(Console::GoS) => "83L3",
            _ => "83N0",
        },
    };
    if battery {
        match key {
            "83L3" | "83N6" => [(10, 10, 20), (15, 15, 30), (25, 25, 35)],
            "83E1" => [(8, 8, 20), (15, 15, 30), (20, 20, 35)],
            _ => [(8, 8, 20), (16, 16, 30), (20, 20, 35)],
        }
    } else {
        match key {
            "83L3" | "83N6" => [(10, 15, 20), (15, 25, 30), (30, 35, 40)],
            "83E1" => [(8, 15, 20), (15, 25, 30), (20, 32, 35)],
            _ => [(8, 15, 20), (16, 25, 30), (20, 32, 35)],
        }
    }
}

pub(crate) fn presets_table(
    console: Option<Console>,
    model: Option<&str>,
    caps: Option<WmiCaps>,
    battery: bool,
) -> Presets {
    let std = ceilings_mw(caps);
    let mins = caps.map_or((HARD_MIN_MW, HARD_MIN_MW, HARD_MIN_MW), |c| c.mins_mw());
    let [silent, balanced, performance] = preset_row(console, model, battery)
        .map(|(a, b, c)| clamp_triplet((a * 1000, b * 1000, c * 1000), mins, std));
    [
        ("silent", silent),
        ("balanced", balanced),
        ("performance", performance),
        ("max", std),
    ]
}

/// The values of a preset; nothing for another name.
pub(crate) fn preset(table: &Presets, name: &str) -> Option<Mw> {
    table.iter().find(|(key, _)| *key == name).map(|(_, v)| *v)
}

pub(crate) fn presets_json(table: &Presets) -> Value {
    let rows = table
        .iter()
        .map(|(name, values)| ((*name).to_owned(), watts_json(*values)));
    Value::Object(rows.collect())
}

/// `{"spl": 16, "sppt": 25, "fppt": 30}`
pub(crate) fn watts_json((spl, sppt, fppt): Mw) -> Value {
    json!({"spl": spl / 1000, "sppt": sppt / 1000, "fppt": fppt / 1000})
}

pub(crate) fn safe_label(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(|s| s.chars().take(MAX_LABEL_LENGTH).collect())
        .unwrap_or_default()
}

pub(crate) fn canonical_epp_syntax(value: Option<&Value>) -> Option<String> {
    canonical_epp_str(value?.as_str()?)
}

pub(crate) fn canonical_epp_str(value: &str) -> Option<String> {
    if value.is_empty() || value == "custom" {
        return None;
    }
    if value == "0"
        || (value.len() <= 3
            && value.as_bytes()[0].is_ascii_digit()
            && value.as_bytes()[0] != b'0'
            && value.bytes().all(|b| b.is_ascii_digit()))
    {
        let n: i64 = value.parse().ok()?;
        return (EPP_MIN..=EPP_MAX).contains(&n).then(|| value.to_owned());
    }
    let bytes = value.as_bytes();
    if bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        Some(value.to_owned())
    } else {
        None
    }
}

pub(crate) fn is_epp_decimal(value: &str) -> bool {
    value == "0"
        || (!value.is_empty()
            && value.len() <= 3
            && value.as_bytes()[0] != b'0'
            && value.bytes().all(|b| b.is_ascii_digit()))
}

pub(crate) fn epp_named_numeric(name: &str) -> Option<i64> {
    EPP_NAMED_VALUES
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, v)| *v)
}

pub(crate) fn parse_ryzenadj_output(text: &str) -> BTreeMap<String, f64> {
    let mut values = BTreeMap::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() < 3 {
            continue;
        }
        let name = parts[1].trim().to_ascii_uppercase();
        let Ok(val) = parts[2].trim().parse::<f64>() else {
            continue;
        };
        if !val.is_finite() {
            continue;
        }
        if name.contains("STAPM") && name.contains("LIMIT") {
            values.insert("spl_limit".into(), val);
        } else if name.contains("STAPM") && name.contains("VALUE") {
            values.insert("spl_value".into(), val);
        } else if name.contains("FAST") && name.contains("LIMIT") {
            values.insert("fppt_limit".into(), val);
        } else if name.contains("FAST") && name.contains("VALUE") {
            values.insert("fppt_value".into(), val);
        } else if name.contains("SLOW") && name.contains("LIMIT") {
            values.insert("sppt_limit".into(), val);
        } else if name.contains("SLOW") && name.contains("VALUE") {
            values.insert("sppt_value".into(), val);
        } else if name.contains("PPT")
            && name.contains("LIMIT")
            && !name.contains("APU")
            && !values.contains_key("sppt_limit")
        {
            values.insert("sppt_limit".into(), val);
        } else if name.contains("PPT")
            && name.contains("VALUE")
            && !name.contains("APU")
            && !values.contains_key("sppt_value")
        {
            values.insert("sppt_value".into(), val);
        }
    }
    values
}

/// Whether the limits read back are the wanted ones, in watts. RyzenAdj reports the STAPM limit for SPL, which drifts
/// watts below what was set under load; SPPT and FPPT do not, so a reverted boost shows.
pub(crate) fn limits_match_target(
    current: (f64, f64, f64),
    wanted: (f64, f64, f64),
    source: &str,
) -> bool {
    let spl_tol = if source == "wmi" {
        DRIFT_TOLERANCE_WMI_W
    } else {
        DRIFT_TOLERANCE_RYZENADJ_SPL_W
    };
    (current.0 - wanted.0).abs() <= spl_tol
        && (current.1 - wanted.1).abs() <= DRIFT_TOLERANCE_WMI_W
        && (current.2 - wanted.2).abs() <= DRIFT_TOLERANCE_WMI_W
}
