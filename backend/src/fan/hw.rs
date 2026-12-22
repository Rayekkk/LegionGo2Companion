// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What the guardian, its backup and the plugin's own reading share: `/dev/port`, the temperature sensors, who else
//! uses the ports, the lock of the one owner and the files of a session.

use std::collections::BTreeSet;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use dk::{Error, Map, Value, json};
use nix::errno::Errno;
use nix::fcntl::OFlag;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{MsgFlags, recv, send};

use super::ec::{Ports, fault, retry};
use super::sleep::{Login, SleepGuard};
use crate::core::Root;
use crate::core::store::{Replace, write_file};
use crate::diag::{Diag, Key};

/// How often the sensors are read, and how long that may take.
pub const SAMPLE_S: f64 = 0.25;
/// (BIOS, EC) pairs tested on a console before the self-test existed.
const VALIDATED: [(&str, &str); 1] = [("RRCN16WW", "1.16")];
const RUNTIME: &str = "run/legiongo2companion-fan";
/// Outside Decky's settings folder, which Decky gives to the desktop user at every load.
const FIRMWARE_FILE: &str = "var/lib/legiongo2companion-fan/fan_firmware.json";

/// The longest waits of a session; tests shorten them.
#[derive(Clone, Copy)]
pub struct Times {
    /// A raised target has to be followed within this time (self-test of a new BIOS/EC pair).
    pub self_test: f64,
    /// Until a slow fan counts as stalled after its start.
    pub tach_grace: f64,
    /// Until a fan that was told to stop has to stand.
    pub stop_settle: f64,
}

impl Times {
    pub const REAL: Self = Self {
        self_test: 15.0,
        tach_grace: 12.0,
        stop_settle: 20.0,
    };
}

/// What tests replace: where the files are, the ports, and how one of the two processes is started.
pub trait Host: Send + Sync {
    fn root(&self) -> Root;
    fn ports(&self) -> Result<Box<dyn Ports>, Error>;
    /// `fan-guardian` or `fan-backup` with its arguments.
    fn program(&self, role: &str, args: &[String]) -> Command;
    fn sleep(&self) -> Result<Box<dyn SleepGuard>, Error> {
        let bus = self.root().path("run/dbus/system_bus_socket");
        Ok(Box::new(Login::open(&bus)?))
    }
    fn times(&self) -> Times {
        Times::REAL
    }
}

/// The console.
pub struct Console;

impl Host for Console {
    fn root(&self) -> Root {
        Root::system()
    }

    fn ports(&self) -> Result<Box<dyn Ports>, Error> {
        Ok(Box::new(DevPort::open(&self.root().path("dev/port"))?))
    }

    /// This very program through `/proc/self/exe`, which still opens it after Decky deleted the plugin's folder or an
    /// update put another version there: a session never mixes two versions and never misses its backup.
    fn program(&self, role: &str, args: &[String]) -> Command {
        let mut command = Command::new("/proc/self/exe");
        command.arg(role).args(args);
        command
    }
}

/// `/dev/port`: the offset is the port, one byte is one access.
pub struct DevPort(File);

impl DevPort {
    pub fn open(path: &Path) -> Result<Self, Error> {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .custom_flags(OFlag::O_NOFOLLOW.bits());
        Ok(Self(options.open(path)?))
    }
}

impl Ports for DevPort {
    fn read(&mut self, port: u16) -> Result<u8, Error> {
        let mut byte = [0];
        match self.0.read_at(&mut byte, port.into())? {
            1 => Ok(byte[0]),
            _ => Err(retry("Short EC port read.")),
        }
    }

    fn write(&mut self, port: u16, value: u8) -> Result<(), Error> {
        match self.0.write_at(&[value], port.into())? {
            1 => Ok(()),
            _ => Err(retry("Short EC port write.")),
        }
    }

    fn try_lock(&mut self) -> Result<bool, Error> {
        try_lock(&self.0)
    }

    fn unlock(&mut self) -> Result<(), Error> {
        Ok(self.0.unlock()?)
    }
}

/// `flock` without waiting; `false`: someone else has it.
pub fn try_lock(file: &File) -> Result<bool, Error> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// CLOCK_MONOTONIC in seconds: the same clock in every process, which the session's files rely on.
pub fn monotonic() -> f64 {
    use nix::time::{ClockId, clock_gettime};
    let now = clock_gettime(ClockId::CLOCK_MONOTONIC).map(Duration::from);
    now.unwrap_or_default().as_secs_f64()
}

