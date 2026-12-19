// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Whatever comes while a module starts, waits or is given back: in the end it is what the user chose last.

use super::*;

const CONTROLLERS: [Name; 4] = [Name::Vibration, Name::Rgb, Name::Remap, Name::Controller];

fn updater_begins(root: &std::path::Path, env: &Env) {
    std::fs::create_dir_all(root.join("proc/77")).unwrap();
    std::fs::write(root.join("proc/77/comm"), "fwupdtool\n").unwrap();
    env.clock.advance(Duration::from_secs(5)); // past the last look for one
}

fn updater_ends(fakes: &Fakes) {
    std::fs::remove_dir_all(fakes.root.0.join("proc/77")).unwrap();
}

/// Its first start meets an updater that has just begun.
fn meets_an_updater(fakes: &Fakes, name: Name) {
    let root = fakes.root.0.clone();
    let first = Cell::new(true);
    fakes.module(name).on("start", move |op, _| {
        if first.replace(false) {
            updater_begins(&root, &op.env);
        }
        async move { op.controller().map(|_| Value::Null) }
    });
}

#[test]
fn controllers_that_startup_left_out_for_an_updater_start_after_it() {
    run(async {
        for waited in [false, true] {
            let fakes = Fakes::new();
            meets_an_updater(&fakes, Name::Vibration);
            if waited {
                // Steam writes the parts one after another, each with a program of its own
                fakes.root.write("proc/77/comm", "fwupdtool\n");
            }
            fakes.core.start().await;
            if waited {
                updater_ends(&fakes);
                seconds(3).await;
            }
            for name in CONTROLLERS {
                let status = fakes.status(name.as_str());
                assert_eq!(status["ready"], false, "{name:?} waits");
            }
            updater_ends(&fakes);
            seconds(60).await;
            let did = fakes.did();
            for name in CONTROLLERS.map(Name::as_str) {
                assert!(has(&did, &format!("{name}.start")), "{name}: {did:?}");
                assert_eq!(fakes.status(name)["ready"], true, "{name}");
            }
        }
    });
}

async fn given_back(fakes: &Fakes, name: Name) {
    seconds(600).await;
    let (key, did) = (name.as_str(), fakes.did());
    assert!(has(&did, &format!("{key}.withdraw")), "{did:?}");
    assert_eq!(fakes.saved(key), json!({"enabled": false}));
    assert!(fakes.status(key).get("starting").is_none());
}

/// Its hardware comes after startup: a pass starts it beside the calls.
async fn comes(name: Name, prepare: impl FnOnce(&Fakes)) -> Fakes {
    let fakes = Fakes::new();
    fakes.module(name).applies.set(false);
    fakes.core.start().await;
    fakes.module(name).applies.set(true);
    fakes.did();
    prepare(&fakes);
    let core = fakes.core.clone();
    tokio::task::spawn_local(async move { core.controller_event().await });
    fakes
}

#[test]
fn a_module_turned_off_as_its_start_ends_is_given_back() {
    run(async {
        let cases = [
            (Name::Rgb, "resume"),
            (Name::Fan, "fan_set_enabled"), // the firmware has it before the choice is saved
        ];
        for (name, slow) in cases {
            // the second is longer than a start may hold back the next module
            for time in [5, 20] {
                let fakes = comes(name, |fakes| {
                    takes(fakes, name, "start", time);
                    takes(fakes, name, slow, 2);
                })
                .await;
                seconds(time - 1).await;
                assert_eq!(fakes.status(name.as_str())["starting"], true);
                fakes.switch(name.as_str(), false).await.unwrap();
                given_back(&fakes, name).await;
            }
        }
    });
}

#[test]
fn a_module_turned_off_during_a_start_that_fails_is_given_back() {
    run(async {
        let fakes = comes(Name::Rgb, |fakes| {
            fakes.module(Name::Rgb).on("start", |_, _| async {
                seconds(5).await;
                Err(Error::refusal("Busy."))
            });
        })
        .await;
        seconds(1).await;
        fakes.switch("rgb", false).await.unwrap();
        given_back(&fakes, Name::Rgb).await;
    });
}

/// Its work with the controllers comes `time` seconds after it began.
fn reaches_the_controllers_after(fakes: &Fakes, method: &'static str, time: u64) {
    fakes.module(Name::Rgb).on(method, move |op, _| async move {
        seconds(time).await;
        op.controller().map(|_| Value::Null)
    });
}

/// Off, with a choice to bring back.
async fn rgb_off() -> Fakes {
    let fakes = started().await;
    let rgb = fakes.module(Name::Rgb);
    rgb.on("resume", |_, _| async {
        Ok(json!({"control_enabled": true}))
    });
    fakes.switch("rgb", false).await.unwrap();
    fakes
}

async fn short_updater(fakes: &Fakes) {
    let env = &fakes.core.env;
    updater_begins(&fakes.root.0, env);
    let (work, _) = op(env, Name::Vibration, Kind::Work);
    work.controller().err().unwrap();
    seconds(1).await;
    updater_ends(fakes);
}

#[test]
fn choices_a_pause_cut_short_come_back_after_it() {
    run(async {
        for own in [false, true] {
            let fakes = rgb_off().await;
            // still busy when the updater has ended
            reaches_the_controllers_after(&fakes, "restore", 6);
            let (on, ()) = tokio::join!(fakes.switch("rgb", true), async {
                seconds(1).await;
                match own {
                    // the try alone, given up while the module is busy
                    true => assert!(fakes.core.maintenance().await.is_err()),
                    false => short_updater(&fakes).await,
                }
            });
            assert_eq!(on.unwrap_err(), PAUSED_TEXT);
            seconds(60).await;
            assert_eq!(fakes.saved("rgb"), json!({"enabled": true}), "{own}");
            assert_eq!(fakes.status("rgb")["ready"], true, "{own}");
        }
    });
}

#[test]
fn a_start_a_pause_cut_short_is_made_again_after_it() {
    run(async {
        for own in [false, true] {
            let fakes = comes(Name::Rgb, |fakes| {
                reaches_the_controllers_after(fakes, "start", 3);
                takes(fakes, Name::Rgb, "unload", 5); // still cleaning up when the pause has ended
            })
            .await;
            seconds(1).await;
            match own {
                true => drop(fakes.core.maintenance().await),
                false => {
                    seconds(1).await;
                    updater_begins(&fakes.root.0, &fakes.core.env);
                    seconds(2).await; // the start has met it
                    updater_ends(&fakes);
                }
            }
            seconds(60).await;
            assert_eq!(fakes.status("rgb")["ready"], true, "{own}");
        }
    });
}

#[test]
fn hardware_that_comes_during_a_maintenance_starts_after_it() {
    run(async {
        let fakes = Fakes::new();
        fakes.module(Name::Rgb).applies.set(false);
        fakes.core.start().await;
        let maintenance = fakes.core.maintenance().await.unwrap();
        fakes.module(Name::Rgb).applies.set(true);
        fakes.core.controller_event().await;
        assert!(!has(&fakes.did(), "rgb.start"));
        drop(maintenance);
        seconds(1).await;
        assert_eq!(fakes.status("rgb")["ready"], true);
    });
}
