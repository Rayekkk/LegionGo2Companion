// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The kind of virtual pad: chosen, tried, kept, set again and given back.

use super::super::target::{DECK, KINDS, offered};
use super::*;

const EDGE: &str = "ds5-edge";
const XBOX: &str = "xbox-elite";
/// One nobody here ever sets.
const OTHER: &str = "xb360";
const DEAD: &str = "The virtual controller stopped working. Companion is restoring it.";
const UNCHANGED: &str = "InputPlumber did not change the controller type. Try again.";

fn kind(id: &str) -> Pad {
    Pad::Kind(id.to_owned())
}

impl Rig {
    /// Both modules, in the order of the plugin.
    async fn start_both(&self) {
        self.start().await;
        self.controller_on().await;
    }

    pub(super) async fn unload_both(&self) {
        self.unload().await;
        self.controller_unload().await;
    }

    fn cleanup(&self, name: Name) -> Op {
        op(&self.env, name, Kind::Cleanup).0
    }

    pub(super) async fn controller_on(&self) {
        let op = op(&self.env, Name::Controller, Kind::Work).0;
        self.controller.start(op).await.unwrap();
    }

    async fn controller_unload(&self) {
        let op = self.cleanup(Name::Controller);
        self.controller.unload(op).await.unwrap();
    }

    /// As the plugin turns a module off.
    async fn controller_off(&self) {
        self.controller_unload().await;
        let op = self.cleanup(Name::Controller);
        self.controller.withdraw(op).await.unwrap();
    }

    async fn mapping_off(&self) {
        let op = self.cleanup(Name::Remap);
        self.module.unload(op).await.unwrap();
        let op = self.cleanup(Name::Remap);
        self.module.withdraw(op).await.unwrap();
    }

    /// What the core tells every module that runs.
    fn virtual_pad(&self) {
        self.module.virtual_pad();
        self.controller.virtual_pad();
    }

    fn controller_event(&self) {
        self.module.controller_event();
        self.controller.controller_event();
    }

    fn resumed(&self) {
        self.module.resumed();
        self.controller.resumed();
    }

    async fn answer(&self, rpc: &'static str, args: Vec<Value>) -> Value {
        let op = op(&self.env, Name::Controller, Kind::Work).0;
        match self.controller.call(op, rpc, args).await {
            Ok(state) => json!({"ok": true, "state": state["type"]}),
            Err(error) => json!({"ok": false, "error": shown(&error)}),
        }
    }

    pub(super) async fn choose(&self, id: &str) -> Value {
        self.answer("controller_set_type", vec![json!(id)]).await
    }

    pub(super) async fn keep(&self) -> Value {
        self.answer("controller_keep_type", vec![]).await
    }

    async fn shown(&self) -> Value {
        self.answer("controller_get_status", vec![]).await["state"].take()
    }

    /// Started, past its first checks, with this kind chosen and kept.
    async fn with(id: &str) -> Self {
        let rig = Self::new();
        rig.start_both().await;
        rig.seconds(40).await;
        assert_eq!(rig.choose(id).await["ok"], true);
        assert_eq!(rig.keep().await["ok"], id != DECK, "{id}");
        rig.state().sets.clear();
        rig
    }

    fn pad(&self) -> Pad {
        self.state().pad.clone()
    }

    /// Something else makes the pad this; InputPlumber's new device is seen a second later.
    async fn becomes(&self, pad: Pad) {
        self.state().pad = pad;
        self.virtual_pad();
        self.seconds(1).await;
    }

    fn asked(&self) -> Vec<String> {
        self.state()
            .sets
            .iter()
            .map(|(kind, _)| kind.clone())
            .collect()
    }

    fn extra(&self, key: &str) -> Value {
        self.file()["extras"][key].clone()
    }
}

