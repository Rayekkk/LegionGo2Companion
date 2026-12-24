// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The buttons of single games.

use super::*;

const HELD: &str = "The running game changed. Check the buttons and try again.";

impl Rig {
    /// The panel says that this game runs, and the watch hears of it.
    async fn plays(&self, app: &str) {
        self.reports(app).await;
        self.seconds(1).await;
    }

    async fn reports(&self, app: &str) {
        let reply = self.call("remap_set_active_app", vec![json!(app)]).await;
        assert_eq!(reply["ok"], true);
    }

    async fn per_game(&self, app: &str, on: bool) -> Value {
        self.call("remap_set_per_game", vec![json!(app), json!(on)])
            .await
    }

    /// Started and on, with Page = F1 and M1 = F2; game 10 has Desktop = F3, Page = Default and M1 = F4 of its own.
    async fn with_a_game() -> Self {
        let rig = Self::new();
        rig.start().await;
        rig.enable(true).await;
        rig.set("page", "f1").await;
        rig.set("m1", "f2").await;
        rig.plays("10").await;
        assert_eq!(rig.per_game("10", true).await["ok"], true);
        for (button, action) in [("desktop", "f3"), ("page", "default"), ("m1", "f4")] {
            assert_eq!(rig.set(button, action).await["ok"], true);
        }
        rig
    }

    /// The F keys in the profile, in its order.
    fn keys(&self) -> Vec<String> {
        let profile = self.profile();
        let keys = profile.lines().filter_map(|l| l.split_once("KeyF"));
        keys.map(|(_, key)| key.to_owned()).collect()
    }
}

#[test]
fn a_game_has_its_own_buttons_only_while_it_runs() {
    run(async {
        let rig = Rig::with_a_game().await;
        assert_eq!(rig.keys(), ["3", "4"]);
        let status = rig.call("remap_get_status", vec![]).await;
        for (key, value) in [
            ("app_id", json!("10")),
            ("per_game", json!(true)),
            ("active", json!(true)),
            ("page_action", json!("default")),
            ("m1_action", json!("f4")),
        ] {
            assert_eq!(status[key], value, "{key}");
        }
        for other in ["20", ""] {
            rig.plays(other).await;
            assert_eq!(rig.keys(), ["1", "2"], "{other:?}");
            let status = rig.call("remap_get_status", vec![]).await;
            assert_eq!(status["per_game"], false);
            assert_eq!(status["m1_action"], "f2");
            rig.plays("10").await;
            assert_eq!(rig.keys(), ["3", "4"]);
        }
        // the global ones, with those of the game kept for later
        assert_eq!(
            rig.per_game("10", false).await["state"]["page_action"],
            "f1"
        );
        assert_eq!(rig.keys(), ["1", "2"]);
        rig.set("m1", "f5").await;
        rig.per_game("10", true).await;
        assert_eq!(rig.keys(), ["3", "4"]);
        let reply = rig.call("remap_restore_defaults", vec![]).await;
        assert_eq!(reply["state"]["desktop_action"], "default");
        assert!(rig.keys().is_empty());
        rig.plays("0").await;
        assert_eq!(rig.keys(), ["1", "5"]);
        rig.plays("10").await;
        rig.set("m1", "f6").await;
        rig.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
    });
}

/// M1 without an action has no mapping of its own that would replace what the game before left.
#[test]
fn nothing_of_the_game_before_is_left() {
    run(async {
        let rig = Rig::with_a_game().await;
        rig.plays("").await;
        rig.call("remap_restore_defaults", vec![]).await;
        rig.plays("20").await;
        rig.per_game("20", true).await;
        rig.set("m2", "f7").await;
        for _ in 0..3 {
            rig.plays("10").await;
            assert_eq!(rig.keys(), ["3", "4"]);
            rig.plays("20").await;
            assert_eq!(rig.keys(), ["7"]);
            rig.plays("").await;
            assert!(rig.keys().is_empty());
            assert!(extra_blocks(&rig.profile()).is_empty());
        }
        // several changes before the watch gets to them: one profile, for the last game
        let loaded = rig.state().load_calls;
        for app in ["10", "20", "10", "20"] {
            rig.reports(app).await;
        }
        rig.seconds(1).await;
        assert_eq!(rig.keys(), ["7"]);
        assert_eq!(rig.state().load_calls, loaded + 1);
        // each of them waited for the buttons to be released
        let waits = rig.state().waits.clone();
        assert_eq!(waits, Vec::from_iter(0..=loaded));
        rig.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
    });
}

