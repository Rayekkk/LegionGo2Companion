// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The fan registers of the embedded controller behind I/O ports 0x4E (index) and 0x4F (data). SOURCE.md says where the
//! facts about the protocol come from.
//!
//! Only the consoles of [`MODELS`] get here. BIOS and EC versions are not pinned: the guardian checks how the interface
//! behaves ([`Ec::plausible`], its self-test). The only registers ever written are the two bytes of the override.

use std::time::Duration;

use dk::{Error, Map, Value, json};

use super::policy::{MAX_RPM, MIN_RPM, STOP_OVERRIDE, encode_target};
use crate::core::Root;
use crate::diag::{Diag, Key};

/// The two ports and the lock every process that uses them holds around a transaction.
pub trait Ports {
    fn read(&mut self, port: u16) -> Result<u8, Error>;
    fn write(&mut self, port: u16, value: u8) -> Result<(), Error>;
    /// Take the lock; `false` while another process has it.
    fn try_lock(&mut self) -> Result<bool, Error>;
    fn unlock(&mut self) -> Result<(), Error>;
}

const INDEX: u16 = 0x4E;
const DATA: u16 = 0x4F;
const OVERRIDE_LOW: u16 = 0xC6C8;
const OVERRIDE_HIGH: u16 = 0xC6C9;
const WHITELIST: [u16; 10] = [
    0xC300, 0xC301, 0xC307, 0xC683, 0xC6C0, 0xC6C1, 0xC6C2, 0xC6C3, 0xC6C8, 0xC6C9,
];

// the errnos of Linux, also where the tests run on Windows
const EPIPE: i32 = 32;
const ECONNABORTED: i32 = 103;
const ECONNRESET: i32 = 104;
const ESHUTDOWN: i32 = 108;
const ETIMEDOUT: i32 = 110;
const ECONNREFUSED: i32 = 111;

const PAUSE: &str = "Pause";
const RETRY: &str = "Retry";
pub(super) const FAULT: &str = "Fault";
/// The EC or the guardian did not answer in time.
pub const TIMED_OUT: &str = "FanTimeout";

/// Power or process lifecycle: release, keep the saved choice, go on later.
pub fn pause(text: impl Into<String>) -> Error {
    Error::new(PAUSE, text)
}

/// A passing software or timing failure: release, try again a few times.
pub fn retry(text: impl Into<String>) -> Error {
    Error::new(RETRY, text)
}

/// Anything else: release and stay off.
pub fn fault(text: impl Into<String>) -> Error {
    Error::new(FAULT, text)
}

/// Whether the text was written for the user.
pub fn for_user(error: &Error) -> bool {
    [PAUSE, RETRY, FAULT, dk::INVALID].contains(&error.name())
}

/// The class of a session's end: "pause", "retry" or "fault".
pub fn outcome_of(error: &Error) -> &'static str {
    match (error.name(), error.errno()) {
        (PAUSE, _) => "pause",
        (RETRY | TIMED_OUT, _) => "retry",
        // a dead or stopping plugin breaks the socket
        (_, Some(EPIPE | ESHUTDOWN | ECONNABORTED | ECONNRESET | ECONNREFUSED)) => "pause",
        (_, Some(ETIMEDOUT)) => "retry",
        _ => "fault",
    }
}

