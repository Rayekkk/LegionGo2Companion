// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The way out of the module: the lock, the folders and files root trusts, and what is asked of the system itself.

use std::time::Duration;

use super::super::hw::{Runner, System};
use super::fake::Rig;
use crate::core::work::Stop;

const FOLDER: &str = "var/lib/legiongo2companion-wifi";

#[test]
fn the_monitors_own_signal_ends_its_waits() {
    let rig = Rig::iwd();
    let cut = Stop::default();
    let net = rig.net().cut_by(&cut);
    let second = Duration::from_secs(1);
    assert!(net.wait(second).is_ok());
    cut.request();
    assert!(net.wait(second).is_err());
    assert!(rig.net().wait(second).is_ok(), "others go on");
}

#[cfg(unix)]
#[test]
fn the_lock_is_waited_for_as_long_as_was_said() {
    let rig = Rig::iwd();
    let net = rig.net();
    let held = net.lock(Duration::ZERO).unwrap().unwrap();
    let began = rig.env.clock.now();
    assert!(net.lock(Duration::from_secs(5)).unwrap().is_none());
    assert_eq!(rig.env.clock.now() - began, Duration::from_secs(5));
    drop(held);
}

#[cfg(unix)]
#[test]
fn a_folder_others_may_enter_is_closed() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::iwd();
    let folder = rig.env.root.path(FOLDER);
    std::fs::create_dir_all(&folder).unwrap();
    for mode in [0o755, 0o777, 0o500] {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
        rig.net().private_folder(FOLDER).unwrap();
        let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[test]
fn a_file_that_stays_is_not_reported_as_deleted() {
    let rig = Rig::iwd();
    let net = rig.net();
    net.private_folder(FOLDER).unwrap();
    net.remove_guard().unwrap();
    for name in ["wifi-guard", "band-policy-transaction.json"] {
        std::fs::create_dir(rig.env.root.path(FOLDER).join(name)).unwrap();
    }
    assert!(net.remove_guard().is_err());
    assert!(net.remove_journal().is_err());
}

/// After a power cut the timer must find the guard, and iwd the file the journal speaks of.
#[cfg(unix)]
#[test]
fn the_guard_and_iwds_file_count_only_once_the_disk_confirmed_them() {
    use super::super::hw::Net;
    use dk::fs::fault;
    type Write = fn(&Net) -> Result<(), dk::Error>;
    let writes: [Write; 2] = [Net::install_guard, |net| {
        net.set_iwd_modifier(Some("0.01"), false)
    }];
    for write in writes {
        let rig = || {
            let rig = Rig::iwd();
            rig.scratch.write("etc/iwd/main.conf", "[General]\n");
            rig
        };
        let works = rig();
        fault::record();
        write(&works.net()).unwrap();
        let last = fault::steps().len() - 1;
        assert_eq!(fault::steps()[last], fault::Step::SyncFolder);
        let fails = rig();
        fault::fail_at_step(last, fault::EIO);
        let written = write(&fails.net());
        fault::clear();
        assert_eq!(written.unwrap_err().errno(), Some(fault::EIO));
    }
}

#[cfg(unix)]
#[test]
fn the_cards_driver_is_the_module_or_else_the_driver() {
    let rig = Rig::iwd();
    let link = |target: &str, at: &str| {
        rig.scratch.write(&format!("{target}/uevent"), "");
        let at = rig.env.root.path(at);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(rig.env.root.path(target), at).unwrap();
    };
    let driver = || System.driver(&rig.env.root, "wlan0");
    assert_eq!(driver(), "unknown");
    let device = "sys/class/net/wlan0/device";
    link("sys/bus/pci/drivers/mt7921e", &format!("{device}/driver"));
    assert_eq!(driver(), "mt7921e");
    link("sys/module/mt7921e_mod", &format!("{device}/driver/module"));
    assert_eq!(driver(), "mt7921e_mod");
}

/// The guard is a copy of it.
#[test]
fn the_running_program_is_read_whole() {
    let own = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    assert!(System.program().unwrap() == own);
}

/// The guard runs as root: its copy is never written to where a link points.
#[cfg(unix)]
#[test]
fn the_guards_copy_is_not_written_through_a_link() {
    let rig = Rig::iwd();
    let folder = rig.net().private_folder(FOLDER).unwrap();
    rig.scratch.write("victim", "untouched");
    let victim = rig.scratch.0.join("victim");
    std::os::unix::fs::symlink(victim, folder.join("wifi-guard")).unwrap();
    assert!(rig.net().install_guard().is_err());
    assert_eq!(rig.scratch.read("victim"), "untouched");
}

/// So a full disk does not stand in the way of a file that is right already.
#[cfg(unix)]
#[test]
fn iwds_file_is_written_only_for_another_value() {
    use dk::fs::fault;
    let rig = Rig::iwd();
    let text = "[Rank]\nBandModifier2_4GHz=0.01\n";
    rig.scratch.write("etc/iwd/main.conf", text);
    let set = |value| {
        fault::fail_at_step(0, fault::EIO);
        let written = rig.net().set_iwd_modifier(Some(value), false);
        fault::clear();
        written.is_ok()
    };
    assert!(set("0.01"));
    assert!(!set("0.0"));
    assert_eq!(rig.conf().as_deref(), Some(text));
}
