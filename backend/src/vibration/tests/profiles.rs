// SPDX-License-Identifier: GPL-3.0-or-later AND MIT
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What the panel is told and what a change, a refusal or a reset leaves on the controller and in the saved profiles.

use super::*;

const ATTRS: [&str; 5] = PROFILE_ATTRS;

impl Rig {
    async fn started(self) -> Self {
        self.module.start(self.op(Kind::Start).0).await.unwrap();
        self
    }

    /// What was written since the last call.
    fn wrote(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.hw.lock().unwrap().writes)
    }

    fn set_attr(&self, name: &str, value: &str) {
        let mut hw = self.hw.lock().unwrap();
        hw.attrs.insert(name.into(), value.into());
    }

    fn pad(&self) -> [String; 5] {
        ATTRS.map(|name| self.hw.lock().unwrap().attrs[name].clone())
    }
}

#[test]
fn a_switch_saved_as_a_number_and_a_number_saved_as_a_switch_are_read() {
    assert_eq!(coerce_int(Some(&json!(true)), 3, 0, Some(3)), 1);
    assert_eq!(coerce_int(Some(&json!(false)), 3, 0, Some(3)), 0);
    for default in [false, true] {
        assert!(coerce_bool(Some(&json!(1)), default));
        assert!(!coerce_bool(Some(&json!(0)), default));
        assert_eq!(coerce_bool(Some(&json!(2)), default), default);
    }
}

#[test]
fn the_panel_gets_the_drivers_values_and_after_a_wake_the_new_ones() {
    run(async {
        let rig = Rig::go2().at_pad();
        let defaults = json!({
            "intensity": LEVEL_NAMES, "mode": RUMBLE_MODES, "tp_intensity": LEVEL_NAMES,
        });
        // An empty list is none; the driver's own order counts.
        rig.set_attr("rumble_intensity_index", "");
        rig.set_attr("left_handle/rumble_mode_index", "standard fps\n");
        let mut caps = defaults.clone();
        caps["mode"] = json!(["standard", "fps"]);
        assert_eq!(rig.call("vibe_get_capabilities", vec![]).await, caps);
        let status = rig.call("vibe_get_driver_status", vec![]).await;
        let path = rig.env.root.path(&format!("sys{PAD}"));
        let found = json!({
            "found": true, "paths": [path.to_string_lossy()], "method": "fake", "ids": "17ef:61eb",
        });
        assert_eq!(status, found);

        // Other firmware after a wake, which the core reports or the panel notices.
        for (modes, by_core) in [("rpg spg", true), ("spg fps rpg", false)] {
            rig.set_attr("left_handle/rumble_mode_index", modes);
            assert_eq!(rig.call("vibe_get_capabilities", vec![]).await, caps);
            match by_core {
                true => rig.module.resumed(),
                false => assert_eq!(rig.call("vibe_reapply", vec![]).await["ok"], json!(true)),
            }
            caps["mode"] = json!(modes.split(' ').collect::<Vec<_>>());
            assert_eq!(rig.call("vibe_get_capabilities", vec![]).await, caps);
        }

        rig.hw.lock().unwrap().dev_dir = None;
        rig.module.resumed();
        assert_eq!(rig.call("vibe_get_capabilities", vec![]).await, defaults);
        let status = rig.call("vibe_get_driver_status", vec![]).await;
        let missing = json!({"found": false, "paths": [], "method": "", "ids": ""});
        assert_eq!(status, missing);
    });
}

