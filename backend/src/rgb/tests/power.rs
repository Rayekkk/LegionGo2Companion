// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The power-button light: what its ACPI table must say, and that nothing is touched until it does.

use super::*;
use crate::rgb::aml::{aml_integer, aml_pkglen, read_dsdt_path};

const BYTE: u8 = 0x0A;
const WORD: u8 = 0x0B;
const DWORD: u8 = 0x0C;
const QWORD: u8 = 0x0E;

/// A table with the Go 2's region, its base and length as given, and these elements in the region's Field.
fn table(base: &[u8], length: &[u8], elements: &[u8]) -> Vec<u8> {
    let mut body = [&[0x5B, 0x80], b"ERAM".as_slice(), &[0x00], base, length].concat();
    body.extend([0x5B, 0x81, (1 + 4 + 1 + elements.len()) as u8]);
    body.extend(b"ERAM\x01");
    body.extend(elements);
    let total = (36 + body.len()) as u32;
    [b"DSDT", total.to_le_bytes().as_slice(), &[0; 28], &body].concat()
}

#[test]
fn the_light_is_found_however_the_bios_compiler_wrote_its_table() {
    let base = POWER_LED_GO2.base;
    let dword = [&[DWORD], (base as u32).to_le_bytes().as_slice()].concat();
    let qword = [&[QWORD], base.to_le_bytes().as_slice()].concat();
    let byte = [BYTE, 0xFF].to_vec();
    let word = [WORD, 0x00, 0x01].to_vec();
    // 0x86 bits are skipped (a length of two bytes, or of three), then the light is one bit.
    let plain = b"\x00\x46\x08LPBL\x01".as_slice();
    let long = b"\x00\x86\x08\x00LPBL\x01".as_slice();
    // AccessField and ExtendedAccessField take no bits of the region.
    let access = b"\x01\x00\x00\x00\x46\x08\x01\x01\x02\x03\x00\x00\x00LPBL\x01".as_slice();
    for base in [&dword, &qword] {
        for length in [&byte, &word] {
            for elements in [plain, long, access] {
                let table = table(base, length, elements);
                assert!(power_led_layout_ok(&table, POWER_LED_GO2), "{table:02X?}");
            }
        }
    }
    for elements in [
        b"\x00\x47\x08LPBL\x01".as_slice(),
        b"\x00\x86\x08\x01LPBL\x01",
        b"\x01\x00\x00\x00\x47\x08\x03\x00\x00\x00LPBL\x01",
    ] {
        let table = table(&dword, &byte, elements);
        assert!(!power_led_layout_ok(&table, POWER_LED_GO2), "{table:02X?}");
    }
}

#[test]
fn every_aml_number_is_read_with_its_size() {
    for (bytes, value, size) in [
        (&[0x00][..], 0, 1),
        (&[0x01], 1, 1),
        (&[BYTE, 0xFF], 0xFF, 2),
        (&[WORD, 0x34, 0x12], 0x1234, 3),
        (&[DWORD, 4, 3, 2, 1], 0x0102_0304, 5),
        (&[QWORD, 8, 7, 6, 5, 4, 3, 2, 1], 0x0102_0304_0506_0708, 9),
    ] {
        let within = [&[0xFF], bytes, &[0xFF]].concat();
        assert_eq!(aml_integer(&within, 1), Some((value, size)), "{bytes:02X?}");
        if size > 1 {
            assert_eq!(aml_integer(&within[..size], 1), None, "{bytes:02X?} cut");
        }
    }
    assert_eq!(aml_integer(&[0xFF], 0), None);
    for (bytes, value, size) in [
        (&[0x3F][..], 0x3F, 1),
        (&[0x46, 0x08], 0x86, 2),
        (&[0x8C, 0x34, 0x12], 0x1234C, 3),
        (&[0xCC, 0x56, 0x34, 0x12], 0x123_456C, 4),
    ] {
        let within = [&[0x11], bytes].concat();
        assert_eq!(aml_pkglen(&within, 1), Some((value, size)), "{bytes:02X?}");
        assert_eq!(aml_pkglen(&within[..size], 1), None, "{bytes:02X?} cut");
    }
}

#[test]
fn the_whole_table_is_read_and_one_over_the_limit_is_refused() {
    let scratch = Scratch::go2();
    let good = make_dsdt(POWER_LED_GO2);
    scratch.write("sys/firmware/acpi/tables/DSDT", "");
    let path = scratch.0.join("sys/firmware/acpi/tables/DSDT");
    std::fs::write(&path, &good).unwrap();
    assert_eq!(RealHw.read_dsdt(&scratch.root()).unwrap(), good);
    let cut = read_dsdt_path(&path, good.len() - 2).unwrap();
    assert_eq!(cut, good[..good.len() - 1]);
    assert!(!power_led_layout_ok(&cut, POWER_LED_GO2));
}

