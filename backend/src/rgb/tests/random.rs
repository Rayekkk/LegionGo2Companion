// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The rings' attributes, the saved state and the DSDT, with random data.

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::*;
use crate::core::testing::random::{any_json, cases, damage, with_other};
use crate::rgb::aml::{aml_fields, aml_region};

/// What the driver may have said: each channel and the brightness with its own maximum.
fn snapshot() -> impl Strategy<Value = RgbSnapshot> {
    let part = (0..=255i64, 1..=255i64).prop_map(|(value, max)| (value.min(max), max));
    let profile = prop::option::of(1..=3i64);
    let mode = select(vec!["dynamic", "custom"]);
    let names = (mode, select(RGB_EFFECTS.to_vec()));
    (
        profile,
        names,
        part.clone(),
        prop::collection::vec(part, 3),
        0..=100i64,
        any::<bool>(),
    )
        .prop_map(
            |(profile, (mode, effect), brightness, rgb, speed, enabled)| RgbSnapshot {
                profile,
                mode: mode.into(),
                effect: effect.into(),
                brightness: brightness.0,
                brightness_max: brightness.1,
                rgb: [rgb[0].0, rgb[1].0, rgb[2].0],
                rgb_max: [rgb[0].1, rgb[1].1, rgb[2].1],
                speed,
                enabled,
            },
        )
}

/// A state that can be saved; `pending` comes on top.
fn settled() -> impl Strategy<Value = RgbState> {
    let levels = (0..=359i64, 0..=100i64, 0..=100i64, 0..=100i64);
    let snapshots = prop::option::of(snapshot());
    let effect = select(RGB_EFFECTS.to_vec());
    (
        any::<[bool; 5]>(),
        effect,
        levels,
        snapshots,
        any::<Option<bool>>(),
    )
        .prop_map(
            |(flags, effect, (hue, saturation, brightness, speed), original_rgb, power)| RgbState {
                configured: flags[0],
                control_enabled: flags[1] && original_rgb.is_some(),
                rings_enabled: flags[2],
                effect: effect.into(),
                hue,
                saturation,
                brightness,
                speed,
                original_rgb,
                power_led_managed: flags[3] && power.is_some(),
                power_led_enabled: flags[4],
                power_led_original_enabled: power,
                pending: None,
            },
        )
}

fn state() -> impl Strategy<Value = RgbState> {
    let pending = (
        settled(),
        prop::option::of(snapshot()),
        any::<Option<bool>>(),
    );
    (settled(), prop::option::of(pending)).prop_map(|(state, pending)| {
        let pending = pending.filter(|(_, rgb, power)| rgb.is_some() || power.is_some());
        let pending = pending.map(|(previous, before_rgb, before_power)| PendingTx {
            previous: Box::new(previous),
            before_rgb,
            before_power,
        });
        RgbState { pending, ..state }
    })
}

/// A number a damaged file may hold, often at an edge of what is accepted.
fn number() -> impl Strategy<Value = i64> {
    let edges = vec![i64::MIN, -1, 0, 1, 255, 256, i64::MAX - 1, i64::MAX];
    prop_oneof![select(edges), 0..=255i64, any::<i64>()]
}

