// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Curves, saved settings, the watchdog's reports and the sensors, with random data.

use dk::{Value, json};
use proptest::prelude::*;
use proptest::sample::{Index, subsequence};

use crate::core::testing::random::{any_json, cases, with_other};
use crate::fan::policy::*;
use crate::fan::{READING_MAX_AGE_S, measured_readings};

/// Eight points that only rise, the last one at 100 °C and at this speed.
fn curve(last: std::ops::RangeInclusive<i64>) -> impl Strategy<Value = Curve> {
    let temperatures = subsequence(Vec::from_iter(0..100), 7);
    let speeds = prop::collection::vec(prop_oneof![Just(0), MIN_RPM..=MAX_RPM], 7);
    (temperatures, speeds, last).prop_map(|(mut temperatures, mut speeds, last)| {
        temperatures.push(100);
        speeds.iter_mut().for_each(|rpm| *rpm = last.min(*rpm));
        speeds.sort_unstable();
        speeds.push(last);
        std::array::from_fn(|i| [temperatures[i], speeds[i]])
    })
}

fn valid_curve() -> impl Strategy<Value = Curve> {
    curve(LAST_MIN_RPM..=MAX_RPM)
}

fn settings() -> impl Strategy<Value = Settings> {
    let presets = subsequence(PRESETS.map(str::to_owned).to_vec(), 0..=PRESETS.len());
    let presets = presets.prop_flat_map(|names| {
        let count = names.len();
        (Just(names), prop::collection::vec(valid_curve(), count))
    });
    (any::<[bool; 3]>(), 0..=i64::MAX, valid_curve(), presets).prop_map(
        |([enabled, percent, assign], revision, global, (names, curves))| Settings {
            enabled,
            revision,
            unit: if percent { "percent" } else { "rpm" }.into(),
            global,
            presets: names.into_iter().zip(curves).collect(),
            assign,
            stopped: if enabled { "" } else { "Fan stalled." }.into(),
        },
    )
}

fn temperature() -> impl Strategy<Value = f64> {
    prop_oneof![-50.0..200.0, Just(0.0), Just(10.0), Just(105.0)]
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn a_curve_is_read_as_it_is_and_never_slower_when_hotter(
        curve in valid_curve(), one in -50.0..200.0, two in -50.0..200.0
    ) {
        prop_assert_eq!(validate_curve(&json!(curve)).unwrap(), curve);
        let cool = target_for(&curve, f64::min(one, two));
        let hot = target_for(&curve, f64::max(one, two));
        prop_assert!(cool <= hot && valid_rpm(cool) && valid_rpm(hot));
        prop_assert_eq!(target_for(&curve, 100.0), MAX_RPM);
    }

    #[test]
    fn one_wrong_point_refuses_the_curve(
        curve in valid_curve(), at in 0..8usize, rpm in any::<i64>(), t in any::<i64>(), other in any_json()
    ) {
        let broken = |change: &dyn Fn(&mut Value)| {
            let mut broken = json!(curve);
            change(&mut broken);
            validate_curve(&broken).is_err()
        };
        prop_assert!(valid_rpm(rpm) || broken(&|curve| curve[at][1] = json!(rpm)));
        let possible = (0..=100).contains(&t) && (at < 7 || t == 100);
        prop_assert!(possible || broken(&|curve| curve[at][0] = json!(t)));
        prop_assert!(broken(&|curve| curve[at][1] = json!(2000.5)));
        let point = other.as_array().is_some_and(|point| point.len() == 2);
        prop_assert!(point || broken(&|curve| curve[at] = other.clone()), "no point of two numbers");
        prop_assert!(broken(&|curve| drop(curve.as_array_mut().unwrap().remove(at))));
    }

    #[test]
    fn settings_read_back_the_same(settings in settings()) {
        prop_assert_eq!(Settings::parse(&settings.to_json()).unwrap(), settings);
    }

    /// The end of a curve saved before 2.2.1 is raised to the floor, its other points stay.
    #[test]
    fn an_old_curve_keeps_its_shape(
        settings in settings(), old in curve(MIN_RPM..=LAST_MIN_RPM - 1)
    ) {
        let mut saved = settings.to_json();
        saved["global_curve"] = json!(old);
        let mut raised = old;
        raised[7][1] = LAST_MIN_RPM;
        prop_assert_eq!(Settings::parse(&saved).unwrap(), Settings { global: raised, ..settings });
    }

    #[test]
    fn settings_with_one_wrong_value_never_run_the_fan(
        settings in settings(), which in any::<Index>(), other in prop::option::of(any_json())
    ) {
        let (key, saved) = with_other(settings.to_json(), &which, other);
        if let Ok(read) = Settings::parse(&saved) {
            let left_out = saved.get(&key).is_none()
                && ["display_unit", "assign_tdp_presets"].contains(&key.as_str());
            // a reason is only text to show, and only while the fan is off
            let rest = |mut settings: Value| {
                settings.as_object_mut().unwrap().shift_remove("stopped");
                settings
            };
            let same = rest(read.to_json()) == rest(saved.clone());
            prop_assert!(left_out || same, "{}", saved);
        }
        let mut unknown = settings.to_json();
        unknown["presets"]["turbo"] = json!(BALANCED);
        prop_assert!(Settings::parse(&unknown).is_err());
    }

    #[test]
    fn anything_else_is_no_settings(saved in any_json()) {
        prop_assert!(Settings::parse(&saved).is_err());
        prop_assert!(validate_curve(&saved).is_err());
    }

    #[test]
    fn a_reading_is_shown_only_fresh_and_sane(
        cpu in temperature(), gpu in temperature(), rpm in prop_oneof![0..=10_000i64, any::<i64>()],
        age in -1.0..2.0 * READING_MAX_AGE_S, which in any::<Index>(),
        other in prop::option::of(any_json())
    ) {
        let now = 1000.0;
        let at = now - age;
        let sample = json!({"sampled_at": at, "rpm": rpm, "override": 0,
            "temperatures": {"k10temp": cpu, "amdgpu": gpu}});
        let read = |sample: &Value| measured_readings(sample.as_object().unwrap(), "guardian", now);
        let sane = [cpu, gpu].iter().all(|t| (10.0..=105.0).contains(t))
            && (0..=10_000).contains(&rpm)
            && (0.0..=READING_MAX_AGE_S).contains(&(now - at));
        let shown = read(&sample);
        prop_assert_eq!(shown["valid"].as_bool(), Some(sane));
        if sane {
            prop_assert_eq!(&shown["apu_temperature"], &json!(cpu.max(gpu)));
        }
        let (key, changed) = with_other(sample, &which, other);
        let shown = read(&changed);
        if shown["valid"] == true {
            prop_assert!((0..=10_000).contains(&changed["rpm"].as_i64().unwrap()));
            prop_assert!(key != "temperatures", "no random value has both sensors");
        }
    }
}