/// The writes that change the override from `current` to `target`. The firmware may look after either byte, so every
/// value in between is a speed the fan can run at, or for a stop one that asks for a stop; never zero, the firmware's
/// own control, which only [`Ec::release`] reaches.
pub fn transition_bytes(current: i64, target: i64) -> Result<Vec<(u16, u8)>, Error> {
    let speed = |v: i64| (MIN_RPM..=MAX_RPM).contains(&v);
    let allowed = |v: i64| v == 0 || v == STOP_OVERRIDE || speed(v);
    if !allowed(current) || !allowed(target) || target == 0 {
        return Err(fault(
            "Foreign/partial fan target; release instead of overwriting.",
        ));
    }
    let (high, low) = ((target >> 8) as u8, (target & 255) as u8);
    let mut plans = vec![
        vec![(OVERRIDE_HIGH, high), (OVERRIDE_LOW, low)],
        vec![(OVERRIDE_LOW, low), (OVERRIDE_HIGH, high)],
    ];
    // 1500 <-> 4800 is unsafe both ways round: an inner high byte first is the bridge
    plans.extend((MIN_RPM / 256 + 1..MAX_RPM / 256).map(|bridge| {
        vec![
            (OVERRIDE_HIGH, bridge as u8),
            (OVERRIDE_LOW, low),
            (OVERRIDE_HIGH, high),
        ]
    }));
    let safe = |v: i64| match speed(current) && speed(target) {
        true => speed(v),
        false => 0 < v && v < MIN_RPM || speed(v),
    };
    for plan in plans {
        let mut value = current;
        let mut steps = vec![];
        let bounded = plan.into_iter().all(|(address, byte)| {
            let next = match address {
                OVERRIDE_HIGH => i64::from(byte) << 8 | value & 255,
                _ => value & 0xff00 | i64::from(byte),
            };
            if next != value {
                steps.push((address, byte));
            }
            value = next;
            safe(value)
        });
        if bounded {
            return Ok(steps);
        }
    }
    Err(fault("No bounded fan byte transition."))
}

/// A console the fan may be driven on: what its DMI must say, word for word (`bios` is a prefix).
pub struct Model {
    pub product: &'static str,
    version: &'static str,
    board: Option<&'static str>,
    bios: &'static str,
    /// Admitted before it was tested on one.
    pub beta: bool,
}

pub const MODELS: [Model; 4] = [
    Model {
        product: "83N0",
        version: "Legion Go 8ASP2",
        board: Some("LNVNB161216"),
        bios: "",
        beta: false,
    },
    // The same ERAM/SMA2 fields in its BIOS, the fan registers unconfirmed; its board name is unknown, so its BIOS line
    // stands in.
    Model {
        product: "83N1",
        version: "Legion Go 8AHP2",
        board: None,
        bios: "RQCN",
        beta: true,
    },
    // Go S: the same ERAM fields at another base, no ACPI code on 0x4E/0x4F; both BIOSes have identical ERAM/SMA2 fields
    // and one EC code family. The fan registers were confirmed on one 83N6 (issue #11), not yet on an 83L3.
    Model {
        product: "83N6",
        version: "Legion Go S 8APU1",
        board: None,
        bios: "S0CN",
        beta: true,
    },
    Model {
        product: "83L3",
        version: "Legion Go S 8ARP1",
        board: None,
        bios: "QCCN",
        beta: true,
    },
];

/// The model this is, and its BIOS version.
pub fn platform_check(root: &Root) -> Result<(&'static Model, String), Error> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(fault(
            "Fan Control requires a validated Legion Go 2 or Legion Go S platform.",
        ));
    }
    model_check(&|name| root.text(&format!("sys/class/dmi/id/{name}")))
}

pub fn model_check(
    read: &dyn Fn(&str) -> Result<String, Error>,
) -> Result<(&'static Model, String), Error> {
    let product = read("product_name")?;
    let bios = read("bios_version")?;
    let model = MODELS.iter().find(|model| model.product == product);
    if let Some(model) = model
        && read("sys_vendor")? == "LENOVO"
        && read("product_version")? == model.version
        && (model.board.is_none() || read("board_name").ok().as_deref() == model.board)
        && bios.starts_with(model.bios)
    {
        return Ok((model, bios));
    }
    Err(fault(
        "Fan Control supports only the Legion Go 2 (83N0 / 83N1) and the Legion Go S (83L3 / 83N6).",
    ))
}

/// The selectors found at the first transaction (primary, secondary, address high and low); every transaction leaves
/// them as they were.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Baseline(pub [u8; 4]);

/// One reading of the fan registers.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub ec_version: String,
    pub rpm: i64,
    pub effective: i64,
    pub override_: i64,
    pub ec_temperature: i64,
    pub power_mode: i64,
    /// Set when three reads in a row said the firmware drives the fan.
    pub automatic_reads: Option<i64>,
}

