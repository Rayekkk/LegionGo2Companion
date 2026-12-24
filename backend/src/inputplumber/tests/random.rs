// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What systemd, the bus, fwupd and the kernel answer, with random data.

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::*;
use crate::core::testing::Scratch;
use crate::core::testing::random::{cases, damage};

const TREE: &str = "/org/shadowblip/InputPlumber\n/org/shadowblip/InputPlumber/Manager\n";
const PATH: &str = "/org/shadowblip/InputPlumber/CompositeDevice";

proptest! {
    #![proptest_config(cases(128))]

    /// Only a running InputPlumber that the user left on and that lost its device is restarted.
    #[test]
    fn a_lost_controller_needs_every_answer(
        load in select(vec!["loaded", "not-found", ""]), active in select(vec!["active", "inactive", "failed"]),
        file in select(vec!["enabled", "static", "disabled", "masked", ""]), junk in "[ -<>-~]{0,20}",
        device in prop::option::of(0..20u32), order in any::<Index>(), damage in damage(),
        dead in any::<bool>()
    ) {
        let mut lines = [
            format!("LoadState={load}"), format!("ActiveState={active}"), format!("UnitFileState={file}"), junk
        ];
        lines.rotate_left(order.index(4));
        let answer = lines.join("\n");
        let device = device.map(|n| format!("  {PATH}{n}\n")).unwrap_or_default();
        let tree = format!("{TREE}{device}");
        let on = load == "loaded" && active == "active" && !USER_OFF.contains(&file);
        let expected = (on && (dead || device.is_empty())).then(|| Some(file.to_owned()).filter(|f| !f.is_empty()));
        prop_assert_eq!(parse_lost_controller(true, true, &answer, Some(&tree), dead), expected);
        for (controller, asked, tree) in [(false, true, Some(tree.as_str())), (true, false, Some(&tree)), (true, true, None)] {
            prop_assert_eq!(parse_lost_controller(controller, asked, &answer, tree, dead), None);
        }
        // a damaged answer never turns a switched-off service into a lost one
        let damaged = damage.text(&answer);
        if parse_lost_controller(true, true, &damaged, Some(TREE), dead).is_some() {
            prop_assert!(damaged.contains("LoadState=loaded") && damaged.contains("ActiveState=active"));
        }
    }

    #[test]
    fn fwupd_is_idle_only_when_it_says_so(status in any::<u32>(), small in 0..30u32, other in ".{0,12}") {
        for status in [status, small] {
            let busy = FWUPD_DEVICE_WORK.contains(&status.to_string().as_str());
            prop_assert_eq!(parse_fwupd_busy(Some(&format!("u {status}\n")), None), busy);
            assert!(parse_fwupd_busy(Some(&format!("s {status}")), None));
            assert!(parse_fwupd_busy(Some(&format!("u {status} 0")), Some("b false")));
        }
        let number = other.trim().strip_prefix('u').is_some_and(|rest| rest.trim().parse::<u64>().is_ok());
        prop_assert!(number || parse_fwupd_busy(Some(&other), None));
        prop_assert!(parse_fwupd_busy(None, Some(&other)));
    }

    #[test]
    fn names_are_matched_whole(
        a in 0..999u32, b in 0..999u32, kind in "[B-Eb-e]", instance in "[0-9A-F]{4}", other in ".{0,40}"
    ) {
        assert!(is_dbus_owner(&format!(":{a}.{b}")));
        assert!(is_composite_device_path(&format!("{PATH}{a}")));
        let pad = format!("0003:17EF:61E{kind}.{instance}");
        prop_assert!(is_controller_hid(&pad) && is_controller_hid(&pad.to_lowercase()));
        for wrong in [format!(":{a}"), format!(":{a}.{b}x"), format!("{PATH}{a}/x"), format!("{pad}:"), format!("x{pad}"), other] {
            prop_assert!(!is_dbus_owner(&wrong) && !is_composite_device_path(&wrong) && !is_controller_hid(&wrong));
        }
    }
}

proptest! {
    #![proptest_config(cases(48))]

    /// The name of a program may hold anything, also what looks like the rest of the line.
    #[test]
    fn a_process_is_read_past_any_name(
        name in "[ -~]{0,15}", state in select(vec!["R", "S", "D", "Z", "X"]), started in 0..=i64::MAX, damage in damage()
    ) {
        let root = Scratch::new();
        let rest = "1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0";
        let good = format!("42 ({name}) {state} {rest} {started} 0 0\n");
        root.write("proc/42/stat", &good);
        prop_assert_eq!(read_process(&root.root(), 42), Some((state.to_owned(), started)));
        prop_assert_eq!(read_process(&root.root(), 43), Some(("missing".to_owned(), 0)));
        root.write("proc/43/stat", &good);
        prop_assert_eq!(read_process(&root.root(), 43), None, "another process");
        std::fs::write(root.0.join("proc/42/stat"), damage.of(good.as_bytes())).unwrap();
        if let Some((state, started)) = read_process(&root.root(), 42) {
            prop_assert!(state.len() == 1 && started >= 0);
        }
    }
}
