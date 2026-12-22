// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The settings, RyzenAdj's table and archive, and the kernel's files, with random data.

use std::sync::atomic::AtomicU64;

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::super::cpu::{capture_cpu_boost, capture_epp};
use super::super::hw::Hw;
use super::super::limits::{Limits, Object};
use super::super::presets::{MAX_LABEL_LENGTH, SAVED_MAX_MW, safe_label, saved_triplet};
use super::super::ryzenadj::{FOLDER, Ryzenadj};
use super::*;
use crate::core::testing::random::{any_json, cases, damage, with_other};

const ROWS: [(&str, &str); 6] = [
    ("STAPM LIMIT", "spl_limit"),
    ("STAPM VALUE", "spl_value"),
    ("PPT LIMIT FAST", "fppt_limit"),
    ("PPT VALUE FAST", "fppt_value"),
    ("PPT LIMIT SLOW", "sppt_limit"),
    ("PPT VALUE SLOW", "sppt_value"),
];

fn preference() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_-]{0,12}".prop_filter("the numeric mode", |name| name != "custom")
}

fn limits() -> impl Strategy<Value = Limits> {
    let console = prop::option::of(select(vec![Console::Go1, Console::GoS, Console::Go2]));
    let range = || (0..=20i64, 21..=60i64);
    let caps =
        (range(), range(), range()).prop_map(|(spl, sppt, fppt)| WmiCaps { spl, sppt, fppt });
    (console, prop::option::of(caps), any::<bool>()).prop_map(|(console, caps, helper)| Limits {
        console,
        caps,
        live: caps,
        helper,
        ..Limits::default()
    })
}