impl Status {
    pub fn to_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        for (key, value) in [
            ("ec_version", json!(self.ec_version)),
            ("rpm", json!(self.rpm)),
            ("effective", json!(self.effective)),
            ("override", json!(self.override_)),
            ("ec_temperature", json!(self.ec_temperature)),
            ("power_mode", json!(self.power_mode)),
        ] {
            map.insert(key.into(), value);
        }
        if let Some(reads) = self.automatic_reads {
            map.insert("automatic_reads".into(), json!(reads));
        }
        map
    }
}

/// The fan registers, through [`Ports`].
pub struct Ec {
    ports: Box<dyn Ports>,
    diag: Diag,
    pub baseline: Option<Baseline>,
    version: Option<String>,
}

impl Ec {
    pub fn new(ports: Box<dyn Ports>, diag: &Diag, baseline: Option<Baseline>) -> Self {
        Self {
            ports,
            diag: diag.clone(),
            baseline,
            version: None,
        }
    }

    fn primary(&mut self, value: u8) -> Result<(), Error> {
        self.ports.write(INDEX, value)?;
        match self.ports.read(INDEX)? == value {
            true => Ok(()),
            false => Err(retry("EC primary selector interference.")),
        }
    }

    fn secondary(&mut self, value: u8) -> Result<(), Error> {
        if !(0x10..=0x12).contains(&value) {
            return Err(Error::new(dk::INVALID, "Unknown EC selector."));
        }
        self.primary(0x2E)?;
        self.ports.write(DATA, value)?;
        match self.ports.read(DATA)? == value {
            true => Ok(()),
            false => Err(retry("EC secondary selector interference.")),
        }
    }

    fn selector_read(&mut self, register: u8) -> Result<u8, Error> {
        self.secondary(register)?;
        self.primary(0x2F)?;
        self.ports.read(DATA)
    }

    fn selector_write(&mut self, register: u8, value: u8) -> Result<(), Error> {
        self.secondary(register)?;
        self.primary(0x2F)?;
        self.ports.write(DATA, value)?;
        match self.ports.read(DATA)? == value {
            true => Ok(()),
            false => Err(retry("EC address selector interference.")),
        }
    }

    fn address(&mut self, address: u16) -> Result<(), Error> {
        if !WHITELIST.contains(&address) {
            let text = "EC address outside the fan whitelist.";
            return Err(Error::new(dk::INVALID, text));
        }
        self.selector_write(0x11, (address >> 8) as u8)?;
        self.selector_write(0x10, (address & 255) as u8)?;
        self.secondary(0x12)?;
        self.primary(0x2F)
    }

    pub fn byte(&mut self, address: u16) -> Result<u8, Error> {
        self.address(address)?;
        self.ports.read(DATA)
    }

    /// Two bytes the EC may change in between: the high one has to read the same before and after.
    pub fn word(&mut self, address: u16) -> Result<i64, Error> {
        for _ in 0..3 {
            let high = self.byte(address + 1)?;
            let low = self.byte(address)?;
            if high == self.byte(address + 1)? {
                return Ok(i64::from(high) << 8 | i64::from(low));
            }
        }
        Err(retry("Unstable EC word."))
    }

    pub fn override_(&mut self) -> Result<i64, Error> {
        self.word(OVERRIDE_LOW)
    }