/// In a process without an event loop.
pub fn sleep(seconds: f64) {
    std::thread::sleep(Duration::from_secs_f64(seconds));
}

/// Whether there is something to read (also an end) within this many seconds.
pub fn readable(fd: BorrowedFd, seconds: f64) -> Result<bool, Error> {
    let ms = (seconds.max(0.0) * 1000.0).ceil() as i32;
    let timeout = PollTimeout::try_from(ms).unwrap_or(PollTimeout::ZERO);
    match poll(&mut [PollFd::new(fd, PollFlags::POLLIN)], timeout) {
        Ok(count) => Ok(count > 0),
        Err(Errno::EINTR) => Ok(false),
        Err(errno) => Err(os(errno)),
    }
}

pub fn os(errno: Errno) -> Error {
    Error::os(Some(errno as i32), "")
}

/// The packets between the plugin and the guardian (a SEQPACKET socket, one JSON object each, never waiting).
pub struct Channel(pub OwnedFd);

impl Channel {
    pub fn pair() -> Result<(Self, Self), Error> {
        use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
        let (family, kind) = (AddressFamily::Unix, SockType::SeqPacket);
        let (a, b) = socketpair(family, kind, None, SockFlag::SOCK_CLOEXEC).map_err(os)?;
        Ok((Self(a), Self(b)))
    }

    pub fn send(&self, value: &Value) -> Result<(), Error> {
        let flags = MsgFlags::MSG_DONTWAIT | MsgFlags::MSG_NOSIGNAL;
        send(self.0.as_raw_fd(), value.to_string().as_bytes(), flags).map_err(os)?;
        Ok(())
    }

    /// The next packet; `None`: the other side is gone.
    pub fn receive(&self) -> Result<Option<Vec<u8>>, Error> {
        let mut data = vec![0; 16384];
        let count = recv(self.0.as_raw_fd(), &mut data, MsgFlags::MSG_DONTWAIT).map_err(os)?;
        data.truncate(count);
        Ok((count > 0).then_some(data))
    }

    /// Nothing more will be sent: the guardian releases the fan and ends.
    pub fn finish(&self) -> Result<(), Error> {
        use nix::sys::socket::{Shutdown, shutdown};
        shutdown(self.0.as_raw_fd(), Shutdown::Write).map_err(os)
    }

    pub fn readable(&self, seconds: f64) -> Result<bool, Error> {
        readable(self.0.as_fd(), seconds)
    }
}

