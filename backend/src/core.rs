// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The core: what starts, stops, admits and pauses the modules, and what they are built on.
//!
//! # How to write a module
//!
//! A module is one file or folder of `src/` with a type that implements [`Module`] and `pub fn new(env: &Env) -> Self`.
//! The core alone decides when it runs; nothing else in the program changes.
//!
//! **Interface.** Everything runs on one thread, so a module keeps its state in `Cell`/`RefCell` (never borrowed across
//! an `.await`) and what its threads need in `Arc<Mutex<_>>`. The core never runs two of a module's `start`, `call`,
//! `restore`, `unload`, `uninstall` and `withdraw` at once (controller and remap share one queue); monitors run beside
//! them. A `call` gets its arguments with the defaults filled in, unchecked: check them. It answers a D2 answer
//! (`dk::rpc::ok`/`fail`) or a plain value, which becomes the state. An error made with [`dk::Error::refusal`] shows
//! its text to the user; any other is "Unexpected error (...)", so use the first for what the user can act on.
//! `unload` may come after a failed start, without one, and twice. `withdraw` follows `unload`.
//!
//! **Work and locks.** Each call carries an [`Op`]. Files and devices: `op.blocking(|op| ...)`, a thread that always
//! runs to its end, so half a change is never left because a caller went away. In it, hold `op.firmware()?` around one
//! WMI or EC call and `op.controller()?` around one exchange with the pads (`controller` first when both are needed);
//! never take another lock or wait while holding one. Programs: `dk::process`, with a time limit.
//!
//! **Stop.** The core calls `closing` on every module, then has 4 s for all of them: each waits for its own running
//! call only, then `unload`s. So call `op.check()?` between the steps of anything that takes longer than a second and
//! wait with `op.sleep()`/`op.pause()`: they end at once. Work that must not stay half done writes a journal first
//! ([`store::write_object`]) and finishes or undoes it at the next start. Keep the handles of `op.monitor(...)` and
//! stop them in `unload`.
//!
//! **Device events.** [`uevent::Uevents`] in a monitor: hints to look again, never the only check.
//!
//! **Settings.** Keep one [`Store`], opened in the first `op.blocking` of `start` (opening reads the disk). `set`
//! changes memory, `commit` saves; commit only what the hardware confirmed. Formats and names stay those of 2.5.0.
//!
//! **Log.** `op.event(...)`, `op.transition(...)`: see [`crate::diag`].
//!
//! **Tests.** Never the real `/sys` or `/dev`: take every path from `op.env.root`, which a test points at a
//! [`testing::Scratch`] folder, and time from `op.env.clock`, which it moves. Keep decisions in plain functions and put
//! the hardware or program behind a small trait or function the test replaces. [`testing::run`] runs async tests,
//! [`testing::env`] makes an [`Env`], [`testing::op`] an [`Op`].

pub mod active_app;
pub mod clock;
pub mod conflict;
pub mod device;
pub mod life;
pub mod root;
pub mod store;
pub mod uevent;
pub mod work;

#[cfg(test)]
pub mod testing;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use dk::{Error, Map, Value};

pub use clock::{Clock, ResumeWatch};
pub use device::{Console, Device};
pub use life::{Core, Maintenance, Source};
pub use root::Root;
pub use store::Store;
pub use work::{Kind, Monitor, Op, Stop, settled_read};

use crate::diag::Diag;

/// The modules, in the order they start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Name {
    /// Power limits and CPU.
    Tdp,
    /// Fan curves.
    Fan,
    /// Vibration.
    Vibration,
    /// HDR brightness of games.
    Display,
    /// Band policy.
    Wifi,
    /// Stick rings and the power-button light.
    Rgb,
    /// Button mapping.
    Remap,
    /// Charging limit.
    Battery,
    /// Gyro source and controller sleep.
    Controller,
}

impl Name {
    /// All of them, in the order they start.
    pub const ALL: [Name; 9] = [
        Name::Tdp,
        Name::Fan,
        Name::Vibration,
        Name::Display,
        Name::Wifi,
        Name::Rgb,
        Name::Remap,
        Name::Battery,
        Name::Controller,
    ];

    /// Its name in settings, events and the panel.
    pub fn as_str(self) -> &'static str {
        match self {
            Name::Tdp => "tdp",
            Name::Fan => "fan",
            Name::Vibration => "vibration",
            Name::Display => "display",
            Name::Wifi => "wifi",
            Name::Rgb => "rgb",
            Name::Remap => "remap",
            Name::Battery => "battery",
            Name::Controller => "controller",
        }
    }

    /// The module of that name.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|n| n.as_str() == name)
    }

    /// Whether it uses the controllers: it pauses while their firmware is written.
    pub fn is_controller(self) -> bool {
        matches!(
            self,
            Name::Controller | Name::Remap | Name::Rgb | Name::Vibration
        )
    }
}

/// The console's (Decky's) user, never root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    /// Login name.
    pub name: String,
    /// Home folder.
    pub home: PathBuf,
    /// User id.
    pub uid: u32,
    /// Group id.
    pub gid: u32,
}

