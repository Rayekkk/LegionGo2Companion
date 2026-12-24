// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Pure packet decoders and InputPlumber filter math.

use std::collections::{BTreeMap, BTreeSet};

use dk::Error;
use serde_json::{Value, json};

pub(crate) const SOURCES: [&str; 4] = ["system", "combined", "left", "right"];
pub(crate) const SIDES: [&str; 2] = ["left", "right"];
pub(crate) const SLEEP_MINUTES: [i64; 7] = [0, 5, 10, 15, 30, 45, 60];
/// What hid-lenovo-go takes for `fps_mode_dpi`.
pub(crate) const MOUSE_DPI: [i64; 4] = [500, 800, 1200, 1800];
pub(crate) const IMU_KEYS: [&str; 6] = [
    "Accelerometer:Center",
    "Accelerometer:Left",
    "Accelerometer:Right",
    "Gyroscope:Center",
    "Gyroscope:Left",
    "Gyroscope:Right",
];

pub(crate) fn ctl_err(msg: impl Into<String>) -> Error {
    Error::new("ControllerError", msg).into_refusal()
}

pub(crate) fn imu_err(msg: impl Into<String>) -> Error {
    Error::new("ImuError", msg).into_refusal()
}

pub(crate) fn choice_pending_err(msg: impl Into<String>) -> Error {
    Error::new("ChoicePending", msg).into_refusal()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ImuPair {
    pub left: bool,
    pub right: bool,
}

impl ImuPair {
    pub(crate) fn get(&self, side: &str) -> bool {
        if side == "left" {
            self.left
        } else {
            self.right
        }
    }

    pub(crate) fn set(&mut self, side: &str, value: bool) {
        if side == "left" {
            self.left = value;
        } else {
            self.right = value;
        }
    }

    pub(crate) fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        if obj.len() != 2 {
            return None;
        }
        Some(Self {
            left: obj.get("left")?.as_bool()?,
            right: obj.get("right")?.as_bool()?,
        })
    }

    pub(crate) fn to_json(self) -> Value {
        json!({ "left": self.left, "right": self.right })
    }
}

/// Whether the source uses the motion sensor of this pad.
pub(crate) fn selects(source: &str, side: &str) -> bool {
    source == "combined" || source == side
}

pub(crate) fn desired_filters(source: &str) -> Vec<String> {
    let keep_side = match source {
        "combined" => "Center",
        "left" => "Left",
        "right" => "Right",
        _ => return Vec::new(),
    };
    IMU_KEYS
        .iter()
        .filter(|k| k.rsplit(':').next() != Some(keep_side))
        .map(|s| (*s).to_owned())
        .collect()
}

pub(crate) fn imu_values(filters: &BTreeMap<String, Vec<String>>, source: &str) -> Vec<String> {
    let Some(list) = filters.get(source) else {
        return Vec::new();
    };
    let set: BTreeSet<&str> = list.iter().map(String::as_str).collect();
    IMU_KEYS
        .iter()
        .filter(|k| set.contains(**k))
        .map(|s| (*s).to_owned())
        .collect()
}

pub(crate) fn filter_map(raw: &Value) -> Result<BTreeMap<String, Vec<String>>, Error> {
    let Some(obj) = raw.as_object() else {
        return Err(ctl_err("InputPlumber returned an invalid filter map."));
    };
    if obj.len() > 128 {
        return Err(ctl_err("InputPlumber returned an invalid filter map."));
    }
    let mut out = BTreeMap::new();
    for (source, values) in obj {
        if source.len() > 512 || source.contains('\0') {
            return Err(ctl_err("InputPlumber returned invalid filter entries."));
        }
        let Some(arr) = values.as_array() else {
            return Err(ctl_err("InputPlumber returned invalid filter entries."));
        };
        if arr.len() > 2048 {
            return Err(ctl_err("InputPlumber returned invalid filter entries."));
        }
        let mut set = BTreeSet::new();
        for item in arr {
            let Some(s) = item.as_str() else {
                return Err(ctl_err("InputPlumber returned invalid filter entries."));
            };
            if s.is_empty() || s.len() > 256 || s.contains('\0') {
                return Err(ctl_err("InputPlumber returned invalid filter entries."));
            }
            set.insert(s.to_owned());
        }
        out.insert(source.clone(), set.into_iter().collect());
    }
    Ok(out)
}