/// The APU's two temperature sensors, kept open.
pub struct Sensors {
    files: Vec<(&'static str, File)>,
    /// About the last reading, for a fault's record.
    pub last: Map<String, Value>,
}

/// What both sensors said, in °C.
#[derive(Clone)]
pub struct Temperatures(Vec<(&'static str, f64)>);

impl Temperatures {
    pub fn highest(&self) -> f64 {
        self.0.iter().map(|(_, t)| *t).fold(f64::MIN, f64::max)
    }

    pub fn to_json(&self) -> Value {
        Value::Object(
            self.0
                .iter()
                .map(|(k, t)| ((*k).into(), json!(t)))
                .collect(),
        )
    }
}

impl Sensors {
    /// A device that goes away while they are listed (a graphics card being unplugged) is worth another try.
    pub fn open(root: &Root) -> Result<Self, Error> {
        Self::find(root).map_err(|error| match error.is_os() {
            true => retry(format!("APU temperature sensors: {}.", error.shown())),
            false => error,
        })
    }

    fn find(root: &Root) -> Result<Self, Error> {
        let (mut cpus, mut gpus) = (vec![], vec![]);
        for entry in std::fs::read_dir(root.path("sys/class/hwmon"))? {
            let folder = entry?.path();
            match std::fs::read_to_string(folder.join("name"))?.trim() {
                "k10temp" => cpus.push(folder),
                "amdgpu" => gpus.push(folder),
                _ => {}
            }
        }
        if gpus.len() > 1 {
            // an external card is an amdgpu too; the driver shows the VDDNB rail only for graphics inside an APU
            gpus.retain(|folder| {
                std::fs::read_to_string(folder.join("in1_label")).is_ok_and(|l| l.trim() == "vddnb")
            });
            if gpus.is_empty() {
                return Err(fault("Ambiguous APU temperature sensors."));
            }
        }
        if cpus.len() > 1 || gpus.len() > 1 {
            return Err(fault("Ambiguous APU temperature sensors."));
        }
        let (Some(cpu), Some(gpu)) = (cpus.pop(), gpus.pop()) else {
            return Err(retry("Both independent APU sensors are required."));
        };
        Ok(Self {
            files: vec![
                ("k10temp", File::open(cpu.join("temp1_input"))?),
                ("amdgpu", File::open(gpu.join("temp1_input"))?),
            ],
            last: Map::new(),
        })
    }

    pub fn read(&mut self) -> Result<Temperatures, Error> {
        let began = monotonic();
        self.last = Map::new();
        self.note("sensor_started_at", json!(began));
        let values = self.read_all();
        let finished = monotonic();
        self.note("sensor_finished_at", json!(finished));
        self.note("acquisition_ms", json!((finished - began) * 1000.0));
        let values = values?;
        if finished - began > SAMPLE_S {
            self.note("code", json!("sensor_acquisition_timeout"));
            return Err(retry("Stale/slow APU temperature acquisition."));
        }
        Ok(values)
    }

    fn note(&mut self, key: &str, value: Value) {
        self.last.insert(key.into(), value);
    }

    fn read_all(&mut self) -> Result<Temperatures, Error> {
        let mut values = vec![];
        for i in 0..self.files.len() {
            let name = self.files[i].0;
            self.note("sensor_name", json!(name));
            self.note("code", json!("sensor_io"));
            let mut data = [0; 64];
            let count = self.files[i].1.read_at(&mut data, 0);
            let count = count.map_err(|_| retry("APU temperature read failed."))?;
            self.note("code", json!("sensor_value_format"));
            let text = String::from_utf8_lossy(&data[..count]);
            let raw: i64 = text.trim().parse().map_err(|_| {
                Error::new(dk::INVALID, "The APU temperature is not a whole number.")
            })?;
            let temperature = raw as f64 / 1000.0;
            let channel = match name {
                "k10temp" => "cpu_temperature",
                _ => "gpu_temperature",
            };
            self.note(channel, json!(temperature));
            self.note("code", json!("sensor_range"));
            if !(10.0..=105.0).contains(&temperature) {
                return Err(fault("Invalid APU temperature reading."));
            }
            values.push((name, temperature));
        }
        self.last.shift_remove("code");
        self.last.shift_remove("sensor_name");
        Ok(Temperatures(values))
    }
}

/// Names of the `/proc/ioports` entries over the EC's index ports 0x4E-0x4F. A PCI bus window is no driver.
pub fn ec_port_claims(ioports: &str) -> Vec<String> {
    let number = |text: &str| i64::from_str_radix(text.trim(), 16).ok();
    let claim = |line: &str| {
        let (range, name) = line.trim().split_once(':').unwrap_or((line, ""));
        let (low, high) = range.split_once('-')?;
        let overlaps = number(low)? <= 0x4F && number(high)? >= 0x4E;
        let name = name.trim();
        (overlaps && !name.starts_with("PCI Bus ")).then(|| name.to_owned())
    };
    ioports.lines().filter_map(claim).collect()
}

/// Call `found` with the pid of every other process that has `/dev/port` open until it says `false`; after half a
/// second the scan gives up.
fn port_holders(root: &Root, mut found: impl FnMut(u32) -> bool) -> Result<(), Error> {
    let began = Instant::now();
    let port = root.path("dev/port");
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    for entry in std::fs::read_dir(root.path("proc"))? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        match std::fs::read_dir(entry.path().join("fd")) {
            Err(e) if gone(&e) => {}
            Err(e) => return Err(e.into()),
            Ok(descriptors) => {
                for descriptor in descriptors {
                    match descriptor.and_then(|d| std::fs::read_link(d.path())) {
                        Ok(target) if target == port => {
                            if !found(pid) {
                                return Ok(());
                            }
                            break;
                        }
                        Err(e) if !gone(&e) => return Err(e.into()),
                        _ => {}
                    }
                }
            }
        }
        if began.elapsed() > Duration::from_millis(500) {
            return Err(retry("Raw-port ownership scan exceeded its time budget."));
        }
    }
    Ok(())
}

/// A process by its name (which carries no arguments), and whether it is a session of this plugin: this version's or
/// one 2.5.0 left running.
fn holder(root: &Root, pid: u32) -> (String, bool) {
    let folder = root.path(&format!("proc/{pid}"));
    let read = |name: &str| std::fs::read(folder.join(name)).unwrap_or_default();
    let command = String::from_utf8_lossy(&read("cmdline")).into_owned();
    if ["fan_guardian.py", "\0fan-guardian\0", "\0fan-backup\0"]
        .iter()
        .any(|own| command.contains(own))
    {
        let text = format!("Another Companion Fan Control session (pid {pid})");
        return (text, true);
    }
    let plain = |c: char| match (' '..='~').contains(&c) {
        true => c,
        false => '?',
    };
    let name = String::from_utf8_lossy(&read("comm")).trim().to_owned();
    let name: String = name.chars().map(plain).take(32).collect();
    let name = if name.is_empty() {
        "Another app"
    } else {
        &name
    };
    (format!("{name} (pid {pid})"), false)
}

/// " X (pid n) has the fan controller open." for a fault's text; this session's own backup is not foreign. Best effort:
/// empty when nobody can be named.
pub fn foreign_writers(root: &Root) -> String {
    let mut names = vec![];
    let scan = port_holders(root, |pid| {
        let (name, companion) = holder(root, pid);
        if !companion {
            names.push(name);
        }
        true
    });
    if scan.is_err() || names.is_empty() {
        return String::new();
    }
    let have = if names.len() == 1 { "has" } else { "have" };
    names.truncate(3);
    format!(" {} {have} the fan controller open.", names.join(", "))
}

/// Refuse while something else may drive the fan; before a session and every reading of the plugin. Later the
/// readback of the override catches a foreign writer.
pub fn check_owners(root: &Root) -> Result<(), Error> {
    let modules = std::fs::read_to_string(root.path("proc/modules"))?;
    let modules = modules.lines().filter_map(|l| l.split_whitespace().next());
    let drivers: BTreeSet<&str> = modules
        .filter(|name| ["legion_laptop", "gpd_fan"].contains(name))
        .collect();
    if !drivers.is_empty() {
        let names = Vec::from_iter(drivers).join(", ");
        return Err(fault(format!("Conflicting fan driver {names} is loaded.")));
    }
    let claims = ec_port_claims(&std::fs::read_to_string(root.path("proc/ioports"))?);
    if !claims.is_empty() {
        let names: String = claims.join(", ").chars().take(64).collect();
        return Err(fault(format!(
            "Another driver ({names}) is using the fan controller."
        )));
    }
    let mut first = None;
    port_holders(root, |pid| {
        first = Some(pid);
        false
    })?;
    match first {
        Some(pid) => Err(fault(format!(
            "{} is using the fan controller.",
            holder(root, pid).0
        ))),
        None => Ok(()),
    }
}

fn own_uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

fn private_folder(path: &Path) -> Result<(), Error> {
    match DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e.into()),
        _ => Ok(()),
    }
}

