// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Checked sysfs, hidraw and D-Bus access for Legion Go controllers.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use dk::Error;
use serde_json::{Value, json};

use super::packets::{ctl_err, imu_err, parse_physical_report};
use crate::core::device::Console;
use crate::core::root::{Root, read_text};
use crate::diag::shown;
use crate::inputplumber;

const GO2_PIDS: [u16; 4] = [0x61EB, 0x61EC, 0x61ED, 0x61EE];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HidRecord {
    pub path: String,
    pub sysfs: String,
    pub pid: String,
    pub driver: String,
    pub devnum: String,
    pub identity: String,
}

impl HidRecord {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "sysfs": self.sysfs,
            "pid": self.pid,
            "driver": self.driver,
            "devnum": self.devnum,
            "identity": self.identity,
        })
    }
}

/// The class of a read from a device that is gone.
const DISCONNECTED: &str = "ControllerDisconnected";

pub(crate) trait PacketReader: Send {
    fn read_packet(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, Error>;
    #[cfg(unix)]
    fn borrowed_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        None
    }
}

pub(crate) trait ControllerHw: Send + Sync {
    fn hid_inventory(
        &self,
        root: &Root,
        console: Console,
    ) -> (Option<HidRecord>, Option<HidRecord>);
    fn busctl_text(&self, args: &[&str], timeout: Duration) -> Result<String, Error>;
    fn busctl_json(&self, args: &[&str]) -> Result<Value, Error>;
    /// The one hid-lenovo-go configuration interface of this console's controllers.
    fn imu_device(&self, root: &Root, console: Console) -> Result<PathBuf, Error>;
    /// Read an attribute below that device. A pad's own attribute is one command to the pad.
    fn read_attr(&self, device: &Path, name: &str) -> Result<String, Error>;
    /// `Ok` also when the pad did not answer in time: read it back.
    fn write_attr(&self, device: &Path, name: &str, value: &str) -> Result<(), Error>;
    /// Whether it may be written; `Err` when it is no plain file of that device. Sends nothing to the pads.
    fn attr_writable(&self, device: &Path, name: &str) -> Result<bool, Error>;
    fn sample_battery(
        &self,
        root: &Root,
        console: Console,
        physical: &HidRecord,
        timeout: Duration,
    ) -> Result<Option<Value>, Error>;
    fn open_stream(
        &self,
        root: &Root,
        console: Console,
        record: &HidRecord,
    ) -> Result<Box<dyn PacketReader>, Error>;
}

pub(crate) struct RealHw;

pub(super) fn virtual_target(console: Console) -> Option<(u16, &'static str)> {
    match console {
        Console::Go1 => Some((0x12FE, "Legion Go Controller")),
        Console::Go2 => Some((0x12FB, "Legion Go 2 Controller")),
        Console::GoS => None,
    }
}