#[test]
fn a_kind_is_on_trial_until_it_is_kept() {
    run(async {
        let rig = Rig::new();
        rig.start_both().await;
        let reply = rig.choose(EDGE).await;
        assert_eq!(reply["ok"], true, "{reply}");
        let state = &reply["state"];
        assert_eq!(state["chosen"], DECK);
        assert_eq!(state["active"], EDGE);
        let trial = json!({"id": EDGE, "seconds_left": 15});
        assert_eq!(state["trial"], trial);
        assert_eq!(rig.pad(), kind(EDGE));
        rig.seconds(10).await;
        assert_eq!(rig.shown().await["trial"]["seconds_left"], 5);
        assert_eq!(rig.extra("controller"), Value::Null);
        assert_eq!(rig.extra("target_applied"), EDGE);

        let reply = rig.keep().await;
        assert_eq!(reply["state"]["chosen"], EDGE);
        assert_eq!(reply["state"]["trial"], Value::Null);
        assert_eq!(rig.extra("controller"), EDGE);
        rig.seconds(100).await;
        assert_eq!((rig.pad(), rig.asked()), (kind(EDGE), vec![EDGE.into()]));
        // back without a question, and nothing of ours is left
        let reply = rig.choose(DECK).await;
        assert_eq!(reply["state"]["chosen"], DECK);
        assert_eq!(reply["state"]["trial"], Value::Null);
        assert_eq!(rig.pad(), kind(DECK));
        for key in ["controller", "target_applied"] {
            assert_eq!(rig.extra(key), Value::Null);
        }
        rig.unload_both().await;
    });
}

#[test]
fn a_kind_that_is_not_kept_gives_way_to_the_saved_one_after_15_seconds() {
    run(async {
        for saved in [DECK, EDGE] {
            let rig = Rig::with(saved).await;
            rig.choose(XBOX).await;
            rig.seconds(14).await;
            assert_eq!(rig.pad(), kind(XBOX));
            rig.seconds(2).await;
            assert_eq!(rig.pad(), kind(saved));
            let refused = rig.keep().await;
            assert_eq!(refused["ok"], false);
            assert_eq!(rig.shown().await["chosen"], saved);
            assert_eq!(rig.pad(), kind(saved));
            rig.unload_both().await;
            assert_eq!(rig.pad(), kind(DECK));
        }
    });
}

#[test]
fn with_steam_deck_the_pad_is_never_asked_for() {
    run(async {
        let rig = Rig::new();
        rig.start_both().await;
        rig.enable(true).await;
        rig.set("m1", "f1").await;
        rig.choose(DECK).await;
        rig.virtual_pad();
        rig.seconds(100).await;
        rig.mapping_off().await;
        rig.controller_off().await;
        assert!(rig.asked().is_empty());
        assert_eq!(rig.state().pad_reads, 0);
    });
}

/// The kinds of the table that the user may not choose yet.
#[test]
fn only_an_offered_kind_can_be_chosen_or_is_used() {
    run(async {
        for (id, label, open) in KINDS {
            let rig = Rig::offering(offered, Scratch::go2(), FakeHw::new());
            let file = json!({"extras": {"controller": id}}).to_string();
            rig.scratch.write("settings/remap_settings.json", &file);
            rig.start_both().await;
            let status = rig.shown().await;
            let used = if open { id } else { DECK };
            assert_eq!(status["chosen"], used);
            assert_eq!(rig.pad(), kind(used));
            let shown = status["options"].as_array().unwrap();
            assert_eq!(shown.contains(&json!({"id": id, "label": label})), open);
            let reply = rig.choose(id).await;
            assert_eq!(reply["ok"], open, "{reply}");
            rig.unload_both().await;
        }
        let rig = Rig::new();
        rig.start_both().await;
        for bad in [json!(OTHER), json!(""), Value::Null] {
            let reply = rig.answer("controller_set_type", vec![bad]).await;
            assert_eq!(reply["error"], "Unsupported controller type.");
        }
        rig.unload_both().await;
    });
}

/// It is still given back when it was set by a version that offered it.
#[test]
fn a_kind_no_longer_offered_is_cleaned_up() {
    run(async {
        let rig = Rig::offering(|id| id == DECK, Scratch::go2(), FakeHw::new());
        let extras = json!({"controller": EDGE, "target_applied": EDGE});
        let file = json!({"extras": extras}).to_string();
        rig.scratch.write("settings/remap_settings.json", &file);
        rig.state().pad = kind(EDGE);
        rig.start_both().await;
        assert_eq!(rig.pad(), kind(DECK));
        let refused = rig.choose(EDGE).await;
        assert_eq!(refused["error"], "Unsupported controller type.");
        assert_eq!(rig.pad(), kind(DECK));
        rig.unload_both().await;
    });
}

