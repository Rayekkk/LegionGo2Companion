// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The battery's answer and the saved state, with random data.

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::*;
use crate::core::testing::random::{any_json, cases, damage, with_other};

fn mode() -> impl Strategy<Value = String> {
    select(ALLOWED_MODES.to_vec()).prop_map(str::to_owned)
}

fn managed() -> impl Strategy<Value = BatteryState> {
    let normal = select(vec!["Standard", "Fast"]).prop_map(str::to_owned);
    (any::<bool>(), mode(), normal, mode()).prop_map(|(on, baseline, normal, last)| BatteryState {
        managed: true,
        requested_enabled: Some(on),
        baseline: Some(baseline),
        normal_mode: Some(normal),
        last_applied: Some(last),
    })
}

/// Modes in any order, others of a future firmware among them.
fn modes() -> impl Strategy<Value = Vec<String>> {
    let others = prop::collection::btree_set("[A-Z][a-z]{1,6}(_[A-Z][a-z]{1,4})?", 0..3);
    (others, any::<bool>()).prop_flat_map(|(mut names, fast)| {
        names.extend(["Standard".to_owned(), "Long_Life".to_owned()]);
        if fast {
            names.insert("Fast".to_owned());
        }
        Just(Vec::from_iter(names)).prop_shuffle()
    })
}

fn written(modes: &[String], active: &str) -> String {
    let token = |mode: &String| match mode == active {
        true => format!("[{mode}]"),
        false => mode.clone(),
    };
    modes.iter().map(token).collect::<Vec<_>>().join(" ") + "\n"
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn the_modes_and_the_active_one_are_read_in_any_order(
        modes in modes(), active in any::<Index>(), bad in "[^A-Za-z\\s]{1,4}", at in any::<Index>()
    ) {
        let active = active.get(&modes).clone();
        let read = parse_modes(&written(&modes, &active));
        match ALLOWED_MODES.contains(&active.as_str()) {
            true => prop_assert_eq!(read.unwrap(), (modes.clone(), active.clone())),
            false => prop_assert!(read.is_err()),
        }
        // one word that is no mode makes the answer unusable, wherever it stands
        let mut broken = modes.clone();
        broken.insert(at.index(modes.len() + 1), bad);
        prop_assert!(parse_modes(&written(&broken, &active)).is_err());
        prop_assert!(parse_modes(&modes.join(" ")).is_err(), "none is active");
    }

    #[test]
    fn a_damaged_answer_never_gives_a_mode_it_does_not_name(
        modes in modes(), active in any::<Index>(), damage in damage()
    ) {
        let text = damage.text(&written(&modes, active.get(&modes)));
        if let Ok((options, active)) = parse_modes(&text) {
            let named = format!("[{active}]");
            prop_assert!(text.split_whitespace().any(|word| word == named));
            prop_assert!(ALLOWED_MODES.contains(&active.as_str()));
            for needed in ["Standard", "Long_Life"] {
                prop_assert!(options.iter().any(|mode| mode == needed));
            }
            prop_assert_eq!(parse_modes(&written(&options, &active)).unwrap(), (options, active));
        }
    }

    #[test]
    fn the_saved_state_reads_back_the_same(state in managed()) {
        prop_assert_eq!(BatteryState::parse(&state.to_json()).unwrap(), state);
    }

    #[test]
    fn a_state_with_one_wrong_value_never_restores_a_mode_nobody_saved(
        state in managed(), which in any::<Index>(), other in prop::option::of(any_json())
    ) {
        let (key, saved) = with_other(state.to_json(), &which, other);
        match BatteryState::parse(&saved) {
            Err(_) => {}
            Ok(read) if !read.managed => {
                prop_assert_eq!(key, "managed");
                prop_assert_eq!(read, BatteryState::default());
            }
            // the value was a good one after all
            Ok(read) => prop_assert_eq!(read.to_json(), saved),
        }
    }

    #[test]
    fn anything_else_is_no_managed_battery(saved in any_json()) {
        if let Ok(state) = BatteryState::parse(&saved) {
            prop_assert_eq!(state, BatteryState::default());
        }
    }
}