fn lock_file(root: &Root, create: bool) -> Result<File, Error> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(create).mode(0o600);
    options.custom_flags(OFlag::O_NOFOLLOW.bits());
    Ok(options.open(root.path(RUNTIME).join("owner.lock"))?)
}

/// The lock of the one owner of the fan: held by a session and its backup until the fan is back with the firmware, and
/// by the plugin for a moment while it reads.
pub fn own_fan(root: &Root) -> Result<File, Error> {
    let folder = root.path(RUNTIME);
    private_folder(&folder)?;
    let info = std::fs::symlink_metadata(&folder)?;
    if !info.is_dir() || info.uid() != own_uid() || info.mode() & 0o7777 != 0o700 {
        return Err(fault("Unsafe fan runtime directory."));
    }
    let file = lock_file(root, true)?;
    let info = file.metadata()?;
    if !info.is_file() || info.uid() != own_uid() || info.nlink() != 1 {
        return Err(fault("Unsafe fan ownership file."));
    }
    match try_lock(&file) {
        Ok(true) => Ok(file),
        _ => Err(retry(
            "Another Fan Control instance still owns EC recovery.",
        )),
    }
}

/// Whether surely no session and no backup lives, so nobody can still write a receipt.
pub fn fan_unowned(root: &Root) -> bool {
    match lock_file(root, false) {
        Ok(file) => try_lock(&file) == Ok(true),
        Err(e) => e.errno() == Some(Errno::ENOENT as i32),
    }
}

