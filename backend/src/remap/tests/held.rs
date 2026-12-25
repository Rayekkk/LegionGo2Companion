// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! A mapped button that stays pressed: InputPlumber would never release its key after another profile.

use super::*;

impl Rig {
    /// Started and on, with Page = F8, which is pressed.
    async fn holding_page() -> Self {
        let rig = Self::new();
        rig.start().await;
        rig.enable(true).await;
        assert_eq!(rig.set("page", "f8").await["state"]["waiting"], false);
        // past the first checks
        rig.seconds(40).await;
        rig.state().held = true;
        rig
    }

    fn loads(&self) -> usize {
        self.state().load_calls
    }
}

#[test]
fn a_change_waits_for_the_release_and_then_applies_by_itself() {
    run(async {
        let rig = Rig::holding_page().await;
        let loaded = rig.loads();
        assert_eq!(rig.state().waits, Vec::from_iter(0..loaded));
        assert!(rig.env.diag.find("button_held").is_none());
        let reply = rig.set("page", "f9").await;
        assert_eq!(reply["ok"], true, "{reply}");
        for (key, value) in [
            ("page_action", json!("f9")),
            ("waiting", json!(true)),
            ("active", json!(false)),
            ("drift", json!(false)),
            ("error", json!("")),
        ] {
            assert_eq!(reply["state"][key], value, "{key}");
        }
        let first = std::mem::take(&mut rig.state().longest);
        assert_eq!(first, Duration::from_secs(2));
        // as 3.0.0 reads it, also after one more change
        assert_eq!(rig.saved()["page_action"], "f9");
        rig.set("desktop", "f1").await;
        let previous = json!({"desktop": "default", "page": "f8"});
        assert_eq!(rig.saved()["previous_actions"], previous);
        rig.seconds(130).await;
        assert_eq!(rig.loads(), loaded);
        assert!(rig.profile().contains("KeyF8"));
        assert_eq!(rig.status().await["waiting"], true);

        let later = rig.state().longest;
        assert!(later < Duration::from_secs(1), "a stop has 2 s of its own");
        rig.state().held = false;
        rig.seconds(2).await;
        assert_eq!(rig.loads(), loaded + 1);
        assert!(rig.profile().contains("KeyF9") && rig.profile().contains("KeyF1"));
        let status = rig.status().await;
        assert_eq!(
            (&status["waiting"], &status["active"]),
            (&json!(false), &json!(true))
        );
        assert!(rig.saved()["previous_actions"].is_null());
        rig.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
    });
}

#[test]
fn the_old_choice_again_ends_the_wait() {
    run(async {
        let rig = Rig::holding_page().await;
        let loaded = rig.loads();
        rig.set("page", "f9").await;
        let reply = rig.set("page", "f8").await;
        assert_eq!(reply["state"]["waiting"], false);
        assert_eq!(reply["state"]["active"], true);
        assert!(rig.saved()["previous_actions"].is_null());
        assert_eq!(rig.loads(), loaded);
        rig.unload().await;
    });
}

#[test]
fn a_repair_waits_too() {
    run(async {
        let rig = Rig::holding_page().await;
        let loaded = rig.loads();
        rig.state().profile = BASELINE_YAML.to_owned();
        rig.module.controller_event();
        rig.seconds(10).await;
        assert_eq!(rig.loads(), loaded);
        assert_eq!(rig.status().await["waiting"], true);
        rig.state().held = false;
        rig.seconds(2).await;
        assert!(rig.profile().contains("KeyF8"));
        rig.unload().await;
    });
}

#[test]
fn a_stop_gives_the_profile_back_also_with_a_button_pressed() {
    for uninstall in [false, true] {
        run(async move {
            let rig = Rig::holding_page().await;
            rig.set("page", "f9").await;
            if uninstall {
                let (op, _) = op(&rig.env, Name::Remap, Kind::Cleanup);
                rig.module.uninstall(op).await.unwrap();
            } else {
                rig.unload().await;
            }
            assert_eq!(rig.profile(), BASELINE_YAML);
            assert!(rig.env.diag.find("button_held").is_some());
            let rig = rig.again();
            rig.state().held = false;
            rig.start().await;
            assert!(rig.profile().contains("KeyF9"));
            rig.unload().await;
        });
    }
}