#[cfg(target_os = "linux")]
mod on_linux {
    use super::super::bench::Bench;
    use super::*;
    use crate::core::testing::env;
    use crate::core::testing::random::damage;
    use crate::fan::client::{accepted, recovered};
    use crate::fan::hw::{
        Sensors, ec_port_claims, last_session, remember_firmware, validated_firmware,
    };

    const FIRMWARE: &str = "var/lib/legiongo2companion-fan/fan_firmware.json";

    proptest! {
        #![proptest_config(cases(128))]

        #[test]
        fn only_a_confirmed_end_is_believed(
            kind in prop::sample::select(vec!["ready", "configured", "telemetry", "closed"]),
            [active, automatic] in any::<[bool; 2]>(), own in 0..3i64, reads in 0..5i64,
            which in any::<Index>(), other in prop::option::of(any_json()),
        ) {
            let packet = json!({"kind": kind, "session": "session-a", "active": active,
                "automatic": automatic, "error": "", "override": own, "automatic_reads": reads});
            let released = !active && (!automatic || own == 0 && reads == 3);
            let known = accepted("session-a", packet.clone());
            prop_assert_eq!(known.is_ok(), kind != "closed" || released);
            prop_assert!(accepted("session-b", packet.clone()).is_err());
            // what is believed is the packet itself, and it names its state
            let (_, changed) = with_other(packet, &which, other);
            if let Ok(known) = accepted("session-a", changed.clone()) {
                prop_assert_eq!(known["session"].as_str(), Some("session-a"));
                prop_assert!(known["active"].is_boolean() && known["automatic"].is_boolean());
                prop_assert!(known["error"].is_string());
                prop_assert_eq!(Value::Object(known), changed);
            }
        }

        #[test]
        fn a_receipt_with_one_wrong_value_proves_nothing(
            at in 0.0..20.0, which in any::<Index>(), other in prop::option::of(any_json()),
            packet in any_json()
        ) {
            let seen = json!({"session": "session-a", "error": "", "rpm": 1800});
            let receipt = json!({"session": "session-a", "monotonic": at, "automatic": true,
                "active": false, "state": {"override": 0, "automatic_reads": 3}});
            let read = |receipt: &Value| {
                let receipt = receipt.as_object().unwrap().clone();
                recovered(seen.as_object().unwrap(), receipt, 9.0, 11.0)
            };
            prop_assert_eq!(read(&receipt).is_some(), (9.0..=11.0).contains(&at));
            let (key, changed) = with_other(receipt.clone(), &which, other);
            if let Some(known) = read(&changed) {
                prop_assert!(known["active"] == false && known["automatic"] == true);
                prop_assert!(key == "monotonic" || changed == receipt);
            }
            prop_assert!(accepted("", packet).is_err());
        }

        #[test]
        fn a_driver_over_the_ports_of_the_ec_is_named(
            low in 0..0x100i64, size in 0..0x20i64, name in "[a-z][a-z0-9_ ]{0,10}[a-z]",
            junk in "[g-z :-]{0,20}"
        ) {
            let high = low + size;
            let table = format!(
                "{junk}\n  {low:04x}-{high:04x} : {name}\n0000-0cf7 : PCI Bus 0000:00\n"
            );
            let expected = Vec::from_iter((low <= 0x4F && high >= 0x4E).then_some(name));
            prop_assert_eq!(ec_port_claims(&table), expected);
        }
    }