/// Replace a JSON file in `/run` (memory, written all the time): no fsync on the way of the fan.
fn replace(path: &Path, value: &Value) -> Result<(), Error> {
    let temporary = path.with_file_name(format!(".write-{}", dk::fs::token(6)));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let written = options
        .open(&temporary)
        .and_then(|mut file| file.write_all(value.to_string().as_bytes()))
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    Ok(written?)
}

/// The files of one session in `/run`: `pulse.json` (the owner lives), `owned-target.json`, `reason.json` (why it
/// ended: the first cause wins) and the markers `armed` (the override is ours), `stop` (no more targets) and
/// `hard-max` (the backup set full speed). Beside it `last.json` and `last-fault.json` outlive it.
pub struct Files {
    runtime: PathBuf,
    folder: PathBuf,
    pub session: String,
}

impl Files {
    /// A new session, with the owner's lock held. What killed ones left is removed, but not the record of a release
    /// that is owed: this session may not get to it.
    pub fn create(root: &Root) -> Result<Self, Error> {
        let runtime = root.path(RUNTIME);
        let owed = unproven_sessions(root);
        remove_sessions(&runtime, |folder| !owed.contains(folder));
        let session = format!("session-{}", dk::fs::token(6));
        let folder = runtime.join(&session);
        DirBuilder::new().mode(0o700).create(&folder)?;
        Ok(Self {
            runtime,
            folder,
            session,
        })
    }

    /// The one of the process that started this backup.
    pub fn of(root: &Root, session: &str) -> Self {
        let runtime = root.path(RUNTIME);
        Self {
            folder: runtime.join(session),
            runtime,
            session: session.into(),
        }
    }

    pub fn has(&self, marker: &str) -> bool {
        self.folder.join(marker).exists()
    }