/// Sends an event to the panel.
pub type Emit = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// What the program gives every module. Clones share it.
#[derive(Clone)]
pub struct Env {
    /// Where `/sys`, `/proc` and the others are.
    pub root: Root,
    /// Monotonic time and suspend.
    pub clock: Clock,
    /// The event log.
    pub diag: Diag,
    /// Decky's folder for the plugin's settings.
    pub settings: PathBuf,
    /// The installed plugin.
    pub plugin: PathBuf,
    /// Its version.
    pub version: String,
    /// The desktop user; `None` when Decky does not say who it is.
    pub account: Option<Account>,
    /// `(env.emit)("tdp_info", json!({...}))`: an event for the panel.
    pub emit: Emit,
    /// The power preset now in effect ("silent", "balanced"...), kept by TDP for the fan's assigned curves; `None`
    /// while TDP does not control the power.
    pub power_preset: Arc<Mutex<Option<String>>>,
    /// The hardware locks and the controllers' pause.
    pub(crate) shared: Arc<work::Shared>,
}

/// The future of a module's method: `Box::pin(async move { ... })`.
pub type Fut<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + 'a>>;

/// A part of the plugin the user can turn off. See the top of this file.
pub trait Module {
    /// Whether this console has what it controls: else it is hidden, never started and its calls are refused. Reads
    /// only; an error hides it too.
    fn applicable<'a>(&'a self, env: &'a Env, device: &'a Device) -> Fut<'a, bool>;

    /// Read the settings, take back what an earlier run left, apply the user's choices, begin monitors.
    fn start(&self, op: Op) -> Fut<'_, ()>;

    /// One of its RPCs, by name.
    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value>;

    /// A stop was announced: what must not wait for the running call (the fan's lease, a download). Returns at once.
    fn closing(&self) {}

    /// End monitors and put back what may not outlive the plugin.
    fn unload(&self, op: Op) -> Fut<'_, ()>;

    /// Give the hardware back for good (also before every update). The user's choices stay saved.
    fn uninstall(&self, op: Op) -> Fut<'_, ()>;

    /// The user turned the module off: give the hardware back and say so only when it is confirmed. An error is shown
    /// and the user, or the next start, tries again.
    fn withdraw(&self, op: Op) -> Fut<'_, ()>;

    /// What turning the module on again should bring back (the user's choices, no hardware state); read before
    /// `withdraw` changes it.
    fn resume(&self, _op: Op) -> Fut<'_, Map<String, Value>> {
        Box::pin(async { Ok(Map::new()) })
    }

    /// Bring that back, after a start.
    fn restore(&self, _op: Op, _resume: Map<String, Value>) -> Fut<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    /// A controller came or went, or its driver did.
    fn controller_event(&self) {}

    /// Controller maintenance ended: the pads may have other device paths now.
    fn resumed(&self) {}
}

/// `Err` unless a D2 answer says ok, with the refusal's code (its state's `error`) kept for [`refusal_code`].
pub fn require_ok(answer: &Value) -> Result<(), Error> {
    if answer.get("ok") == Some(&Value::Bool(true)) {
        return Ok(());
    }
    let text = answer.get("error").and_then(Value::as_str);
    let text = text
        .filter(|t| !t.is_empty())
        .unwrap_or("Hardware restoration was not confirmed.");
    let code = answer.pointer("/state/error").cloned().unwrap_or_default();
    Err(Error::new("NotConfirmed", text)
        .into_refusal()
        .with("code", code))
}

/// The code of a refused answer or error: why nothing was changed.
pub fn refusal_code(error: &Error) -> Option<&str> {
    error.extra().get("code").and_then(Value::as_str)
}

/// Replaced by each module as it is written.
pub fn not_implemented(what: &str) -> Error {
    Error::refusal(format!("{what} is not implemented yet."))
}

/// A module that is not written yet: nothing starts, every call is refused, nothing is touched.
#[macro_export]
macro_rules! unwritten_module {
    ($module:ident, $what:literal) => {
        /// Not written yet.
        pub struct $module;

        impl $module {
            /// The module.
            pub fn new(_env: &$crate::core::Env) -> Self {
                Self
            }
        }

        impl $crate::core::Module for $module {
            fn applicable<'a>(
                &'a self,
                _env: &'a $crate::core::Env,
                device: &'a $crate::core::Device,
            ) -> $crate::core::Fut<'a, bool> {
                Box::pin(async { Ok(device.console.is_some()) })
            }
            fn start(&self, _op: $crate::core::Op) -> $crate::core::Fut<'_, ()> {
                Box::pin(async { Err($crate::core::not_implemented($what)) })
            }
            fn call(
                &self,
                _op: $crate::core::Op,
                _rpc: &'static str,
                _args: Vec<dk::Value>,
            ) -> $crate::core::Fut<'_, dk::Value> {
                Box::pin(async { Err($crate::core::not_implemented($what)) })
            }
            fn unload(&self, _op: $crate::core::Op) -> $crate::core::Fut<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn uninstall(&self, _op: $crate::core::Op) -> $crate::core::Fut<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn withdraw(&self, _op: $crate::core::Op) -> $crate::core::Fut<'_, ()> {
                Box::pin(async { Ok(()) })
            }
        }
    };
}
