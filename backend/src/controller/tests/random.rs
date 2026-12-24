// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The journal, the pads' packets and what InputPlumber and the kernel say of them, with random data.

use proptest::prelude::*;
use proptest::sample::{Index, select, subsequence};

use super::*;
use crate::controller::Ownership;
use crate::controller::hw::parse_hid_id;
use crate::controller::packets::{ImuPair, SOURCES};
use crate::core::testing::random::{any_json, cases, with_other};

fn pair() -> impl Strategy<Value = ImuPair> {
    any::<(bool, bool)>().prop_map(|(left, right)| ImuPair { left, right })
}

fn ownership() -> impl Strategy<Value = Ownership> {
    let keys = || {
        let keys = IMU_KEYS.map(str::to_owned).to_vec();
        subsequence(keys, 0..=IMU_KEYS.len())
    };
    let sides = subsequence(SIDES.to_vec(), 0..=2);
    let pairs = (pair(), pair(), pair());
    let filters = (keys(), keys(), keys());
    (".{1,30}", filters, any::<bool>(), pairs, sides).prop_map(
        |(identity, (baseline, applied, previous), pending, imu, unread)| Ownership {
            identity,
            baseline,
            applied,
            previous,
            pending,
            imu_baseline: imu.0,
            imu_applied: imu.1,
            imu_previous: imu.2,
            unread,
        },
    )
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn the_journal_reads_back_the_same(
        owner in prop::option::of(ownership()), source in select(SOURCES.to_vec())
    ) {
        let state = ControllerState { gyro_source: source.into(), ownership: owner };
        let read = ControllerState::parse(&state.to_json());
        prop_assert_eq!(&read.ownership, &state.ownership);
        let expected = if state.ownership.is_some() { source } else { "system" };
        prop_assert_eq!(read.gyro_source, expected);
    }

    #[test]
    fn filters_in_any_order_and_twice_are_the_same_filters(
        owner in ownership(), shift in any::<Index>()
    ) {
        let mut saved = owner.to_json();
        let keys = saved["baseline"].as_array_mut().unwrap();
        if !keys.is_empty() {
            let shift = shift.index(keys.len());
            keys.rotate_left(shift);
            keys.push(keys[0].clone());
        }
        prop_assert_eq!(Ownership::parse(&saved), Some(owner));
    }

    /// What the hardware is given back to comes only from a whole journal.
    #[test]
    fn a_journal_with_one_wrong_value_is_refused(
        owner in ownership(), which in any::<Index>(), other in prop::option::of(any_json())
    ) {
        let (key, saved) = with_other(owner.to_json(), &which, other);
        match Ownership::parse(&saved) {
            None => prop_assert!(key != "imu_unread"),
            Some(read) if key == "imu_unread" => {
                prop_assert_eq!(Ownership { unread: owner.unread.clone(), ..read }, owner);
            }
            Some(read) => prop_assert_eq!(&read.to_json()[&key], &saved[&key]),
        }
        let state = ControllerState::parse(&json!({"gyro_source": "left", "ownership": saved}));
        prop_assert_eq!(state.gyro_source == "left", state.ownership.is_some());
    }

    #[test]
    fn an_interrupted_release_goes_on_from_the_owner_it_came_from(
        owner in ownership(), from in ownership(), same in any::<bool>(), nested in any::<bool>()
    ) {
        let mut resumed = from.to_json();
        if same {
            resumed["identity"] = json!(owner.identity);
        }
        let expected = Ownership::parse_one(resumed.as_object().unwrap());
        let expected = expected.filter(|from| !nested && from.identity == owner.identity);
        if nested {
            resumed["release_pending"] = json!(true);
        }
        let mut saved = owner.to_json();
        saved["release_pending"] = json!(true);
        prop_assert_eq!(Ownership::parse(&saved), None, "from nobody");
        saved["resume_owner"] = resumed;
        prop_assert_eq!(Ownership::parse(&saved), expected);
    }

    #[test]
    fn anything_else_leaves_the_system_source(saved in any_json()) {
        prop_assert_eq!(ControllerState::parse(&saved), ControllerState::system(None));
        prop_assert_eq!(Ownership::parse(&saved), None);
    }

    #[test]
    fn a_physical_report_gives_its_own_bytes(
        mut packet in prop::collection::vec(any::<u8>(), 64),
        short in any::<bool>(), small in any::<bool>()
    ) {
        packet.truncate(if short { 60 } else { 64 });
        packet[..3].copy_from_slice(&[0x04, 0x3c, 0x74]);
        if small {
            (packet[26], packet[28]) = (packet[26] % 4, packet[28] % 4);
        }
        let bit = |byte: usize, bit: u8| packet[byte] >> bit & 1 == 1;
        let pressed = bit(20, 4) || bit(20, 3) || bit(21, 6) || bit(21, 5);
        prop_assert_eq!(mapped_button_pressed(&packet), Some(pressed));
        let read = parse_physical_report(&packet).unwrap();
        let be = |at: usize| i16::from_be_bytes([packet[at], packet[at + 1]]);
        prop_assert_eq!(&read["gyro_left"], &json!({"x": be(41), "y": be(43), "z": be(45)}));
        prop_assert_eq!(&read["accel_right"], &json!({"x": be(50), "y": be(48), "z": be(52)}));
        for (side, at) in [("battery_left", 5), ("battery_right", 7)] {
            let level = (packet[at] <= 100).then_some(packet[at]);
            prop_assert_eq!(&read[side], &json!(level));
        }
        let (x, y) = (be(26) as u16, be(28) as u16);
        let pad = &read["touchpad"];
        prop_assert_eq!(pad.is_null(), x > 1024 || y > 1024);
        if !pad.is_null() {
            prop_assert_eq!(&pad["raw_x"], &json!(x));
            prop_assert_eq!(pad["x"].is_null(), x == 0 || y == 0);
            for axis in ["x", "y"] {
                prop_assert!(pad[axis].as_f64().is_none_or(|at| (0.0..=1.0).contains(&at)));
            }
        }
    }

    #[test]
    fn a_virtual_report_gives_its_own_bytes(mut packet in prop::collection::vec(any::<u8>(), 64)) {
        packet[..4].copy_from_slice(&[0x01, 0x00, 0x09, 0x40]);
        let read = parse_virtual_report(&packet).unwrap();
        let le = |at: usize| i16::from_le_bytes([packet[at], packet[at + 1]]);
        prop_assert_eq!(&read["gyro"], &json!({"x": le(30), "y": le(32), "z": le(34)}));
        prop_assert_eq!(&read["accel"], &json!({"x": le(24), "y": le(26), "z": le(28)}));
        let touching = packet[10] & 0x10 != 0;
        for axis in ["x", "y"] {
            let at = read["touchpad"][axis].as_f64();
            prop_assert_eq!(at.is_some(), touching);
            prop_assert!(at.is_none_or(|at| (0.0..=1.0).contains(&at)));
        }
    }

    #[test]
    fn only_a_whole_report_of_the_right_kind_is_read(
        mut packet in prop::collection::vec(any::<u8>(), 70),
        length in prop_oneof![Just(60), Just(64), 0..=70usize], head in 0..3usize
    ) {
        packet.truncate(length);
        let heads = [&[0x04, 0x3c, 0x74][..], &[0x01, 0x00, 0x09, 0x40], &[]];
        for (byte, good) in packet.iter_mut().zip(heads[head]) {
            *byte = *good;
        }
        let physical = matches!(packet.len(), 60 | 64) && packet.starts_with(heads[0]);
        let of_steam = packet.len() == 64 && packet.starts_with(heads[1]);
        prop_assert_eq!(parse_physical_report(&packet).is_some(), physical);
        prop_assert_eq!(mapped_button_pressed(&packet).is_some(), physical);
        prop_assert_eq!(parse_virtual_report(&packet).is_some(), of_steam);
    }

    #[test]
    fn filters_are_sorted_and_one_bad_entry_refuses_them_all(
        sources in prop::collection::btree_map(
            "[A-Za-z0-9/]{1,12}", prop::collection::vec("[A-Za-z:]{1,12}", 0..6), 1..5
        ),
        at in any::<Index>(),
        bad in select(vec![json!(""), json!("a\0b"), json!("x".repeat(257)), json!(1), Value::Null]),
    ) {
        let read = filter_map(&json!(sources)).unwrap();
        prop_assert!(read.keys().eq(sources.keys()));
        for (source, keys) in &sources {
            let mut sorted = keys.clone();
            sorted.sort();
            sorted.dedup();
            prop_assert_eq!(&read[source], &sorted);
            prop_assert!(imu_values(&read, source).iter().all(|key| keys.contains(key)));
        }
        let mut broken = json!(sources);
        let source = at.get(&Vec::from_iter(sources.keys())).to_owned();
        broken[source.as_str()].as_array_mut().unwrap().push(bad);
        prop_assert!(filter_map(&broken).is_err());
    }

    #[test]
    fn any_answer_of_inputplumber_is_judged(answer in any_json()) {
        let good = |key: &Value| key.as_str().is_some_and(|key| !key.is_empty() && !key.contains('\0'));
        let whole = answer.as_object().is_some_and(|all| all.iter().all(|(source, keys)| {
            !source.contains('\0') && keys.as_array().is_some_and(|keys| keys.iter().all(good))
        }));
        prop_assert_eq!(filter_map(&answer).is_ok(), whole);
    }

    #[test]
    fn a_hid_id_is_usb_with_both_numbers(
        vendor in any::<u16>(), product in any::<u16>(), other in ".{0,24}"
    ) {
        let id = format!("0003:{vendor:08X}:{product:08X}");
        prop_assert_eq!(parse_hid_id(&id), Some((vendor, product)));
        for wrong in [
            format!("0005:{vendor:08X}:{product:08X}"), // Bluetooth
            format!("0003:{vendor:04X}:{product:04X}"),
            format!("0003:0001{vendor:04X}:{product:08X}"),
            format!("{id}:1"),
            id[..id.len() - 1].to_owned(),
        ] {
            prop_assert_eq!(parse_hid_id(&wrong), None, "{}", wrong);
        }
        prop_assert!(parse_hid_id(&other).is_none() || other.starts_with("0003:"));
    }
}

#[test]
fn the_filters_have_their_limits() {
    let sources = |count: usize| Value::from_iter((0..count).map(|n| (n.to_string(), json!([]))));
    let entries = |count: usize| json!({"pad": vec!["Gyroscope:Left"; count]});
    let name = |length: usize| Value::from_iter([("x".repeat(length), json!([]))]);
    let key = |length: usize| json!({"pad": ["x".repeat(length)]});
    for (largest, larger) in [
        (sources(128), sources(129)),
        (entries(2048), entries(2049)),
        (name(512), name(513)),
        (key(256), key(257)),
    ] {
        assert!(filter_map(&largest).is_ok());
        assert!(filter_map(&larger).is_err());
    }
}
