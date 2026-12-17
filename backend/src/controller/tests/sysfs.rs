// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The real checks and file access over a folder with the receiver as the kernel shows it.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

const PORT: &str = "sys/devices/pci0000:00/0000:00:08.1/usb3/3-1";

/// The receiver under this HID id, with the pads' values of `rig`.
fn plug(rig: &Rig, interface: &str, pid: &str, instance: u32, hidraw: u32) -> String {
    let root = &rig.scratch.0;
    let id = format!("0003:17EF:{pid}.{instance:04X}");
    let parent = format!("{PORT}/3-1:1.{interface}");
    let device = format!("{parent}/{id}");
    let write = |name: &str, value: &str| rig.scratch.write(&format!("{device}/{name}"), value);
    rig.scratch.write(
        &format!("{parent}/bInterfaceNumber"),
        &format!("0{interface}\n"),
    );
    write(
        "uevent",
        &format!("HID_ID=0003:000017EF:0000{pid}\nHID_NAME=Legion\n"),
    );
    write("hardware_generation", "2\n");
    for (side, pad) in SIDES.iter().zip(rig.hw().pads) {
        write(
            &format!("{side}_handle/imu_bypass_enabled"),
            &format!("{}\n", pad.bypass),
        );
        write(
            &format!("{side}_handle/imu_bypass_enabled_index"),
            "false true\n",
        );
        write(
            &format!("{side}_handle/auto_sleep_time"),
            &format!("{}\n", pad.sleep),
        );
    }
    let driver = root.join("sys/bus/hid/drivers/hid-lenovo-go");
    fs::create_dir_all(&driver).unwrap();
    symlink(&driver, root.join(&device).join("driver")).unwrap();
    let hid = root.join("sys/bus/hid/devices");
    fs::create_dir_all(&hid).unwrap();
    symlink(root.join(&device), hid.join(&id)).unwrap();
    let class = format!("sys/class/hidraw/hidraw{hidraw}");
    rig.scratch
        .write(&format!("{class}/dev"), &format!("240:{hidraw}\n"));
    symlink(root.join(&device), root.join(&class).join("device")).unwrap();
    device
}

fn unplug(rig: &Rig) {
    for path in [PORT, "sys/bus/hid/devices", "sys/class/hidraw"] {
        fs::remove_dir_all(rig.scratch.0.join(path)).unwrap();
    }
}

fn plugged() -> (Rig, String) {
    let rig = Rig::new();
    rig.state().files = true;
    let device = plug(&rig, "2", "61EB", 5, 0);
    (rig, device)
}

#[test]
fn a_source_survives_a_pad_that_detaches_and_changes_the_pid() {
    run(async {
        let (rig, device) = plugged();
        rig.start().await;
        let bypass = |device: &str, side: &str| {
            let path = format!("{device}/{side}_handle/imu_bypass_enabled");
            rig.scratch.read(&path).trim().to_owned()
        };
        let status = rig.choose("combined").await.unwrap();
        assert_eq!(status["controlled"], true, "{status}");
        assert_eq!(bypass(&device, "left"), "true");
        let usb = rig.scratch.0.join(format!("{PORT}/3-1:1.2"));
        let usb = fs::canonicalize(usb).unwrap();
        let identity = usb.to_str().unwrap().to_owned();
        assert_eq!(rig.saved()["ownership"]["identity"], json!(identity));
        assert_eq!(status["physical"]["identity"], json!(identity));
        assert_eq!(status["physical"]["pid"], "61eb");

        // the right pad is taken off: the receiver comes back as 61ED, the pad with its own value
        rig.state().hw.pads[1].bypass = false;
        unplug(&rig);
        let device = plug(&rig, "2", "61ED", 6, 0);
        rig.module.controller_event();
        rig.seconds(1).await;
        let status = rig.status().await;
        assert_eq!(status["controlled"], true, "{status}");
        assert_eq!(status["physical"]["pid"], "61ed");
        assert_eq!(bypass(&device, "right"), "true");
        assert_eq!(rig.saved()["ownership"]["identity"], json!(identity));

        // off again, and System default chosen before it answers
        unplug(&rig);
        let status = rig.choose("system").await.unwrap();
        assert_eq!(status["recovery_pending"], true);
        let device = plug(&rig, "2", "61EB", 7, 0);
        rig.module.controller_event();
        rig.seconds(1).await;
        assert_eq!(rig.status().await["recovery_pending"], false);
        assert_eq!(bypass(&device, "left"), "false");
        assert_eq!(bypass(&device, "right"), "false");
        rig.unload().await;
    });
}

