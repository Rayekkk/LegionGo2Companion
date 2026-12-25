// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The real checks and file access over a folder with the receiver as the kernel shows it.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::super::{fps_mode, wait_released};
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

pub fn plugged() -> (Rig, String) {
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
fn the_mouse_mode_is_read_and_set_at_the_receiver() {
    run(async {
        let (rig, device) = plugged();
        rig.start().await;
        let nothing = json!({"available": false, "dpi": null, "switch": null, "error": ""});
        assert_eq!(rig.status().await["mouse"], nothing, "an older driver");
        let dpi = format!("{device}/fps_mode_dpi");
        rig.scratch.write(&dpi, "800\n");
        let switch = format!("{device}/fps_switch_status");
        rig.scratch.write(&switch, "fps\n");
        let path = rig.scratch.0.join(switch);
        fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
        let set = rig.call("controller_set_mouse_dpi", vec![json!(1200)]);
        let status = set.await.unwrap();
        let mouse = json!({"available": true, "dpi": 1200, "switch": "fps", "error": ""});
        assert_eq!(status["mouse"], mouse);
        assert!(fps_mode(&rig.op(), Console::Go2));
        assert_eq!(rig.scratch.read(&dpi), "1200\n");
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
fn a_folder_in_the_place_of_an_attribute_is_refused() {
    let (rig, device) = plugged();
    let device = rig.scratch.0.join(device);
    let attribute = device.join("left_handle/imu_bypass_enabled");
    fs::remove_file(&attribute).unwrap();
    fs::create_dir(&attribute).unwrap();
    let name = "left_handle/imu_bypass_enabled";
    let text = "The IMU attribute is not a regular sysfs file.";
    assert_eq!(RealHw.read_attr(&device, name).unwrap_err().message(), text);
    let written = RealHw.write_attr(&device, name, "true\n");
    assert_eq!(written.unwrap_err().message(), text);
}

#[test]
fn a_device_node_that_changed_is_not_read() {
    let (rig, _) = plugged();
    rig.scratch.write("dev/hidraw0", "");
    let levels = read_batteries(&RealHw, &rig.env, Console::Go2);
    assert_eq!(levels["available"], false);
    assert_eq!(levels["reason"], "The controller device node changed.");
    assert!(rig.env.diag.find("battery_read_failed").is_some());
    // nor does a new button mapping wait for it
    assert!(wait_released(&rig.env.root, Console::Go2, Duration::ZERO));
}

/// A HID device below `sys/devices` with its hidraw node.
fn hid(rig: &Rig, number: u32, folder: &str, id: &str, name: &str, driver: &str) -> HidRecord {
    let root = fs::canonicalize(&rig.scratch.0).unwrap();
    let write = |path: String, text: String| rig.scratch.write(&path, &text);
    let parent = format!("sys/devices/{folder}");
    let device = format!("{parent}/0003:{id}.{number:04X}");
    let (vendor, product) = id.split_once(':').unwrap();
    let hid_id = format!("HID_ID=0003:0000{vendor}:0000{product}");
    write(
        format!("{device}/uevent"),
        format!("{hid_id}\nHID_NAME={name}\n"),
    );
    let drivers = root.join("sys/bus/hid/drivers").join(driver);
    fs::create_dir_all(&drivers).unwrap();
    symlink(drivers, root.join(&device).join("driver")).unwrap();
    let class = format!("sys/class/hidraw/hidraw{number}");
    let devnum = format!("240:{number}");
    write(format!("{class}/dev"), format!("{devnum}\n"));
    symlink(root.join(&device), root.join(class).join("device")).unwrap();
    let path = |path: &str| root.join(path).to_str().unwrap().to_owned();
    HidRecord {
        path: format!("/dev/hidraw{number}"),
        sysfs: path(&device),
        pid: product.to_lowercase(),
        driver: driver.into(),
        devnum,
        identity: path(&parent),
    }
}

#[test]
fn only_the_receivers_own_interface_is_the_physical_controller() {
    for (id, driver, interface, ours) in [
        ("17EF:61EB", "hid-lenovo-go", "02", true),
        ("17EF:61EE", "hid-lenovo-go", "02", true),
        ("17EF:61EB", "hid-generic", "02", false),
        ("17EF:61EB", "hid-lenovo-go", "01", false),
        ("17EF:6182", "hid-lenovo-go", "02", false),
        ("1A86:61EB", "hid-lenovo-go", "02", false),
    ] {
        let rig = Rig::new();
        let record = hid(&rig, 3, "usb3/3-1:1.2", id, "Legion", driver);
        let path = "sys/devices/usb3/3-1:1.2/bInterfaceNumber";
        rig.scratch.write(path, &format!("{interface}\n"));
        let found = RealHw.hid_inventory(&rig.scratch.root(), Console::Go2);
        let expected = (ours.then_some(record), None);
        assert_eq!(found, expected, "{id} {driver} {interface}");
    }
}

#[test]
fn only_steams_own_pad_is_the_virtual_controller() {
    const UHID: &str = "virtual/misc/uhid";
    const NAME: &str = "Legion Go 2 Controller";
    for (folder, id, name, driver, ours) in [
        (UHID, "28DE:12FB", NAME, "hid-steam", true),
        (UHID, "28DE:12FB", NAME, "hid-generic", true),
        ("usb3/3-2:1.0", "28DE:12FB", NAME, "hid-steam", false),
        (UHID, "28DE:12FB", NAME, "hid-other", false),
        (UHID, "28DE:12FB", "Steam Deck", "hid-steam", false),
        (UHID, "28DE:1205", NAME, "hid-steam", false),
        (UHID, "17EF:12FB", NAME, "hid-steam", false),
    ] {
        let rig = Rig::new();
        let record = hid(&rig, 4, folder, id, name, driver);
        let found = || RealHw.hid_inventory(&rig.scratch.root(), Console::Go2);
        let expected = (None, ours.then_some(record));
        assert_eq!(found(), expected, "{folder} {id} {name} {driver}");
        hid(&rig, 5, folder, id, name, driver);
        assert_eq!(found(), (None, None), "none of two is picked");
    }
}

#[test]
fn a_hidraw_node_without_a_proper_number_is_not_used() {
    let (rig, _) = plugged();
    for (number, ours) in [
        ("240:0", true),
        ("240", false),
        (":0", false),
        ("240:", false),
        ("x:0", false),
        ("240:x", false),
    ] {
        let path = "sys/class/hidraw/hidraw0/dev";
        rig.scratch.write(path, &format!("{number}\n"));
        let found = RealHw.hid_inventory(&rig.scratch.root(), Console::Go2).0;
        assert_eq!(found.is_some(), ours, "{number}");
    }
}

#[test]
fn only_a_hid_id_of_the_receiver_is_looked_at() {
    let (rig, device) = plugged();
    let hid = rig.scratch.0.join("sys/bus/hid/devices");
    for (id, ours) in [
        ("0003:17EF:61EB.0005", true),
        ("0003:17ef:61ee.00af", true),
        ("0005:17EF:61EB.0005", false),
        ("0003:1A86:61EB.0005", false),
        ("0003:17EF:61EA.0005", false),
        ("0003:17EF:61EF.0005", false),
        ("0003:17EF:618B.0005", false),
        ("0003:17EF:61EBB.0005", false),
        ("0003:17EF:61EB", false),
        ("0003:17EF:61EB.", false),
        ("0003:17EF:61EB.000G", false),
        ("0003:17EF:61EB.0005:1", false),
    ] {
        fs::remove_dir_all(&hid).unwrap();
        fs::create_dir_all(&hid).unwrap();
        symlink(rig.scratch.0.join(&device), hid.join(id)).unwrap();
        let found = RealHw.imu_device(&rig.scratch.root(), Console::Go2);
        assert_eq!(found.is_ok(), ours, "{id}");
    }
}
