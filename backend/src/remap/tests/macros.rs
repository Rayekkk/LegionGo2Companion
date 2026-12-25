// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Macros: what is saved, the profile and the life of their player.

use super::*;

fn keys(keys: [&str; 2]) -> Value {
    json!({"keys": keys, "gap_ms": 20, "together": false})
}

impl Rig {
    async fn type_with(&self, button: &str, given: Value) -> Value {
        self.call("remap_set_action", vec![json!(button), given])
            .await
    }

    /// Started and on, with a macro on this button.
    async fn with_a_macro(button: &str) -> Self {
        let rig = Self::new();
        rig.start().await;
        rig.enable(true).await;
        assert!(rig.state().played.is_empty());
        let reply = rig.type_with(button, keys(["a", "b"])).await;
        assert_eq!(reply["ok"], true, "{reply}");
        rig
    }

    /// What the player was told since the last call.
    fn played(&self) -> Vec<String> {
        let told = std::mem::take(&mut self.state().played);
        told.into_iter().map(|(what, _)| what).collect()
    }
}

#[test]
fn a_macro_is_ready_before_its_profile_and_another_one_loads_none() {
    run(async {
        let rig = Rig::with_a_macro("m1").await;
        assert!(rig.profile().contains("  - dbus: companion_m1\n"));
        let loaded = rig.state().load_calls;
        let told = [("made", loaded - 1), (":m1=[\"a\",\"b\"] ", loaded - 1)];
        let told = told.map(|(what, at)| (what.trim_end().replace(":m1", ": m1"), at));
        assert_eq!(rig.state().played, told);
        rig.played();

        let reply = rig.type_with("m1", keys(["c", "d"])).await;
        assert_eq!(reply["state"]["m1_action"], "macro");
        assert_eq!(reply["state"]["m1_macro"], keys(["c", "d"]));
        assert_eq!(reply["state"]["m2_macro"], Value::Null);
        assert_eq!(reply["state"]["active"], true);
        assert_eq!(
            reply["state"]["macro_keys"][0],
            json!({"id": "ctrl", "label": "Ctrl"})
        );
        assert_eq!(rig.played(), [": m1=[\"c\",\"d\"]"]);
        assert_eq!(rig.state().load_calls, loaded);

        // the name alone keeps the macro there is, else gives one to start with
        let reply = rig.set("m1", "macro").await;
        assert_eq!(reply["state"]["m1_macro"], keys(["c", "d"]));
        let reply = rig.set("page", "macro").await;
        let first = json!({"keys": ["1", "2"], "gap_ms": 50, "together": false});
        assert_eq!(reply["state"]["page_macro"], first);
        rig.played();

        let before = rig.file();
        let bad = rig.type_with("m1", keys(["a", "jump"])).await;
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["error"], "A macro needs 2 to 5 keys from the list.");
        assert_eq!(bad["state"]["m1_macro"], keys(["c", "d"]));
        assert_eq!((rig.file(), rig.played()), (before, vec![]));

        rig.set("page", "f1").await;
        assert_eq!(rig.played(), [": m1=[\"c\",\"d\"]"]);
        rig.set("m1", "default").await;
        assert_eq!(rig.played(), ["gone"]);
        assert!(!rig.profile().contains("dbus"));
        rig.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
        assert!(rig.played().is_empty());
    });
}

#[test]
fn a_change_of_the_game_changes_the_macros_and_ends_the_one_typed() {
    run(async {
        let rig = Rig::with_a_macro("m1").await;
        rig.played();
        let app = |app: &str| rig.call("remap_set_active_app", vec![json!(app)]);
        app("10").await;
        rig.seconds(1).await;
        assert_eq!(
            rig.played(),
            ["10: m1=[\"a\",\"b\"]"],
            "one without buttons of its own"
        );
        let on = vec![json!("10"), json!(true)];
        assert_eq!(rig.call("remap_set_per_game", on).await["ok"], true);
        rig.type_with("desktop", keys(["e", "f"])).await;
        rig.set("m1", "f2").await;
        assert_eq!(rig.played().last().unwrap(), "10: desktop=[\"e\",\"f\"]");
        app("0").await;
        rig.seconds(1).await;
        assert_eq!(rig.played(), [": m1=[\"a\",\"b\"]"]);
        assert!(rig.profile().contains("companion_m1") && !rig.profile().contains("KeyF2"));
        rig.unload().await;
    });
}

#[test]
fn every_way_out_ends_the_macros_before_the_profile_is_given_back() {
    for way in [
        "off",
        "unload",
        "uninstall",
        "withdraw",
        "a file that cannot be read",
    ] {
        run(async move {
            let rig = Rig::with_a_macro("m1").await;
            rig.played();
            let loaded = rig.state().load_calls;
            let cleanup = || op(&rig.env, Name::Remap, Kind::Cleanup).0;
            let mut given_back = true;
            match way {
                "off" => assert_eq!(rig.enable(false).await["ok"], true),
                "unload" => rig.unload().await,
                "uninstall" => rig.module.uninstall(cleanup()).await.unwrap(),
                "withdraw" => rig.module.withdraw(rig.op()).await.unwrap(),
                _ => {
                    given_back = false;
                    let store = "settings/remap_settings.json";
                    let mut file = rig.file();
                    file["state"]["previous_actions"] = json!(1);
                    rig.scratch.write(store, &file.to_string());
                    // the module reads the file only when it opens it
                    rig.module.worker().lock().store = None;
                    rig.unload().await;
                }
            }
            assert_eq!(rig.state().played, [("gone".to_owned(), loaded)], "{way}");
            assert_eq!(rig.profile() == BASELINE_YAML, given_back, "{way}");
        });
    }
}