#[cfg(unix)]
#[test]
fn a_table_behind_a_link_is_not_read() {
    let scratch = Scratch::go2();
    scratch.write("DSDT", "DSDT");
    let (table, link) = (scratch.0.join("DSDT"), scratch.0.join("link"));
    std::os::unix::fs::symlink(&table, &link).unwrap();
    assert_eq!(read_dsdt_path(&table, 100).unwrap(), b"DSDT");
    let refused = read_dsdt_path(&link, 100).unwrap_err();
    assert_eq!(refused.errno(), Some(nix::errno::Errno::ELOOP as i32));
}

#[test]
fn an_unproven_light_is_neither_read_nor_written() {
    const OTHER: &str =
        "Power-button light is unavailable: this BIOS uses a different ACPI layout for it.";
    const UNREAD: &str = "The BIOS ACPI table could not be read.";
    const NO_ACCESS: &str = "The verified power-button interface is unavailable.";
    let moved = |offset, bit| {
        make_dsdt(PowerLedLayout {
            offset,
            bit,
            ..POWER_LED_GO2
        })
    };
    run(async {
        for (dsdt, dev_mem_ok, reason) in [
            (Some(make_dsdt(POWER_LED_GOS)), true, OTHER),
            (Some(make_dsdt(POWER_LED_GO1)), true, OTHER),
            (Some(moved(0x10, 5)), true, OTHER),
            (Some(moved(0x11, 6)), true, OTHER),
            (Some(vec![]), true, OTHER),
            (None, true, UNREAD),
            (Some(make_dsdt(POWER_LED_GO2)), false, NO_ACCESS),
        ] {
            let rig = Rig::go2();
            // It was managed before a BIOS update.
            let answer = rig.call("rgb_set_power_led", vec![json!(false)]).await;
            assert_eq!(answer["ok"], true, "{answer}");
            let memory = {
                let mut hw = rig.hw.lock().unwrap();
                (hw.dsdt, hw.dev_mem_ok) = (dsdt, dev_mem_ok);
                (hw.power_reads, hw.power_write_calls) = (0, 0);
                hw.mmio_bytes.clone()
            };
            let rig = Rig {
                module: Rgb::with_hw(rig.module.hw.clone()),
                ..rig
            };
            rig.module.start(rig.op(Kind::Start).0).await.unwrap();
            for enabled in [true, false] {
                let answer = rig.call("rgb_set_power_led", vec![json!(enabled)]).await;
                assert_eq!(
                    (&answer["ok"], &answer["error"]),
                    (&json!(false), &json!(reason))
                );
            }
            let status = rig.call("rgb_get_status", vec![]).await;
            let light = &status["power_led"];
            assert_eq!(light["supported"], false, "{light}");
            assert_eq!(light["current"], json!(null), "{light}");
            assert_eq!(light["reason"], reason);
            assert_eq!(status["error"], reason);
            assert_eq!(
                rig.call("rgb_restore_original", vec![]).await["ok"],
                json!(false)
            );
            rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
            let hw = rig.hw.lock().unwrap();
            assert_eq!((hw.power_reads, hw.power_write_calls), (0, 0), "{reason}");
            assert_eq!(hw.mmio_bytes, memory, "{reason}");
        }
    });
}

#[test]
fn a_table_that_failed_is_not_read_again_for_five_seconds() {
    run(async {
        let rig = Rig::go2();
        rig.hw.lock().unwrap().dsdt = None;
        for (seconds, supported) in [(0, false), (4, false), (1, true)] {
            rig.env.clock.advance(Duration::from_secs(seconds));
            let status = rig.call("rgb_get_status", vec![]).await;
            assert_eq!(status["power_led"]["supported"], supported, "{seconds}");
            rig.hw.lock().unwrap().dsdt = Some(make_dsdt(POWER_LED_GO2));
        }
    });
}

