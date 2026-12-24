// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! InputPlumber's profiles and the saved state, with random data.

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::*;
use crate::core::testing::random::{any_json, cases, damage, with_other};
use crate::remap::profile::replace_name;

/// The name of an action.
fn name() -> impl Strategy<Value = String> {
    select(ACTION_LABELS.to_vec()).prop_map(|(id, _)| id.to_owned())
}

fn action() -> impl Strategy<Value = Action> {
    let keys = prop::sample::subsequence(vec!["a", "f1", "super", "slash", "9"], 2..=5);
    (name(), keys, 10..=1000u16, any::<bool>()).prop_map(|(name, keys, gap, together)| {
        let keys = json!({"keys": keys, "gap_ms": gap, "together": together});
        match name.as_str() {
            "macro" => Action::Macro(Macro::read(&keys).unwrap()),
            _ => Action::Named(name),
        }
    })
}

const BUTTON_IDS: [&str; 4] = ["desktop", "page", "m1", "m2"];

/// An action for some of the buttons; the others have Default.
fn actions() -> impl Strategy<Value = BTreeMap<&'static str, Action>> {
    prop::collection::btree_map(select(BUTTON_IDS.to_vec()), action(), 0..=4).prop_map(|mut all| {
        all.retain(|_, action| action.name() != "default");
        all
    })
}

fn games() -> impl Strategy<Value = BTreeMap<String, GameButtons>> {
    let own = prop::collection::btree_map(select(BUTTON_IDS.to_vec()), action(), 0..=4);
    let own = (any::<bool>(), own).prop_map(|(active, actions)| GameButtons { active, actions });
    prop::collection::btree_map("[1-9][0-9]{0,2}", own, 0..4)
}

/// The events of each button in the profile.
fn own_events(profile: &str) -> Vec<String> {
    let blocks = mapping_blocks(profile).unwrap().1.into_iter();
    let events = |b: String| format!("{:?} {:?}", source_for_block(&b), events_for_block(&b));
    let mut all = Vec::from_iter(blocks.map(events));
    all.sort();
    all
}

/// The mapping of a button with this source, with the events of any of the actions.
fn block(source: &str, name: &str, events: &str) -> String {
    format!(
        "- name: {name}\n  source_event:\n    gamepad:\n      button: {source}\n  target_events:\n{events}"
    )
}

fn events() -> impl Strategy<Value = Vec<(String, String)>> {
    let kind = select(vec!["gamepad", "mouse", "keyboard", "dbus"]).prop_map(str::to_owned);
    prop::collection::vec((kind, "[A-Za-z0-9]{1,10}"), 0..4)
}

fn written(events: &[(String, String)]) -> String {
    let event = |(kind, value): &(String, String)| match kind.as_str() {
        "keyboard" | "dbus" => format!("  - {kind}: {value}\n"),
        _ => format!("  - {kind}:\n      button: {value}\n"),
    };
    events.iter().map(event).collect()
}