fn axes_be(packet: &[u8], offsets: [usize; 3]) -> Value {
    let x = i16::from_be_bytes([packet[offsets[0]], packet[offsets[0] + 1]]);
    let y = i16::from_be_bytes([packet[offsets[1]], packet[offsets[1] + 1]]);
    let z = i16::from_be_bytes([packet[offsets[2]], packet[offsets[2] + 1]]);
    json!({ "x": x, "y": y, "z": z })
}

fn axes_le(packet: &[u8], offsets: [usize; 3]) -> Value {
    let x = i16::from_le_bytes([packet[offsets[0]], packet[offsets[0] + 1]]);
    let y = i16::from_le_bytes([packet[offsets[1]], packet[offsets[1] + 1]]);
    let z = i16::from_le_bytes([packet[offsets[2]], packet[offsets[2] + 1]]);
    json!({ "x": x, "y": y, "z": z })
}

fn is_physical_report(packet: &[u8]) -> bool {
    matches!(packet.len(), 60 | 64) && packet[..3] == [0x04, 0x3c, 0x74]
}

/// Whether Desktop, Page, M1 or M2 is pressed (InputPlumber `src/drivers/lego/hid_report.rs`: `show_desktop`,
/// `alt_tab`, `m1`, `m2`); `None` for another report.
pub(crate) fn mapped_button_pressed(packet: &[u8]) -> Option<bool> {
    is_physical_report(packet).then(|| packet[20] & 0x18 != 0 || packet[21] & 0x60 != 0)
}

pub(crate) fn parse_physical_report(packet: &[u8]) -> Option<Value> {
    if !is_physical_report(packet) {
        return None;
    }
    let x = u16::from_be_bytes([packet[26], packet[27]]);
    let y = u16::from_be_bytes([packet[28], packet[29]]);
    let touching = x != 0 && y != 0;
    let touchpad = if x.max(y) <= 1024 {
        json!({
            "x": if touching { json!(f64::from(x) / 1024.0) } else { Value::Null },
            "y": if touching { json!(f64::from(y) / 1024.0) } else { Value::Null },
            "is_touching": touching,
            "raw_x": x,
            "raw_y": y,
        })
    } else {
        Value::Null
    };
    let conn = |v: u8| match v {
        1 => json!("connecting"),
        2 => json!("attached"),
        3 => json!("detached"),
        _ => Value::Null,
    };
    let mode = match packet[9] {
        0 => json!("xinput"),
        1 => json!("dinput"),
        2 => json!("fps"),
        _ => Value::Null,
    };
    let bat_l = if packet[5] <= 100 {
        json!(packet[5])
    } else {
        Value::Null
    };
    let bat_r = if packet[7] <= 100 {
        json!(packet[7])
    } else {
        Value::Null
    };
    Some(json!({
        "touchpad": touchpad,
        "gyro_left": axes_be(packet, [41, 43, 45]),
        "gyro_right": axes_be(packet, [56, 54, 58]),
        "accel_left": axes_be(packet, [35, 37, 39]),
        "accel_right": axes_be(packet, [50, 48, 52]),
        "imu_timestamp_left": packet[34],
        "imu_timestamp_right": packet[47],
        "battery_left": bat_l,
        "battery_right": bat_r,
        "connection_left": conn(packet[12]),
        "connection_right": conn(packet[13]),
        "mode": mode,
    }))
}

pub(crate) fn parse_virtual_report(packet: &[u8]) -> Option<Value> {
    if packet.len() != 64 || packet[..4] != [0x01, 0x00, 0x09, 0x40] {
        return None;
    }
    let touching = (packet[10] & 0x10) != 0;
    let x = i16::from_le_bytes([packet[20], packet[21]]);
    let y = i16::from_le_bytes([packet[22], packet[23]]);
    let frame = u32::from_le_bytes([packet[4], packet[5], packet[6], packet[7]]);
    Some(json!({
        "gyro": axes_le(packet, [30, 32, 34]),
        "accel": axes_le(packet, [24, 26, 28]),
        "frame": frame,
        "touchpad": {
            "x": if touching { json!(f64::from(i32::from(x).max(-32767) + 32767) / 65534.0) } else { Value::Null },
            "y": if touching { json!(f64::from(32767 - i32::from(y).max(-32767)) / 65534.0) } else { Value::Null },
            "is_touching": touching,
            "raw_x": x,
            "raw_y": y,
        },
    }))
}
