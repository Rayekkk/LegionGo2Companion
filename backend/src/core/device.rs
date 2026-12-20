// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Which console this is, from the DMI and the controller's driver; read once at startup and after a controller event.

use dk::{Value, json};

use super::Root;
use super::root::read_text;

/// A family of consoles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Console {
    /// Legion Go.
    Go1,
    /// Legion Go S.
    GoS,
    /// Legion Go 2.
    Go2,
}

impl Console {
    /// Its name for the panel and the Desktop app.
    pub fn name(self) -> &'static str {
        match self {
            Console::Go1 => "go1",
            Console::GoS => "gos",
            Console::Go2 => "go2",
        }
    }
}

/// What the machine says it is. Fan, the power light and controller firmware have their own, stricter model gates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Device {
    /// `None` outside the family.
    pub console: Option<Console>,
    /// The machine type ("83N0"); empty for another vendor.
    pub model: String,
    /// Lenovo's controller firmware is offered (Go 2 only).
    pub firmware: bool,
    /// A model whose power-button light the plugin may switch (each use still proves the DSDT layout).
    pub power_led: bool,
    /// hid-lenovo-go serves the controllers. False on a Go 1: its older controller firmware has no kernel driver.
    pub controller_driver: bool,
}

impl Device {
    /// Reads it; what cannot be read counts as another machine.
    pub fn detect(root: &Root) -> Self {
        let read = |name: &str| {
            read_text(&root.path("sys/class/dmi/id").join(name), 128).unwrap_or_default()
        };
        let controller_driver = controller_driver(root);
        if read("sys_vendor") != "LENOVO" {
            return Self {
                controller_driver,
                ..Self::default()
            };
        }
        let model = read("product_name");
        let version = read("product_version");
        let console = match model.as_str() {
            "83E1" => Some(Console::Go1),
            "83L3" | "83N6" => Some(Console::GoS),
            "83N0" | "83N1" => Some(Console::Go2),
            // left out on purpose, so product_version does not place them either
            "83Q2" | "83Q3" => None,
            // an unknown machine type is never a Go 2: its modules stay with the types they were tested on
            _ if version.starts_with("Legion Go S ") => Some(Console::GoS),
            _ if version == "Legion Go 8APU1" => Some(Console::Go1),
            _ => None,
        };
        let firmware = matches!(
            (model.as_str(), version.as_str()),
            ("83N0", "Legion Go 8ASP2") | ("83N1", "Legion Go 8AHP2")
        );
        let power_led = match model.as_str() {
            "83N0" => {
                read("product_family") == "Legion Go 8ASP2" && read("board_name") == "LNVNB161216"
            }
            // its board name is unknown; its BIOS (RQCN17WW) has the 83N0's ERAM and LPBL bit for bit
            "83N1" => read("product_family") == "Legion Go 8AHP2",
            "83L3" | "83N6" | "83E1" => true,
            _ => false,
        };
        Self {
            console,
            model,
            firmware,
            power_led,
            controller_driver,
        }
    }

    /// The panel's `device` field.
    pub fn status(&self) -> Value {
        json!({
            "console": self.console.map(Console::name),
            "model": Some(self.model.as_str()).filter(|m| !m.is_empty()),
            "firmware": self.firmware,
            "power_led": self.power_led,
            "controller_driver": self.controller_driver,
        })
    }
}

/// A controller served by hid-lenovo-go: the Go 2's, or a Go 1's on the 2025 controller firmware (61EB-61EE). The
/// Go 1's older firmware (6182-6185) has no kernel driver for vibration, lights or gyro.
fn controller_driver(root: &Root) -> bool {
    let devices = root.path("sys/bus/hid/devices");
    let names = std::fs::read_dir(devices).into_iter().flatten().flatten();
    names
        .filter(|entry| is_controller(&entry.file_name().to_string_lossy()))
        .any(|entry| {
            let driver = std::fs::canonicalize(entry.path().join("driver"));
            driver.is_ok_and(|d| d.file_name().is_some_and(|name| name == "hid-lenovo-go"))
        })
}