/// SteamOS puts Steam Deck on every new device; InputPlumber's own default there is an Xbox pad.
#[test]
fn the_choice_is_set_again_on_a_new_device_also_with_mapping_off() {
    run(async {
        for (chosen, mapping) in [(EDGE, false), (EDGE, true), (XBOX, false)] {
            let rig = Rig::with(chosen).await;
            rig.enable(mapping).await;
            rig.seconds(40).await;
            rig.becomes(kind(XBOX)).await;
            assert_eq!(rig.pad(), kind(XBOX), "not Steam Deck and not ours");
            rig.becomes(kind(DECK)).await;
            assert_eq!(rig.pad(), kind(chosen));
            // without the event
            rig.state().pad = kind(DECK);
            rig.seconds(10).await;
            assert_eq!(rig.pad(), kind(DECK));
            rig.seconds(60).await;
            assert_eq!(rig.pad(), kind(chosen));
            rig.unload_both().await;
        }
    });
}

const EARLY: &str = "run/udev/rules.d/50-inputplumber-hide-hidraw1-early.rules";
const LATE: &str = "run/udev/rules.d/96-inputplumber-hide-hidraw1-late.rules";

/// Found on a Legion Go 2 with InputPlumber 0.78.0: the pad was detached right after a wake, its rules stayed, and the new
/// virtual pad got its number. Steam opened it before the later repair, without gyro and touchpad.
#[test]
fn rules_left_for_a_node_that_is_gone_are_removed_before_the_pad_is_made() {
    run(async {
        let rig = Rig::with(EDGE).await;
        let others = [
            LATE.replace("hidraw1", "hidraw2"), // its node is there
            LATE.replace("hidraw1", "event1"),
            LATE.replace("hidraw1", "hidraw"),
            LATE.replace("96-inputplumber", "96-other"),
            LATE.replace("late", "early"),
        ];
        rig.scratch.write("dev/hidraw2", "");
        for rule in others.iter().map(String::as_str).chain([EARLY, LATE]) {
            rig.scratch.write(rule, "");
        }
        rig.becomes(kind(DECK)).await;
        assert_eq!(rig.pad(), kind(EDGE));
        assert_eq!(rig.state().reloads, [0], "before the kind is set");
        for rule in [EARLY, LATE] {
            assert!(!rig.scratch.0.join(rule).exists(), "{rule}");
        }
        for rule in &others {
            assert!(rig.scratch.0.join(rule).exists(), "{rule}");
        }
        let event = rig.env.diag.find("stale_hide_rules").unwrap();
        assert_eq!(event["level"], "info");
        assert_eq!(event["context"]["count"], 2);
        rig.becomes(kind(DECK)).await;
        assert_eq!(rig.asked(), [EDGE, EDGE]);
        assert_eq!(rig.state().reloads, [0], "nothing was left");
        rig.unload_both().await;
    });
}

/// InputPlumber stops the old virtual pad first, so the new one gets its number.
#[cfg(unix)] // paths with a colon
#[test]
fn rules_that_hide_the_virtual_pad_of_now_are_removed_before_the_next_one_is_made() {
    run(async {
        let pads = [
            ("virtual/misc/uhid/0003:28DE:12FB.001E", false),
            ("virtual/misc/uhid/0005:054C:0DF2.001E", true), // Bluetooth
            ("pci0000:00/usb3/3-1:1.2/0003:17EF:61EB.001E", true),
        ];
        for (device, stays) in pads {
            let rig = Rig::with(EDGE).await;
            let node = format!("sys/devices/{device}/hidraw/hidraw1/dev");
            for path in [node.as_str(), "dev/hidraw1", EARLY, LATE] {
                rig.scratch.write(path, "");
            }
            rig.becomes(kind(DECK)).await;
            assert_eq!(rig.pad(), kind(EDGE));
            for rule in [EARLY, LATE] {
                assert_eq!(rig.scratch.0.join(rule).exists(), stays, "{device} {rule}");
            }
            assert_eq!(rig.state().reloads.len(), usize::from(!stays));
            rig.unload_both().await;
        }
    });
}

#[test]
fn a_stale_rule_that_stays_does_not_stop_the_change() {
    run(async {
        for refused in [false, true] {
            let rig = Rig::with(EDGE).await;
            rig.scratch.write(EARLY, "");
            if !refused {
                rig.scratch.write(&format!("{LATE}/x"), ""); // a folder is not removed
            }
            rig.state().fail_reload = refused;
            rig.becomes(kind(DECK)).await;
            assert_eq!(rig.pad(), kind(EDGE));
            assert_eq!(rig.state().reloads, [0]);
            assert!(!rig.scratch.0.join(EARLY).exists());
            let event = rig.env.diag.find("stale_hide_rules").unwrap();
            assert_eq!(event["level"], "warning");
            rig.unload_both().await;
        }
    });
}

