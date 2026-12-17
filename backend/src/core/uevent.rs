// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The kernel's device events (a charger, a pad or a driver that came or went), read from its netlink socket.
//!
//! An event is only a hint to look again: events get lost when the queue is full, so every user also checks from time
//! to time, and reads the state from /sys, never from the event.

use std::collections::BTreeMap;

/// One event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uevent {
    /// `add`, `remove`, `change`, `bind`...
    pub action: String,
    /// The device's path below /sys.
    pub path: String,
    /// `SUBSYSTEM`, `DEVNAME`, `HID_ID`...
    pub values: BTreeMap<String, String>,
}

impl Uevent {
    /// `add@/devices/...`, then `KEY=value` lines, all ended by a zero byte.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let mut parts = data.split(|b| *b == 0).map(String::from_utf8_lossy);
        let head = parts.next()?;
        let (action, path) = head.split_once('@')?;
        if action.is_empty() || !path.starts_with('/') {
            return None;
        }
        let values = parts
            .filter_map(|part| {
                let (key, value) = part.split_once('=')?;
                Some((key.to_owned(), value.to_owned()))
            })
            .collect();
        Some(Self {
            action: action.to_owned(),
            path: path.to_owned(),
            values,
        })
    }

    /// In place of events that got lost: it has no path and no subsystem.
    pub fn lost() -> Self {
        Self {
            action: "lost".to_owned(),
            path: String::new(),
            values: BTreeMap::new(),
        }
    }

    /// `power_supply`, `hid`, `hidraw`...
    pub fn subsystem(&self) -> &str {
        self.values.get("SUBSYSTEM").map_or("", String::as_str)
    }
}

/// The events from now on. Blocking: for a thread of [`super::Op::blocking`].
#[cfg(target_os = "linux")]
pub struct Uevents(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl Uevents {
    /// Begins to listen.
    pub fn open() -> std::io::Result<Self> {
        use nix::sys::socket::{
            AddressFamily, NetlinkAddr, SockFlag, SockProtocol, SockType, bind, socket,
        };
        use std::os::fd::AsRawFd;
        let fd = socket(
            AddressFamily::Netlink,
            SockType::Datagram,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            SockProtocol::NetlinkKObjectUEvent,
        )?;
        bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 1))?;
        Ok(Self(fd))
    }

    /// The next event ([`Uevent::lost`] when the queue was full), or `None` after `wait` without one.
    pub fn next(&self, wait: std::time::Duration) -> std::io::Result<Option<Uevent>> {
        use nix::errno::Errno;
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
        use nix::sys::socket::{NetlinkAddr, recvfrom};
        use std::os::fd::{AsFd, AsRawFd};
        let end = std::time::Instant::now() + wait;
        loop {
            let left = end.saturating_duration_since(std::time::Instant::now());
            let timeout = PollTimeout::try_from(left).unwrap_or(PollTimeout::MAX);
            match poll(
                &mut [PollFd::new(self.0.as_fd(), PollFlags::POLLIN)],
                timeout,
            ) {
                Ok(0) => return Ok(None),
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(e.into()),
            }
            let mut data = [0; 8192];
            match recvfrom::<NetlinkAddr>(self.0.as_raw_fd(), &mut data) {
                // port 0 is the kernel: a program may send to this socket too
                Ok((size, Some(from))) if from.pid() == 0 => {
                    if let Some(event) = Uevent::parse(&data[..size]) {
                        return Ok(Some(event));
                    }
                }
                Ok(_) | Err(Errno::EAGAIN | Errno::EINTR) => {}
                Err(Errno::ENOBUFS) => return Ok(Some(Uevent::lost())),
                Err(e) => return Err(e.into()),
            }
            if std::time::Instant::now() >= end {
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_gives_its_action_path_and_values() {
        let data = b"change@/devices/LNXSYSTM:00/power_supply/ACAD\0ACTION=change\0SUBSYSTEM=power_supply\0POWER_SUPPLY_ONLINE=1\0";
        let event = Uevent::parse(data).unwrap();
        assert_eq!(event.action, "change");
        assert_eq!(event.path, "/devices/LNXSYSTM:00/power_supply/ACAD");
        assert_eq!(event.subsystem(), "power_supply");
        assert_eq!(event.values["POWER_SUPPLY_ONLINE"], "1");
    }

    #[test]
    fn what_is_no_kernel_event_is_dropped() {
        for data in [
            &b""[..],
            b"\0",
            b"libudev\0\xfe\xed",
            b"@/x\0",
            b"add@x\0",
            b"\xff\xfe@",
        ] {
            assert_eq!(Uevent::parse(data), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn waiting_ends_in_time() {
        let events = Uevents::open().unwrap();
        let begin = std::time::Instant::now();
        while begin.elapsed() < std::time::Duration::from_millis(50) {
            events.next(std::time::Duration::from_millis(20)).unwrap();
        }
        assert!(begin.elapsed() < std::time::Duration::from_secs(2));
    }
}
