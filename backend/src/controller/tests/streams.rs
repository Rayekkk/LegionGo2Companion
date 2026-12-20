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

/// Gives nothing although something is there, as after another reader took it.
struct Taken(HidrawReader);

impl PacketReader for Taken {
    fn read_packet(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, Error> {
        Ok(None)
    }

    fn borrowed_fd(&self) -> Option<BorrowedFd<'_>> {
        self.0.borrowed_fd()
    }
}

const OF_PAD: [u8; 3] = [0x04, 0x3c, 0x74];
const OF_STEAM: [u8; 4] = [0x01, 0x00, 0x09, 0x40];

/// One report that begins like this.
fn send(stream: &mut File, head: &[u8]) {
    let mut packet = [0; 64];
    packet[..head.len()].copy_from_slice(head);
    stream.write_all(&packet).unwrap();
}

/// A controller test over the two readers: of the pad and of Steam's virtual one.
async fn test_of(pad: Box<dyn PacketReader>, steam: Box<dyn PacketReader>) -> (Rig, Vec<Value>) {
    let rig = Rig::new();
    rig.start().await;
    {
        let mut state = rig.state();
        let mut record = state.physical.clone().unwrap();
        record.path = "/dev/hidraw1".into();
        state.virtual_pad = Some(record);
        state.streams.insert("/dev/hidraw0".into(), pad);
        state.streams.insert("/dev/hidraw1".into(), steam);
    }
    let start = rig.call("controller_start_diagnostics", vec![]);
    let token = vec![start.await.unwrap()["token"].clone()];
    (rig, token)
}

/// The test reads in a thread of its own: its answer once so many reports came.
async fn wait_for(rig: &Rig, token: &[Value], reports: [u64; 2]) -> Value {
    let began = std::time::Instant::now();
    loop {
        let test = rig.call("controller_get_diagnostics", token.to_vec());
        let test = test.await.unwrap();
        if ["physical", "virtual"].map(|s| test[s]["reports"].as_u64().unwrap()) == reports {
            return test;
        }
        assert!(began.elapsed() < Duration::from_secs(30), "{test}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_test_reads_each_stream_when_it_has_something() {
    run(async {
        let (mut physical, physical_reader) = pipe();
        let (mut steam, steam_reader) = pipe();
        // Both at once first.
        send(&mut physical, &OF_PAD);
        send(&mut steam, &OF_STEAM);
        let readers = [physical_reader, steam_reader].map(|r| Box::new(Strict(r)));
        let [physical_reader, steam_reader] = readers;
        let (rig, token) = test_of(physical_reader, steam_reader).await;
        wait_for(&rig, &token, [1, 1]).await;
        send(&mut steam, &OF_STEAM);
        wait_for(&rig, &token, [1, 2]).await;
        send(&mut physical, &OF_PAD);
        wait_for(&rig, &token, [2, 2]).await;
        send(&mut steam, &OF_STEAM);
        wait_for(&rig, &token, [2, 3]).await;
        rig.env.clock.advance(Duration::from_secs(1));
        let test = wait_for(&rig, &token, [2, 3]).await;
        assert_eq!(test["physical"]["rate_hz"], 2.0);
        assert_eq!(test["virtual"]["rate_hz"], 3.0);
        let stop = rig.call("controller_stop_diagnostics", token.clone());
        let test = stop.await.unwrap();
        assert_eq!(test["reason"], "stopped");
        for stream in ["physical", "virtual"] {
            assert_eq!(test[stream]["error"], "", "{stream}");
            assert_eq!(test[stream]["invalid_reports"], 0, "{stream}");
        }
        rig.unload().await;
        let complete = rig.env.diag.find("diagnostics_complete").unwrap();
        assert_eq!(complete["context"]["count"], 5);
    });
}

#[test]
fn a_stream_that_gives_nothing_or_ends_does_not_touch_the_other() {
    run(async {
        for ends in [false, true] {
            let (mut physical, reader) = pipe();
            send(&mut physical, &OF_PAD);
            let pad: Box<dyn PacketReader> = match ends {
                true => Box::new(pipe().1),
                false => Box::new(Taken(reader)),
            };
            let (mut steam, steam_reader) = pipe();
            let (rig, token) = test_of(pad, Box::new(Strict(steam_reader))).await;
            if ends {
                let began = std::time::Instant::now();
                while rig.env.diag.find("diagnostics_stream").is_none() {
                    assert!(began.elapsed() < Duration::from_secs(30));
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            for count in 1..=3 {
                send(&mut steam, &OF_STEAM);
                let test = wait_for(&rig, &token, [0, count]).await;
                assert_eq!(test["virtual"]["error"], "", "ends: {ends}");
            }
            rig.unload().await;
        }
    });
}

#[test]
fn a_stream_that_cannot_be_opened_says_so_for_itself_only() {
    run(async {
        for (shut, failed, other) in [
            ("/dev/hidraw0", "physical", "virtual"),
            ("/dev/hidraw1", "virtual", "physical"),
        ] {
            let rig = Rig::new();
            rig.start().await;
            {
                let mut state = rig.state();
                let mut record = state.physical.clone().unwrap();
                record.path = "/dev/hidraw1".into();
                state.virtual_pad = Some(record);
                state.shut = Some(shut);
            }
            let start = rig.call("controller_start_diagnostics", vec![]);
            let token = vec![start.await.unwrap()["token"].clone()];
            let test = rig.call("controller_stop_diagnostics", token).await;
            let test = test.unwrap();
            assert_eq!(test[failed]["error"], "Permission denied");
            assert_eq!(test[other]["error"], "");
            rig.unload().await;
        }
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
fn only_a_numbered_node_of_the_receiver_seen_now_is_opened() {
    let (rig, record) = numbered("0:0");
    // No device has that number, and neither has a file.
    rig.scratch.write("dev/hidraw0", "");
    let root = rig.scratch.root();
    let open = |change: &dyn Fn(&mut HidRecord)| {
        let mut record = record.clone();
        change(&mut record);
        let read = RealHw.sample_battery(&root, Console::Go2, &record, Duration::ZERO);
        read.unwrap_err().message().to_owned()
    };
    for path in ["/dev/hidraw", "/dev/hidrawx", "/dev/null"] {
        let text = "The controller identity could not be verified.";
        assert_eq!(open(&|record| record.path = path.into()), text, "{path}");
    }
    let text = "The controller changed before the test started.";
    assert_eq!(open(&|record| record.identity.push('x')), text);
    assert_eq!(open(&|_| {}), "The controller device node changed.");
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
