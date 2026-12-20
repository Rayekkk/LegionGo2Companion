// SPDX-License-Identifier: GPL-3.0-or-later AND MIT
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The saved profiles and the names of the controller's files, with random data.

use proptest::prelude::*;
use proptest::sample::Index;

use super::*;
use crate::core::testing::random::{any_json, cases, with_other};

fn profile() -> impl Strategy<Value = Profile> {
    (0..=3i64, 0..=i64::MAX, 0..=3i64, any::<bool>()).prop_map(
        |(level, mode, tp_intensity, tp_enabled)| Profile {
            level,
            mode,
            tp_intensity,
            tp_enabled,
        },
    )
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn a_profile_reads_back_the_same_and_one_wrong_value_is_its_default(
        profile in profile(), which in any::<Index>(), other in prop::option::of(any_json()), any in any_json()
    ) {
        let saved = profile.to_json();
        prop_assert_eq!(&Profile::coerce(Some(&saved)), &profile);
        let (key, damaged) = with_other(saved.clone(), &which, other);
        for (name, value) in Profile::coerce(Some(&damaged)).to_json().as_object().unwrap() {
            prop_assert!(*name == key || saved[name] == *value, "{} with another {}", name, key);
        }
        for raw in [damaged, any] {
            let read = Profile::coerce(Some(&raw));
            prop_assert!((0..=3).contains(&read.level) && (0..=3).contains(&read.tp_intensity) && read.mode >= 0);
            // every value names something the controller knows
            for (_, value) in profile_targets(&Caps::default(), &read) {
                prop_assert!(!value.is_empty());
            }
        }
    }

    #[test]
    fn numbers_and_switches_are_read_from_text_too(number in any::<i64>(), on in any::<bool>(), other in "[^0-9+-]{0,8}") {
        for value in [json!(number), json!(format!(" {number}\n"))] {
            prop_assert_eq!(coerce_int(Some(&value), 2, 0, Some(3)), number.clamp(0, 3));
            prop_assert_eq!(coerce_int(Some(&value), 2, i64::MIN, None), number);
        }
        prop_assert_eq!(coerce_int(Some(&json!(other)), 2, 0, Some(3)), 2);
        for text in if on { ["true", "1", "YES", " on "] } else { ["False", "0", "no", "off\n"] } {
            prop_assert_eq!(coerce_bool(Some(&json!(text)), !on), on);
        }
        let words = ["true", "yes", "on", "false", "no", "off"];
        let word = words.contains(&other.trim().to_ascii_lowercase().as_str());
        prop_assert!(word || coerce_bool(Some(&json!(other)), on) == on);
    }

    #[test]
    fn the_ids_come_from_a_hid_devices_name(
        bus in "[0-9A-F]{4}", vendor in "[0-9A-Fa-f]{4}", product in "[0-9A-Fa-f]{4}", number in "[0-9A-F]{4}", other in "\\PC{0,24}"
    ) {
        let ids = |name: &str| device_ids(&Path::new("/sys/bus/hid/devices").join(name));
        let expected = (vendor.to_ascii_lowercase(), product.to_ascii_lowercase());
        assert_eq!(ids(&format!("{bus}:{vendor}:{product}.{number}")), Some(expected));
        for wrong in [format!("{bus}:{vendor}"), format!(":{vendor}:{product}"), format!("{bus}:{vendor}0:{product}"),
            format!("{bus}:{vendor}:{}", &product[1..]), format!("{bus}:{vendor}:\u{17c}{product}")] {
            prop_assert_eq!(ids(&wrong), None, "{}", wrong);
        }
        prop_assume!(!other.contains(['/', '\\']));
        let colons = other.matches(':').count();
        prop_assert!(colons >= 2 || ids(&other).is_none());
    }
}

proptest! {
    #![proptest_config(cases(48))]

    /// The profiles on the disk: a broken one between good ones goes or becomes the default, the good ones stay.
    #[test]
    fn saved_profiles_survive_a_broken_one(
        profiles in prop::collection::btree_map("[1-9][0-9]{0,9}", (profile(), any::<bool>(), prop::option::of(".{0,128}")), 0..4),
        bad in any_json(), long in "[a-z]{129,200}"
    ) {
        let rig = Rig::go2();
        let module = rig.module.worker();
        let mut saved = BTreeMap::from_iter(profiles.into_iter().map(|(id, (settings, overwrite, name))| {
            (id, ProfileEntry { overwrite, settings, name })
        }));
        module.save_profiles(&rig.env, &saved).unwrap();
        let default = ProfileEntry { overwrite: false, settings: Profile::default(), name: None };
        saved.insert(DEFAULT_APP.to_owned(), default);
        prop_assert_eq!(&module.load_profiles(&rig.env).unwrap(), &saved);

        let store = module.valid_store(&rig.env).unwrap();
        let mut raw = store.get(SETTINGS_KEY_GAME_PROFILES).unwrap().unwrap();
        raw["not an id"] = json!({"overwrite": true});
        raw["77777777777"] = bad.clone();
        raw["88888888888"] = json!({"overwrite": true, "name": long, "settings": bad});
        store.set(SETTINGS_KEY_GAME_PROFILES, raw).unwrap();
        let mut read = module.load_profiles(&rig.env).unwrap();
        let named = read.remove("88888888888").unwrap();
        prop_assert_eq!(named.name.unwrap().len(), MAX_NAME_LENGTH);
        prop_assert_eq!(read.remove("77777777777").is_some(), bad.is_object());
        prop_assert_eq!(read, saved);
        store.set(SETTINGS_KEY_GAME_PROFILES, bad).unwrap();
        prop_assert!(module.load_profiles(&rig.env).unwrap().contains_key(DEFAULT_APP));
    }
}
