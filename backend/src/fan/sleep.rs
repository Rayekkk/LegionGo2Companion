// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The fan goes back to the firmware before the console sleeps: a delay inhibitor of login1 and its signal, over a
//! connection of our own to the system bus. The static program cannot load libsystemd, and `busctl` cannot hold an
//! inhibitor, so the few D-Bus messages this takes are written here.

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::io::IoSliceMut;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use dk::Error;
use nix::errno::Errno;
use nix::sys::socket::{ControlMessageOwned, MsgFlags, recvmsg, send};

use super::ec::{fault, outcome_of, pause, retry};
use super::hw::{monotonic, readable};

/// Looked at on every round of the guardian and its backup.
pub trait SleepGuard {
    /// An error as soon as the console wants to sleep, or this protection is gone.
    fn check(&mut self) -> Result<(), Error>;
}

const LOGIN: &str = "org.freedesktop.login1";
const LOGIN_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
/// For one call, its answer included.
const CALL_S: f64 = 1.0;
/// Far more than any message used here.
const LONGEST: usize = 128 * 1024;

/// The delay inhibitor, held until this is dropped: after the last readback of a released fan.
pub struct Login {
    bus: Bus,
    owner: String,
    _inhibitor: OwnedFd,
}

impl Login {
    /// `socket`: the system bus. A console that already goes to sleep is a pause.
    pub fn open(socket: &Path) -> Result<Self, Error> {
        let mut bus = Bus::open(socket)?;
        let sleep = format!(
            "type='signal',sender='{LOGIN}',path='{LOGIN_PATH}',interface='{MANAGER}',member='PrepareForSleep'"
        );
        let owner = format!(
            "type='signal',sender='{BUS}',path='{BUS_PATH}',interface='{BUS}',member='NameOwnerChanged',arg0='{LOGIN}'"
        );
        bus.call(BUS, BUS_PATH, BUS, "AddMatch", &[&sleep])?;
        bus.call(BUS, BUS_PATH, BUS, "AddMatch", &[&owner])?;
        let reply = bus.call(BUS, BUS_PATH, BUS, "GetNameOwner", &[LOGIN])?;
        let owner = reply.reader("s").and_then(|mut body| body.string());
        let owner = owner.filter(|name| !name.is_empty());
        let owner = owner.ok_or_else(|| fault("Missing login1 owner; fan control remains off."))?;
        let why = "Release custom fan override before sleep";
        let arguments = ["sleep", "LegionGo2Companion", why, "delay"];
        let mut reply = bus.call(LOGIN, LOGIN_PATH, MANAGER, "Inhibit", &arguments)?;
        let index = reply.reader("h").and_then(|mut body| body.u32());
        let held = index.filter(|i| (*i as usize) < reply.files.len());
        let held = held.ok_or_else(|| fault("Missing fan sleep delay inhibitor."))?;
        let inhibitor = reply.files.swap_remove(held as usize);
        // a sleep that was already being prepared sends no signal any more
        let properties = "org.freedesktop.DBus.Properties";
        let asked = [MANAGER, "PreparingForSleep"];
        let reply = bus.call(LOGIN, LOGIN_PATH, properties, "Get", &asked)?;
        let preparing = reply.reader("v").and_then(|mut body| {
            (body.signature()? == "b").then_some(())?;
            body.u32()
        });
        if preparing != Some(0) {
            return Err(preparing_sleep());
        }
        let mut login = Self {
            bus,
            owner,
            _inhibitor: inhibitor,
        };
        login.check()?;
        Ok(login)
    }
}

fn preparing_sleep() -> Error {
    pause("Sleep is preparing; fan control remains off.")
}