#[test]
fn a_light_that_was_off_is_shown_so_and_given_back_off() {
    run(async {
        let rig = Rig::go2();
        let byte = || rig.hw.lock().unwrap().mmio_bytes[&POWER_LED_GO2.address()];
        let lit = byte();
        let off = lit | POWER_LED_GO2.mask();
        let set = |byte| {
            let mut hw = rig.hw.lock().unwrap();
            hw.mmio_bytes.insert(POWER_LED_GO2.address(), byte);
        };
        let light = async || rig.call("rgb_get_status", vec![]).await["power_led"].take();
        assert_eq!(light().await["current"], true);
        set(off);
        assert_eq!(light().await["current"], false);

        let answer = rig.call("rgb_set_power_led", vec![json!(true)]).await;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(byte(), lit);
        assert_eq!(light().await["drift"], false);
        set(off);
        assert_eq!(light().await["drift"], true);
        let answer = rig.call("rgb_restore_original", vec![]).await;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(byte(), off);
    });
}

#[test]
fn a_light_change_nobody_confirmed_is_owed_until_it_is_undone() {
    run(async {
        let rig = Rig::go2();
        let byte = || rig.hw.lock().unwrap().mmio_bytes[&POWER_LED_GO2.address()];
        let before = byte();
        rig.hw.lock().unwrap().fail_power_write = true;
        let answer = rig.call("rgb_set_power_led", vec![json!(false)]).await;
        assert_eq!(
            answer["error"],
            "The hardware did not confirm the complete change. Automatic recovery still needs to finish."
        );
        assert_eq!(answer["state"]["recovery_required"], true);
        assert_eq!(answer["state"]["settings"]["power_led_managed"], false);

        // What the failed write left behind.
        {
            let mut hw = rig.hw.lock().unwrap();
            hw.mmio_bytes
                .insert(POWER_LED_GO2.address(), before | POWER_LED_GO2.mask());
            hw.fail_power_write = false;
        }
        let op = rig.op(Kind::Work).0;
        assert!(rig.module.worker().reconcile(&op, false, false).unwrap());
        assert_eq!(byte(), before);
        let status = rig.call("rgb_get_status", vec![]).await;
        assert_eq!(status["recovery_required"], false);
    });
}

#[test]
fn the_light_is_written_only_when_it_is_wrong_or_after_a_wake() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_power_led", vec![json!(false)]).await;
        let worker = rig.module.worker();
        let op = rig.op(Kind::Work).0;
        let writes = |force| {
            rig.hw.lock().unwrap().power_write_calls = 0;
            assert!(worker.reconcile(&op, force, false).unwrap());
            rig.hw.lock().unwrap().power_write_calls
        };
        assert_eq!((writes(false), writes(true)), (0, 1));
        let lit = 0xA5 & !POWER_LED_GO2.mask();
        let mut hw = rig.hw.lock().unwrap();
        hw.mmio_bytes.insert(POWER_LED_GO2.address(), lit);
        drop(hw);
        assert_eq!(writes(false), 1);
    });
}

#[test]
fn the_error_of_the_light_goes_once_it_is_right() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_power_led", vec![json!(false)]).await;
        let byte = || rig.hw.lock().unwrap().mmio_bytes[&POWER_LED_GO2.address()];
        let set = |byte| {
            let mut hw = rig.hw.lock().unwrap();
            hw.mmio_bytes.insert(POWER_LED_GO2.address(), byte);
        };
        let dark = byte();
        set(dark & !POWER_LED_GO2.mask());
        rig.hw.lock().unwrap().fail_power_write = true;
        let op = rig.op(Kind::Work).0;
        assert!(!rig.module.worker().reconcile(&op, false, false).unwrap());
        let error = async || rig.call("rgb_get_status", vec![]).await["error"].take();
        assert_eq!(
            error().await,
            "The power-button light could not be updated."
        );
        set(dark);
        assert_eq!(error().await, "");
    });
}

#[test]
fn an_uninstall_gives_both_back_or_says_it_did_not() {
    run(async {
        let rig = Rig::go2();
        let byte = || rig.hw.lock().unwrap().mmio_bytes[&POWER_LED_GO2.address()];
        let before = byte();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        rig.call("rgb_set_power_led", vec![json!(false)]).await;
        let worker = rig.module.worker();
        let op = rig.op(Kind::Cleanup).0;
        for (rings_gone, light_fails) in [(false, true), (true, false), (false, false)] {
            {
                let mut hw = rig.hw.lock().unwrap();
                (hw.gone, hw.fail_power_write) = (rings_gone, light_fails);
            }
            let restored = worker.uninstall_restore(&op).unwrap();
            assert_eq!(restored, !rings_gone && !light_fails);
        }
        assert_eq!((rig.attr("profile"), byte()), ("1".into(), before));
    });
}