/// The way back to the game the buttons were set for may meet a change that has just begun.
#[test]
fn every_change_of_the_game_wakes_the_watch() {
    run(async {
        let rig = Rig::with_a_game().await;
        rig.plays("").await;
        let worker = rig.module.worker();
        let news = |app: &str| worker.report_game(&rig.env, app.to_owned());
        assert!(!news(""));
        assert!(news("10"));
        assert!(news(""));
        assert!(!news(""));
        rig.enable(false).await;
        assert!(!news("10"), "nothing to change");
        rig.unload().await;
    });
}

#[test]
fn without_buttons_of_games_a_game_changes_nothing() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.enable(true).await;
        rig.set("m1", "f2").await;
        rig.seconds(40).await;
        rig.state().names = 0;
        rig.plays("10").await;
        rig.plays("20").await;
        assert_eq!(rig.state().names, 0, "InputPlumber is not asked");
        assert_eq!(rig.file()["extras"]["games"], json!({}));
        rig.unload().await;
    });
}

#[test]
fn a_silent_panel_leaves_the_last_game_until_it_ends() {
    run(async {
        let rig = Rig::with_a_game().await;
        let game = |pid: &str, id: &str| {
            let command = format!("reaper\0SteamLaunch\0AppId={id}\0--\0");
            rig.scratch.write(&format!("proc/{pid}/cmdline"), &command);
        };
        game("5", "20");
        game("7", "10");
        rig.seconds(60).await;
        rig.env.clock.advance(Duration::from_secs(60));
        rig.seconds(10).await;
        assert_eq!(rig.keys(), ["3", "4"], "it still runs");
        std::fs::remove_dir_all(rig.scratch.0.join("proc/7")).unwrap();
        rig.seconds(6).await;
        assert_eq!(rig.keys(), ["1", "2"]);
        // and one that starts meanwhile is found
        game("9", "10");
        std::fs::remove_dir_all(rig.scratch.0.join("proc/5")).unwrap();
        rig.seconds(6).await;
        assert_eq!(rig.keys(), ["3", "4"]);
        rig.unload().await;
    });
}

#[test]
fn a_change_for_another_game_than_the_running_one_is_refused() {
    run(async {
        let rig = Rig::with_a_game().await;
        let before = rig.file();
        let set = |scope: Value| vec![json!("page"), json!("f9"), scope];
        for scope in [json!(""), json!("20"), json!(10)] {
            let reply = rig.call("remap_set_action", set(scope.clone())).await;
            assert_eq!(reply["error"], HELD, "{scope}");
            assert_eq!(reply["state"]["app_id"], "10");
            let reply = rig.call("remap_restore_defaults", vec![scope]).await;
            assert_eq!(reply["error"], HELD);
        }
        for app in ["20", ""] {
            assert_eq!(rig.per_game(app, true).await["error"], HELD);
        }
        let wrong = vec![json!("10"), json!("on")];
        let reply = rig.call("remap_set_per_game", wrong).await;
        assert_eq!(reply["error"], "invalid remapper setting");
        let reply = rig.call("remap_set_active_app", vec![json!("a b")]).await;
        assert_eq!(reply["error"], "invalid app id");
        assert_eq!(rig.file(), before);
        let own = rig.call("remap_set_action", set(json!("10"))).await;
        assert_eq!(own["ok"], true);
        rig.plays("20").await;
        let global = rig.call("remap_set_action", set(json!(""))).await;
        assert_eq!(global["state"]["page_action"], "f9");
        rig.plays("").await;
        assert_eq!(rig.per_game("", true).await["error"], HELD);
        rig.unload().await;
    });
}

