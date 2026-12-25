// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek
// https://github.com/Rayekkk/LegionGo2Companion

//! Legion Go 2 Companion: the hardware controls of Lenovo's handhelds in one plugin.
//!
//! One program in several processes, told apart by the first argument. Without one it is the plugin's backend, run as
//! root by Decky. [`core`] starts, stops and admits the modules (how to write one is at its top), [`rpcs`] lists the
//! calls, [`diag`] is the event log; every other file is one part of the plugin.

#![cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        unused_imports,
        reason = "the fan, its processes and much of the sysfs work are Linux only; on Windows only the tests run"
    )
)]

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
    dk::plugin::relay_if_asked(); // first: under Decky Loader main runs twice
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        None => backend(),
        Some("fan-guardian") => fan::guardian(&args[1..]),
        Some("fan-backup") => fan::backup(&args[1..]),
        Some("wifi-guard") => wifi::guard(&args[1..]),
        Some("display-io") => display::io(&args[1..]),
        Some(_) => {
            eprintln!("Legion Go 2 Companion's backend: unknown argument");
            2
        }
    };
    exit(code)
}

/// The modules, in the order of [`core::Name::ALL`].
fn modules(env: &Env) -> Vec<Rc<dyn Module>> {
    let remap = remap::Remap::new(env);
    let controller = controller::Controller::new(env, remap.pad_type());
    vec![
        Rc::new(tdp::Tdp::new(env)),
        Rc::new(fan::Fan::new(env)),
        Rc::new(vibration::Vibration::new(env)),
        Rc::new(display::Display::new(env)),
        Rc::new(wifi::Wifi::new(env)),
        Rc::new(rgb::Rgb::new(env)),
        Rc::new(remap),
        Rc::new(battery::Battery::new(env)),
        Rc::new(controller),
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
    let diag = Diag::new(&root, &clock);
    diag.note_panics();
    let env = Env {
        diag,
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

#[cfg(all(test, unix))]
mod tests {
    use crate::core::testing::{Scratch, alone};

    #[test]
    fn the_backend_serves_decky_only_with_its_folders() {
        let start = |folders: Option<&Scratch>| {
            let mut test = alone("tests::the_backend_alone");
            test.env_remove("DECKY_PLUGIN_DIR")
                .env_remove("DECKY_PLUGIN_SETTINGS_DIR");
            if let Some(folders) = folders {
                test.env("DECKY_PLUGIN_DIR", &folders.0)
                    .env("DECKY_PLUGIN_SETTINGS_DIR", &folders.0)
                    // it ends here, before the first step of a start
                    .env("DRL_PLUGIN_SOCKET", folders.0.join("none/socket"));
            }
            let done = test.output().unwrap();
            let text = [done.stdout, done.stderr].concat();
            String::from_utf8_lossy(&text).into_owned()
        };
        let text = start(None);
        assert!(text.contains("the backend returned 1"), "{text}");
        assert!(text.contains("Decky did not say where"), "{text}");
        let text = start(Some(&Scratch::new()));
        assert!(text.contains("cannot serve"), "{text}");
        assert!(!text.contains("the backend returned"), "{text}");
    }

    #[test]
    fn an_unknown_argument_starts_nothing() {
        let done = alone("tests::the_program_alone").output().unwrap();
        let text = String::from_utf8_lossy(&done.stderr);
        assert_eq!(done.status.code(), Some(2), "{text}");
        assert!(text.contains("unknown argument"), "{text}");
    }

    #[test]
    #[ignore = "started by the test above"]
    fn the_program_alone() {
        // the first argument is one of the test's
        assert!(std::env::args().nth(1).is_some());
        super::main();
    }

    #[test]
    fn files_are_for_deckys_user_and_never_for_root() {
        for (user, known) in [
            (Some("nobody"), true),
            (Some("root"), false),
            (Some("no such user"), false),
            (None, false),
        ] {
            let mut test = alone("tests::the_account_alone");
            match user {
                Some(user) => test.env("DECKY_USER", user),
                None => test.env_remove("DECKY_USER"),
            };
            let done = test.output().unwrap();
            let text = String::from_utf8_lossy(&done.stdout);
            let expected = format!("account: {:?}", user.filter(|_| known));
            assert!(text.contains(&expected), "{expected}: {text}");
        }
    }

    #[test]
    #[ignore = "started by the test above"]
    fn the_account_alone() {
        let account = super::account();
        assert!(account.as_ref().is_none_or(|account| account.uid > 0));
        println!("account: {:?}", account.map(|account| account.name));
    }

    #[test]
    #[ignore = "started by the test above"]
    fn the_backend_alone() {
        // never with a socket it could serve: it would start on this machine
        if let Some(socket) = std::env::var_os("DRL_PLUGIN_SOCKET") {
            assert!(!std::path::Path::new(&socket).parent().unwrap().exists());
        } else {
            assert!(std::env::var_os("DECKY_PLUGIN_DIR").is_none());
        }
        println!("the backend returned {}", super::backend());
    }
}