#[test]
fn a_new_device_or_a_wake_ends_the_trial() {
    run(async {
        for saved in [DECK, EDGE] {
            let deck = |rig: &Rig| rig.state().pad = kind(DECK);
            let ends: [&dyn Fn(&Rig); 4] = [
                &|rig| {
                    deck(rig);
                    rig.virtual_pad();
                },
                &|rig| rig.controller_event(),
                &|rig| {
                    rig.state().pad = Pad::None;
                    rig.virtual_pad();
                },
                &|rig| {
                    let slept = Some(Duration::from_secs(900));
                    rig.env.clock.sleep_until(slept);
                },
            ];
            for (number, end) in ends.into_iter().enumerate() {
                let rig = Rig::with(saved).await;
                rig.choose(XBOX).await;
                rig.seconds(1).await;
                end(&rig);
                rig.seconds(6).await;
                assert_eq!(rig.shown().await["trial"], Value::Null);
                assert_eq!(rig.keep().await["ok"], false);
                if rig.pad() == Pad::None {
                    rig.becomes(kind(DECK)).await;
                }
                assert_eq!(rig.pad(), kind(saved), "{number}");
                assert_ne!(rig.extra("controller"), XBOX);
                rig.unload_both().await;
            }
        }
    });
}

/// The new device came just now and the watch has not looked yet.
#[test]
fn only_the_kind_that_runs_can_be_kept() {
    run(async {
        let rig = Rig::with(DECK).await;
        rig.choose(EDGE).await;
        rig.state().pad = kind(DECK);
        assert_eq!(rig.keep().await["ok"], false);
        assert_eq!(rig.extra("controller"), Value::Null);
        rig.unload_both().await;
    });
}

/// A profile may bring its own kind.
#[test]
fn the_kind_is_set_after_the_profile_and_neither_stops_the_other() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.enable(true).await;
        rig.set("page", "f12").await;
        let loaded = rig.state().load_calls;
        rig.state().profile = BASELINE_YAML.to_owned();
        rig.becomes(kind(DECK)).await;
        assert_eq!(rig.state().sets, [(EDGE.to_owned(), loaded + 1)]);
        assert!(rig.profile().contains("KeyF12"));

        // the mapping cannot be repaired
        rig.state().profile = "x".to_owned();
        rig.becomes(kind(DECK)).await;
        assert_eq!(rig.pad(), kind(EDGE));
        // the pad does not answer
        rig.state().fail_pad = Some(STALLED.into());
        rig.state().profile = BASELINE_YAML.to_owned();
        rig.controller_event();
        rig.seconds(1).await;
        assert!(rig.profile().contains("KeyF12"));
        assert_eq!(rig.shown().await["error"], STALLED);
        rig.state().fail_pad = None;
        rig.seconds(6).await;
        assert_eq!(rig.shown().await["error"], "");
        rig.unload_both().await;
        assert_eq!(
            (rig.profile(), rig.pad()),
            (BASELINE_YAML.into(), kind(DECK))
        );
    });
}

#[test]
fn a_kind_another_program_set_is_left_alone() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.becomes(kind(OTHER)).await;
        rig.seconds(100).await;
        let refused = rig.choose(XBOX).await;
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .starts_with("Another program")
        );
        assert_eq!(rig.shown().await["active"], OTHER);
        assert_eq!(rig.choose(DECK).await["ok"], true);
        rig.mapping_off().await;
        rig.controller_off().await;
        assert_eq!((rig.pad(), rig.asked().len()), (kind(OTHER), 0));
    });
}

/// Found on a Legion Go 2: after a wake SteamOS looked for updates for 20 s, and Steam had a Steam Deck pad for that time.
#[test]
fn an_updater_of_someone_else_does_not_hold_the_pad_and_the_buttons_back() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.enable(true).await;
        rig.set("page", "f12").await;
        let shared = &rig.env.shared;
        let new_device = async || {
            rig.state().profile = BASELINE_YAML.to_owned();
            rig.becomes(kind(DECK)).await;
            (rig.pad(), rig.profile().contains("KeyF12"))
        };
        rig.scratch.write("proc/77/comm", "fwupdmgr\n");
        rig.env.clock.advance(Duration::from_secs(3));
        assert!(rig.op().controller().is_err());
        assert!(shared.paused());
        assert_eq!(new_device().await, (kind(EDGE), true));
        // what reaches the controllers still waits, also for this module
        assert!(rig.op().controller().is_err());
        assert_eq!(rig.choose(XBOX).await["ok"], false);

        // the plugin's own install
        shared.resume();
        assert!(shared.pause());
        assert_eq!(new_device().await, (kind(DECK), false));
        shared.resume();
        rig.resumed();
        rig.seconds(1).await;
        assert_eq!(rig.pad(), kind(EDGE));
        rig.unload_both().await;
    });
}

