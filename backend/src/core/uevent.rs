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

/// The events from now on. Waiting for one costs nothing: the event loop wakes only when one comes.
#[cfg(target_os = "linux")]
pub struct Uevents(tokio::net::UnixDatagram);

#[cfg(target_os = "linux")]
impl Uevents {
    /// Begins to listen (on the event loop).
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
        // only waited on and read with recvfrom below: tokio has no type for netlink, and its AsyncFd needs `unsafe`
        let socket = std::os::unix::net::UnixDatagram::from(fd);
        Ok(Self(tokio::net::UnixDatagram::from_std(socket)?))
    }

    /// The next event, or [`Uevent::lost`] when the queue was full.
    pub async fn next(&self) -> std::io::Result<Uevent> {
        use nix::errno::Errno;
        use nix::sys::socket::{NetlinkAddr, recvfrom};
        use std::os::fd::AsRawFd;
        use tokio::io::Interest;
        loop {
            let mut data = [0; 8192];
            let fd = self.0.as_raw_fd();
            let mut read = || Ok(recvfrom::<NetlinkAddr>(fd, &mut data)?);
            match self.0.async_io(Interest::READABLE, &mut read).await {
                // port 0 is the kernel: a program may send to this socket too
                Ok((size, Some(from))) if from.pid() == 0 => {
                    if let Some(event) = Uevent::parse(&data[..size]) {
                        return Ok(event);
                    }
                }
                Ok(_) => {}
                Err(e) if e.raw_os_error() == Some(Errno::ENOBUFS as i32) => {
                    return Ok(Uevent::lost());
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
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

    /// Only root may ask the kernel for an event.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_event_of_the_kernel_arrives() {
        use std::time::Duration;
        crate::core::testing::run(async {
            let events = Uevents::open().unwrap();
            if std::fs::write("/sys/class/net/lo/uevent", "change").is_err() {
                return;
            }
            let found = async { while events.next().await.unwrap().subsystem() != "net" {} };
            tokio::time::timeout(Duration::from_secs(60), found)
                .await
                .unwrap();
        });
    }
}
