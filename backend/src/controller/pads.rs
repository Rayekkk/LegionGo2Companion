// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The two settings Companion keeps in each pad: its IMU bypass and its sleep time.
//!
//! Every read is a command to the pad. hid-lenovo-go reports success also when the pad did not answer, and can hand
//! back the reply to the command before, so only two equal reads count and every write is read back. Each pad is dealt
//! with on its own: one that sleeps says nothing about the other.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use dk::Error;
use serde_json::{Value, json};

use super::hw::ControllerHw;
use super::packets::{SIDES, imu_err};
use crate::core::device::Console;
use crate::core::work::{Op, settled_read};
use crate::diag::shown;

const BYPASS: &str = "imu_bypass_enabled";
const SLEEP: &str = "auto_sleep_time";

fn attribute(side: &str, name: &str) -> String {
    format!("{side}_handle/{name}")
}

/// [`settled_read`], where a failed read only counts as one that agrees with no other.
fn settled<T: PartialEq>(op: &Op, read: impl Fn() -> Result<T, Error>) -> Result<Option<T>, Error> {
    let failed = RefCell::new(None);
    let count = Cell::new(0);
    let value = settled_read(op, || {
        Ok(read().map_err(|error| {
            failed.replace(Some(error));
            count.set(count.get() + 1);
            count.get()
        }))
    })?;
    match (value, failed.take()) {
        (Some(Ok(value)), _) => Ok(Some(value)),
        (_, Some(error)) => Err(error),
        _ => Ok(None),
    }
}

/// The pads behind one checked device, which is kept for the whole operation: a hotplug cannot redirect a rollback.
pub(crate) struct Pads<'a> {
    hw: &'a dyn ControllerHw,
    op: &'a Op,
    device: PathBuf,
}

impl<'a> Pads<'a> {
    /// The receiver, with both IMU switches as the driver describes them.
    pub(crate) fn open(
        hw: &'a dyn ControllerHw,
        op: &'a Op,
        console: Console,
    ) -> Result<Self, Error> {
        let _held = op.controller()?;
        let device = hw.imu_device(&op.env.root, console)?;
        for side in SIDES {
            let options = hw.read_attr(&device, &attribute(side, "imu_bypass_enabled_index"))?;
            let mut options: Vec<&str> = options.split_whitespace().collect();
            options.sort_unstable();
            if options != ["false", "true"] {
                return Err(imu_err(format!(
                    "The {side} controller does not advertise the expected bypass values."
                )));
            }
            if !hw.attr_writable(&device, &attribute(side, BYPASS))? {
                return Err(imu_err(format!(
                    "The {side} controller IMU bypass is read-only."
                )));
            }
        }
        Ok(Self { hw, op, device })
    }

    /// The same device for undoing a change, which a stop does not refuse.
    pub(crate) fn with_op<'b>(&'b self, op: &'b Op) -> Pads<'b> {
        Pads {
            hw: self.hw,
            op,
            device: self.device.clone(),
        }
    }

    fn bypass_once(&self, side: &str) -> Result<bool, Error> {
        match self
            .hw
            .read_attr(&self.device, &attribute(side, BYPASS))?
            .as_str()
        {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(imu_err(format!(
                "The {side} controller returned an invalid IMU bypass state."
            ))),
        }
    }

    fn bypass_settled(&self, side: &str) -> Result<bool, Error> {
        settled(self.op, || self.bypass_once(side))?.ok_or_else(|| {
            imu_err(format!(
                "The {side} controller IMU bypass reading did not settle."
            ))
        })
    }

    /// The bypass of one pad.
    pub(crate) fn read(&self, side: &str) -> Result<bool, Error> {
        let _held = self.op.controller()?;
        self.bypass_settled(side)
    }

    /// Change the bypass of one pad from a value that was read, and confirm it.
    pub(crate) fn change(&self, side: &str, from: bool, to: bool) -> Result<(), Error> {
        let _held = self.op.controller()?;
        if self.bypass_once(side).ok() != Some(from) && self.bypass_settled(side)? != from {
            return Err(imu_err(
                "IMU bypass changed before the operation; no setting was written.",
            ));
        }
        self.hw.write_attr(
            &self.device,
            &attribute(side, BYPASS),
            if to { "true\n" } else { "false\n" },
        )?;
        match self.bypass_settled(side)? == to {
            true => Ok(()),
            false => Err(imu_err(format!(
                "The {side} controller did not confirm its IMU bypass setting."
            ))),
        }
    }

    /// For the panel: each pad's value, `null` for one that does not answer; available when any does.
    pub(crate) fn status(&self) -> Value {
        let reads = SIDES.map(|side| self.read(side));
        let reason = match &reads {
            [Err(error), Err(_)] => shown(error),
            _ => String::new(),
        };
        let [left, right] = reads.map(|read| json!(read.ok()));
        match reason.is_empty() {
            false => unavailable(&reason),
            true => json!({
                "available": true,
                "actual": {"left": left, "right": right},
                "identity": self.device.to_string_lossy(),
                "reason": "",
            }),
        }
    }
}

pub(crate) fn unavailable(reason: &str) -> Value {
    json!({"available": false, "actual": null, "identity": null, "reason": reason})
}

/// Whether both pads offer the sleep timer. Sends them nothing.
pub(crate) fn sleep_supported(hw: &dyn ControllerHw, op: &Op, console: Console) -> bool {
    let Ok(_held) = op.controller() else {
        return false;
    };
    hw.imu_device(&op.env.root, console).is_ok_and(|device| {
        SIDES
            .iter()
            .all(|side| hw.attr_writable(&device, &attribute(side, SLEEP)).is_ok())
    })
}

/// Write each pad whose sleep time differs, at most once; whether both report theirs. The lock is held per pad: the
/// other modules reach them in between.
pub(crate) fn apply_sleep(
    hw: &dyn ControllerHw,
    op: &Op,
    console: Console,
    minutes: u8,
) -> Result<bool, Error> {
    let device = {
        let _held = op.controller()?;
        hw.imu_device(&op.env.root, console)?
    };
    let one_pad = |side: &str| -> Result<bool, Error> {
        let _held = op.controller()?;
        let name = attribute(side, SLEEP);
        let read = || {
            let raw = hw.read_attr(&device, &name)?;
            Some(raw.as_str())
                .filter(|raw| raw.len() <= 3 && raw.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|raw| raw.parse::<u8>().ok())
                .ok_or_else(|| {
                    imu_err(format!(
                        "The {side} controller returned an invalid sleep time."
                    ))
                })
        };
        match settled(op, read)? {
            Some(current) if current == minutes => Ok(true),
            None => Ok(false), // never written on a guess: the next check reads again
            Some(_) => {
                hw.write_attr(&device, &name, &format!("{minutes}\n"))?;
                Ok(settled(op, read)? == Some(minutes))
            }
        }
    };
    let [left, right] = SIDES.map(one_pad);
    Ok(left? & right?)
}