/// The plugin was killed while the game ran.
#[test]
fn the_buttons_of_a_game_that_ended_meanwhile_go_at_the_next_start() {
    run(async {
        let rig = Rig::with_a_game().await;
        rig.plays("").await;
        rig.set("m1", "default").await;
        rig.plays("10").await;
        assert_eq!(rig.keys(), ["3", "4"]);
        let rig = rig.again();
        rig.start().await;
        assert_eq!(rig.keys(), ["1"]);
        rig.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);

        // or it stops before it could set anything
        let rig = Rig::with_a_game().await.again();
        rig.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
    });
}

/// 3.0.0 finds only the global Desktop and Page, sets those two and leaves M1 of the game where it is.
#[test]
fn a_stay_on_3_0_0_from_within_a_game_leaves_nothing() {
    run(async {
        let rig = Rig::with_a_game().await;
        rig.state().stubborn = true;
        assert_eq!(rig.set("desktop", "f8").await["ok"], false);
        rig.state().stubborn = false;
        let mut file = rig.file();
        assert_eq!(file["state"]["desktop_action"], "default");
        assert_eq!(file["state"]["page_action"], "f1");
        let previous = json!({"desktop": "f3", "page": "default"});
        assert_eq!(file["state"]["previous_actions"], previous);
        let own = json!({"desktop": "f8", "page": "default", "m1": "f4", "m2": "default"});
        let games = json!({"10": {"active": true, "buttons": own}});
        assert_eq!(file["extras"]["games"], games);

        file["state"]["previous_actions"] = Value::Null;
        file["extras"]["buttons"] = json!({});
        rig.scratch
            .write("settings/remap_settings.json", &file.to_string());
        let page = render_mapping("page", "f1").unwrap();
        let left = extra_blocks(&rig.profile()).concat();
        assert!(left.contains("KeyF4"));
        let (header, blocks) = mapping_blocks(BASELINE_YAML).unwrap();
        let header = header.replace("Legion Go 2 Default", PROFILE_NAME);
        rig.state().profile = format!("{header}{}{page}{}{left}", blocks[0], blocks[2]);
        let rig = rig.again();
        rig.start().await;
        assert_eq!(rig.keys(), ["1"]);
        rig.plays("10").await;
        assert_eq!(rig.keys(), ["8", "4"]);
        rig.unload().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
    });
}

#[test]
fn a_bad_entry_of_a_game_is_left_out_alone() {
    let read = |games: Value| {
        let state = RemapState::sanitize(&json!({"page_action": "f1"}), &json!({"games": games}));
        state.unwrap()
    };
    for bad in [json!(5), json!([1]), Value::Null] {
        assert!(read(bad.clone()).games.is_empty());
        let games = json!({"0": {"active": true}, "a b": {"active": true}, "": {"active": true}, "9": bad,
            "10": {"active": true, "buttons": {"page": bad, "m1": "jump", "m2": "f3", "up": "f4"}},
            "11": {"active": 1, "buttons": bad}});
        let mut state = read(games);
        assert_eq!(Vec::from_iter(state.games.keys()), ["10", "11"]);
        state.game = "10".into();
        let actions = BUTTONS.map(|(button, ..)| state.action(button).to_owned());
        assert_eq!(
            actions,
            ["default", "f1", "default", "f3"],
            "the global one"
        );
        state.game = "11".into();
        assert_eq!(state.scope(), "");
    }
}

#[test]
fn the_number_of_games_is_limited() {
    let mut state = RemapState::default();
    for id in 1..=512 {
        state.game = id.to_string();
        state.set_per_game(true).unwrap();
    }
    state.game = "513".into();
    assert!(state.set_per_game(true).is_err());
    state.set_per_game(false).unwrap();
    assert_eq!(state.games.len(), 512);
    state.game = "7".into();
    state.set_per_game(false).unwrap();
    state.set_per_game(true).unwrap();
    assert_eq!(state.scope(), "7");
}