    /// The only place that writes EC data.
    pub(super) fn write_byte(
        &mut self,
        address: u16,
        value: u8,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(), Error> {
        let high = address == OVERRIDE_HIGH && i64::from(value) <= MAX_RPM / 256;
        if !(high || address == OVERRIDE_LOW) {
            return Err(Error::new(dk::INVALID, "Unsafe EC data write."));
        }
        self.address(address)?;
        if stopped() {
            return Err(fault(
                "Fan lease expired immediately before its data write.",
            ));
        }
        self.ports.write(DATA, value)?;
        match self.byte(address)? == value {
            true => Ok(()),
            false => Err(fault("EC write readback mismatch.")),
        }
    }

    pub(super) fn snapshot(&mut self) -> Result<Baseline, Error> {
        let primary = self.ports.read(INDEX)?;
        self.primary(0x2E)?;
        let mut secondary = self.ports.read(DATA)?;
        if !(0x10..=0x12).contains(&secondary) {
            // A full power loss leaves a selector nothing else sets again (no ACPI code uses 0x4E/0x4F): leave the data
            // selector, as every user of this interface does, so that later sessions start clean (issue #8).
            self.diag
                .event("fan", "ec_selector_reset")
                .warning()
                .with(Key::Previous, i32::from(secondary))
                .log();
            secondary = 0x12;
        }
        let high = self.selector_read(0x11)?;
        let baseline = Baseline([primary, secondary, high, self.selector_read(0x10)?]);
        self.baseline = Some(baseline);
        self.restore()?;
        Ok(baseline)
    }

    pub(super) fn restore(&mut self) -> Result<(), Error> {
        let Some(Baseline(before)) = self.baseline else {
            return Ok(());
        };
        self.selector_write(0x11, before[2])?;
        self.selector_write(0x10, before[3])?;
        let high = self.selector_read(0x11)?;
        let low = self.selector_read(0x10)?;
        self.secondary(before[1])?;
        let secondary = self.ports.read(DATA)?;
        self.primary(before[0])?;
        match [self.ports.read(INDEX)?, secondary, high, low] == before {
            true => Ok(()),
            false => Err(fault("EC selector restoration failed.")),
        }
    }

    /// Alone on the ports (0.3 s to get there), with the selectors put back afterwards, also after an error.
    pub fn transaction<T>(
        &mut self,
        work: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let began = std::time::Instant::now();
        while !self.ports.try_lock()? {
            if began.elapsed() >= Duration::from_millis(300) {
                let text = "EC transaction ownership timeout.";
                return Err(Error::new(TIMED_OUT, text));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let known = match self.baseline {
            Some(_) => Ok(()),
            None => self.snapshot().map(drop),
        };
        let result = known.and_then(|()| work(self));
        let restored = self.restore();
        let unlocked = self.ports.unlock();
        restored.and(unlocked).and(result)
    }

    pub fn status(&mut self) -> Result<Status, Error> {
        let version = format!("{}.{}", self.byte(0xC300)?, self.byte(0xC301)?);
        if *self.version.get_or_insert_with(|| version.clone()) != version {
            return Err(fault("EC version changed during the session."));
        }
        let status = Status {
            ec_version: version,
            rpm: self.word(0xC6C0)?,
            effective: self.word(0xC6C2)?,
            override_: self.override_()?,
            ec_temperature: self.byte(0xC307)?.into(),
            power_mode: self.byte(0xC683)?.into(),
            automatic_reads: None,
        };
        if [status.rpm, status.effective, status.override_]
            .iter()
            .any(|v| *v > 10000)
        {
            return Err(fault("Implausible EC fan telemetry."));
        }
        Ok(status)
    }

    /// Before the first write: two readings of everything have to agree.
    pub fn plausible(&mut self) -> Result<Status, Error> {
        let (first, second) = (self.status()?, self.status()?);
        if first.override_ != second.override_
            || (first.ec_temperature - second.ec_temperature).abs() > 2
        {
            return Err(fault(
                "EC fan readings are unstable; Fan Control stays on automatic.",
            ));
        }
        Ok(second)
    }

    /// Ask for a speed (0: a real stop). `stopped` is asked again right before each byte.
    pub fn set_target(&mut self, rpm: i64, stopped: &dyn Fn() -> bool) -> Result<(), Error> {
        let target = encode_target(rpm)?;
        let plan = transition_bytes(self.override_()?, target)?;
        if stopped() {
            return Err(fault("Fan lease already withdrawn."));
        }
        for (address, byte) in plan {
            self.write_byte(address, byte, stopped)?;
        }
        match self.override_()? == target {
            true => Ok(()),
            false => Err(fault("Fan target readback failed.")),
        }
    }

    /// Give the fan back to the firmware, whatever the override is.
    pub fn release(&mut self) -> Result<(), Error> {
        if self.override_()? != 0 {
            // keep it running on the way where possible, also from a foreign half-written value
            let order = match self.byte(OVERRIDE_HIGH)? >= 6 {
                true => [OVERRIDE_LOW, OVERRIDE_HIGH],
                false => [OVERRIDE_HIGH, OVERRIDE_LOW],
            };
            for address in order {
                self.write_byte(address, 0, &|| false)?;
            }
        }
        match self.override_()? {
            0 => Ok(()),
            _ => Err(fault("Firmware automatic release not confirmed.")),
        }
    }
}