#[test]
fn a_refused_change_of_any_setting_leaves_the_saved_one() {
    run(async {
        let rig = Rig::used().started().await;
        let before = rig.call("vibe_get_settings", vec![]).await;
        rig.hw.lock().unwrap().drop_writes = true;
        for (rpc, value) in [
            ("vibe_set_intensity", json!(3)),
            ("vibe_set_rumble_mode", json!(1)),
            ("vibe_set_touchpad_intensity", json!(3)),
            ("vibe_set_touchpad_enabled", json!(false)),
        ] {
            let answer = rig.call(rpc, vec![value]).await;
            assert_eq!(answer["error"], json!(NOT_CONFIRMED), "{rpc}");
            assert_eq!(answer["state"]["settings"], before["settings"], "{rpc}");
            assert_eq!(rig.call("vibe_get_settings", vec![]).await, before, "{rpc}");
        }
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_change_is_written_only_when_the_pad_does_not_have_it_and_a_reset_always() {
    run(async {
        let rig = Rig::go2().started().await;
        let high = || vec![("rumble_intensity".to_owned(), "high".to_owned())];
        let set = async || {
            let answer = rig.call("vibe_set_intensity", vec![json!(3)]).await;
            assert_eq!(answer["ok"], json!(true), "{answer}");
            rig.wrote()
        };
        rig.wrote();
        assert_eq!(set().await, high());
        assert_eq!(set().await, []);
        // One stale reply is not a lost value.
        let stale = HashMap::from([("rumble_intensity".into(), vec!["off".into()])]);
        rig.hw.lock().unwrap().stale_reads = stale;
        assert_eq!(set().await, []);
        rig.set_attr("rumble_intensity", "off");
        assert_eq!(set().await, high());

        for _ in 0..2 {
            let answer = rig.call("vibe_reset_to_default", vec![]).await;
            assert_eq!(answer["ok"], json!(true), "{answer}");
            let written = rig.wrote().into_iter().map(|(name, _)| name);
            assert_eq!(written.collect::<Vec<_>>(), ATTRS);
        }
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_reset_says_whether_the_pad_is_away_or_refuses() {
    run(async {
        let rig = Rig::go2().started().await;
        rig.hw.lock().unwrap().drop_writes = true;
        rig.set_attr("rumble_intensity", "off");
        let answer = rig.call("vibe_reset_to_default", vec![]).await;
        assert_eq!(answer["error"], json!(NOT_CONFIRMED));
        rig.hw.lock().unwrap().dev_dir = None;
        let answer = rig.call("vibe_reset_to_default", vec![]).await;
        assert_eq!(answer["error"], json!(NOT_CONNECTED));
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

/// Another page's change must not reach the profile that became active meanwhile.
#[test]
fn a_change_meant_for_another_game_or_profile_is_refused() {
    run(async {
        let rig = Rig::go2().started().await;
        let state = rig.call("vibe_set_active_app", vec![json!("250900")]).await;
        assert_eq!(state["state"]["app_id"], json!("250900"));
        assert_eq!(state["state"]["profile_id"], json!("0"), "it has none");
        for (app, profile, fits) in [
            (json!("250900"), json!("0"), true),
            (json!("250900"), Value::Null, true),
            (Value::Null, json!("0"), true),
            (Value::Null, Value::Null, true),
            (json!("0"), json!("0"), false),
            (json!("0"), Value::Null, false),
            (json!("250900"), json!("250900"), false),
            (Value::Null, json!("250900"), false),
        ] {
            for (rpc, mut args) in [
                ("vibe_set_intensity", vec![json!(3)]),
                ("vibe_reset_to_default", vec![]),
            ] {
                args.extend([app.clone(), profile.clone()]);
                rig.wrote();
                let answer = rig.call(rpc, args).await;
                assert_eq!(answer["ok"], json!(fits), "{rpc} {app} {profile}");
                assert_eq!(!rig.wrote().is_empty(), fits, "{rpc} {app} {profile}");
            }
        }
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_game_uses_its_profile_only_while_it_is_on_and_keeps_its_name() {
    run(async {
        let rig = Rig::used().started().await;
        let switch = async |on: bool, name: &str| {
            let args = vec![json!("250900"), json!(on), json!(name)];
            let answer = rig.call("vibe_set_profile_overwrite", args).await;
            assert_eq!(answer["ok"], json!(true), "{answer}");
            let saved = rig.settings_json()["game_profiles"]["250900"]["name"].clone();
            (answer["state"]["profile_id"].clone(), saved)
        };
        rig.call("vibe_set_active_app", vec![json!("250900")]).await;
        assert_eq!(switch(true, "").await, (json!("250900"), Value::Null));
        rig.call("vibe_set_intensity", vec![json!(3)]).await;
        assert_eq!(rig.pad()[0], "high");
        assert_eq!(switch(false, "Game").await, (json!("0"), json!("Game")));
        assert_eq!(rig.pad()[0], "medium");
        assert_eq!(switch(true, "").await, (json!("250900"), json!("Game")));
        assert_eq!(rig.pad()[0], "high");

        // No game, as the panel says it.
        let answer = rig.call("vibe_set_active_app", vec![json!("")]).await;
        assert_eq!(answer["ok"], json!(true), "{answer}");
        assert_eq!(answer["state"]["app_id"], json!("0"));
        assert_eq!(rig.pad()[0], "medium");
        let args = vec![json!("7"), json!(true), json!("New")];
        rig.call("vibe_set_profile_overwrite", args).await;
        let saved = rig.settings_json()["game_profiles"]["7"]["name"].clone();
        assert_eq!(saved, json!("New"));
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_report_after_the_last_one_ran_out_counts_as_a_change() {
    run(async {
        let rig = Rig::go2().started().await;
        let report = async |app: &str| {
            let answer = rig.call("vibe_set_active_app", vec![json!(app)]).await;
            assert_eq!(answer["ok"], json!(true), "{answer}");
            answer["state"]["changed"].clone()
        };
        let late = || rig.env.clock.advance(Duration::from_secs(13));
        assert_eq!(report("250900").await, json!(true));
        assert_eq!(report("250900").await, json!(false));
        late(); // no game since then: the same game runs again
        assert_eq!(report("250900").await, json!(true));
        late(); // no game since then, and now the panel says so too
        assert_eq!(report("0").await, json!(true));
        assert_eq!(report("0").await, json!(false));
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn turning_off_never_writes_over_values_that_could_not_be_saved_first() {
    run(async {
        let rig = Rig::go2();
        let worker = rig.module.worker();
        worker.migrate(&rig.env).unwrap();
        let before = rig.pad();
        // The last one never reads the same twice.
        let unsettled = ["a", "b", "a", "b"].map(str::to_owned).to_vec();
        let stale = HashMap::from([(ATTRS[4].to_owned(), unsettled)]);
        rig.hw.lock().unwrap().stale_reads = stale;
        assert!(!worker.restore_baseline(&rig.op(Kind::Cleanup).0).unwrap());
        assert_eq!(rig.wrote(), []);
        assert_eq!(rig.pad(), before);
    });
}

#[test]
fn a_damaged_copy_of_the_drivers_values_is_replaced_by_the_defaults() {
    run(async {
        let good = ["low", "spg", "rpg", "off", "false"];
        let defaults = ["medium", "fps", "fps", "medium", "true"];
        let mut cases = vec![(good, good)];
        for at in 0..5 {
            let mut damaged = good;
            damaged[at] = "turbo";
            cases.push((damaged, defaults));
        }
        for (saved, wanted) in cases {
            let rig = Rig::go2();
            let worker = rig.module.worker();
            let store = worker.valid_store(&rig.env).unwrap();
            let values = ATTRS.into_iter().zip(saved);
            let values = Map::from_iter(values.map(|(name, value)| (name.into(), json!(value))));
            let baseline = Value::Object(values);
            store.set(SETTINGS_KEY_BASELINE, baseline).unwrap();
            assert!(worker.restore_baseline(&rig.op(Kind::Cleanup).0).unwrap());
            assert_eq!(rig.pad(), wanted, "{saved:?}");
        }
    });
}

#[test]
fn the_test_rumble_is_as_strong_as_the_setting_and_needs_a_node() {
    run(async {
        let rig = Rig::go2().at_pad().started().await;
        let test = async || rig.call("vibe_test_vibration", vec![json!(100)]).await;
        let answer = test().await;
        let error = answer["error"].as_str().unwrap();
        assert!(error.starts_with("No matching"), "{error}");
        assert!(rig.hw.lock().unwrap().rumble_calls.is_empty());

        rig.hw.lock().unwrap().ff_node = Some(rig._scratch.0.join("event0"));
        // A third, two thirds and all of 0xFFFF.
        for (level, magnitude) in [(1, 21_626), (2, 43_253), (3, 65_535)] {
            rig.call("vibe_set_intensity", vec![json!(level)]).await;
            assert_eq!(test().await["ok"], json!(true));
            let calls = std::mem::take(&mut rig.hw.lock().unwrap().rumble_calls);
            assert_eq!(calls, [(100, magnitude)]);
        }
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

/// `08 01 <strength>` and `08 03 <touchpad>`, each only once the user changed it.
#[test]
fn a_go_s_remembers_each_setting_changed_here() {
    run(async {
        let rig = Rig::go_s();
        let frames = || {
            let sent = std::mem::take(&mut rig.hw.lock().unwrap().go_s_frames);
            let heads = sent.iter().map(|frame| [frame[0], frame[1], frame[2]]);
            heads.collect::<Vec<_>>()
        };
        let configured = async || rig.call("vibe_get_settings", vec![]).await["configured"].clone();
        assert_eq!(configured().await, json!(false));
        rig.call("vibe_set_intensity", vec![json!(3)]).await;
        assert_eq!(frames(), [[8, 1, 3]]);
        let off = vec![json!(false)];
        rig.call("vibe_set_touchpad_enabled", off).await;
        assert_eq!(frames(), [[8, 1, 3], [8, 3, 0]]);
        assert_eq!(configured().await, json!(true));
        let again = Vibration::with_hw(rig.module.hw.clone()).worker();
        assert!(again.apply_active(&rig.op(Kind::Start).0, None).unwrap().0);
        assert_eq!(frames(), [[8, 1, 3], [8, 3, 0]]);
    });
}

/// Also while the pad is away: it gets the defaults when it comes back.
#[test]
fn a_reset_of_a_go_s_is_remembered_too() {
    run(async {
        for away in [false, true] {
            let rig = Rig::go_s();
            let dir = rig.hw.lock().unwrap().go_s_dir.take();
            if !away {
                rig.hw.lock().unwrap().go_s_dir = dir;
            }
            let answer = rig.call("vibe_reset_to_default", vec![]).await;
            assert_eq!(answer["ok"], json!(!away), "{answer}");
            assert_eq!(answer["state"]["configured"], json!(true), "{answer}");
            let saved = rig.call("vibe_get_settings", vec![]).await;
            assert_eq!(saved["configured"], json!(true), "away: {away}");
        }
    });
}
