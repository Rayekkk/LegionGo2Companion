// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The firmware's power limits (WMI attributes and the platform profile), the charger and the package's energy counter.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dk::Error;

use super::io::Io;
use super::presets::{HARD_MIN_MW, WMI_ATTRS, WmiCaps};
use crate::core::root::Root;
use crate::core::work::Op;
use crate::diag::Key;

/// A RAPL sample older than this (the panel was closed) says nothing about now: the counter may have wrapped more than
/// once meanwhile.
pub(crate) const RAPL_MAX_AGE: Duration = Duration::from_secs(10);

/// How a change went. A refusal is an answer, with the text for the user; an `Err` beside it is a stop or a fault.
#[derive(Clone, Debug)]
pub(crate) struct Applied {
    pub success: bool,
    pub error: String,
    pub code: Option<i32>,
    /// Every write went through, but the hardware holds other limits.
    pub unreached: bool,
    /// What CPU Boost and EPP, applied after the limits, could not do.
    pub cpu_errors: Vec<String>,
}

impl Applied {
    pub(crate) fn ok() -> Self {
        Self {
            success: true,
            error: String::new(),
            code: None,
            unreached: false,
            cpu_errors: vec![],
        }
    }

    pub(crate) fn fail(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: error.into(),
            ..Self::ok()
        }
    }
}

#[derive(Default)]
pub(crate) struct RaplTracker {
    last: Option<(u64, Duration)>,
}

impl RaplTracker {
    pub(crate) fn reset(&mut self) {
        self.last = None;
    }

    /// Average package draw in watts since the previous sample.
    pub(crate) fn sample(
        &mut self,
        energy_uj: u64,
        max_range_uj: Option<u64>,
        now: Duration,
    ) -> Option<f64> {
        let prev = self.last.replace((energy_uj, now))?;
        let dt = now.checked_sub(prev.1)?;
        if dt.is_zero() || dt > RAPL_MAX_AGE {
            return None;
        }
        let delta_e: u64 = if energy_uj >= prev.0 {
            energy_uj - prev.0
        } else {
            let max_range = max_range_uj?;
            max_range.checked_sub(prev.0)?.checked_add(energy_uj)?
        };
        Some(delta_e as f64 / dt.as_secs_f64() / 1_000_000.0)
    }
}

/// The firmware calls over an [`Io`]. An `Err` means a call was not made (a stop, or the hardware is busy), never that
/// the firmware refused: that would let a stopped start go on as if the attribute were missing.
pub(crate) struct Hw<'a> {
    pub io: &'a dyn Io,
    pub op: &'a Op,
    /// Grows with each write.
    pub writes: &'a AtomicU64,
}