pub(super) fn is_hidraw_name(name: &str) -> bool {
    name.strip_prefix("hidraw")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn is_go_hid_id(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("0003:") else {
        return false;
    };
    let mut parts = rest.split(':');
    let Some(vid) = parts.next() else {
        return false;
    };
    let Some(pid_inst) = parts.next() else {
        return false;
    };
    if parts.next().is_some() || !vid.eq_ignore_ascii_case("17EF") {
        return false;
    }
    let Some((pid, inst)) = pid_inst.split_once('.') else {
        return false;
    };
    let pid_ok = pid.len() == 4
        && pid[..3].eq_ignore_ascii_case("61E")
        && matches!(pid.as_bytes()[3].to_ascii_uppercase(), b'B'..=b'E');
    pid_ok && !inst.is_empty() && inst.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn parse_hid_id(value: &str) -> Option<(u16, u16)> {
    let mut parts = value.split(':');
    if parts.next()? != "0003" {
        return None;
    }
    let vid_s = parts.next()?;
    let pid_s = parts.next()?;
    if parts.next().is_some() || vid_s.len() != 8 || pid_s.len() != 8 {
        return None;
    }
    let vid = u32::from_str_radix(vid_s, 16).ok()?;
    let pid = u32::from_str_radix(pid_s, 16).ok()?;
    Some((u16::try_from(vid).ok()?, u16::try_from(pid).ok()?))
}

fn is_devnum(value: &str) -> bool {
    let Some((maj, min)) = value.split_once(':') else {
        return false;
    };
    !maj.is_empty()
        && maj.bytes().all(|b| b.is_ascii_digit())
        && !min.is_empty()
        && min.bytes().all(|b| b.is_ascii_digit())
}

fn read_small(path: &Path) -> Option<String> {
    read_text(path, 4096).ok()
}

fn check_regular(path: &Path, within: &Path) -> Result<PathBuf, Error> {
    let resolved = fs::canonicalize(path).map_err(|e| imu_err(shown(&e.into())))?;
    let boundary = fs::canonicalize(within).map_err(|e| imu_err(shown(&e.into())))?;
    if !resolved.starts_with(&boundary) {
        return Err(imu_err(
            "The IMU attribute resolves outside its checked sysfs device.",
        ));
    }
    let meta = fs::symlink_metadata(path).map_err(|e| imu_err(shown(&e.into())))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(imu_err("The IMU attribute is not a regular sysfs file."));
    }
    Ok(resolved)
}

fn read_attr(path: &Path, within: &Path) -> Result<String, Error> {
    let checked = check_regular(path, within)?;
    read_text(&checked, 512).map_err(|e| imu_err(shown(&e)))
}

fn write_attr(path: &Path, within: &Path, payload: &[u8]) -> Result<(), Error> {
    use std::io::Write;
    let checked = check_regular(path, within)?;
    let mut opts = fs::OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    let mut file = opts.open(&checked).map_err(|e| imu_err(shown(&e.into())))?;
    if !file
        .metadata()
        .map_err(|e| imu_err(shown(&e.into())))?
        .is_file()
    {
        return Err(imu_err("The controller attribute changed during access."));
    }
    taken(file.write(payload), payload.len())
}

/// Whether the driver took a value of this length. It can report a timeout for one the pad took: that is no refusal, and
/// the reads that follow every write decide.
pub(super) fn taken(written: std::io::Result<usize>, length: usize) -> Result<(), Error> {
    match written {
        Ok(written) if written == length => Ok(()),
        Ok(_) => Err(imu_err(
            "The kernel accepted only part of the controller setting.",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Ok(()),
        Err(error) => Err(imu_err(shown(&error.into()))),
    }
}

fn find_imu_device(root: &Root, console: Console) -> Result<PathBuf, Error> {
    if !matches!(console, Console::Go1 | Console::Go2) {
        return Err(imu_err(
            "IMU control is available only on the Lenovo Legion Go and Legion Go 2.",
        ));
    }
    let sys_root = fs::canonicalize(root.path("sys")).map_err(|e| imu_err(shown(&e.into())))?;
    let sys_devices =
        fs::canonicalize(root.path("sys/devices")).map_err(|e| imu_err(shown(&e.into())))?;
    let hid_dir = root.path("sys/bus/hid/devices");
    let entries = fs::read_dir(&hid_dir).map_err(|e| imu_err(shown(&e.into())))?;
    let mut matches = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_go_hid_id(name_str) {
            continue;
        }
        let Ok(device) = fs::canonicalize(entry.path()) else {
            continue;
        };
        if !device.starts_with(&sys_devices) {
            return Err(imu_err(
                "The controller resolves outside physical sysfs devices.",
            ));
        }
        let Ok(driver) = fs::canonicalize(device.join("driver")) else {
            continue;
        };
        if !driver.starts_with(&sys_root) {
            return Err(imu_err("The controller driver resolves outside sysfs."));
        }
        if driver.file_name().and_then(|s| s.to_str()) != Some("hid-lenovo-go") {
            continue;
        }
        let Some(parent) = device.parent() else {
            continue;
        };
        if read_attr(&parent.join("bInterfaceNumber"), &sys_root)
            .ok()
            .as_deref()
            != Some("02")
        {
            continue;
        }
        if console == Console::Go2
            && read_attr(&device.join("hardware_generation"), &device)
                .ok()
                .as_deref()
                != Some("2")
        {
            continue;
        }
        matches.push(device);
    }
    match matches.len() {
        0 => Err(imu_err(
            "A compatible Legion Go controller IMU was not found.",
        )),
        1 => Ok(matches.into_iter().next().unwrap()),
        _ => Err(imu_err(
            "More than one Legion Go controller IMU was found; none was selected.",
        )),
    }
}

#[cfg(unix)]
pub(super) struct HidrawReader {
    pub(super) file: fs::File,
}

#[cfg(unix)]
impl PacketReader for HidrawReader {
    fn read_packet(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, Error> {
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
        use std::io::Read;
        use std::os::fd::AsFd;

        let ms = u16::try_from(timeout.as_millis()).unwrap_or(u16::MAX);
        let mut fds = [PollFd::new(self.file.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, PollTimeout::from(ms)) {
            Ok(0) => return Ok(None),
            Ok(_) => {}
            Err(nix::errno::Errno::EINTR) => return Ok(None),
            Err(e) => return Err(Error::os(Some(e as i32), &e.to_string())),
        }
        let mut buf = [0u8; 256];
        match self.file.read(&mut buf) {
            Ok(0) => Err(Error::new(DISCONNECTED, "The controller disconnected.").into_refusal()),
            Ok(n) => Ok(Some(buf[..n].to_vec())),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(Error::from(e)),
        }
    }

    fn borrowed_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        use std::os::fd::AsFd;
        Some(self.file.as_fd())
    }
}

#[cfg(unix)]
fn open_hidraw_verified(
    hw: &RealHw,
    root: &Root,
    console: Console,
    record: &HidRecord,
) -> Result<HidrawReader, Error> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
    let valid_path = record
        .path
        .strip_prefix("/dev/hidraw")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
    if !valid_path {
        return Err(ctl_err("The controller identity could not be verified."));
    }
    let (phys, virt) = hw.hid_inventory(root, console);
    if phys.as_ref() != Some(record) && virt.as_ref() != Some(record) {
        return Err(ctl_err("The controller changed before the test started."));
    }
    let dev_path = root.path(&record.path);
    let mut opts = fs::OpenOptions::new();
    opts.read(true).custom_flags(
        (nix::fcntl::OFlag::O_NONBLOCK
            | nix::fcntl::OFlag::O_CLOEXEC
            | nix::fcntl::OFlag::O_NOFOLLOW)
            .bits(),
    );
    let file = opts.open(&dev_path)?;
    let meta = file.metadata()?;
    let (maj, min) = record
        .devnum
        .split_once(':')
        .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?)))
        .ok_or_else(|| ctl_err("The controller device node changed."))?;
    let expected_rdev = nix::sys::stat::makedev(maj, min);
    if !meta.file_type().is_char_device() || meta.rdev() != expected_rdev {
        return Err(ctl_err("The controller device node changed."));
    }
    Ok(HidrawReader { file })
}

