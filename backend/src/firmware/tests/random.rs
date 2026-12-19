// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Lenovo's catalog and images, fwupd's list and the console's batteries, with random data.

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::*;
use crate::core::testing::random::{any_json, cases, damage, with_other};
use crate::firmware::image::check_structure;

fn part() -> impl Strategy<Value = Part> {
    select(Part::ALL.to_vec())
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn a_version_is_a_day_and_a_revision(
        (year, month, day) in (0..100i64, 0..14i64, 0..33i64), revision in 0..9usize, other in ".{0,14}", damage in damage()
    ) {
        let text = format!("v{year:02}.{month:02}.{day:02}.{revision:02}");
        let long = [31, 28 + i64::from(year % 4 == 0), 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let real = (1..=12).contains(&month) && (1..=long[(month - 1).clamp(0, 11) as usize]).contains(&day);
        let letter = ["0", "A", "B", "C", "D", "E", "F"].get(revision);
        let expected = letter.filter(|_| real).map(|r| format!("{year:02}{month:02}{day:02}{r}"));
        let read = feed::raw_version(&json!(text)).ok();
        prop_assert_eq!(&read, &expected);
        if let Some(version) = read {
            // as fwupd counts it: the same digits
            prop_assert_eq!(format!("{:07X}", version_number(&version).unwrap()), version);
        }
        for text in [other, damage.text(&text)] {
            if let Ok(version) = feed::raw_version(&json!(text)) {
                prop_assert!(text.len() == 12 && version_number(&version).is_ok());
            }
            prop_assert!(version_number(&text).is_err() || text.len() == 7);
        }
    }

    #[test]
    fn only_a_plain_name_on_lenovos_host_is_downloaded(name in "[A-Za-z0-9_-]{1,128}", bad in "[^A-Za-z0-9_-]", at in any::<Index>()) {
        let files = "https://s3.service.lenovo.com/legion/cms/package/";
        assert!(feed::valid_image_url(&format!("{files}{name}.bin")));
        let mut spoiled = name.clone();
        spoiled.insert_str(at.index(name.len() + 1), &bad);
        for wrong in [
            format!("{files}{spoiled}.bin"), format!("{files}{name}"), format!("{files}.bin"), format!("{files}{name:x<129}.bin"),
            format!("http{}{name}.bin", &files[5..]), format!("https://{name}/{files}{name}.bin"),
        ] {
            prop_assert!(!feed::valid_image_url(&wrong), "{}", wrong);
        }
    }

    /// One other value of the answer refuses it, unless nothing reads that value.
    #[test]
    fn an_offer_with_one_wrong_value_is_refused(
        part in part(), which in any::<Index>(), other in prop::option::of(any_json()), any in any_json()
    ) {
        let good = offer(part, "v26.03.10.01");
        let found = feed::candidate(&good, part).unwrap().unwrap();
        let (key, entry) = with_other(good["data"][0].clone(), &which, other);
        let read = feed::candidate(&json!({"code": 200, "data": [entry]}), part);
        let unread = key == "versionName" || entry.get(&key) == good["data"][0].get(&key);
        prop_assert_eq!(read.is_ok(), unread, "{}", key);
        prop_assert!(read.is_err() || read.unwrap() == Some(found));
        for wrong in Part::ALL.into_iter().filter(|other| *other != part) {
            prop_assert!(feed::candidate(&good, wrong).is_err());
        }
        prop_assert!(feed::candidate(&any, part).is_err());
        assert!(feed::candidate(&json!({"code": 200, "data": any}), part).is_err());
    }

    #[test]
    fn the_region_comes_only_from_the_reviewed_service(
        area in "[A-Z]{2}", bad in "[a-z0-9/&]{1,3}", more in prop::collection::vec(any_json(), 0..4), at in any::<Index>(),
        any in any_json()
    ) {
        let model = "Legion Go 8ASP2";
        let mut body = bootstrap();
        body["data"]["areaCode"] = json!(area);
        // other machines, also broken ones, around ours
        let machines = body["data"]["extend"]["MachineAdaption"].as_array_mut().unwrap();
        for machine in more {
            machines.insert(at.index(machines.len() + 1), machine);
        }
        prop_assert_eq!(feed::region(&body, model).unwrap(), area);
        for (key, value) in [("areaCode", json!(bad)), ("extend", any.clone()), ("gameDomain", any.clone())] {
            let mut body = body.clone();
            body["data"][key] = value;
            prop_assert!(feed::region(&body, model).is_err(), "{}", key);
        }
        prop_assert!(feed::region(&any, model).is_err());
    }

    /// fwupd lists other devices too; a change of one of ours is noticed.
    #[test]
    fn the_controllers_are_found_among_other_devices(
        more in prop::collection::vec(any_json(), 0..4), turn in any::<Index>(), which in any::<Index>(),
        other in prop::option::of(any_json()), damage in damage()
    ) {
        let mut answer = listing(&strings(OLD));
        let rows = answer["Devices"].as_array_mut().unwrap();
        rows.extend(more);
        let turn = turn.index(rows.len());
        rows.rotate_left(turn);
        let text = answer.to_string();
        let found = hw::listed(text.as_bytes()).unwrap();
        prop_assert_eq!(found.each_ref().map(|d| d.id.as_str()), IDS);
        prop_assert_eq!(found.each_ref().map(|d| d.version.as_str()), OLD);
        for found in hw::listed(&damage.of(text.as_bytes())).into_iter().flatten() {
            prop_assert_eq!(found.id.len(), 40);
        }
        let rows = answer["Devices"].as_array_mut().unwrap();
        let ours = rows.iter().position(|row| row["DeviceId"] == IDS[0]).unwrap();
        let (key, row) = with_other(rows[ours].clone(), &which, other);
        let text_there = key == "Version" && row[&key].is_string();
        rows[ours] = row;
        prop_assert_eq!(hw::listed(answer.to_string().as_bytes()).is_ok(), text_there, "{}", key);
    }

    #[test]
    fn scrambling_twice_changes_nothing(data in prop::collection::vec(any::<u8>(), 0..300)) {
        prop_assert_eq!(descramble(&descramble(&data)), data);
    }

    /// The directory and the payloads have checksums: no single byte of them can change, only the space between.
    #[test]
    fn one_changed_byte_of_an_image_is_noticed(part in part(), fill in any::<u8>(), at in 0..288usize, by in 1..=255u8, cut in 196..288usize) {
        let good = body(part, fill, |_| {});
        prop_assert!(check_structure(&good).is_ok());
        let mut changed = good.clone();
        changed[at] ^= by;
        prop_assert!(check_structure(&changed).is_err());
        prop_assert!(check_structure(&good[..cut]).is_err());
    }

    /// Sizes and addresses at the ends of their type are refused, not added up past them.
    #[test]
    fn a_directory_that_points_outside_the_image_is_refused(
        at in 1..3usize, address in any::<u32>(), size in any::<u32>(), near in 0..400u32
    ) {
        for (address, size) in [(address, size), (near, size), (address, near), (u32::MAX, u32::MAX), (192, 0)] {
            let image = body(Part::Left, 1, |plain| {
                plain[at * 32 + 4..][..4].copy_from_slice(&address.to_le_bytes());
                plain[at * 32 + 8..][..4].copy_from_slice(&size.to_le_bytes());
                seal(plain);
            });
            let right = [(192, 64), (256, 32)][at - 1] == (address, size);
            prop_assert_eq!(check_structure(&image).is_ok(), right);
        }
    }

    #[test]
    fn the_pads_need_thirty_percent_each(left in any_json(), right in -5..120i64, place in "[a-z]{0,9}", any in any_json()) {
        let both = [Part::Left, Part::Right];
        let enough = left.as_i64().is_some_and(|level| level >= 30);
        let levels = pads(left, json!(right), "attached", "attached");
        prop_assert_eq!(hw::pad_power(&levels, &both, false).is_ok(), enough && right >= 30);
        prop_assert_eq!(hw::pad_power(&levels, &both[1..], false).is_ok(), right >= 30);
        let levels = pads(json!(100), json!(100), &place, "attached");
        prop_assert_eq!(hw::pad_power(&levels, &[], true).is_ok(), place == "attached");
        prop_assert!(hw::pad_power(&any, &[], false).is_err());
    }
}

proptest! {
    #![proptest_config(cases(32))]

    /// Nothing but the file Lenovo signed is ever accepted.
    #[test]
    fn a_damaged_image_is_refused(
        part in part(), damage in damage(), other in prop::collection::vec(any::<u8>(), 0..900), version in "[0-9A-F]{7}"
    ) {
        let good = &files()[part as usize];
        let check = |bytes: Vec<u8>| validate(&trust(), part, NEW[part as usize], bytes).is_ok();
        let damaged = damage.of(good);
        let same = damaged == *good;
        prop_assert_eq!(check(damaged), same);
        prop_assert!(!check([&good[..], &other[..1.min(other.len())], b"x"].concat()));
        prop_assert!(!check(other));
        // a known image under another version is a wrong label
        let labelled = validate(&trust(), part, &version, good.clone());
        prop_assert_eq!(labelled.is_ok(), version == NEW[part as usize]);
    }

    #[test]
    fn power_is_enough_only_with_readable_batteries(level in -5..130i64, online in "[01x]{0,2}", bad in "[ -~]{0,4}", pad in 0..=100u8) {
        let root = Scratch::new();
        let enough = || hw::console_power(&root.root()).is_ok();
        let folder = "sys/class/power_supply";
        for (path, value) in [("BAT0/type", "Battery"), ("pad/type", "Battery"), ("pad/scope", "Device")] {
            root.write(&format!("{folder}/{path}"), &format!("{value}\n"));
        }
        root.write(&format!("{folder}/pad/capacity"), &pad.to_string());
        root.write(&format!("{folder}/BAT0/capacity"), &format!("{level}\n"));
        prop_assert_eq!(enough(), (30..=100).contains(&level));
        root.write(&format!("{folder}/ACAD/type"), "Mains\n");
        root.write(&format!("{folder}/ACAD/online"), &format!("{online}\n"));
        prop_assert_eq!(enough(), (30..=100).contains(&level) || online == "1");
        root.write(&format!("{folder}/BAT0/capacity"), &bad);
        let level = bad.trim().parse::<i64>();
        prop_assert_eq!(enough(), level.is_ok_and(|level| online == "1" || (30..=100).contains(&level)));
    }
}