#[test]
fn turning_off_waits_for_the_release() {
    for then in [
        "release",
        "crash",
        "defaults",
        "another action",
        "on again",
        "stop",
    ] {
        run(async move {
            let mut rig = Rig::holding_page().await;
            rig.set("page", "f9").await;
            let loaded = rig.loads();
            let reply = rig.enable(false).await;
            assert_eq!(reply["ok"], true, "{reply}");
            assert_eq!(reply["state"]["enabled"], false);
            assert_eq!(reply["state"]["waiting"], true);
            assert_eq!(rig.saved()["enabled"], false);
            assert_eq!(rig.saved()["previous_actions"]["page"], "f8");
            rig.seconds(70).await;
            assert_eq!(rig.loads(), loaded);
            match then {
                "crash" => {
                    rig = rig.again();
                    rig.start().await;
                    assert_eq!(rig.status().await["waiting"], true);
                }
                "defaults" => {
                    let reply = rig.call("remap_restore_defaults", vec![]).await;
                    assert_eq!(reply["state"]["waiting"], true);
                    assert_eq!(rig.saved()["previous_actions"]["page"], "f8");
                }
                "another action" => {
                    rig.set("page", "f2").await;
                }
                "on again" => {
                    let reply = rig.enable(true).await;
                    assert_eq!(reply["state"]["waiting"], true);
                    assert_eq!(rig.saved()["previous_actions"]["page"], "f8");
                }
                _ => {}
            }
            assert_eq!(rig.loads(), loaded, "{then}");
            assert!(rig.saved()["baseline_profile"] == BASELINE_YAML, "{then}");
            if then != "stop" {
                rig.state().held = false;
                rig.seconds(2).await;
                let on = then == "on again";
                assert_eq!(rig.profile().contains("KeyF9"), on, "{then}");
                assert_eq!(rig.profile() == BASELINE_YAML, !on, "{then}");
                assert_eq!(rig.saved()["baseline_profile"].is_null(), !on, "{then}");
                assert!(rig.saved()["previous_actions"].is_null(), "{then}");
                assert_eq!(rig.status().await["waiting"], false);
            }
            rig.unload().await;
            assert_eq!(rig.profile(), BASELINE_YAML, "{then}");
        });
    }
}

/// Nothing watches the button once the module is off, so it stays pending until the user tries again.
#[test]
fn the_module_turns_off_only_after_the_release() {
    run(async {
        let rig = Rig::holding_page().await;
        let loaded = rig.loads();
        let off = async || {
            let (op, _) = op(&rig.env, Name::Remap, Kind::Cleanup);
            rig.module.unload(op.clone()).await.unwrap();
            rig.state().longest = Duration::ZERO;
            rig.module.withdraw(op).await
        };
        let refused = off().await.unwrap_err();
        assert!(refused.message().starts_with("Release the "), "{refused:?}");
        let again = rig.state().longest;
        assert!(again < Duration::from_secs(1), "the stop waited already");
        assert_eq!(rig.loads(), loaded);
        rig.state().held = false;
        off().await.unwrap();
        assert_eq!(rig.profile(), BASELINE_YAML);
        assert!(rig.saved()["baseline_profile"].is_null());

        // the plugin stops with that still pending
        rig.start().await;
        rig.enable(true).await;
        rig.state().held = true;
        assert!(off().await.is_err());
        rig.module.closing();
        off().await.unwrap();
        assert_eq!(rig.profile(), BASELINE_YAML);
    });
}

/// The old profile stays with the macros of the new choice: a button without one of them types nothing.
#[test]
fn a_change_of_the_game_waits_with_its_macros_ready() {
    run(async {
        let keys = |keys: [&str; 2]| json!({"keys": keys, "gap_ms": 20, "together": false});
        let rig = Rig::holding_page().await;
        let give =
            |button: &str, action: Value| rig.call("remap_set_action", vec![json!(button), action]);
        rig.state().held = false;
        give("m1", keys(["a", "b"])).await;
        give("m2", keys(["c", "d"])).await;
        rig.call("remap_set_active_app", vec![json!("10")]).await;
        rig.call("remap_set_per_game", vec![json!("10"), json!(true)])
            .await;
        give("page", json!("f9")).await;
        give("m1", json!("f1")).await;
        give("m2", keys(["e", "f"])).await;
        let loaded = rig.loads();
        rig.state().held = true;
        rig.state().played.clear();
        rig.call("remap_set_active_app", vec![json!("0")]).await;
        rig.seconds(10).await;
        assert_eq!(rig.loads(), loaded);
        assert!(rig.profile().contains("KeyF9"));
        let told = |rig: &Rig| rig.state().played.last().unwrap().0.clone();
        assert_eq!(told(&rig), ": m1=[\"a\",\"b\"] m2=[\"c\",\"d\"]");
        // back in the game before the release: nothing is left to do
        rig.call("remap_set_active_app", vec![json!("10")]).await;
        rig.seconds(1).await;
        assert_eq!(rig.status().await["waiting"], false);
        assert_eq!(told(&rig), "10: m2=[\"e\",\"f\"]");
        rig.call("remap_set_active_app", vec![json!("0")]).await;
        rig.seconds(1).await;
        rig.enable(false).await;
        assert_eq!(told(&rig), "gone");
        rig.state().held = false;
        rig.seconds(2).await;
        assert_eq!(rig.profile(), BASELINE_YAML);
        rig.unload().await;
    });
}

/// The end of a trial does not wait, and a profile that did is followed by a look at the pad.
#[test]
fn a_pressed_button_holds_no_controller_type_back() {
    run(async {
        let rig = Rig::holding_page().await;
        rig.controller_on().await;
        assert_eq!(rig.choose("ds5-edge").await["ok"], true);
        rig.set("page", "f9").await;
        rig.seconds(17).await;
        assert_eq!(rig.state().pad, Pad::Kind("deck-uhid".to_owned()));
        assert_eq!(rig.status().await["waiting"], true);
        rig.choose("ds5-edge").await;
        rig.keep().await;
        rig.seconds(40).await;
        let loaded = rig.loads();
        rig.state().pad = Pad::Kind("deck-uhid".to_owned());
        rig.state().held = false;
        rig.seconds(2).await;
        assert_eq!(rig.loads(), loaded + 1);
        assert_eq!(
            rig.state().sets.last(),
            Some(&("ds5-edge".to_owned(), loaded + 1))
        );
        rig.unload_both().await;
    });
}