/// A stop, an update of the plugin or an uninstall may come in those 20 s.
#[test]
fn an_updater_of_someone_else_does_not_keep_the_pad_and_the_buttons_from_coming_back() {
    run(async {
        let a_macro = json!({"keys": ["a", "b"], "gap_ms": 20, "together": false});
        for (button, action) in [("page", json!("f12")), ("m1", a_macro)] {
            for uninstall in [false, true] {
                let rig = Rig::with(EDGE).await;
                rig.enable(true).await;
                let args = vec![json!(button), action.clone()];
                assert_eq!(rig.call("remap_set_action", args).await["ok"], true);
                assert_ne!(rig.profile(), BASELINE_YAML);
                rig.scratch.write("proc/77/comm", "fwupdmgr\n");
                rig.env.clock.advance(Duration::from_secs(3));
                assert!(rig.op().controller().is_err());
                assert!(rig.env.shared.paused());
                if uninstall {
                    let op = rig.cleanup(Name::Remap);
                    rig.module.uninstall(op).await.unwrap();
                    let op = rig.cleanup(Name::Controller);
                    rig.controller.uninstall(op).await.unwrap();
                } else {
                    rig.unload_both().await;
                }
                let left = (rig.pad(), rig.profile());
                let original = (kind(DECK), BASELINE_YAML.to_owned());
                assert_eq!(left, original, "{button}, uninstall: {uninstall}");
            }
        }
    });
}

/// InputPlumber says yes before it does anything.
#[test]
fn only_the_kind_that_is_read_back_counts() {
    run(async {
        let rig = Rig::with(DECK).await;
        rig.state().turns = Some(kind(DECK));
        let reply = rig.choose(EDGE).await;
        assert_eq!(
            (&reply["ok"], &reply["error"]),
            (&json!(false), &json!(UNCHANGED))
        );
        assert_eq!(rig.shown().await["trial"], Value::Null);
        rig.seconds(100).await;
        assert_eq!(rig.asked(), [EDGE], "it is not tried again and again");
        // a refusal is told in its own words
        rig.state().fail_set = Some("Access denied".into());
        assert_eq!(rig.choose(EDGE).await["error"], "Access denied");
        rig.unload_both().await;
    });
}

#[test]
fn a_pad_that_comes_a_moment_after_the_answer_counts() {
    run(async {
        let rig = Rig::with(DECK).await;
        rig.state().late = 4;
        let reply = rig.choose(EDGE).await;
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["state"]["trial"]["id"], EDGE);
        assert_eq!((rig.pad(), rig.asked()), (kind(EDGE), vec![EDGE.into()]));
        rig.unload_both().await;
    });
}

#[test]
fn a_saved_kind_that_fails_is_tried_once_for_each_wake() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.state().turns = Some(kind(DECK));
        rig.becomes(kind(DECK)).await;
        rig.seconds(200).await;
        assert_eq!(rig.asked(), [EDGE]);
        assert_eq!(rig.shown().await["error"], UNCHANGED);
        rig.state().turns = None;
        rig.resumed();
        rig.seconds(1).await;
        assert_eq!(rig.pad(), kind(EDGE));
        assert_eq!(rig.shown().await["error"], "");
        // The user picks the same kind again instead.
        rig.state().turns = Some(kind(DECK));
        rig.becomes(kind(DECK)).await;
        assert_eq!(rig.shown().await["error"], UNCHANGED);
        rig.state().turns = None;
        assert_eq!(rig.choose(EDGE).await["state"]["error"], "");
        assert_eq!(rig.pad(), kind(EDGE));
        rig.unload_both().await;
    });
}

#[test]
fn without_a_pad_steam_deck_is_set_at_once() {
    run(async {
        let rig = Rig::with(DECK).await;
        rig.state().turns = Some(Pad::None);
        assert_eq!(rig.choose(XBOX).await["error"], UNCHANGED);
        assert_eq!(
            (rig.pad(), rig.asked()),
            (kind(DECK), vec![XBOX.into(), DECK.into()])
        );
        rig.state().pad = Pad::None;
        let error = "The controller is not ready. Try again in a moment.";
        assert_eq!(rig.choose(XBOX).await["error"], error);
        rig.unload_both().await;
    });
}