#[test]
fn the_sleep_time_is_written_to_both_pads() {
    run(async {
        let (rig, device) = plugged();
        rig.start().await;
        rig.call("controller_set_sleep_time", vec![json!(45)])
            .await
            .unwrap();
        for side in SIDES {
            let path = format!("{device}/{side}_handle/auto_sleep_time");
            assert_eq!(rig.scratch.read(&path), "45\n");
        }
        rig.unload().await;
    });
}

#[test]
fn only_the_one_checked_device_is_written() {
    type Change = fn(&Rig, &str);
    let refused: [(Change, &str); 9] = [
        (
            |rig, device| {
                let link = rig.scratch.0.join(device).join("driver");
                fs::remove_file(&link).unwrap();
                let other = rig.scratch.0.join("sys/bus/hid/drivers/hid-generic");
                fs::create_dir_all(&other).unwrap();
                symlink(other, link).unwrap();
            },
            "A compatible Legion Go controller IMU was not found.",
        ),
        (
            |rig, _| {
                let path = format!("{PORT}/3-1:1.2/bInterfaceNumber");
                rig.scratch.write(&path, "01\n");
            },
            "A compatible Legion Go controller IMU was not found.",
        ),
        (
            |rig, device| {
                let path = format!("{device}/hardware_generation");
                rig.scratch.write(&path, "1\n");
            },
            "A compatible Legion Go controller IMU was not found.",
        ),
        (
            |rig, _| {
                fs::rename(
                    rig.scratch.0.join("sys/class/hidraw/hidraw0"),
                    rig.scratch.0.join("kept"),
                )
                .unwrap();
                plug(rig, "3", "61EB", 9, 1);
                let path = format!("{PORT}/3-1:1.3/bInterfaceNumber");
                rig.scratch.write(&path, "02\n");
            },
            "More than one Legion Go controller IMU was found; none was selected.",
        ),
        (
            |rig, device| {
                let attribute = rig
                    .scratch
                    .0
                    .join(device)
                    .join("left_handle/imu_bypass_enabled");
                fs::remove_file(&attribute).unwrap();
                rig.scratch.write("outside", "false\n");
                symlink(rig.scratch.0.join("outside"), attribute).unwrap();
            },
            "The IMU attribute resolves outside its checked sysfs device.",
        ),
        (
            |rig, device| {
                let path = format!("{device}/right_handle/imu_bypass_enabled_index");
                rig.scratch.write(&path, "0 1\n");
            },
            "The right controller does not advertise the expected bypass values.",
        ),
        (
            |rig, device| {
                let path = format!("{device}/left_handle/imu_bypass_enabled");
                let path = rig.scratch.0.join(path);
                fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
            },
            "The left controller IMU bypass is read-only.",
        ),
        (
            |rig, device| {
                let path = format!("{device}/left_handle/imu_bypass_enabled");
                rig.scratch.write(&path, "maybe\n");
            },
            SILENT_LEFT,
        ),
        (
            |rig, device| {
                let outside = rig.scratch.0.join("elsewhere");
                fs::rename(rig.scratch.0.join(device), &outside).unwrap();
                let hid = rig
                    .scratch
                    .0
                    .join("sys/bus/hid/devices/0003:17EF:61EB.0005");
                fs::remove_file(&hid).unwrap();
                symlink(&outside, hid).unwrap();
            },
            "The controller resolves outside physical sysfs devices.",
        ),
    ];
    let (rig, _) = plugged();
    let worker = rig.module.worker();
    worker.select(&rig.op(), Some("left")).unwrap();
    for (change, text) in refused {
        let (rig, device) = plugged();
        change(&rig, &device);
        let op = rig.op();
        let error = super::super::pads::Pads::open(&FakeHw(rig.state.clone()), &op, Console::Go2)
            .and_then(|pads| pads.change("left", false, true))
            .unwrap_err();
        assert_eq!(error.message(), text);
        assert!(rig.writes().is_empty(), "{text}");
    }
}

#[test]
fn a_device_node_that_changed_is_not_read() {
    let (rig, _) = plugged();
    rig.scratch.write("dev/hidraw0", "");
    let levels = read_batteries(&RealHw, &rig.env, Console::Go2);
    assert_eq!(levels["available"], false);
    assert_eq!(levels["reason"], "The controller device node changed.");
    assert!(rig.env.diag.find("battery_read_failed").is_some());
}
