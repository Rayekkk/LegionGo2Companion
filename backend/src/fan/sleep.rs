// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The fan goes back to the firmware before the console sleeps: a delay inhibitor of login1 and its signal, over a
//! connection of our own to the system bus.

use std::os::fd::OwnedFd;
use std::path::Path;

use dk::Error;
use nix::errno::Errno;

use super::ec::{fault, pause};
use crate::core::dbus::{BUS, BUS_PATH, Bus};

/// Looked at on every round of the guardian and its backup.
pub trait SleepGuard {
    /// An error as soon as the console wants to sleep, or this protection is gone.
    fn check(&mut self) -> Result<(), Error>;
}

const LOGIN: &str = "org.freedesktop.login1";
const LOGIN_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
/// Of system errors, which a session that is starting tries again. In one that runs the errno says how it counts: a bus
/// that went away is a pause, a slow one worth a retry.
const UNAVAILABLE: &str = "Fan suspend protection is unavailable.";

/// The delay inhibitor, held until this is dropped: after the last readback of a released fan.
pub struct Login {
    bus: Bus,
    owner: String,
    _inhibitor: OwnedFd,
}

impl Login {
    /// `socket`: the system bus. A console that already goes to sleep is a pause.
    pub fn open(socket: &Path) -> Result<Self, Error> {
        let mut bus = Bus::open(socket, UNAVAILABLE)?;
        let sleep = format!(
            "type='signal',sender='{LOGIN}',path='{LOGIN_PATH}',interface='{MANAGER}',member='PrepareForSleep'"
        );
        let owner = format!(
            "type='signal',sender='{BUS}',path='{BUS_PATH}',interface='{BUS}',member='NameOwnerChanged',arg0='{LOGIN}'"
        );
        bus.call(BUS, BUS_PATH, BUS, "AddMatch", &[&sleep])?;
        bus.call(BUS, BUS_PATH, BUS, "AddMatch", &[&owner])?;
        let reply = bus.call(BUS, BUS_PATH, BUS, "GetNameOwner", &[LOGIN])?;
        let owner = reply.reader("s").and_then(|mut body| body.string());
        let owner = owner.filter(|name| !name.is_empty());
        let owner = owner.ok_or_else(|| fault("Missing login1 owner; fan control remains off."))?;
        let why = "Release custom fan override before sleep";
        let arguments = ["sleep", "LegionGo2Companion", why, "delay"];
        let reply = bus.call(LOGIN, LOGIN_PATH, MANAGER, "Inhibit", &arguments);
        let mut reply = reply.map_err(|error| match error.errno() {
            // login1 gives out no inhibitors while a sleep is under way
            Some(errno) if errno == Errno::EINPROGRESS as i32 => preparing_sleep(),
            _ => error,
        })?;
        let index = reply.reader("h").and_then(|mut body| body.u32());
        let held = index.filter(|i| (*i as usize) < reply.files.len());
        let held = held.ok_or_else(|| fault("Missing fan sleep delay inhibitor."))?;
        let inhibitor = reply.files.swap_remove(held as usize);
        // a sleep that was already being prepared sends no signal any more
        let properties = "org.freedesktop.DBus.Properties";
        let asked = [MANAGER, "PreparingForSleep"];
        let reply = bus.call(LOGIN, LOGIN_PATH, properties, "Get", &asked)?;
        let preparing = reply.reader("v").and_then(|mut body| {
            (body.signature()? == "b").then_some(())?;
            body.u32()
        });
        if preparing != Some(0) {
            return Err(preparing_sleep());
        }
        let mut login = Self {
            bus,
            owner,
            _inhibitor: inhibitor,
        };
        login.check()?;
        Ok(login)
    }
}

fn preparing_sleep() -> Error {
    pause("Sleep is preparing; fan control remains off.")
}

impl SleepGuard for Login {
    fn check(&mut self) -> Result<(), Error> {
        for _ in 0..16 {
            let Some(message) = self.bus.next(0.0)? else {
                return Ok(());
            };
            if message.is_signal(BUS, "NameOwnerChanged") {
                let name = message.reader("sss").and_then(|mut body| body.string());
                if name.is_none_or(|name| name == LOGIN) {
                    return Err(pause(
                        "login1 restarted; fan sleep protection must be renewed.",
                    ));
                }
            }
            if message.is_signal(MANAGER, "PrepareForSleep") {
                if message.sender != self.owner {
                    return Err(fault(
                        "Unexpected sleep signal owner; fan control withdrawn.",
                    ));
                }
                if message.reader("b").and_then(|mut body| body.u32()) != Some(0) {
                    return Err(pause(
                        "Suspend requested; firmware automatic restored before sleep.",
                    ));
                }
            }
        }
        Err(fault("Fan sleep event queue exceeded its bounded budget."))
    }
}