/// The restart of InputPlumber brings Steam Deck; a second death within ten minutes would leave no pad at all.
#[test]
fn a_dead_pad_is_not_brought_back_before_the_next_wake() {
    run(async {
        let rig = Rig::with(XBOX).await;
        rig.becomes(Pad::Dead).await;
        assert_eq!(rig.shown().await["error"], DEAD);
        assert_eq!(rig.choose(EDGE).await["error"], DEAD);
        rig.seconds(5).await;
        for new in [XBOX, DECK] {
            rig.becomes(kind(new)).await;
        }
        rig.seconds(200).await;
        // InputPlumber hides the real pads again after its restart, which looks like new ones
        rig.controller_event();
        rig.seconds(200).await;
        assert_eq!((rig.pad(), rig.asked().len()), (kind(DECK), 0));
        rig.env.clock.sleep_until(Some(Duration::from_secs(900)));
        rig.seconds(6).await;
        assert_eq!(rig.pad(), kind(XBOX));

        // it dies while it is set
        rig.state().turns = Some(Pad::Dead);
        assert_eq!(rig.choose(EDGE).await["error"], DEAD);
        rig.unload_both().await;
    });
}

#[test]
fn a_way_back_that_fails_is_tried_until_it_works() {
    run(async {
        for saved in [DECK, EDGE] {
            let rig = Rig::with(saved).await;
            rig.choose(XBOX).await;
            rig.state().fail_set = Some(STALLED.into());
            rig.seconds(17).await;
            assert_eq!(rig.pad(), kind(XBOX));
            assert_eq!(rig.shown().await["error"], STALLED);
            rig.state().fail_set = None;
            rig.seconds(60).await;
            assert_eq!(rig.pad(), kind(saved));
            assert_eq!(rig.shown().await["error"], "");
            rig.unload_both().await;
        }
    });
}

/// InputPlumber answers neither the change nor what is asked after it, so nobody knows which of the two runs.
#[test]
fn a_kind_of_ours_is_still_ours_after_a_change_without_an_answer() {
    run(async {
        // the way back from a trial
        let rig = Rig::with(EDGE).await;
        rig.choose(XBOX).await;
        rig.state().mute = true;
        rig.seconds(17).await;
        assert_eq!(rig.pad(), kind(XBOX));
        assert_eq!(rig.shown().await["error"], STALLED);
        rig.state().mute = false;
        rig.state().fail_pad = None;
        rig.seconds(60).await;
        assert_eq!(rig.pad(), kind(EDGE));
        assert_eq!(rig.shown().await["error"], "");
        rig.unload_both().await;
        assert_eq!(rig.pad(), kind(DECK));

        // the trial itself
        let rig = Rig::with(EDGE).await;
        rig.state().mute = true;
        assert_eq!(rig.choose(XBOX).await["error"], STALLED);
        rig.state().mute = false;
        rig.state().fail_pad = None;
        assert_eq!(rig.choose(DECK).await["ok"], true);
        assert_eq!(rig.pad(), kind(DECK));
        rig.unload_both().await;
    });
}

#[test]
fn a_failed_change_between_two_kinds_leaves_the_first_one_ours() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.state().turns = Some(kind(EDGE));
        assert_eq!(rig.choose(XBOX).await["ok"], false);
        assert_eq!(rig.extra("target_applied"), EDGE);
        rig.choose(DECK).await;
        assert_eq!(rig.pad(), kind(DECK));
        rig.unload_both().await;
    });
}

#[test]
fn a_failed_change_during_a_trial_brings_the_saved_kind_back() {
    run(async {
        let rig = Rig::with(DECK).await;
        rig.choose(EDGE).await;
        rig.state().turns = Some(kind(EDGE));
        assert_eq!(rig.choose(XBOX).await["ok"], false);
        rig.seconds(1).await;
        assert_eq!(rig.pad(), kind(DECK));
        rig.unload_both().await;
    });
}