impl ControllerHw for RealHw {
    fn hid_inventory(
        &self,
        root: &Root,
        console: Console,
    ) -> (Option<HidRecord>, Option<HidRecord>) {
        let Some(virt_target) = virtual_target(console) else {
            return (None, None);
        };
        let hid_class = root.path("sys/class/hidraw");
        let Ok(sys_devices) = fs::canonicalize(root.path("sys/devices")) else {
            return (None, None);
        };
        let uhid_prefix = sys_devices.join("virtual/misc/uhid");
        let Ok(entries) = fs::read_dir(&hid_class) else {
            return (None, None);
        };
        let mut physical = Vec::new();
        let mut virtual_recs = Vec::new();
        for entry in entries.flatten().take(128) {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !is_hidraw_name(name_str) {
                continue;
            }
            let Ok(device) = fs::canonicalize(entry.path().join("device")) else {
                continue;
            };
            if !device.starts_with(&sys_devices) {
                continue;
            }
            let uevent = read_small(&device.join("uevent")).unwrap_or_default();
            let mut hid_id = "";
            let mut hid_name = "";
            for line in uevent.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    if k == "HID_ID" {
                        hid_id = v;
                    } else if k == "HID_NAME" {
                        hid_name = v;
                    }
                }
            }
            let Some((vid, pid)) = parse_hid_id(hid_id) else {
                continue;
            };
            let driver = fs::canonicalize(device.join("driver"))
                .ok()
                .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
                .unwrap_or_default();
            let Some(devnum) = read_small(&entry.path().join("dev")) else {
                continue;
            };
            if !is_devnum(&devnum) {
                continue;
            }
            let pid_hex = format!("{pid:04x}");
            // the USB interface: a pad that leaves or comes changes the receiver's PID, not this
            let identity = device
                .parent()
                .map_or_else(String::new, |p| p.to_string_lossy().into_owned());
            let record = HidRecord {
                path: format!("/dev/{name_str}"),
                sysfs: device.to_string_lossy().into_owned(),
                pid: pid_hex,
                driver: driver.clone(),
                devnum,
                identity,
            };
            if vid == 0x17EF
                && GO2_PIDS.contains(&pid)
                && driver == "hid-lenovo-go"
                && device
                    .parent()
                    .and_then(|p| read_small(&p.join("bInterfaceNumber")))
                    .as_deref()
                    == Some("02")
            {
                physical.push(record.clone());
            }
            if vid == 0x28DE
                && (pid, hid_name) == virt_target
                && device.starts_with(&uhid_prefix)
                && matches!(driver.as_str(), "hid-steam" | "hid-generic")
            {
                virtual_recs.push(record);
            }
        }
        (
            if physical.len() == 1 {
                physical.into_iter().next()
            } else {
                None
            },
            if virtual_recs.len() == 1 {
                virtual_recs.into_iter().next()
            } else {
                None
            },
        )
    }

    fn busctl_text(&self, args: &[&str], timeout: Duration) -> Result<String, Error> {
        inputplumber::run_busctl(args, timeout)
    }

    fn busctl_json(&self, args: &[&str]) -> Result<Value, Error> {
        inputplumber::json_value(args)
    }

    fn imu_device(&self, root: &Root, console: Console) -> Result<PathBuf, Error> {
        find_imu_device(root, console)
    }

    fn read_attr(&self, device: &Path, name: &str) -> Result<String, Error> {
        read_attr(&device.join(name), device)
    }

    fn write_attr(&self, device: &Path, name: &str, value: &str) -> Result<(), Error> {
        write_attr(&device.join(name), device, value.as_bytes())
    }

    fn attr_writable(&self, device: &Path, name: &str) -> Result<bool, Error> {
        let checked = check_regular(&device.join(name), device)?;
        let mode = fs::metadata(&checked)
            .map_err(|e| imu_err(shown(&e.into())))?
            .permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            Ok(mode.mode() & 0o222 != 0)
        }
        #[cfg(not(unix))]
        Ok(!mode.readonly())
    }

    fn sample_battery(
        &self,
        root: &Root,
        console: Console,
        physical: &HidRecord,
        timeout: Duration,
    ) -> Result<Option<Value>, Error> {
        #[cfg(unix)]
        {
            let mut reader = open_hidraw_verified(self, root, console, physical)?;
            let deadline = std::time::Instant::now() + timeout;
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Ok(None);
                }
                let packet = reader.read_packet(remaining).map_err(|e| match e.name() {
                    DISCONNECTED => Error::new(
                        DISCONNECTED,
                        "The controller disconnected during the battery read.",
                    )
                    .into_refusal(),
                    _ => e,
                })?;
                if let Some(pkt) = packet
                    && let Some(sample) = parse_physical_report(&pkt)
                {
                    return Ok(Some(sample));
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (root, console, physical, timeout);
            Err(ctl_err(
                "The supported Legion Go controller is unavailable.",
            ))
        }
    }

    fn open_stream(
        &self,
        root: &Root,
        console: Console,
        record: &HidRecord,
    ) -> Result<Box<dyn PacketReader>, Error> {
        #[cfg(unix)]
        {
            let reader = open_hidraw_verified(self, root, console, record)?;
            Ok(Box::new(reader))
        }
        #[cfg(not(unix))]
        {
            let _ = (root, console, record);
            Err(ctl_err("The controller report endpoint is unavailable."))
        }
    }
}