/// A profile with any other buttons, and with or without a mapping of Desktop, Page and M1.
fn profile() -> impl Strategy<Value = String> {
    let others = prop::collection::vec(("[A-Z][a-z]{2,8}", "[A-Za-z ]{1,10}", events()), 0..4);
    let own = || prop::option::of(events());
    let own = (own(), own(), own());
    ("[A-Za-z][A-Za-z0-9 ]{0,20}", others, own, any::<bool>()).prop_map(
        |(name, others, (desktop, page, m1), crlf)| {
            let mut blocks = Vec::from_iter(
                others
                    .iter()
                    .filter(|(source, ..)| source != "Keyboard")
                    .map(|(source, name, events)| block(source, name, &written(events))),
            );
            for (source, events) in [
                ("Keyboard", desktop),
                ("QuickAccess2", page),
                ("LeftStickTouch", m1),
            ] {
                blocks.extend(events.map(|events| block(source, "Own", &written(&events))));
            }
            let mapping = if blocks.is_empty() { " []" } else { "" };
            let text = format!(
                "version: 1\nkind: DeviceProfile\nname: {name}\nmapping:{mapping}\n{}",
                blocks.concat()
            );
            if crlf {
                text.replace('\n', "\r\n")
            } else {
                text
            }
        },
    )
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn a_mapping_gives_its_source_and_events(
        events in events(), name in "[ -~]{0,12}", bad in select(vec!["  - dial: X\n", "  - gamepad:\n", "  - keyboard:\n", "  - dbus:\n", "    x\n"]),
        at in any::<Index>()
    ) {
        for source in ["Keyboard", "QuickAccess2", "LeftStickTouch", "RightStickTouch"] {
            let text = block(source, &name, &written(&events));
            prop_assert_eq!(source_for_block(&text), Some(source));
            prop_assert_eq!(events_for_block(&text), Some(events.clone()));
            prop_assert_eq!(events_for_block(&text.replace('\n', "\r\n")), Some(events.clone()));
        }
        prop_assert_eq!(source_for_block(&block("East", &name, "")), None);
        // one event that is not understood makes the mapping unknown, wherever it stands
        let at = at.index(events.len() + 1);
        let broken = format!("{}{bad}{}", written(&events[..at]), written(&events[at..]));
        prop_assert_eq!(events_for_block(&block("Keyboard", &name, &broken)), None);
    }

    /// The four buttons change, everything else in the profile stays byte for byte.
    #[test]
    fn a_built_profile_is_recognised_and_keeps_the_other_mappings(
        base in profile(), actions in actions(), next in action()
    ) {
        prop_assert!(valid_profile(&base));
        let state = RemapState {
            enabled: true,
            actions,
            baseline_profile: Some(base.clone()),
            ..RemapState::default()
        };
        let built = build_profile(&base, &state).unwrap();
        prop_assert!(profile_matches(&built, &state), "{}", built);
        prop_assert_eq!(profile_name(&built), PROFILE_NAME);
        prop_assert!(!profile_matches(&base, &state), "another name");
        let others = |profile: &str| {
            let blocks = mapping_blocks(profile).unwrap().1.into_iter();
            Vec::from_iter(blocks.filter(|block| source_for_block(block).is_none()))
        };
        prop_assert_eq!(others(&built), others(&base));
        // built on its own result with another choice it is that choice
        for button in BUTTON_IDS {
            let previous_actions = Some(previous_actions(&built, &state).unwrap());
            let mut state = RemapState { previous_actions, ..state.clone() };
            state.set_action(button, next.clone());
            let again = build_profile(&built, &state).unwrap();
            prop_assert!(profile_matches(&again, &state));
            prop_assert_eq!(others(&again), others(&base));
            let whole = build_profile(&base, &state).unwrap();
            prop_assert!(profile_matches(&whole, &state));
            prop_assert_eq!(own_events(&again), own_events(&whole), "{}", again);
        }
    }

    /// Whatever ran before, a game's profile is the one made for it from the original.
    #[test]
    fn a_change_of_the_game_leaves_nothing_of_the_one_before(
        base in profile(), actions in actions(), games in games(), order in prop::collection::vec(any::<Index>(), 1..6)
    ) {
        let mut state = RemapState {
            enabled: true,
            actions,
            baseline_profile: Some(base.clone()),
            games,
            ..RemapState::default()
        };
        let all = Vec::from_iter(state.games.keys().cloned().chain([String::new()]));
        let mut now = base.clone();
        for next in order {
            state.game = all[next.index(all.len())].clone();
            now = build_profile(&now, &state).unwrap();
            prop_assert!(profile_matches(&now, &state));
            let whole = build_profile(&base, &state).unwrap();
            prop_assert_eq!(own_events(&now), own_events(&whole), "{}", now);
        }
    }

    #[test]
    fn a_profile_taken_apart_goes_together_again(base in profile(), name in "[A-Za-z][A-Za-z ]{0,10}[a-z]") {
        let (header, blocks) = mapping_blocks(&base).unwrap();
        let joined = join_profile(header.clone(), &blocks).unwrap();
        prop_assert!(restore_confirmed(&joined, &base), "{}", joined);
        let header = replace_name(&header, &format!("name: {name}\n")).unwrap();
        let renamed = join_profile(header, &blocks).unwrap();
        prop_assert_eq!(profile_name(&renamed), name.clone());
        prop_assert_eq!(restore_confirmed(&renamed, &base), profile_name(&base) == name);
        prop_assert!(replace_name("version: 1\n", "name: x\n").is_err());
    }

    #[test]
    fn a_damaged_profile_is_refused_or_still_built_on_safely(base in profile(), damage in damage(), other in ".{0,80}") {
        let state = RemapState { enabled: true, baseline_profile: Some(base.clone()), ..RemapState::default() };
        for text in [damage.text(&base), other] {
            prop_assert!(valid_profile(&text) || mapping_blocks(&text).is_err());
            if let Ok(built) = build_profile(&text, &state) {
                prop_assert!(valid_profile(&text) && valid_profile(&built));
                prop_assert!(profile_matches(&built, &state), "{}", built);
            }
        }
    }

    #[test]
    fn the_saved_state_reads_back_the_same(
        base in prop::option::of(profile()), on in any::<bool>(), actions in actions(),
        previous_actions in prop::option::of(prop::collection::btree_map(select(BUTTON_IDS.to_vec()), name(), 0..=4)),
        games in games()
    ) {
        let state = RemapState {
            enabled: on && base.is_some(),
            actions,
            baseline_profile: base,
            games,
            game: String::new(),
            previous_actions,
        };
        prop_assert_eq!(RemapState::sanitize(&state.to_json(), &Value::Object(state.extras_json())).unwrap(), state);
    }

    #[test]
    fn a_damaged_state_is_never_on_without_the_profile_to_restore(
        base in profile(), which in any::<Index>(), other in prop::option::of(any_json()), any in any_json(),
        extras in any_json()
    ) {
        let state = RemapState {
            enabled: true,
            baseline_profile: Some(base),
            previous_actions: Some(BTreeMap::new()),
            ..RemapState::default()
        };
        let (key, saved) = with_other(state.to_json(), &which, other);
        for (key, saved) in [(key, saved), ("previous_actions".into(), any)] {
            match RemapState::sanitize(&saved, &extras) {
                Err(_) => prop_assert_eq!(key, "previous_actions"),
                Ok(read) => {
                    prop_assert!(!read.enabled || read.baseline_profile.is_some());
                    for button in BUTTON_IDS {
                        prop_assert!(ACTION_LABELS.iter().any(|(id, _)| *id == read.action(button)));
                    }
                }
            }
        }
    }
}

#[test]
fn a_profile_has_a_largest_size() {
    let fill = |size: usize| BASELINE_YAML.to_owned() + &" ".repeat(size - BASELINE_YAML.len());
    let most = 131_072;
    assert!(valid_profile(&fill(most)));
    assert!(!valid_profile(&fill(most + 1)));
    let header = "mapping:\n";
    let join = |size: usize| {
        let block = " ".repeat(size - header.len() - 1) + "\n";
        join_profile(header.into(), &[block])
    };
    assert_eq!(join(most).unwrap().len(), most);
    assert!(join(most + 1).is_err());
}