#[test]
fn every_way_out_gives_steam_deck_back_and_keeps_the_choice() {
    run(async {
        for way in 0..3 {
            let rig = Rig::with(EDGE).await;
            match way {
                0 => rig.unload_both().await,
                1 => {
                    let op = rig.cleanup(Name::Controller);
                    rig.controller.uninstall(op).await.unwrap()
                }
                _ => rig.controller_off().await,
            }
            assert_eq!(rig.pad(), kind(DECK), "{way}");
            assert_eq!(rig.extra("controller"), EDGE);
            assert_eq!(rig.extra("target_applied"), Value::Null);
            let rig = rig.again();
            rig.start_both().await;
            assert_eq!(rig.pad(), kind(EDGE));
            rig.unload_both().await;
        }
    });
}

/// The choice belongs to the Controller module: without the buttons its own watch holds it.
#[test]
fn button_mapping_off_changes_nothing_about_the_pad() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.enable(true).await;
        rig.set("page", "f12").await;
        rig.choose(XBOX).await;
        rig.mapping_off().await;
        assert_eq!(rig.profile(), BASELINE_YAML);
        assert_eq!(rig.shown().await["trial"]["id"], XBOX, "the trial goes on");
        rig.seconds(14).await;
        assert_eq!(rig.pad(), kind(XBOX));
        rig.seconds(2).await;
        assert_eq!(rig.pad(), kind(EDGE));

        rig.becomes(kind(DECK)).await;
        assert_eq!(rig.pad(), kind(EDGE));
        rig.state().pad = kind(DECK);
        rig.env.clock.sleep_until(Some(Duration::from_secs(900)));
        rig.seconds(6).await;
        assert_eq!(rig.pad(), kind(EDGE));
        // one that failed is tried again after a controller event
        rig.state().turns = Some(kind(DECK));
        rig.becomes(kind(DECK)).await;
        rig.state().turns = None;
        rig.becomes(kind(DECK)).await;
        assert_eq!(rig.pad(), kind(DECK));
        rig.controller_event();
        rig.seconds(1).await;
        assert_eq!(rig.pad(), kind(EDGE));
        // also while an updater of someone else runs
        rig.scratch.write("proc/77/comm", "fwupdmgr\n");
        rig.env.clock.advance(Duration::from_secs(3));
        assert!(rig.op().controller().is_err());
        rig.becomes(kind(DECK)).await;
        assert_eq!(rig.pad(), kind(EDGE));
        rig.env.shared.resume();
        rig.controller_unload().await;
        assert_eq!(rig.pad(), kind(DECK));
    });
}

/// Turned on again, the buttons come first again and only their watch is at work.
#[test]
fn button_mapping_on_again_takes_the_watch_back() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.enable(true).await;
        rig.set("page", "f12").await;
        rig.unload().await;
        rig.start().await;
        rig.seconds(40).await;
        assert!(rig.profile().contains("KeyF12"));
        assert!(rig.asked().is_empty(), "the pad stayed as it was");
        let loaded = rig.state().load_calls;
        rig.state().profile = BASELINE_YAML.to_owned();
        rig.becomes(kind(DECK)).await;
        assert_eq!(rig.state().sets, [(EDGE.to_owned(), loaded + 1)]);
        rig.unload_both().await;
    });
}

#[test]
fn the_controller_module_off_brings_steam_deck_and_the_buttons_stay() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.enable(true).await;
        rig.set("page", "f12").await;
        rig.controller_off().await;
        assert_eq!(rig.pad(), kind(DECK));
        rig.virtual_pad();
        rig.controller_event();
        rig.seconds(100).await;
        assert_eq!(rig.asked(), [DECK], "nothing holds the choice now");
        assert!(rig.profile().contains("KeyF12"));
        rig.controller_on().await;
        assert_eq!(rig.pad(), kind(EDGE));
        rig.unload_both().await;
    });
}

#[test]
fn a_console_without_the_choice_has_no_pad_in_its_status() {
    run(async {
        let rig = Rig::new();
        rig.module.worker().lock().is_go2 = false;
        rig.controller_on().await;
        assert_eq!(rig.shown().await, Value::Null);
        rig.controller.virtual_pad();
        rig.seconds(100).await;
        rig.controller_off().await;
        assert_eq!(rig.state().pad_reads, 0);
    });
}

#[test]
fn a_pad_that_is_not_given_back_is_logged_and_keeps_the_module_from_being_off() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.state().fail_pad = Some(STALLED.into());
        rig.unload_both().await;
        let event = rig.env.diag.find("restore_failed").unwrap();
        assert_eq!(event["component"], "controller");
        let withdraw = || rig.controller.withdraw(rig.cleanup(Name::Controller));
        assert_eq!(withdraw().await.unwrap_err().message(), STALLED);
        rig.state().fail_pad = None;
        withdraw().await.unwrap();
        assert_eq!(rig.pad(), kind(DECK));
    });
}

