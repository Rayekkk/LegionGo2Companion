// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek
// https://github.com/Rayekkk/LegionGo2Companion

//! Legion Go 2 Companion: the hardware controls of Lenovo's handhelds in one plugin.
//!
//! One program in several processes, told apart by the first argument. Without one it is the plugin's backend, run as
//! root by Decky. [`core`] starts, stops and admits the modules (how to write one is at its top), [`rpcs`] lists the
//! calls, [`diag`] is the event log; every other file is one part of the plugin.

// shortcut: the core offers what the modules still to be written need; remove this with the last unwritten one
#![allow(dead_code, unused_imports)]

mod battery;
mod controller;
mod core;
mod desktop;
mod diag;
mod display;
mod fan;
mod firmware;
mod inputplumber;
mod remap;
mod report;
mod rgb;
mod rpcs;
mod tdp;
mod updates;
mod vibration;
mod wifi;

use std::process::exit;
use std::rc::Rc;
use std::sync::Arc;

use dk::plugin::Plugin;

use crate::core::{Account, Clock, Core, Env, Module, Root};
use crate::diag::Diag;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        None => backend(),
        Some("fan-guardian") => fan::guardian(&args[1..]),
        Some("fan-backup") => fan::backup(&args[1..]),
        Some("wifi-guard") => wifi::guard(&args[1..]),
        Some("display-io") => display::io(&args[1..]),
        Some("desktop-launch") => desktop::launch(&args[1..]),
        Some(_) => {
            eprintln!("Legion Go 2 Companion's backend: unknown argument");
            2
        }
    };
    exit(code)
}

fn unwritten_process(name: &str) -> i32 {
    eprintln!("{name} is not implemented yet");
    1
}

/// The modules, in the order of [`core::Name::ALL`].
fn modules(env: &Env) -> Vec<Rc<dyn Module>> {
    vec![
        Rc::new(tdp::Tdp::new(env)),
        Rc::new(fan::Fan::new(env)),
        Rc::new(vibration::Vibration::new(env)),
        Rc::new(display::Display::new(env)),
        Rc::new(wifi::Wifi::new(env)),
        Rc::new(rgb::Rgb::new(env)),
        Rc::new(remap::Remap::new(env)),
        Rc::new(battery::Battery::new(env)),
        Rc::new(controller::Controller::new(env)),
    ]
}

fn backend() -> i32 {
    // without these folders every path would be relative to wherever the process was started
    let (Some(plugin), Some(settings)) = (dk::plugin::plugin_dir(), dk::plugin::settings_dir())
    else {
        eprintln!(
            "Legion Go 2 Companion cannot start: Decky did not say where the plugin and settings folders are"
        );
        return 1;
    };
    let (root, clock) = (Root::system(), Clock::real());
    let env = Env {
        diag: Diag::new(&root, &clock),
        root,
        clock,
        version: dk::plugin_version(&plugin, env!("CARGO_PKG_VERSION")),
        settings,
        plugin,
        account: account(),
        emit: Arc::new(|event, payload| dk::plugin::emit(event, vec![payload])),
        power_preset: Arc::default(),
        shared: Arc::default(),
    };
    let modules = modules(&env);
    let core = Core::new(env, modules);
    let (start, stop, remove) = (core.clone(), core.clone(), core.clone());
    rpcs::table(&core)
        .register(Plugin::new())
        .on_main(move || async move { start.start().await })
        .on_unload(move || async move { stop.unload().await })
        .on_uninstall(move || async move { remove.uninstall().await })
        .run()
}

/// The user Decky runs for, never root.
#[cfg(unix)]
fn account() -> Option<Account> {
    let name = std::env::var("DECKY_USER").ok()?;
    let user = nix::unistd::User::from_name(&name).ok()??;
    (user.uid.as_raw() > 0).then(|| Account {
        name: user.name,
        home: user.dir,
        uid: user.uid.as_raw(),
        gid: user.gid.as_raw(),
    })
}

#[cfg(not(unix))]
fn account() -> Option<Account> {
    None
}