impl SleepGuard for Login {
    fn check(&mut self) -> Result<(), Error> {
        for _ in 0..16 {
            let Some(message) = self.bus.next(0.0)? else {
                return Ok(());
            };
            if message.is_signal(BUS, "NameOwnerChanged") {
                let name = message.reader("sss").and_then(|mut body| body.string());
                if name.is_none_or(|name| name == LOGIN) {
                    return Err(pause(
                        "login1 restarted; fan sleep protection must be renewed.",
                    ));
                }
            }
            if message.is_signal(MANAGER, "PrepareForSleep") {
                if message.sender != self.owner {
                    return Err(fault(
                        "Unexpected sleep signal owner; fan control withdrawn.",
                    ));
                }
                if message.reader("b").and_then(|mut body| body.u32()) != Some(0) {
                    return Err(pause(
                        "Suspend requested; firmware automatic restored before sleep.",
                    ));
                }
            }
        }
        Err(fault("Fan sleep event queue exceeded its bounded budget."))
    }
}

/// The class follows the errno: a bus that went away is a pause, a slow one worth a retry.
fn unavailable(errno: Errno) -> Error {
    let number = errno as i32;
    let text = format!("[Errno {number}] Fan suspend protection is unavailable.");
    match outcome_of(&Error::os(Some(number), "")) {
        "pause" => pause(text),
        "retry" => retry(text),
        _ => fault(text),
    }
}

/// A refusal of the other side as an errno, as libsystemd translates the few that can come here.
fn refused(name: &str) -> Error {
    unavailable(match name {
        // login1 gives out no inhibitors while a sleep is under way
        "org.freedesktop.login1.OperationInProgress" => return preparing_sleep(),
        "org.freedesktop.DBus.Error.AccessDenied" => Errno::EACCES,
        "org.freedesktop.DBus.Error.ServiceUnknown" => Errno::EHOSTUNREACH,
        "org.freedesktop.DBus.Error.NameHasNoOwner" => Errno::ENXIO,
        "org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Timeout" => {
            Errno::ETIMEDOUT
        }
        _ => Errno::EIO,
    })
}

/// A connection to the system bus.
struct Bus {
    socket: UnixStream,
    serial: u32,
    /// Read, but not yet a whole message.
    buffer: Vec<u8>,
    files: Vec<OwnedFd>,
    /// Signals that came while a call waited for its answer.
    waiting: VecDeque<Message>,
}

impl Bus {
    fn open(path: &Path) -> Result<Self, Error> {
        let io = |e: std::io::Error| unavailable(Errno::from_raw(e.raw_os_error().unwrap_or(5)));
        let mut bus = Self {
            socket: UnixStream::connect(path).map_err(io)?,
            serial: 0,
            buffer: vec![],
            files: vec![],
            waiting: VecDeque::new(),
        };
        let deadline = monotonic() + CALL_S;
        let uid = nix::unistd::geteuid().to_string();
        let uid: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
        bus.write(format!("\0AUTH EXTERNAL {uid}\r\n").as_bytes())?;
        bus.expect("OK ", deadline)?;
        bus.write(b"NEGOTIATE_UNIX_FD\r\n")?;
        bus.expect("AGREE_UNIX_FD", deadline)?;
        bus.write(b"BEGIN\r\n")?;
        bus.call(BUS, BUS_PATH, BUS, "Hello", &[])?;
        Ok(bus)
    }

    fn write(&self, data: &[u8]) -> Result<(), Error> {
        let flags = MsgFlags::MSG_NOSIGNAL | MsgFlags::MSG_DONTWAIT;
        match send(self.socket.as_raw_fd(), data, flags) {
            Ok(count) if count == data.len() => Ok(()),
            Ok(_) => Err(unavailable(Errno::EIO)),
            Err(errno) => Err(unavailable(errno)),
        }
    }

    /// One line of the greeting.
    fn expect(&mut self, start: &str, deadline: f64) -> Result<(), Error> {
        loop {
            if let Some(end) = self.buffer.windows(2).position(|pair| pair == b"\r\n") {
                let line: Vec<u8> = self.buffer.drain(..end + 2).collect();
                return match line.starts_with(start.as_bytes()) {
                    true => Ok(()),
                    false => Err(unavailable(Errno::EACCES)),
                };
            }
            if !self.fill(deadline - monotonic())? {
                return Err(unavailable(Errno::ETIMEDOUT));
            }
        }
    }

