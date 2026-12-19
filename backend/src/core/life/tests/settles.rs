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
