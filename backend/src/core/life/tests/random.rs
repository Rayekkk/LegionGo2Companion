// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The saved choices of the modules, with random data.

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::*;
use crate::core::testing::random::{any_json, cases};
use crate::core::testing::{Scratch, env};

fn choice() -> impl Strategy<Value = Choice> {
    let resume = prop::collection::btree_map("[a-z_]{1,8}", any_json(), 0..3);
    (any::<[bool; 3]>(), resume, ".{0,20}").prop_map(
        |([enabled, pending, update], resume, error)| Choice {
            enabled,
            pending,
            update,
            resume: Map::from_iter(resume),
            error,
            unread: false,
        },
    )
}

fn load(modules: &Value) -> Vec<Option<Choice>> {
    let root = Scratch::new();
    let saved = json!({ "modules": modules });
    root.write("settings/module_settings.json", &saved.to_string());
    load_choices(&env(&root)).1
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn a_choice_reads_back_the_same(choice in choice()) {
        prop_assert_eq!(Choice::parse(&choice.to_json()), choice);
    }

    #[test]
    fn a_damaged_choice_turns_its_module_off(
        choice in choice(), key in select(vec!["enabled", "pending", "resume"]), other in any_json()
    ) {
        let mut saved = choice.to_json();
        saved[key] = other.clone();
        let expected = match (key, other) {
            ("enabled", Value::Bool(enabled)) => Choice { enabled, ..choice },
            ("pending", Value::Bool(pending)) => Choice { pending, ..choice },
            ("resume", Value::Object(resume)) => Choice { resume, ..choice },
            _ => Choice::off(INVALID_CHOICE),
        };
        prop_assert_eq!(Choice::parse(&saved), expected);
    }

    #[test]
    fn only_the_exact_name_is_a_module(name in "[a-z]{0,10}", other in ".{0,12}") {
        for name in [name, other] {
            let known = Name::ALL.into_iter().find(|known| known.as_str() == name);
            prop_assert_eq!(Name::parse(&name), known);
        }
        for known in Name::ALL {
            prop_assert_eq!(Name::parse(known.as_str()), Some(known));
        }
    }
}

proptest! {
    #![proptest_config(cases(24))]

    #[test]
    fn one_damaged_choice_leaves_the_others(
        choices in prop::collection::vec(choice(), Name::ALL.len()), bad in any::<Index>()
    ) {
        let mut modules = Map::new();
        for (name, choice) in Name::ALL.iter().zip(&choices) {
            modules.insert(name.as_str().into(), choice.to_json());
        }
        let bad = bad.index(choices.len());
        modules.insert(Name::ALL[bad].as_str().into(), json!("off"));
        modules.insert("a module of a later version".into(), json!(1));
        for (i, (read, saved)) in load(&Value::Object(modules)).into_iter().zip(choices).enumerate() {
            let expected = match i == bad {
                true => Choice::off(INVALID_CHOICE),
                false => saved,
            };
            prop_assert_eq!(read, Some(expected));
        }
    }
}