    /// Read what has come, waiting this long for the first byte; `false`: nothing.
    fn fill(&mut self, seconds: f64) -> Result<bool, Error> {
        if !readable(self.socket.as_fd(), seconds)? {
            return Ok(false);
        }
        let mut data = [0; 4096];
        let mut space = nix::cmsg_space!([std::os::fd::RawFd; 8]);
        let flags = MsgFlags::MSG_DONTWAIT | MsgFlags::MSG_CMSG_CLOEXEC;
        let mut parts = [IoSliceMut::new(&mut data)];
        let fd = self.socket.as_raw_fd();
        let got = match recvmsg::<()>(fd, &mut parts, Some(&mut space), flags) {
            Err(Errno::EAGAIN) => return Ok(false),
            got => got.map_err(unavailable)?,
        };
        let count = got.bytes;
        for control in got.cmsgs().map_err(unavailable)? {
            if let ControlMessageOwned::ScmRights(files) = control {
                for file in files {
                    self.files.push(legion_sys::own_fd(file)?);
                }
            }
        }
        if count == 0 {
            return Err(unavailable(Errno::ECONNRESET));
        }
        self.buffer.extend_from_slice(&data[..count]);
        Ok(true)
    }

    /// The next message, waiting this long for it.
    fn next(&mut self, seconds: f64) -> Result<Option<Message>, Error> {
        if let Some(message) = self.waiting.pop_front() {
            return Ok(Some(message));
        }
        self.read(monotonic() + seconds)
    }

    fn read(&mut self, deadline: f64) -> Result<Option<Message>, Error> {
        loop {
            let size = match self.buffer.len() >= 16 {
                true => Message::size(&self.buffer).ok_or_else(|| unavailable(Errno::EBADMSG))?,
                false => usize::MAX,
            };
            if self.buffer.len() >= size {
                let data: Vec<u8> = self.buffer.drain(..size).collect();
                let message = Message::parse(&data, &mut self.files);
                return message.map(Some).ok_or_else(|| unavailable(Errno::EBADMSG));
            }
            if !self.fill(deadline - monotonic())? {
                return Ok(None);
            }
        }
    }

    /// A method whose arguments are all strings.
    fn call(
        &mut self,
        to: &str,
        path: &str,
        interface: &str,
        member: &str,
        arguments: &[&str],
    ) -> Result<Message, Error> {
        self.serial += 1;
        let deadline = monotonic() + CALL_S;
        self.write(&method(self.serial, to, path, interface, member, arguments))?;
        while let Some(message) = self.read(deadline)? {
            match message.kind {
                METHOD_RETURN if message.reply_to == self.serial => return Ok(message),
                ERROR if message.reply_to == self.serial => return Err(refused(&message.error)),
                _ => self.waiting.push_back(message),
            }
            if self.waiting.len() > 64 {
                break;
            }
        }
        Err(unavailable(Errno::ETIMEDOUT))
    }
}

const METHOD_RETURN: u8 = 2;
const ERROR: u8 = 3;
const SIGNAL: u8 = 4;

fn pad(data: &mut Vec<u8>, to: usize) {
    data.resize(data.len().next_multiple_of(to), 0);
}

fn put(data: &mut Vec<u8>, text: &str) {
    pad(data, 4);
    data.extend((text.len() as u32).to_le_bytes());
    data.extend(text.as_bytes());
    data.push(0);
}

/// A method call on the wire.
fn method(
    serial: u32,
    to: &str,
    path: &str,
    interface: &str,
    member: &str,
    arguments: &[&str],
) -> Vec<u8> {
    let mut body = vec![];
    for argument in arguments {
        put(&mut body, argument);
    }
    let mut fields = vec![];
    for (code, kind, value) in [
        (1, b'o', path),
        (2, b's', interface),
        (3, b's', member),
        (6, b's', to),
    ] {
        pad(&mut fields, 8);
        fields.extend([code, 1, kind, 0]);
        put(&mut fields, value);
    }
    if !arguments.is_empty() {
        pad(&mut fields, 8);
        fields.extend([8, 1, b'g', 0, arguments.len() as u8]);
        fields.extend("s".repeat(arguments.len()).bytes());
        fields.push(0);
    }
    let mut data = vec![b'l', 1, 0, 1];
    for number in [body.len() as u32, serial, fields.len() as u32] {
        data.extend(number.to_le_bytes());
    }
    data.extend(fields);
    pad(&mut data, 8);
    data.extend(body);
    data
}