impl Hw<'_> {
    fn root(&self) -> &Root {
        &self.op.env.root
    }

    fn read(&self, path: &Path) -> Option<String> {
        self.io.read_text(path).ok()
    }

    /// For files whose read runs a firmware method.
    fn read_firmware(&self, path: &Path) -> Result<Option<String>, Error> {
        let _held = self.op.firmware()?;
        Ok(self.read(path))
    }

    fn write_firmware(&self, path: &Path, value: &str) -> Result<Result<(), Error>, Error> {
        let _held = self.op.firmware()?;
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(self.io.write_text(path, value).map_err(Error::from))
    }

    /// The lenovo-wmi-other instance with the power attributes; its number is not fixed.
    fn attributes(&self) -> Option<PathBuf> {
        sorted(
            &self.root().path("sys/class/firmware-attributes"),
            "lenovo-wmi-other-",
        )
        .into_iter()
        .map(|dir| dir.join("attributes"))
        .find(|dir| dir.join(WMI_ATTRS[0]).is_dir())
    }

    fn attribute(&self, name: &str, leaf: &str) -> Result<Option<i64>, Error> {
        let Some(dir) = self.attributes() else {
            return Ok(None);
        };
        let text = self.read_firmware(&dir.join(name).join(leaf))?;
        Ok(text.and_then(|text| text.parse().ok()))
    }

    /// What the firmware accepts, in watts; `None` without a sane answer for all three.
    pub(crate) fn caps(&self) -> Result<Option<WmiCaps>, Error> {
        let floor = HARD_MIN_MW / 1000;
        let mut ranges = [(0, 0); 3];
        for (range, name) in ranges.iter_mut().zip(WMI_ATTRS) {
            let low = self.attribute(name, "min_value")?;
            let high = self.attribute(name, "max_value")?;
            let (Some(low), Some(high)) = (low, high) else {
                return Ok(None);
            };
            // a handheld's firmware with a ceiling under 5 W or over 100 W is misread, not a range
            if low < 0 || low > high || !(floor..=100).contains(&high) {
                return Ok(None);
            }
            *range = (low.max(floor), high);
        }
        let [spl, sppt, fppt] = ranges;
        Ok(Some(WmiCaps { spl, sppt, fppt }))
    }

    /// The limits the attributes hold: what was last written, not always what runs.
    pub(crate) fn limits(&self) -> Result<[Option<i64>; 3], Error> {
        let read = |name| self.attribute(name, "current_value");
        Ok([
            read(WMI_ATTRS[0])?,
            read(WMI_ATTRS[1])?,
            read(WMI_ATTRS[2])?,
        ])
    }

    fn choices(&self, dir: &Path) -> Vec<String> {
        let text = self.read(&dir.join("choices")).unwrap_or_default();
        text.split_whitespace().map(str::to_owned).collect()
    }

    /// The platform profile that can be tuned: the one that offers "custom".
    fn profile_dir(&self) -> Option<PathBuf> {
        sorted(&self.root().path("sys/class/platform-profile"), "")
            .into_iter()
            .find(|dir| self.choices(dir).iter().any(|choice| choice == "custom"))
    }

    pub(crate) fn has_profile(&self) -> bool {
        self.profile_dir().is_some()
    }

    /// The platform profile; `None` when there is no tunable one or it cannot be read.
    pub(crate) fn profile(&self) -> Result<Option<String>, Error> {
        match self.profile_dir() {
            Some(dir) => self.read_firmware(&dir.join("profile")),
            None => Ok(None),
        }
    }

    fn write_profile(&self, dir: &Path, value: &str) -> Result<bool, Error> {
        let result = self.write_firmware(&dir.join("profile"), value)?;
        if let Err(error) = &result {
            self.op
                .event("attribute_write")
                .warning()
                .error(error)
                .with(Key::Attribute, "platform_profile")
                .with(Key::Outcome, "failed")
                .repeat()
                .log();
        }
        Ok(result.is_ok())
    }

    /// Whether every write went through.
    fn write_limits(&self, watts: [i64; 3], again: bool) -> Result<bool, Error> {
        let Some(dir) = self.attributes() else {
            return Ok(false);
        };
        let mut all = true;
        for (name, value) in WMI_ATTRS.iter().zip(watts) {
            let path = dir.join(name).join("current_value");
            if let Err(error) = self.write_firmware(&path, &value.to_string())? {
                all = false;
                let event = self
                    .op
                    .event("attribute_write")
                    .error(&error)
                    .with(Key::Attribute, *name)
                    .with(Key::Outcome, if again { "retried" } else { "failed" })
                    .repeat();
                // a refused write in place is normal: the way through another profile writes again
                if again { event } else { event.warning() }.log();
            }
        }
        Ok(all)
    }

    /// Set the limits, in watts, and confirm them.
    ///
    /// Measured on a Legion Go 2: the firmware latches them only when the platform profile changes to "custom", and
    /// that change resets them. So unless a write in place holds, leave "custom", enter it again and write. `gentle`:
    /// not when the write in place was refused, because each time costs power for a moment.
    pub(crate) fn apply(&self, watts: [i64; 3], gentle: bool) -> Result<Applied, Error> {
        let Some(dir) = self.profile_dir() else {
            return Ok(Applied::fail("no custom platform profile"));
        };
        let want = watts.map(Some);
        if self.profile()?.as_deref() == Some("custom") {
            let taken = self.write_limits(watts, true)?;
            if self.limits()? == want {
                return Ok(Applied::ok());
            }
            if gentle && !taken {
                return Ok(Applied::fail("the firmware refuses the limits"));
            }
        }
        // through a low profile, so that the moment between is a dip and never a spike
        let choices = self.choices(&dir);
        let offered = |name: &str| choices.iter().any(|choice| choice == name);
        let between = match ["low-power", "balanced", "performance"]
            .into_iter()
            .find(|name| offered(name))
        {
            Some(name) => name,
            None if choices.is_empty() => "low-power",
            None => choices
                .iter()
                .find(|choice| *choice != "custom")
                .map_or("custom", String::as_str),
        };
        self.write_profile(&dir, between)?;
        if !self.write_profile(&dir, "custom")? {
            return Ok(Applied::fail("cannot select custom profile"));
        }
        let unreached = self.write_limits(watts, false)?;
        let wrong: Vec<String> = WMI_ATTRS
            .iter()
            .zip(watts)
            .zip(self.limits()?)
            .filter(|((_, want), got)| *got != Some(*want))
            .map(|((name, want), got)| {
                let got = got.map_or("None".to_owned(), |got| got.to_string());
                format!("{name}={got} want {want}")
            })
            .collect();
        match wrong.is_empty() {
            true => Ok(Applied::ok()),
            false => Ok(Applied {
                unreached,
                ..Applied::fail(wrong.join("; "))
            }),
        }
    }

    /// Give the limits back to the firmware: its `saved` profile where it is still offered, else Balanced. `None`
    /// without a platform profile.
    pub(crate) fn release(&self, saved: Option<&str>) -> Result<Option<Applied>, Error> {
        let Some(dir) = self.profile_dir() else {
            return Ok(None);
        };
        let choices = self.choices(&dir);
        let target = saved
            .filter(|name| *name != "custom" && choices.iter().any(|choice| choice == name))
            .unwrap_or("balanced");
        if self.write_profile(&dir, target)? && self.profile()?.as_deref() == Some(target) {
            return Ok(Some(Applied::ok()));
        }
        let (first, rest) = target.split_at_checked(1).unwrap_or((target, ""));
        Ok(Some(Applied::fail(format!(
            "{}{rest} firmware profile was not confirmed",
            first.to_uppercase()
        ))))
    }

    /// Whether a charger powers the console. Only the Mains supply says so: the USB-C ports' own `online` follows
    /// their role, and the battery says "Not charging" on the charger too when its limit holds it.
    pub(crate) fn ac_online(&self) -> Result<bool, Error> {
        let base = self.root().path("sys/class/power_supply");
        let mut mains = false;
        for supply in sorted(&base, "") {
            if self.read(&supply.join("type")).as_deref() != Some("Mains") {
                continue;
            }
            mains = true;
            if self.read_firmware(&supply.join("online"))?.as_deref() == Some("1") {
                return Ok(true);
            }
        }
        if mains {
            return Ok(false);
        }
        let status = self
            .read_firmware(&base.join("BAT0/status"))?
            .unwrap_or_default();
        Ok(!["", "Discharging", "Unknown"].contains(&status.as_str()))
    }

    /// The package's energy counter and where it wraps, in microjoules.
    pub(crate) fn energy(&self) -> Option<(u64, Option<u64>)> {
        let number = |path: PathBuf| self.read(&path)?.parse().ok();
        let dir = sorted(&self.root().path("sys/class/powercap"), "intel-rapl:")
            .into_iter()
            .find(|dir| {
                let name = self.read(&dir.join("name"));
                name.is_some_and(|name| name.starts_with("package"))
            })?;
        Some((
            number(dir.join("energy_uj"))?,
            number(dir.join("max_energy_range_uj")),
        ))
    }
}

/// What a folder holds that begins with `prefix`, in order.
fn sorted(folder: &Path, prefix: &str) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut paths: Vec<PathBuf> = entries
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}
