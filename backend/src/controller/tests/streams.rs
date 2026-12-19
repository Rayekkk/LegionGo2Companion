// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Reading reports as from hidraw: a pipe in the place of the node, and nodes that are not what they were.

use std::fs::{self, File};
use std::io::Write;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::fs::symlink;

use nix::sys::stat::Mode;

use super::sysfs::plugged;
use super::*;
use crate::controller::hw::HidrawReader;

const LONG: Duration = Duration::from_secs(60);

fn pipe() -> (File, HidrawReader) {
    let (reader, writer) = std::io::pipe().unwrap();
    let file = File::from(OwnedFd::from(reader));
    (File::from(OwnedFd::from(writer)), HidrawReader { file })
}

#[test]
fn a_report_is_read_as_it_came_and_silence_is_no_report() {
    let (mut writer, mut reader) = pipe();
    let mut read = |wait| reader.read_packet(wait);
    assert_eq!(read(Duration::ZERO).unwrap(), None);
    let packet = Vec::from_iter(0..64);
    writer.write_all(&packet).unwrap();
    assert_eq!(read(Duration::ZERO).unwrap(), Some(packet));
    assert_eq!(read(Duration::ZERO).unwrap(), None);
    drop(writer);
    // Not at once: a program another test is just starting holds a copy until it runs.
    let gone = read(LONG).unwrap_err();
    assert_eq!(gone.message(), "The controller disconnected.");
}

#[test]
fn a_node_that_cannot_be_read_is_an_error_and_not_silence() {
    let scratch = Scratch::new();
    let file = File::open(&scratch.0).unwrap(); // reading a folder fails
    let mut reader = HidrawReader { file };
    assert!(reader.read_packet(Duration::ZERO).is_err());
}

/// Fails when it is read with nothing there.
struct Strict(HidrawReader);

impl PacketReader for Strict {
    fn read_packet(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, Error> {
        let packet = self.0.read_packet(timeout)?;
        packet
            .map(Some)
            .ok_or_else(|| ctl_err("Nothing was there."))
    }

    fn borrowed_fd(&self) -> Option<BorrowedFd<'_>> {
        self.0.borrowed_fd()
    }
}

#[test]
fn a_test_reads_each_stream_when_it_has_something() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        let (mut physical, physical_reader) = pipe();
        let (mut steam, steam_reader) = pipe();
        {
            let mut state = rig.state();
            let mut record = state.physical.clone().unwrap();
            record.path = "/dev/hidraw1".into();
            state.virtual_pad = Some(record);
            for (node, reader) in [(0, physical_reader), (1, steam_reader)] {
                let path = format!("/dev/hidraw{node}");
                state.streams.insert(path, Box::new(Strict(reader)));
            }
        }
        let start = rig.call("controller_start_diagnostics", vec![]);
        let token = vec![start.await.unwrap()["token"].clone()];
        // The test reads in a thread of its own.
        let wait_for = async |reports: [u64; 2]| {
            let began = std::time::Instant::now();
            loop {
                let test = rig.call("controller_get_diagnostics", token.clone());
                let test = test.await.unwrap();
                if ["physical", "virtual"].map(|s| test[s]["reports"].as_u64().unwrap()) == reports
                {
                    return;
                }
                assert!(began.elapsed() < Duration::from_secs(30), "{test}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let (mut of_pad, mut of_steam) = ([0; 64], [0; 64]);
        of_pad[..3].copy_from_slice(&[0x04, 0x3c, 0x74]);
        of_steam[..4].copy_from_slice(&[0x01, 0x00, 0x09, 0x40]);
        steam.write_all(&of_steam).unwrap();
        wait_for([0, 1]).await;
        physical.write_all(&of_pad).unwrap();
        wait_for([1, 1]).await;
        steam.write_all(&of_steam).unwrap();
        wait_for([1, 2]).await;
        let stop = rig.call("controller_stop_diagnostics", token.clone());
        let test = stop.await.unwrap();
        assert_eq!(test["reason"], "stopped");
        for stream in ["physical", "virtual"] {
            assert_eq!(test[stream]["error"], "", "{stream}");
            assert_eq!(test[stream]["invalid_reports"], 0, "{stream}");
        }
        rig.unload().await;
    });
}

/// The receiver with this number as its node's.
fn numbered(number: &str) -> (Rig, HidRecord) {
    let (rig, _) = plugged();
    let path = "sys/class/hidraw/hidraw0/dev";
    rig.scratch.write(path, &format!("{number}\n"));
    fs::create_dir_all(rig.scratch.0.join("dev")).unwrap();
    let physical = RealHw.hid_inventory(&rig.scratch.root(), Console::Go2).0;
    (rig, physical.unwrap())
}

#[test]
fn a_link_in_the_place_of_the_node_is_not_followed() {
    let (rig, record) = numbered("1:3");
    symlink("/dev/null", rig.scratch.0.join("dev/hidraw0")).unwrap();
    let root = rig.scratch.root();
    let read = RealHw.sample_battery(&root, Console::Go2, &record, LONG);
    let text = read.unwrap_err().message().to_owned();
    assert!(text.contains("symbolic link"), "{text}");
}

#[test]
fn a_node_that_nobody_writes_to_is_refused_at_once() {
    let (rig, record) = numbered("240:0");
    let node = rig.scratch.0.join("dev/hidraw0");
    nix::unistd::mkfifo(&node, Mode::S_IRWXU).unwrap();
    let root = rig.scratch.root();
    let (done, answer) = std::sync::mpsc::channel();
    // In a thread: opened without O_NONBLOCK it would wait for a writer for ever.
    std::thread::spawn(move || {
        let read = RealHw.sample_battery(&root, Console::Go2, &record, LONG);
        done.send(read.unwrap_err().message().to_owned())
    });
    let text = "The controller device node changed.";
    let answer = answer.recv_timeout(Duration::from_secs(30));
    assert_eq!(answer.as_deref(), Ok(text));
}

#[test]
#[ignore = "needs root, to make a device node"]
fn owners_only_the_node_with_the_receivers_number_is_read() {
    use nix::sys::stat::{SFlag, makedev, mknod};
    let ended = "The controller disconnected during the battery read.";
    let other = "The controller device node changed.";
    for (number, text) in [("1:3", ended), ("1:5", other)] {
        let (rig, record) = numbered(number);
        let node = rig.scratch.0.join("dev/hidraw0");
        // The null device: it is always at its end.
        mknod(&node, SFlag::S_IFCHR, Mode::S_IRUSR, makedev(1, 3)).unwrap();
        let root = rig.scratch.root();
        let read = RealHw.sample_battery(&root, Console::Go2, &record, LONG);
        assert_eq!(read.unwrap_err().message(), text);
    }
}

/// busctl only prints its version here; a machine without it gives an error.
#[test]
fn what_busctl_says_is_passed_on() {
    let version = RealHw.busctl_text(&["--version"], LONG);
    assert!(version.map_or(true, |text| text.contains("systemd")));
    assert!(RealHw.busctl_json(&["--version"]).is_err(), "no JSON");
}