/// `0003:17EF:61EB.0001`...
fn is_controller(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    let hex = |c: char| c.is_ascii_hexdigit();
    name.strip_prefix("0003:17EF:61E").is_some_and(|rest| {
        let (kind, instance) = rest.split_at_checked(1).unwrap_or_default();
        let instance = instance.strip_prefix('.').unwrap_or_default();
        matches!(kind, "B" | "C" | "D" | "E") && !instance.is_empty() && instance.chars().all(hex)
    })
}

/// Whether Steam's steamos-firmware-update or any fwupd client runs: it may be writing the controllers.
pub fn updater_running(root: &Root) -> bool {
    const PROGRAMS: [&str; 3] = ["fwupdtool", "fwupdmgr", "steamos-firmwar"]; // the kernel cuts comm to 15 bytes
    processes(root).any(|folder| {
        read_text(&folder.join("comm"), 64).is_ok_and(|name| PROGRAMS.contains(&name.as_str()))
    })
}

/// [`updater_running`], or the fwupd service itself writes: Discover asks it directly, with no client of that list.
pub fn updater_busy(root: &Root) -> bool {
    updater_busy_with(root, crate::inputplumber::fwupd_busy)
}

/// The service is asked only when it runs (D-Bus would start it).
pub fn updater_busy_with(root: &Root, service_busy: impl FnOnce() -> bool) -> bool {
    let is_service = |folder: std::path::PathBuf| {
        read_text(&folder.join("comm"), 64).is_ok_and(|name| name == "fwupd")
    };
    updater_running(root) || (processes(root).any(is_service) && service_busy())
}