fn layout() -> impl Strategy<Value = PowerLedLayout> {
    select(vec![POWER_LED_GO2, POWER_LED_GOS, POWER_LED_GO1])
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn numbers_are_read_as_python_writes_them(
        number in -i64::MAX..=i64::MAX, at in any::<Index>(), other in ".{0,10}", low in -9..0i64, high in 0..9i64
    ) {
        let text = number.to_string();
        prop_assert_eq!(parse_py_int(&format!(" {text}\n")), Some(number));
        // an underscore between two digits is none of the number; anywhere else it spoils it
        let at = at.index(text.len() + 1);
        let between = text[..at].ends_with(|c: char| c.is_ascii_digit()) && at < text.len();
        let spaced = format!("{}_{}", &text[..at], &text[at..]);
        prop_assert_eq!(parse_py_int(&spaced), between.then_some(number), "{}", spaced);
        for text in [other.as_str(), &format!("{text}9999999999999999999"), &format!("{text}.5")] {
            let digits = text.trim().trim_start_matches(['+', '-']).replace('_', "");
            let readable = digits.parse::<i64>().is_ok();
            prop_assert!(readable || parse_py_int(text).is_none(), "{}", text);
        }
        prop_assert_eq!(bounded_int(Some(&json!(text)), 5, low, high), number.clamp(low, high));
        prop_assert_eq!(bounded_int(Some(&json!(other)), 5, i64::MIN, i64::MAX), parse_py_int(&other).unwrap_or(5));
    }

    #[test]
    fn a_colour_is_three_numbers(rgb in any::<[i32; 3]>(), more in any::<i32>(), bad in "[^0-9\\s]{1,3}", at in 0..3usize) {
        let [r, g, b] = rgb.map(i64::from);
        prop_assert_eq!(parse_triplet(&format!("{r} {g}\t{b}\n")).unwrap(), [r, g, b]);
        assert!(parse_triplet(&format!("{r} {g}")).is_err());
        assert!(parse_triplet(&format!("{r} {g} {b} {more}")).is_err());
        let mut words = rgb.map(|n| n.to_string());
        words[at] = bad;
        prop_assert!(parse_triplet(&words.join(" ")).is_err());
        prop_assert_eq!(normalise_attr("multi_intensity", &format!(" {r}  {g} {b}\n")).unwrap(), format!("{r} {g} {b}"));
        prop_assert_eq!(normalise_attr("speed", &format!("+{}\n", r.abs())).unwrap(), r.abs().to_string());
        prop_assert!(normalise_attr("speed", &words.join(" ")).is_err());
    }

    #[test]
    fn a_snapshot_and_its_state_read_back_the_same(snapshot in snapshot(), state in state()) {
        prop_assert_eq!(RgbSnapshot::sanitize(&snapshot.to_json()), Some(snapshot));
        prop_assert_eq!(RgbState::sanitize(&state.to_json(), true), state.clone());
        let settled = RgbState { pending: None, ..state.clone() };
        prop_assert_eq!(RgbState::sanitize(&state.to_json(), false), settled);
    }

    /// What the rings are given back to is whole or nothing.
    #[test]
    fn a_snapshot_with_one_wrong_value_is_dropped(
        snapshot in snapshot(), which in any::<Index>(), other in prop::option::of(any_json())
    ) {
        let (key, saved) = with_other(snapshot.to_json(), &which, other);
        match RgbSnapshot::sanitize(&saved) {
            None => prop_assert!(!saved[&key].is_null() || key != "profile"),
            Some(read) => {
                let channels = read.rgb.iter().zip(read.rgb_max);
                prop_assert!(channels.into_iter().all(|(value, max)| (0..=max).contains(value)));
                prop_assert!((0..=read.brightness_max).contains(&read.brightness));
                prop_assert!((0..=100).contains(&read.speed));
                prop_assert!(read.profile.is_none_or(|profile| (1..=3).contains(&profile)));
                // only the one value can differ
                let mut same = read.to_json();
                same[&key] = snapshot.to_json()[&key].clone();
                prop_assert_eq!(same, snapshot.to_json());
            }
        }
    }

    #[test]
    fn a_damaged_state_has_valid_levels_and_controls_nothing_it_cannot_give_back(
        state in state(), which in any::<Index>(), other in prop::option::of(any_json()), any in any_json()
    ) {
        let (key, saved) = with_other(state.to_json(), &which, other);
        for saved in [saved, any] {
            let read = RgbState::sanitize(&saved, true);
            prop_assert!((0..=359).contains(&read.hue));
            for level in [read.saturation, read.brightness, read.speed] {
                prop_assert!((0..=100).contains(&level));
            }
            prop_assert!(RGB_EFFECTS.contains(&read.effect.as_str()));
            prop_assert!(!read.control_enabled || read.original_rgb.is_some());
            prop_assert!(!read.power_led_managed || read.power_led_original_enabled.is_some());
            prop_assert_eq!(RgbState::sanitize(&read.to_json(), true), read, "{}", key);
        }
    }

    #[test]
    fn a_snapshot_scaled_to_another_driver_stays_inside_its_range(
        snapshot in snapshot(), maxima in prop::array::uniform3(1..=255i64), most in 1..=255i64
    ) {
        let scaled = snapshot.scaled(maxima, most);
        prop_assert_eq!(RgbSnapshot::sanitize(&scaled.to_json()), Some(scaled));
        prop_assert_eq!(snapshot.scaled(snapshot.rgb_max, snapshot.brightness_max), snapshot);
    }

    /// Four values with their maxima: three channels and the brightness.
    #[test]
    fn a_saved_snapshot_no_driver_can_give_is_dropped_and_the_settings_stay(
        state in settled(), snapshot in snapshot(),
        levels in prop::array::uniform4(prop_oneof![
            (number(), number()),
            number().prop_map(|n| (n, n)),
            (1..=255i64).prop_map(|n| (n, n)),
        ]),
        maxima in prop::array::uniform3(1..=255i64), most in 1..=255i64
    ) {
        let [r, g, b, light] = levels;
        let damaged = RgbSnapshot {
            rgb: [r.0, g.0, b.0],
            rgb_max: [r.1, g.1, b.1],
            brightness: light.0,
            brightness_max: light.1,
            ..snapshot
        };
        let possible = levels.iter().all(|(value, max)| (1..=255).contains(max) && (0..=*max).contains(value));
        let state = RgbState { original_rgb: Some(damaged.clone()), ..state };
        let read = RgbState::sanitize(&state.to_json(), true);
        prop_assert_eq!(&read.original_rgb, &possible.then_some(damaged));
        if let Some(original) = &read.original_rgb {
            let scaled = original.scaled(maxima, most);
            prop_assert_eq!(RgbSnapshot::sanitize(&scaled.to_json()), Some(scaled));
        }
        let control_enabled = state.control_enabled && possible;
        prop_assert_eq!(&read, &RgbState { control_enabled, original_rgb: read.original_rgb.clone(), ..state });
    }

    /// The light's address is written only where the table says the light is.
    #[test]
    fn a_dsdt_that_places_the_light_elsewhere_is_refused(
        layout in layout(), base in any::<u32>(), offset in 0..0x60u64, bit in 0..8u8, field in "[A-Z_]{4}"
    ) {
        prop_assert!(power_led_layout_ok(&make_dsdt(layout), layout));
        let field = field.as_bytes().try_into().unwrap();
        for other in [
            PowerLedLayout { base: base.into(), ..layout },
            PowerLedLayout { offset, bit, ..layout },
            PowerLedLayout { field, ..layout },
        ] {
            prop_assert_eq!(power_led_layout_ok(&make_dsdt(other), layout), other == layout);
        }
    }

    #[test]
    fn a_cut_dsdt_is_refused_and_a_damaged_one_still_names_the_light(
        layout in layout(), damage in damage(), junk in prop::collection::vec(any::<u8>(), 0..80)
    ) {
        let good = make_dsdt(layout);
        let data = damage.of(&good);
        let holds = |what: &[u8]| data.windows(what.len()).any(|bytes| bytes == what);
        if power_led_layout_ok(&data, layout) {
            prop_assert_eq!(data.len(), good.len());
            prop_assert!(holds(&(layout.base as u32).to_le_bytes()) && holds(&layout.field));
        }
        // anything after the opcodes of a region and a field
        let mut table = vec![];
        for opcode in [0x80, 0x81] {
            table.extend([0x5B, opcode]);
            table.extend(layout.region);
            table.extend(&junk);
        }
        prop_assert!(aml_region(&table, &layout.region).is_none_or(|_| !junk.is_empty()));
        for (_, bit, width) in aml_fields(&table, &layout.region).unwrap_or_default() {
            prop_assert!(bit.checked_add(width).is_some());
        }
        prop_assert!(!power_led_layout_ok(&table, layout));
    }
}
