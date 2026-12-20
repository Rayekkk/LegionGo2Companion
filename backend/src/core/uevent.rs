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
    use proptest::prelude::*;

    use super::*;
    use crate::core::testing::random::{cases, damage};

    proptest! {
        #![proptest_config(cases(128))]

        #[test]
        fn one_damaged_value_leaves_the_others(
            action in "[a-z]{1,8}",
            path in "/[!-~]{0,30}",
            values in prop::collection::btree_map("[A-Z_]{1,8}", "[ -~]{0,12}", 0..5),
            junk in "[^=\0]{0,8}",
        ) {
            let mut data = format!("{action}@{path}\0{junk}\0").into_bytes();
            for (key, value) in &values {
                data.extend(format!("{key}={value}\0").bytes());
            }
            prop_assert_eq!(Uevent::parse(&data), Some(Uevent { action, path, values }));
        }

        #[test]
        fn a_cut_or_damaged_event_gives_only_what_it_holds(
            damage in damage(), any in prop::collection::vec(any::<u8>(), 0..40)
        ) {
            let good = b"bind@/devices/0003:17EF:61EB.0001\0SUBSYSTEM=hid\0HID_ID=0003:000017EF:000061EB\0";
            for data in [damage.of(good), any] {
                let text = String::from_utf8_lossy(&data).into_owned();
                let Some(event) = Uevent::parse(&data) else { continue };
                prop_assert!(!event.action.is_empty() && event.path.starts_with('/'));
                let head = format!("{}@{}", event.action, event.path);
                prop_assert!(text.starts_with(&head));
                for (key, value) in &event.values {
                    let line = format!("{key}={value}");
                    prop_assert!(text.contains(&line));
                }
            }
        }
    }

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
    #[ignore = "needs root, to ask the kernel for an event"]
    fn owners_an_event_of_the_kernel_arrives() {
        use std::time::Duration;
        crate::core::testing::run(async {
            let events = Uevents::open().unwrap();
            std::fs::write("/sys/class/net/lo/uevent", "change").unwrap();
            let found = async { while events.next().await.unwrap().subsystem() != "net" {} };
            tokio::time::timeout(Duration::from_secs(60), found)
                .await
                .unwrap();
        });
    }

    /// Sockets anyone may open in the place of the kernel's events, which only root can cause.
    #[cfg(target_os = "linux")]
    mod sockets {
        use std::os::fd::{AsRawFd, OwnedFd};
        use std::time::Duration;

        use nix::errno::Errno;
        use nix::sys::socket::{
            AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType, bind,
            getsockname, recvfrom, sendto, setsockopt, socket, sockopt,
        };

        use super::super::*;
        use crate::core::testing::run;

        fn netlink(protocol: SockProtocol) -> OwnedFd {
            let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
            let family = AddressFamily::Netlink;
            let fd = socket(family, SockType::Datagram, flags, protocol).unwrap();
            bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 0)).unwrap();
            fd
        }

        fn events(fd: OwnedFd) -> Uevents {
            let socket = std::os::unix::net::UnixDatagram::from(fd);
            Uevents(tokio::net::UnixDatagram::from_std(socket).unwrap())
        }

        #[test]
        fn what_another_program_sends_is_no_event() {
            run(async {
                let fd = netlink(SockProtocol::NetlinkUserSock);
                let raw = fd.as_raw_fd();
                let to: NetlinkAddr = getsockname(raw).unwrap();
                let events = events(fd);
                let program = netlink(SockProtocol::NetlinkUserSock);
                let forged = b"remove@/devices/pad\0SUBSYSTEM=hid\0";
                sendto(program.as_raw_fd(), forged, &to, MsgFlags::empty()).unwrap();
                // the clock is paused: this ends when nothing is left to read
                let next = tokio::time::timeout(Duration::from_secs(1), events.next()).await;
                assert!(next.is_err(), "{next:?}");
                let left = recvfrom::<NetlinkAddr>(raw, &mut [0; 64]);
                assert_eq!(left.unwrap_err(), Errno::EAGAIN, "it was read");
            });
        }

        #[test]
        fn a_full_queue_gives_a_lost_event() {
            run(async {
                let fd = netlink(SockProtocol::NetlinkRoute);
                setsockopt(&fd, sockopt::RcvBuf, &1).unwrap();
                // each message of an unknown type is answered with an error nobody reads
                let mut message = [0; 16];
                message[0] = 16; // the length
                message[4] = 0xff; // the type
                message[5] = 0xff;
                message[6] = 1; // a request
                for _ in 0..64 {
                    let kernel = NetlinkAddr::new(0, 0);
                    sendto(fd.as_raw_fd(), &message, &kernel, MsgFlags::empty()).unwrap();
                }
                assert_eq!(events(fd).next().await.unwrap(), Uevent::lost());
            });
        }

        #[test]
        fn a_socket_that_fails_is_an_error() {
            run(async {
                tokio::time::resume(); // a loop that never ends would keep a paused clock still
                let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
                let unconnected = socket(AddressFamily::Unix, SockType::Stream, flags, None);
                let events = events(unconnected.unwrap());
                let next = tokio::time::timeout(Duration::from_secs(60), events.next());
                let error = next.await.unwrap().unwrap_err();
                assert_eq!(error.raw_os_error(), Some(Errno::EINVAL as i32));
            });
        }
    }
}