    proptest! {
        #![proptest_config(cases(32))]

        /// A pair counts as tested only when it was: the self-test runs for every other.
        #[test]
        fn a_damaged_record_adds_no_firmware(
            pairs in prop::collection::btree_set(("[A-Z]{4}[0-9]{2}WW", "[1-9]\\.[0-9]{2}"), 1..4),
            bad in any_json(), at in any::<Index>(), damage in damage(),
        ) {
            let bench = Bench::new();
            let (root, diag) = (bench.root(), env(&bench.scratch).diag);
            let shipped = validated_firmware(&root);
            for pair in &pairs {
                remember_firmware(&root, &diag, pair);
            }
            let mut expected = shipped.clone();
            expected.extend(pairs);
            prop_assert_eq!(validated_firmware(&root), expected.clone());

            let file = bench.path(FIRMWARE);
            let good = std::fs::read(&file).unwrap();
            let mut record: Value = serde_json::from_slice(&good).unwrap();
            let list = record["validated"].as_array_mut().unwrap();
            let forged = bad.as_array().is_some_and(|pair| pair.len() == 2);
            list.insert(at.index(list.len() + 1), bad);
            std::fs::write(&file, record.to_string()).unwrap();
            prop_assert!(forged || validated_firmware(&root) == expected);

            let damaged = damage.of(&good);
            std::fs::write(&file, &damaged).unwrap();
            let whole: Value = serde_json::from_slice(&damaged).unwrap_or_default();
            for (bios, ec) in validated_firmware(&root).difference(&shipped) {
                let listed = whole["validated"].as_array().unwrap();
                prop_assert!(listed.contains(&json!([bios, ec])));
            }
        }

        #[test]
        fn a_receipt_is_an_object_or_none(receipt in any_json(), damage in damage()) {
            let bench = Bench::new();
            let file = bench.run("last.json");
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, receipt.to_string()).unwrap();
            let expected = receipt.as_object().cloned().unwrap_or_default();
            prop_assert_eq!(last_session(&bench.root()), expected);
            let cut = damage.of(br#"{"session": "session-a", "state": {"override": 0}}"#);
            std::fs::write(&file, &cut).unwrap();
            let whole: Value = serde_json::from_slice(&cut).unwrap_or_default();
            let whole = whole.as_object().cloned().unwrap_or_default();
            prop_assert_eq!(last_session(&bench.root()), whole);
        }

        #[test]
        fn a_sensor_gives_a_sane_temperature_or_an_error(
            cpu in prop_oneof![
                any::<i64>().prop_map(|n| n.to_string()),
                (0..120_000u32).prop_map(|n| n.to_string()),
                ".{0,12}",
            ]
        ) {
            let bench = Bench::new();
            bench.heat(45, 44);
            let mut sensors = Sensors::open(&bench.root()).unwrap();
            bench.scratch.write("sys/class/hwmon/hwmon0/temp1_input", &format!("{cpu}\n"));
            let sane = cpu.trim().parse::<i64>().ok();
            let sane = sane.filter(|n| (10_000..=105_000).contains(n));
            match sensors.read() {
                Ok(read) => {
                    prop_assert!(sane.is_some());
                    prop_assert_eq!(read.highest(), (sane.unwrap() as f64 / 1000.0).max(44.0));
                }
                Err(_) => prop_assert_eq!(sane, None),
            }
        }
    }
}