/// `/proc/<pid>` of every process.
pub fn processes(root: &Root) -> impl Iterator<Item = std::path::PathBuf> {
    let entries = std::fs::read_dir(root.path("proc"));
    let number = |name: &str| !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit());
    entries
        .into_iter()
        .flatten()
        .flatten()
        .filter(move |entry| entry.file_name().to_str().is_some_and(number))
        .map(|entry| entry.path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testing::Scratch;
    use crate::core::testing::random::{cases, damage};
    use proptest::prelude::*;

    fn dmi(root: &Scratch, fields: &[(&str, &str)]) -> Device {
        let _ = std::fs::remove_dir_all(root.0.join("sys/class/dmi"));
        for (name, value) in fields {
            root.write(&format!("sys/class/dmi/id/{name}"), &format!("{value}\n"));
        }
        Device::detect(&root.root())
    }

    #[test]
    fn the_machine_type_names_the_console_and_product_version_never_makes_a_go_2() {
        let root = Scratch::new();
        let console = |vendor, model, version| {
            let fields = [
                ("sys_vendor", vendor),
                ("product_name", model),
                ("product_version", version),
            ];
            dmi(&root, &fields).console
        };
        for (model, expected) in [
            ("83E1", Console::Go1),
            ("83L3", Console::GoS),
            ("83N6", Console::GoS),
            ("83N0", Console::Go2),
            ("83N1", Console::Go2),
        ] {
            assert_eq!(console("LENOVO", model, ""), Some(expected));
        }
        assert_eq!(
            console("LENOVO", "83Z9", "Legion Go S 8ARP1"),
            Some(Console::GoS)
        );
        assert_eq!(
            console("LENOVO", "83Z9", "Legion Go 8APU1"),
            Some(Console::Go1)
        );
        assert_eq!(console("LENOVO", "83Z9", "Legion Go 8ASP2"), None);
        assert_eq!(console("LENOVO", "83Q2", "Legion Go S 8ARP1"), None);
        assert_eq!(console("LENOVO", "83Q3", "Legion Go 8APU1"), None);
        assert_eq!(console("ASUS", "83N0", "Legion Go 8ASP2"), None);
        assert_eq!(Device::detect(&Scratch::new().root()), Device::default());
    }

    #[test]
    fn the_power_light_and_controller_firmware_keep_their_stricter_gates() {
        let root = Scratch::new();
        let go2 = [
            ("sys_vendor", "LENOVO"),
            ("product_name", "83N0"),
            ("product_version", "Legion Go 8ASP2"),
            ("product_family", "Legion Go 8ASP2"),
            ("board_name", "LNVNB161216"),
        ];
        let device = dmi(&root, &go2);
        assert!(device.firmware && device.power_led);
        let device = dmi(&root, &go2[..3]);
        assert!(device.firmware && !device.power_led);
        for one in 3..5 {
            let mut other = go2;
            other[one].1 = "another";
            assert!(!dmi(&root, &other).power_led, "{}", other[one].0);
        }
        let device = dmi(&root, &go2[..2]);
        assert!(!device.firmware && !device.power_led);
        assert_eq!(
            device.status(),
            json!({"console": "go2", "model": "83N0", "firmware": false, "power_led": false,
                "controller_driver": false})
        );
        for (family, power_led) in [("Legion Go 8AHP2", true), ("Legion Go 8ASP2", false)] {
            let z2 = [
                ("sys_vendor", "LENOVO"),
                ("product_name", "83N1"),
                ("product_family", family),
            ];
            assert_eq!(dmi(&root, &z2).power_led, power_led, "83N1 {family}");
        }
        let device = dmi(&root, &[("sys_vendor", "LENOVO"), ("product_name", "83E1")]);
        assert!(device.power_led && !device.firmware);
        assert_eq!(dmi(&root, &[]).status()["model"], Value::Null);
    }

    #[cfg(unix)]
    #[test]
    fn the_controller_needs_the_new_ids_on_hid_lenovo_go() {
        let root = Scratch::new();
        let bind = |id: &str, driver: &str| {
            root.write(&format!("sys/bus/hid/drivers/{driver}/bind"), "");
            root.write(&format!("sys/bus/hid/devices/{id}/uevent"), "");
            let link = root.0.join(format!("sys/bus/hid/devices/{id}/driver"));
            std::os::unix::fs::symlink(root.0.join("sys/bus/hid/drivers").join(driver), link)
                .unwrap();
            let found = Device::detect(&root.root()).controller_driver;
            std::fs::remove_dir_all(root.0.join("sys/bus/hid")).unwrap();
            found
        };
        assert!(bind("0003:17EF:61EB.0001", "hid-lenovo-go"));
        assert!(bind("0003:17ef:61ee.00af", "hid-lenovo-go"));
        assert!(!bind("0003:17EF:61EB.0001", "hid-generic"));
        assert!(!bind("0003:17EF:6182.0001", "hid-lenovo-go"));
        assert!(!bind("0003:17EF:61EF.0001", "hid-lenovo-go"));
        assert!(!bind("0003:17EF:61EB", "hid-lenovo-go"));
    }

    #[test]
    fn a_running_firmware_updater_is_seen_by_its_name() {
        let root = Scratch::new();
        assert!(!updater_running(&root.root()));
        root.write("proc/12/comm", "bash\n");
        root.write("proc/self/comm", "fwupdtool\n");
        assert!(!updater_running(&root.root()));
        root.write("proc/99/comm", "steamos-firmwar\n");
        assert!(updater_running(&root.root()));
    }

    #[test]
    fn the_fwupd_service_counts_while_it_writes_a_device() {
        let root = Scratch::new();
        root.write("proc/12/comm", "bash\n");
        let root_ = root.root();
        assert!(!updater_busy_with(&root_, || panic!("nothing to ask")));
        let busy = |service: bool| updater_busy_with(&root_, || service);
        root.write("proc/40/comm", "fwupd\n");
        assert!(!busy(false));
        assert!(busy(true));
        root.write("proc/41/comm", "fwupdmgr\n");
        assert!(busy(false));
    }

    proptest! {
        #![proptest_config(cases(48))]

        /// No damaged or foreign name opens a module of another console.
        #[test]
        fn only_a_whole_machine_type_is_a_console(model in "[ -~]{0,8}", version in "[ -~]{0,20}", damage in damage()) {
            const KNOWN: [&str; 5] = ["83E1", "83L3", "83N6", "83N0", "83N1"];
            let root = Scratch::new();
            for (model, version) in [(model, version.clone()), (damage.text("83N0"), version)] {
                let fields = [("sys_vendor", "LENOVO"), ("product_name", &model), ("product_version", &version)];
                let device = dmi(&root, &fields);
                let known = KNOWN.contains(&model.trim()) || version.trim().starts_with("Legion Go");
                prop_assert!(known || device.console.is_none(), "{:?}", device);
                let go2 = ["83N0", "83N1"].contains(&model.trim());
                prop_assert_eq!(device.console == Some(Console::Go2), go2);
                prop_assert!(!device.power_led || KNOWN.contains(&model.trim()));
            }
        }
    }
}