#[test]
fn a_player_that_fails_is_tried_again_less_and_less_often() {
    run(async {
        let rig = Rig::with_a_macro("m1").await;
        // past the first checks, which look at the profile anyway
        rig.seconds(100).await;
        rig.played();
        rig.state().player_ended = true;
        rig.seconds(6).await;
        assert_eq!(
            rig.played(),
            [": m1=[\"a\",\"b\"]"],
            "one that ended is set again"
        );

        let loaded = rig.state().load_calls;
        rig.state().fail_player = true;
        rig.state().player_ended = true;
        rig.seconds(76).await;
        assert!(
            (3..=5).contains(&rig.played().len()),
            "after 5, 10, 20 and 40 s"
        );
        let status = rig.call("remap_get_status", vec![]).await;
        assert_eq!(status["error"], "no player");
        rig.state().fail_player = false;
        rig.seconds(61).await;
        assert_eq!(rig.played().len(), 1);
        let status = rig.call("remap_get_status", vec![]).await;
        assert_eq!(status["error"], "");
        assert_eq!(rig.state().load_calls, loaded);
        rig.unload().await;
    });
}

/// A crash leaves the profile of the macro; the next start knows it as its own.
#[test]
fn a_profile_with_a_macro_is_known_after_a_crash() {
    run(async {
        let rig = Rig::with_a_macro("desktop").await;
        let loaded = rig.state().load_calls;
        rig.played();
        let rig = rig.again();
        rig.start().await;
        assert_eq!(rig.state().load_calls, loaded);
        // "gone" is the player that a real crash would have ended too; here it may end a moment later
        let mut played = rig.played();
        played.retain(|what| what != "gone");
        assert_eq!(played, ["made", ": desktop=[\"a\",\"b\"]"]);
        // also when the choice changed meanwhile and the change was not finished
        rig.state().stubborn = true;
        assert_eq!(rig.set("desktop", "f1").await["ok"], false);
        assert_eq!(rig.file()["extras"]["previous"]["desktop"], "macro");
        let previous = &rig.saved()["previous_actions"];
        assert_eq!(previous, &json!({"desktop": null, "page": "default"}));
        rig.state().stubborn = false;
        rig.enable(false).await;
        assert_eq!(rig.profile(), BASELINE_YAML);
        rig.unload().await;
    });
}

#[test]
fn a_macro_is_saved_beside_the_state_3_0_0_reads() {
    run(async {
        let rig = Rig::with_a_macro("desktop").await;
        rig.type_with("m2", keys(["c", "d"])).await;
        let state = rig.saved();
        let names = Vec::from_iter(state.as_object().unwrap().keys().cloned());
        let of_3_0_0 = [
            "baseline_profile",
            "desktop_action",
            "enabled",
            "page_action",
            "previous_actions",
        ];
        assert_eq!(
            std::collections::BTreeSet::from_iter(&names).len(),
            of_3_0_0.len()
        );
        assert!(of_3_0_0.iter().all(|name| names.iter().any(|n| n == name)));
        assert_eq!(state["desktop_action"], "default");
        let saved = json!({"desktop": keys(["a", "b"]), "m2": keys(["c", "d"])});
        assert_eq!(rig.file()["extras"]["buttons"], saved);

        // a choice made there counts more
        let read = |state: &Value| {
            let read = RemapState::sanitize(state, &rig.file()["extras"]).unwrap();
            ["desktop", "m2"].map(|button| read.action(button).to_owned())
        };
        assert_eq!(read(&state), ["macro", "macro"]);
        let mut changed = state.clone();
        changed["desktop_action"] = json!("f1");
        assert_eq!(read(&changed), ["f1", "macro"]);
        rig.unload().await;
    });
}

#[test]
fn a_bad_macro_is_left_out_alone() {
    let bad = [
        json!("macro"),
        json!({}),
        keys(["a", "jump"]),
        json!(["a", "b"]),
    ];
    for bad in bad {
        let buttons = json!({"desktop": bad, "m1": bad, "m2": keys(["a", "b"])});
        let games = json!({"10": {"active": true, "buttons": buttons}});
        let extras = json!({"buttons": buttons, "games": games, "previous": {"m1": "macro"}});
        let state = json!({"desktop_action": "macro", "page_action": "f3"});
        let mut read = RemapState::sanitize(&state, &extras).unwrap();
        for (game, page) in [("", "f3"), ("10", "f3")] {
            read.game = game.to_owned();
            let actions = BUTTONS.map(|(button, ..)| read.action(button));
            assert_eq!(actions, ["default", page, "default", "macro"], "{bad}");
            assert_eq!(Vec::from_iter(read.macros().keys().copied()), ["m2"]);
        }
        assert_eq!(read.previous_actions.unwrap()["m1"], "macro");
    }
}