#[test]
fn turning_the_module_off_waits_for_a_stalled_inputplumber_but_not_for_a_missing_one() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.down(Some(STALLED));
        rig.controller_unload().await;
        let withdraw = || rig.controller.withdraw(rig.cleanup(Name::Controller));
        assert!(withdraw().await.is_err());
        rig.down(Some(ABSENT));
        withdraw().await.unwrap();
        rig.unload().await;
    });
}

/// Killed in the middle of a trial; SteamOS may have put Steam Deck back meanwhile.
#[test]
fn the_next_start_ends_a_trial_that_a_crash_left() {
    run(async {
        for left in [XBOX, DECK] {
            let rig = Rig::new();
            let file = json!({"extras": {"target_applied": XBOX}}).to_string();
            rig.scratch.write("settings/remap_settings.json", &file);
            rig.state().pad = kind(left);
            rig.start_both().await;
            assert_eq!(rig.pad(), kind(DECK));
            assert_eq!(rig.extra("target_applied"), Value::Null);
            // from now on that kind is the one of another program
            rig.becomes(kind(XBOX)).await;
            rig.seconds(100).await;
            assert_eq!(rig.pad(), kind(XBOX), "{left}");
            rig.unload_both().await;
        }
    });
}

#[test]
fn in_fps_mode_only_steam_deck_and_the_saved_kind_can_be_chosen() {
    run(async {
        let rig = Rig::with(EDGE).await;
        rig.state().fps = true;
        let refused = rig.choose(XBOX).await;
        assert!(refused["error"].as_str().unwrap().contains("FPS switch"));
        assert!(rig.asked().is_empty());
        for kind in [EDGE, DECK] {
            assert_eq!(rig.choose(kind).await["ok"], true);
        }
        rig.unload_both().await;
    });
}

#[test]
fn a_trial_that_ends_during_controller_maintenance_is_ended_after_it() {
    run(async {
        let rig = Rig::with(DECK).await;
        rig.choose(EDGE).await;
        rig.seconds(1).await;
        assert!(rig.env.shared.pause());
        assert_eq!(rig.choose(XBOX).await["ok"], false);
        let reads = rig.state().pad_reads;
        // a loop without a wait would never let this end
        rig.seconds(100).await;
        assert_eq!((rig.pad(), rig.state().pad_reads), (kind(EDGE), reads));
        rig.env.shared.resume();
        rig.seconds(6).await;
        assert_eq!(rig.pad(), kind(DECK));
        rig.unload_both().await;
    });
}

#[test]
fn bad_entries_are_left_out_and_the_buttons_keep_the_choice() {
    run(async {
        for bad in [
            json!(5),
            json!([EDGE]),
            json!("jump"),
            json!(DECK),
            Value::Null,
        ] {
            let rig = Rig::new();
            let file = json!({"extras": {"controller": bad, "target_applied": bad, "buttons": {"m2": "f3"}}});
            let path = "settings/remap_settings.json";
            rig.scratch.write(path, &file.to_string());
            rig.start_both().await;
            assert_eq!(rig.shown().await["chosen"], DECK, "{bad}");
            assert_eq!(rig.status().await["m2_action"], "f3");
            assert_eq!(rig.state().pad_reads, 0);
            rig.unload_both().await;
        }
        let rig = Rig::with(EDGE).await;
        rig.enable(true).await;
        rig.set("m1", "f1").await;
        rig.call("remap_restore_defaults", vec![]).await;
        assert_eq!(rig.extra("controller"), EDGE);
        assert_eq!(rig.extra("target_applied"), EDGE);
        // what 3.0.0 reads is only `state`
        assert!(rig.saved().get("controller").is_none());
        rig.unload_both().await;
    });
}

/// What is not noted could not be given back.
#[test]
fn a_kind_that_cannot_be_noted_is_not_set() {
    run(async {
        let rig = Rig::with(DECK).await;
        let folder = rig.env.settings.clone();
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::write(&folder, "").unwrap();
        assert_eq!(rig.choose(EDGE).await["ok"], false);
        assert_eq!((rig.pad(), rig.asked().len()), (kind(DECK), 0));
        rig.unload_both().await;
    });
}