    pub fn mark(&self, marker: &str) -> Result<(), Error> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false).mode(0o600);
        options.open(self.folder.join(marker))?;
        Ok(())
    }

    pub fn unmark(&self, marker: &str) -> Result<(), Error> {
        match std::fs::remove_file(self.folder.join(marker)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    pub fn write(&self, name: &str, value: Value) -> Result<(), Error> {
        replace(&self.folder.join(name), &value)
    }

    pub fn read(&self, name: &str) -> Result<Value, Error> {
        let data = std::fs::read(self.folder.join(name))?;
        serde_json::from_slice(&data).map_err(|e| Error::new(dk::INVALID, e.to_string()))
    }

    /// The target both processes agreed on last.
    pub fn owned_target(&self) -> Result<i64, Error> {
        let owned = self.read("owned-target.json")?;
        let rpm = owned.get("rpm").and_then(Value::as_i64);
        rpm.ok_or_else(|| fault("The owned fan target is unreadable."))
    }

    pub fn pulse(&self, active: bool, target: i64) -> Result<(), Error> {
        let pulse = json!({"monotonic": monotonic(), "active": active, "target": target});
        self.write("pulse.json", pulse)
    }

    /// The receipt of the latest session.
    pub fn last(&self, value: Value) -> Result<(), Error> {
        replace(&self.runtime.join("last.json"), &value)
    }

    /// Why a session first failed, with the readings of that moment. Never delays the release.
    pub fn record_fault(
        &self,
        reason: &str,
        stage: &str,
        outcome: &str,
        mut sample: Map<String, Value>,
    ) {
        let path = self.runtime.join("last-fault.json");
        let known = std::fs::symlink_metadata(&path).is_ok_and(|i| i.is_file() && i.len() < 8192);
        if known
            && let Ok(data) = std::fs::read(&path)
            && let Ok(old) = serde_json::from_slice::<Value>(&data)
            && old["session"] == json!(self.session)
        {
            return;
        }
        sample.retain(|_, value| value.is_number() || value.is_string());
        let reason: String = reason.chars().take(512).collect();
        let _ = replace(
            &path,
            &json!({"session": self.session, "reason": reason, "stage": stage, "outcome": outcome,
                "monotonic": monotonic(), "sample": sample}),
        );
    }

    /// The firmware has the fan, so no session from before owes a release any more.
    pub fn settle(&self) {
        remove_sessions(&self.runtime, |folder| *folder != self.folder);
    }

    pub fn remove(&self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn sessions(runtime: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = std::fs::read_dir(runtime).into_iter().flatten().flatten();
    let entries = entries.filter(|e| e.file_name().to_string_lossy().starts_with("session-"));
    entries.map(|entry| entry.path())
}

fn remove_sessions(runtime: &Path, which: impl Fn(&PathBuf) -> bool) {
    for folder in sessions(runtime).filter(which) {
        let _ = std::fs::remove_dir_all(folder);
    }
}

/// `last.json` of this boot (`/run` does not survive one); empty when there is none.
pub fn last_session(root: &Root) -> Map<String, Value> {
    let data = std::fs::read(root.path(RUNTIME).join("last.json")).unwrap_or_default();
    match serde_json::from_slice(&data) {
        Ok(Value::Object(receipt)) => receipt,
        _ => Map::new(),
    }
}

/// The sessions of this boot whose files still say that the override is ours. Only the receipt of its end (it has an
/// outcome) proves the opposite: the ones before may be from before the fan was taken.
fn unproven_sessions(root: &Root) -> Vec<PathBuf> {
    let last = last_session(root);
    let proven = last.get("automatic") == Some(&Value::Bool(true)) && last.contains_key("outcome");
    let proven = last
        .get("session")
        .and_then(Value::as_str)
        .filter(|_| proven);
    let owes = |folder: &PathBuf| {
        folder.join("armed").exists() && folder.file_name().and_then(|name| name.to_str()) != proven
    };
    sessions(&root.path(RUNTIME)).filter(owes).collect()
}

/// The firmware has the fan and the caller the owner's lock: no session owes a release any more.
pub fn settle(root: &Root) {
    remove_sessions(&root.path(RUNTIME), |_| true);
}

/// Whether a release is owed by a session of this boot.
pub fn unproven(root: &Root) -> bool {
    !unproven_sessions(root).is_empty()
}

type Pairs = BTreeSet<(String, String)>;

/// The folder of the remembered pairs, only when it is ours alone.
fn firmware_folder(root: &Root, create: bool) -> Result<PathBuf, Error> {
    let file = root.path(FIRMWARE_FILE);
    let folder = file.parent().unwrap_or(&file);
    if create {
        private_folder(folder)?;
    }
    let info = std::fs::symlink_metadata(folder)?;
    if !info.is_dir() || info.uid() != own_uid() || info.mode() & 0o077 != 0 {
        return Err(Error::os(None, "Unsafe fan firmware directory."));
    }
    Ok(file)
}

fn tested() -> Pairs {
    VALIDATED.map(|(b, e)| (b.into(), e.into())).into()
}

/// The (BIOS, EC) pairs whose interface is proven. The file counts only as our own regular one (a forged entry would
/// skip the self-test); a missing or damaged one means the self-test runs again.
pub fn validated_firmware(root: &Root) -> Pairs {
    let remembered = || -> Option<Value> {
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(OFlag::O_NOFOLLOW.bits());
        let file = options.open(firmware_folder(root, false).ok()?).ok()?;
        let info = file.metadata().ok()?;
        if !info.is_file() || info.uid() != own_uid() || info.len() > 8192 {
            return None;
        }
        let mut data = vec![0; 8192];
        let count = file.read_at(&mut data, 0).ok()?;
        serde_json::from_slice(&data[..count]).ok()
    };
    let mut pairs = tested();
    let remembered = remembered().unwrap_or_default();
    for pair in remembered["validated"].as_array().into_iter().flatten() {
        if let Some([Value::String(bios), Value::String(ec)]) = pair.as_array().map(Vec::as_slice) {
            pairs.insert((bios.clone(), ec.clone()));
        }
    }
    pairs
}

/// This pair passed the self-test. On the disk at once: a power cut must not leave an empty file.
pub fn remember_firmware(root: &Root, diag: &Diag, pair: &(String, String)) {
    let remember = || {
        let file = firmware_folder(root, true)?;
        let mut pairs = validated_firmware(root);
        pairs.retain(|known| !tested().contains(known));
        pairs.insert(pair.clone());
        let data = json!({ "validated": pairs }).to_string();
        write_file(diag, &file, data.as_bytes(), Replace::default())
    };
    if let Err(error) = remember() {
        diag.event("fan", "firmware_record_failed")
            .warning()
            .with(Key::Version, format!("{}/{}", pair.0, pair.1))
            .error(&error)
            .log();
    }
}