fn object(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

/// SPL up to SPPT up to FPPT, inside the bounds of a settings file.
fn ordered((spl, sppt, fppt): Mw) -> bool {
    HARD_MIN_MW <= spl && spl <= sppt && sppt <= fppt && fppt <= SAVED_MAX_MW
}

proptest! {
    #![proptest_config(cases(128))]

    /// The rows in any order, between rows of no interest and broken ones.
    #[test]
    fn ryzenadjs_table_is_read_by_the_names_of_its_rows(
        values in prop::array::uniform6(0..200_000u32), turn in any::<Index>(), junk in "[ -{}~]{0,30}", damage in damage()
    ) {
        let values = values.map(|v| f64::from(v) / 1000.0);
        let mut rows = Vec::from_iter(ROWS.iter().zip(values).map(|((name, _), v)| format!("| {name} | {v:9.3} | x |")));
        rows.push("| PPT LIMIT APU | 1.000 | x |".into());
        rows.push("| STAPM LIMIT | nan | x |".into());
        rows.push(junk);
        rows.rotate_left(turn.index(9));
        let found = parse_ryzenadj_output(&rows.join("\n"));
        prop_assert_eq!(found.len(), 6);
        for ((_, key), value) in ROWS.iter().zip(values) {
            prop_assert_eq!(found[*key], value, "{}", key);
        }
        for (key, value) in parse_ryzenadj_output(&damage.text(&rows.join("\r\n"))) {
            prop_assert!(value.is_finite() && ROWS.iter().any(|(_, known)| *known == key));
        }
    }

    #[test]
    fn an_energy_preference_is_a_name_or_a_byte(name in preference(), number in any::<u16>(), other in ".{0,70}") {
        let read = |text: &str| canonical_epp_syntax(Some(&json!(text)));
        prop_assert_eq!(read(&name), Some(name.clone()));
        let text = number.to_string();
        prop_assert_eq!(read(&text), (number <= 255).then(|| text.clone()));
        for wrong in [format!("0{text}"), format!("-{text}"), format!("{name} {text}"), format!("{name}\n"), format!("{name:a<65}")] {
            prop_assert_eq!(read(&wrong), None, "{}", wrong);
        }
        prop_assert!(read(&other).is_none_or(|read| read == other && read.is_ascii()));
    }

    #[test]
    fn three_saved_limits_are_ordered_and_bounded(
        values in prop::array::uniform3(prop::option::of(any_json())), good in prop::array::uniform3(HARD_MIN_MW..=SAVED_MAX_MW)
    ) {
        let (missing, defaults) = ((16_000, 25_000, 30_000), (5_000, 6_000, 7_000));
        let read = saved_triplet(values.each_ref().map(Option::as_ref), missing, defaults);
        prop_assert!(ordered(read), "{:?}", read);
        let words = |value: &Option<Value>| value.as_ref().is_some_and(|v| v.is_null() || v.is_array() || v.is_object());
        if values.iter().any(words) {
            prop_assert_eq!(read, defaults);
        }
        let mut good = good;
        good.sort();
        // as a number, a number with a fraction and text
        let saved = [json!(good[0]), json!(good[1] as f64 + 0.5), json!(format!(" {} ", good[2]))];
        prop_assert_eq!(saved_triplet(saved.each_ref().map(Some), missing, defaults), (good[0], good[1], good[2]));
    }

    /// One wrong field never changes another, and what is saved again reads the same.
    #[test]
    fn damaged_settings_keep_their_good_fields(
        limits in limits(), which in any::<Index>(), other in prop::option::of(any_json()), any in any_json()
    ) {
        let good = object(json!({
            "enabled": false, "extras_unlocked": true, "advanced_tdp_control": false, "separate_battery_presets": true,
            "cpu_boost_enabled": true, "epp": "power", "spl": 20_000, "sppt": 25_000, "fppt": 30_000,
            "active_preset": "custom", "mine": 1,
        }));
        prop_assert_eq!(limits.settings(good.clone()), good.clone());
        let (key, damaged) = with_other(Value::Object(good.clone()), &which, other);
        let read = limits.settings(object(damaged));
        let triplet = ["spl", "sppt", "fppt"].contains(&key.as_str());
        for (name, value) in &good {
            let same = *name == key || (triplet && ["spl", "sppt", "fppt"].contains(&name.as_str()));
            prop_assert!(same || read[name] == *value, "{} with another {}", name, key);
        }
        for settings in [read, limits.settings(any.as_object().cloned().unwrap_or_default())] {
            let mw = |key: &str| settings[key].as_i64().unwrap();
            prop_assert!(ordered((mw("spl"), mw("sppt"), mw("fppt"))));
            for key in ["enabled", "extras_unlocked", "advanced_tdp_control", "separate_battery_presets"] {
                prop_assert!(settings[key].is_boolean());
            }
            prop_assert_eq!(limits.settings(settings.clone()), settings.clone());
            // what would run stays inside the console's range
            let (spl, sppt, fppt) = limits.wanted(&settings, None, true);
            let (_, most, peak) = limits.ceilings(&settings);
            prop_assert!(ordered((spl, sppt, fppt)));
            prop_assert!(sppt <= most.max(spl) && fppt <= peak.max(spl));
        }
    }

    #[test]
    fn a_broken_profile_goes_and_the_others_stay(
        limits in limits(), ids in prop::collection::btree_set("[1-9][0-9]{0,9}", 1..5), bad in any_json(), name in ".{0,120}",
        which in any::<Index>(), other in prop::option::of(any_json())
    ) {
        let good = json!({
            "ac_separate": true, "preset": "custom", "spl": 20_000, "sppt": 25_000, "fppt": 30_000, "epp": "power",
            "ac_preset": "silent", "ac_spl": 8_000, "ac_sppt": 15_000, "ac_fppt": 20_000, "ac_cpu_boost_enabled": false,
        });
        let mut raw = Object::from_iter(ids.iter().map(|id| (id.clone(), good.clone())));
        let expected = raw.clone();
        raw.insert("not an id".into(), good.clone());
        raw.insert("77777777777".into(), if bad.is_object() { Value::Null } else { bad });
        let read = limits.profiles(raw);
        prop_assert_eq!(&read, &expected);
        let (key, damaged) = with_other(good, &which, other);
        let read = limits.profiles(Object::from_iter([("1".to_owned(), damaged)]));
        let read = read["1"].as_object().unwrap();
        prop_assert!(read["ac_separate"].is_boolean());
        for prefix in ["", "ac_"] {
            // without its first limit a half follows the other one
            if let Some(values) = limits.values(read, prefix) {
                prop_assert!(ordered(values), "{} with another {}", prefix, key);
            }
        }
        let again = limits.profiles(Object::from_iter([("1".to_owned(), read.clone().into())]));
        prop_assert_eq!(again["1"].as_object(), Some(read));
        let label = safe_label(Some(&json!(name)));
        prop_assert!(name.starts_with(&label) && label.chars().count() == name.chars().count().min(MAX_LABEL_LENGTH));
    }
}

proptest! {
    #![proptest_config(cases(32))]

    /// CPU Boost and EPP count only when every policy that is online says something known.
    #[test]
    fn the_policies_are_read_whole_or_not_at_all(
        states in prop::collection::vec(any::<(bool, bool)>(), 1..4), names in prop::collection::btree_set(preference(), 1..4),
        bad in "[ -~]{0,8}", at in any::<Index>()
    ) {
        let root = Scratch::new();
        let names = Vec::from_iter(names);
        for (number, (on, words)) in states.iter().enumerate() {
            let token = match (on, words) {
                (true, true) => "enabled",
                (true, false) => "1",
                (false, true) => "disabled",
                (false, false) => "0",
            };
            root.write(&format!("{POLICY}{number}/boost"), &format!("{token}\n"));
            let current = &names[number % names.len()];
            root.write(&format!("{POLICY}{number}/energy_performance_preference"), &format!("{current}\n"));
            let offered = format!("{} custom\n", names.join(" "));
            root.write(&format!("{POLICY}{number}/energy_performance_available_preferences"), &offered);
        }
        let boost = || capture_cpu_boost(&root.root(), &RealIo, true);
        let same = states.iter().all(|(on, _)| *on == states[0].0);
        prop_assert!(boost().available);
        prop_assert_eq!(boost().enabled, same.then_some(states[0].0));
        prop_assert!(!capture_cpu_boost(&root.root(), &RealIo, false).available, "another console");
        let epp = || capture_epp(&root.root(), &RealIo, true);
        prop_assert!(epp().available && epp().numeric_supported, "{}", epp().error);
        prop_assert_eq!(epp().value, (states.len() == 1 || names.len() == 1).then(|| names[0].clone()));

        let number = at.index(states.len());
        root.write(&format!("{POLICY}{number}/boost"), &bad);
        let known = ["1", "0", "enabled", "disabled"].contains(&bad.trim());
        prop_assert_eq!(boost().available, known, "{:?}", boost().error);
        prop_assert_eq!(boost().targets.is_empty(), !known);
        root.write(&format!("{POLICY}{number}/energy_performance_preference"), &bad);
        let known = canonical_epp_syntax(Some(&json!(bad.trim()))).is_some();
        prop_assert!(known || !epp().available);
    }

    /// The firmware's range, the charger and the energy counter: a value that is no number is no answer.
    #[test]
    fn the_firmwares_files_are_read_or_count_as_missing(
        ranges in prop::array::uniform3((-5..120i64, -5..120i64)), bad in "[ -~]{0,8}", at in 0..3usize, energy in any::<(u64, u64)>(),
        online in "[ -~]{0,4}"
    ) {
        let root = Scratch::new();
        let env = env(&root);
        let (op, _stop) = op(&env, Name::Tdp, Kind::Work);
        let hw = Hw { io: &RealIo, op: &op, writes: &AtomicU64::default() };
        prop_assert!(hw.caps().unwrap().is_none() && hw.energy().is_none() && !hw.ac_online().unwrap());
        for (name, (low, high)) in PPT.iter().zip(ranges) {
            root.write(&format!("{WMI}/{name}/min_value"), &format!("{low}\n"));
            root.write(&format!("{WMI}/{name}/max_value"), &format!("{high}\n"));
            root.write(&format!("{WMI}/{name}/current_value"), &format!("{high}\n"));
        }
        let sane = ranges.iter().all(|(low, high)| *low >= 0 && low <= high && (5..=100).contains(high));
        let expected = ranges.map(|(low, high)| (low.max(5), high));
        let caps = hw.caps().unwrap();
        prop_assert_eq!(caps.map(|c| [c.spl, c.sppt, c.fppt]), sane.then_some(expected));
        prop_assert_eq!(hw.limits().unwrap(), ranges.map(|(_, high)| Some(high)));
        root.write(&format!("{WMI}/{}/max_value", PPT[at]), &bad);
        root.write(&format!("{WMI}/{}/current_value", PPT[at]), &bad);
        let number = bad.trim().parse::<i64>().ok();
        prop_assert!(number.is_some() || hw.caps().unwrap().is_none());
        prop_assert_eq!(hw.limits().unwrap()[at], number);

        // Windows has no such names
        if cfg!(unix) {
            let rapl = "sys/class/powercap/intel-rapl:0";
            root.write(&format!("{rapl}/name"), "package-0\n");
            root.write(&format!("{rapl}/energy_uj"), &format!("{}\n", energy.0));
            root.write(&format!("{rapl}/max_energy_range_uj"), &format!("{}\n", energy.1));
            prop_assert_eq!(hw.energy(), Some((energy.0, Some(energy.1))));
            root.write(&format!("{rapl}/max_energy_range_uj"), &format!("{bad}x"));
            prop_assert_eq!(hw.energy(), Some((energy.0, None)));
            root.write(&format!("{rapl}/energy_uj"), &format!("{bad}x"));
            prop_assert_eq!(hw.energy(), None);
        }

        root.write("sys/class/power_supply/ACAD/type", "Mains\n");
        root.write("sys/class/power_supply/ACAD/online", &online);
        prop_assert_eq!(hw.ac_online().unwrap(), online.trim() == "1");
    }

    /// The archive comes from the network: only the pinned binary is ever put in place, and nothing stays otherwise.
    #[test]
    fn a_damaged_archive_installs_nothing(name in "[a-z]{1,8}/ryzenadj", content in prop::collection::vec(any::<u8>(), 1..600), damage in damage()) {
        let root = Scratch::new();
        let env = env(&root);
        let (op, _stop) = op(&env, Name::Tdp, Kind::Work);
        let helper = Ryzenadj::new(Arc::new(RealIo), &env.root, &dk::fs::sha256(&content), Arc::default());
        root.write("var/lib/x", "");
        let Archive::Bytes(good) = archive_of(&name, &content) else {
            unreachable!("it makes bytes");
        };
        helper.prepare().unwrap();
        let left = || std::fs::read_dir(root.0.join(FOLDER)).unwrap().count();
        let installed = helper.install(&op, damage.of(&good).as_slice(), &Cancel::new());
        match installed {
            Ok(()) => prop_assert_eq!(std::fs::read(helper.path()).unwrap(), content.clone()),
            Err(_) => prop_assert_eq!(left(), 0),
        }
        helper.prepare().unwrap();
        prop_assert!(helper.install(&op, [&good[..], b"junk"].concat().as_slice(), &Cancel::new()).is_ok());
        prop_assert_eq!(std::fs::read(helper.path()).unwrap(), content);
        let other = Ryzenadj::new(Arc::new(RealIo), &env.root, &dk::fs::sha256(b"another"), Arc::default());
        other.prepare().unwrap();
        prop_assert!(other.install(&op, &good[..], &Cancel::new()).is_err());
        prop_assert_eq!(left(), 0);
    }
}