/// What came from the bus.
#[derive(Debug, Default)]
struct Message {
    kind: u8,
    reply_to: u32,
    interface: String,
    member: String,
    error: String,
    sender: String,
    signature: String,
    body: Vec<u8>,
    little: bool,
    files: Vec<OwnedFd>,
}

impl Message {
    /// How long the message at the start of this data is.
    fn size(data: &[u8]) -> Option<usize> {
        let mut header = Reader::new(data, matches!(data[0], b'l'));
        header.at = 4;
        let (body, _serial, fields) = (header.u32()?, header.u32()?, header.u32()?);
        let size = (16 + fields as usize).next_multiple_of(8) + body as usize;
        (matches!(data[0], b'l' | b'B') && size <= LONGEST).then_some(size)
    }

    fn parse(data: &[u8], files: &mut Vec<OwnedFd>) -> Option<Self> {
        let mut message = Self {
            kind: data[1],
            little: data[0] == b'l',
            ..Self::default()
        };
        let mut header = Reader::new(data, message.little);
        header.at = 12;
        let end = 16 + header.u32()? as usize;
        while header.at < end {
            header.align(8);
            let code = header.byte()?;
            match header.signature()?.as_str() {
                "u" => {
                    let value = header.u32()?;
                    match code {
                        5 => message.reply_to = value,
                        9 => {
                            let count = (value as usize).min(files.len());
                            message.files = files.drain(..count).collect();
                        }
                        _ => {}
                    }
                }
                kind @ ("s" | "o" | "g") => {
                    let value = match kind {
                        "g" => header.signature()?,
                        _ => header.string()?,
                    };
                    match code {
                        2 => message.interface = value,
                        3 => message.member = value,
                        4 => message.error = value,
                        7 => message.sender = value,
                        8 => message.signature = value,
                        _ => {}
                    }
                }
                _ => return None,
            }
        }
        message.body = data.get(end.next_multiple_of(8)..)?.to_vec();
        Some(message)
    }

    fn is_signal(&self, interface: &str, member: &str) -> bool {
        self.kind == SIGNAL && self.interface == interface && self.member == member
    }

    /// The body, when it starts with these types.
    fn reader(&self, signature: &str) -> Option<Reader<'_>> {
        self.signature
            .starts_with(signature)
            .then(|| Reader::new(&self.body, self.little))
    }
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
    little: bool,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], little: bool) -> Self {
        Self {
            data,
            at: 0,
            little,
        }
    }

    fn align(&mut self, to: usize) {
        self.at = self.at.next_multiple_of(to);
    }

    fn byte(&mut self) -> Option<u8> {
        self.at += 1;
        self.data.get(self.at - 1).copied()
    }

    /// Also a boolean and the index of a descriptor.
    fn u32(&mut self) -> Option<u32> {
        self.align(4);
        let bytes: [u8; 4] = self.data.get(self.at..self.at + 4)?.try_into().ok()?;
        self.at += 4;
        Some(match self.little {
            true => u32::from_le_bytes(bytes),
            false => u32::from_be_bytes(bytes),
        })
    }

    fn text(&mut self, length: usize) -> Option<String> {
        let text = self.data.get(self.at..self.at.checked_add(length)?)?;
        self.at += length + 1;
        String::from_utf8(text.to_vec()).ok()
    }

    fn string(&mut self) -> Option<String> {
        let length = self.u32()?;
        self.text(length as usize)
    }

    fn signature(&mut self) -> Option<String> {
        let length = self.byte()?;
        self.text(length.into())
    }
}
