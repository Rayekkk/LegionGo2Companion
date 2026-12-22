// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! A console in a folder, for the tests with real processes: a file plays the EC's ports, and markers in `test/` make
//! things go wrong.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use dk::{Error, Value};
use nix::sys::signal::{SigSet, Signal, kill};
use nix::unistd::Pid;

use crate::core::Root;
use crate::core::testing::Scratch;
use crate::fan::client::Client;
use crate::fan::ec::{Ports, fault, pause};
use crate::fan::hw::{Host, Times, fan_unowned, monotonic, sleep, try_lock};
use crate::fan::policy::{BALANCED, Curve};
use crate::fan::sleep::{Login, SleepGuard};
use crate::fan::{Watchdog, backup, guardian};

/// 1800 RPM at the model's 45 °C.
pub const CURVE: Curve = [
    [0, 1800],
    [20, 1800],
    [35, 1800],
    [50, 1800],
    [65, 1800],
    [80, 2000],
    [90, 3000],
    [100, 4800],
];
const SELECTORS: [u8; 4] = [0xAA, 0x12, 0xC6, 0xC9];
/// Where the file counts the guardian's readings of the EC, outside every register in use.
const LOOKS: u64 = 8;

/// The same speed up to 85 °C.
pub fn flat(rpm: i64, last: i64) -> Curve {
    let mut curve = BALANCED.map(|[t, _]| [t, rpm]);
    curve[7][1] = last;
    curve
}

/// Ask again and again: another process decides when.
pub fn until(seconds: f64, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = monotonic() + seconds;
    while !condition() {
        if monotonic() > deadline {
            return false;
        }
        sleep(0.02);
    }
    true
}

/// `/proc/<pid>/stat` from the state on.
pub fn stat(pid: i32) -> Option<Vec<String>> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat.rsplit_once(") ")?.1.split(' ');
    Some(fields.map(str::to_owned).collect())
}

/// Set in a process that a test started.
static WORKER: OnceLock<()> = OnceLock::new();

#[derive(Clone)]
struct Fake {
    folder: PathBuf,
    /// The guardian, not its backup or the plugin.
    owner: bool,
    /// The ports, locked by somebody until the next process of a session is started.
    held: Arc<Mutex<Option<File>>>,
}

impl Fake {
    fn marker(&self, name: &str) -> PathBuf {
        self.folder.join("test").join(name)
    }

    fn marked(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.marker(name)).ok()
    }

    /// The test program, copied to where starting it is quick; a copy that may be deleted when the test asks for one.
    fn binary(&self) -> PathBuf {
        static COPY: OnceLock<(File, PathBuf)> = OnceLock::new();
        // by another process: a child of ours could still hold a file open for writing, which then cannot run
        let copy = |to: PathBuf| {
            let mut cp = Command::new("cp");
            let copied = cp.arg(std::env::current_exe().unwrap()).arg(&to).status();
            assert!(copied.unwrap().success());
            to
        };
        if self.marked("own-program").is_some() {
            return copy(self.folder.join("plugin/backend"));
        }
        let shared = || {
            let name = format!("fan-test-{}", std::process::id());
            let path = copy(std::env::temp_dir().join(name));
            let file = File::open(&path).unwrap();
            std::fs::remove_file(path).unwrap(); // runs without its name, so nothing is left behind
            let path = format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd());
            (file, path.into())
        };
        COPY.get_or_init(shared).1.clone()
    }
}

impl Host for Fake {
    fn root(&self) -> Root {
        Root::at(&self.folder)
    }

    fn ports(&self) -> Result<Box<dyn Ports>, Error> {
        if self.owner && self.marked("delete-program").is_some() {
            std::fs::remove_dir_all(self.folder.join("plugin")).unwrap();
        }
        let mut options = OpenOptions::new();
        let file = options.read(true).write(true);
        Ok(Box::new(FilePorts {
            file: file.open(self.folder.join("ec"))?,
            fake: self.clone(),
            writes: 0,
        }))
    }

    fn program(&self, role: &str, args: &[String]) -> Command {
        drop(self.held.lock().unwrap().take());
        let mut command = match WORKER.get() {
            Some(()) => Command::new("/proc/self/exe"), // as the real one does
            None => Command::new(self.binary()),
        };
        let worker = "fan::tests::bench::worker";
        command.args(["--exact", worker, "--ignored", "--test-threads=1"]);
        command.arg(&self.folder).arg(role).args(args);
        command
    }

    fn sleep(&self) -> Result<Box<dyn SleepGuard>, Error> {
        if self.marked("sleep-in-progress").is_some() {
            return Err(pause("Sleep is preparing; fan control remains off."));
        }
        if self.owner && std::fs::remove_file(self.marker("no-bus-once")).is_ok() {
            Login::open(Path::new("/nowhere/bus"))?;
        }
        let mine = self.marker(&format!("inhibitor-{}", std::process::id()));
        std::fs::write(&mine, "")?;
        Ok(Box::new(FakeSleep(self.clone(), mine)))
    }

    fn times(&self) -> Times {
        let time = |name: &str, real: f64| match self.marked(name) {
            Some(seconds) => seconds.parse().unwrap(),
            None => real,
        };
        Times {
            self_test: time("self-test", Times::REAL.self_test),
            tach_grace: time("tach-grace", Times::REAL.tach_grace),
            stop_settle: time("stop-settle", Times::REAL.stop_settle),
        }
    }
}

struct FakeSleep(Fake, PathBuf);

impl SleepGuard for FakeSleep {
    fn check(&mut self) -> Result<(), Error> {
        match self.0.marked("prepare-sleep") {
            Some(_) => Err(pause("Suspend requested before sleep")),
            None => Ok(()),
        }
    }
}

impl Drop for FakeSleep {
    fn drop(&mut self) {
        let ec = std::fs::read(self.0.folder.join("ec")).unwrap();
        if ec[0xC6C8..=0xC6C9] != [0, 0] {
            std::fs::write(self.0.marker("slept-with-an-override"), "").unwrap();
        }
        std::fs::remove_file(&self.1).unwrap();
    }
}

/// The EC's memory in a file, the four selectors at its start.
struct FilePorts {
    file: File,
    fake: Fake,
    writes: u32,
}

impl FilePorts {
    fn get(&self, at: u64) -> u8 {
        let mut byte = [0];
        self.file.read_exact_at(&mut byte, at).unwrap();
        byte[0]
    }

    fn put(&self, at: u64, data: &[u8]) {
        self.file.write_all_at(data, at).unwrap();
    }

    /// What the port shows now.
    fn cell(&self, port: u16) -> u64 {
        let [primary, secondary, high, low] = [0, 1, 2, 3].map(|at| self.get(at));
        match (port, primary, secondary) {
            (0x4E, ..) => 0,
            (0x4F, 0x2E, _) => 1,
            (0x4F, 0x2F, 0x10) => 3,
            (0x4F, 0x2F, 0x11) => 2,
            (0x4F, 0x2F, 0x12) => u16::from_be_bytes([high, low]).into(),
            _ => panic!("port {port:#x} with selectors {primary:#x} {secondary:#x}"),
        }
    }

    /// What a real one does with a new override, but at once.
    fn turn(&mut self) {
        let target = u16::from_le_bytes([self.get(0xC6C8), self.get(0xC6C9)]);
        let effective = if target >= 1500 { target } else { 0 };
        let tach = self.fake.marked("tach").map(|rpm| rpm.parse().unwrap());
        self.put(0xC6C0, &tach.unwrap_or(effective).to_le_bytes());
        self.put(0xC6C2, &effective.to_le_bytes());
    }

    /// The guardian has read everything once.
    fn looked(&self) {
        self.put(LOOKS, &[self.get(LOOKS).wrapping_add(1)]);
        let left = self
            .fake
            .marked("follows-for")
            .filter(|_| self.get(0xC6C9) != 0);
        if let Some(left) = left.map(|n| n.parse::<u32>().unwrap()) {
            if left == 1 {
                self.put(0xC6C0, &[0, 0]);
            }
            let left = left.saturating_sub(1).to_string();
            std::fs::write(self.fake.marker("follows-for"), left).unwrap();
        }
    }

    fn die(&mut self, marker: &str, signal: Signal) {
        if let Some(position) = self.fake.marked(marker).filter(|_| self.fake.owner) {
            self.writes += 1;
            if self.writes == position.parse::<u32>().unwrap() {
                kill(Pid::this(), signal).unwrap();
            }
        }
    }
}

impl Ports for FilePorts {
    fn read(&mut self, port: u16) -> Result<u8, Error> {
        let cell = self.cell(port);
        let misread = || std::fs::remove_file(self.fake.marker("misread-once")).is_ok();
        let noise = cell == 0xC6C8 && self.fake.owner && misread();
        if cell == 0xC683 && self.fake.owner {
            self.looked(); // the last byte of a reading
        }
        Ok(self.get(cell) ^ if noise { 0x55 } else { 0 })
    }

    fn write(&mut self, port: u16, value: u8) -> Result<(), Error> {
        let fake = &self.fake;
        if let Some(seconds) = fake.marked("hang").filter(|_| fake.owner) {
            std::fs::remove_file(fake.marker("hang"))?;
            sleep(seconds.parse().unwrap()); // in the middle of a transaction
        }
        let cell = self.cell(port);
        if cell < 4 {
            self.put(cell, &[value]);
            return Ok(());
        }
        assert!([0xC6C8, 0xC6C9].contains(&cell), "a write to {cell:#x}");
        let failures = fake
            .marked("release-fails")
            .map_or(0, |n| n.parse::<u32>().unwrap());
        if value == 0 && failures > 0 {
            std::fs::write(fake.marker("release-fails"), (failures - 1).to_string())?;
            return Err(fault("Transient EC error"));
        }
        if fake.marked("ignore-target").is_some() {
            return Ok(()); // a firmware that no longer takes the override
        }
        self.put(cell, &[value]);
        self.turn();
        self.die("kill-after-write", Signal::SIGKILL);
        self.die("term-after-write", Signal::SIGTERM);
        Ok(())
    }

    fn try_lock(&mut self) -> Result<bool, Error> {
        try_lock(&self.file)
    }

    fn unlock(&mut self) -> Result<(), Error> {
        Ok(self.file.unlock()?)
    }
}

/// Not a test: what the test program does when it was started as one of the processes.
#[test]
#[ignore = "started by the other tests"]
fn worker() {
    let args: Vec<String> = std::env::args().collect();
    let Some(at) = args.iter().position(|arg| arg == "--test-threads=1") else {
        return;
    };
    let [folder, role, args @ ..] = &args[at + 1..] else {
        return;
    };
    // A test runs beside the main thread of its program, which would end with a SIGTERM. Started once more with the
    // signal blocked, every thread has it so; the real processes have one thread only.
    let mut term = SigSet::empty();
    term.add(Signal::SIGTERM);
    if !SigSet::thread_get_mask().unwrap().contains(Signal::SIGTERM) {
        term.thread_block().unwrap();
        let all = std::env::args().map(|arg| CString::new(arg).unwrap());
        nix::unistd::execv(c"/proc/self/exe", &all.collect::<Vec<_>>()).unwrap();
    }
    WORKER.set(()).unwrap();
    let host = Fake {
        folder: folder.into(),
        owner: role == "fan-guardian",
        held: Arc::default(),
    };
    let code = match role.as_str() {
        "fan-guardian" => guardian::run(&host, args),
        "fan-backup" => backup::run(&host, args),
        // the plugin that gets killed
        "plugin" => {
            let client = Client::new(Arc::new(host.clone()));
            client.start().unwrap();
            client.configure(true, &CURVE).unwrap();
            std::fs::write(host.marker("plugin-runs"), "").unwrap();
            loop {
                client.pump().unwrap();
                sleep(0.05);
            }
        }
        _ => 2,
    };
    std::process::exit(code);
}

/// A console at 45 °C, its fan with the firmware.
pub struct Bench {
    pub scratch: Scratch,
    fake: Fake,
}

impl Bench {
    pub fn new() -> Self {
        let scratch = Scratch::go2();
        for folder in ["test", "plugin", "run", "proc", "var/lib"] {
            std::fs::create_dir_all(scratch.0.join(folder)).unwrap();
        }
        for (file, text) in [
            ("sys/class/dmi/id/bios_version", "RRCN16WW\n"),
            ("sys/class/hwmon/hwmon0/name", "k10temp\n"),
            ("sys/class/hwmon/hwmon1/name", "amdgpu\n"),
            ("proc/modules", "amdgpu 1 0 - Live 0x0\n"),
            ("proc/ioports", "0000-0cf7 : PCI Bus 0000:00\n"),
            ("dev/port", ""),
        ] {
            scratch.write(file, text);
        }
        let mut ec = vec![0; 65536];
        ec[..4].copy_from_slice(&SELECTORS);
        (ec[0xC300], ec[0xC301], ec[0xC307]) = (1, 16, 45);
        std::fs::write(scratch.0.join("ec"), ec).unwrap();
        let fake = Fake {
            folder: scratch.0.clone(),
            owner: false,
            held: Arc::default(),
        };
        let bench = Self { scratch, fake };
        bench.heat(45, 44);
        bench
    }

    /// Somebody else is on the ports for longer than one look waits.
    pub fn hold_ports_until_a_session(&self) {
        *self.fake.held.lock().unwrap() = Some(self.lock_ports());
    }

    /// Until this is dropped.
    pub fn lock_ports(&self) -> File {
        let ports = File::open(self.path("ec")).unwrap();
        ports.lock().unwrap();
        ports
    }

    pub fn free_ports(&self) {
        drop(self.fake.held.lock().unwrap().take());
    }

    pub fn host(&self) -> Arc<dyn Host> {
        Arc::new(self.fake.clone())
    }

    pub fn root(&self) -> Root {
        self.fake.root()
    }

    pub fn program(&self, role: &str) -> Command {
        self.fake.program(role, &[])
    }

    /// At once: a worker never reads half of it.
    pub fn mark(&self, name: &str, content: &str) {
        let new = self.fake.marker(&format!("{name}.new"));
        std::fs::write(&new, content).unwrap();
        std::fs::rename(&new, self.fake.marker(name)).unwrap();
    }

    pub fn unmark(&self, name: &str) {
        std::fs::remove_file(self.fake.marker(name)).unwrap();
    }

    pub fn marked(&self, name: &str) -> bool {
        self.content(name).is_some()
    }

    pub fn content(&self, name: &str) -> Option<String> {
        self.fake.marked(name)
    }

    /// The processes that hold back the console's sleep.
    pub fn inhibitors(&self) -> Vec<i32> {
        let files = std::fs::read_dir(self.path("test")).unwrap().flatten();
        let pid = |name: &str| name.strip_prefix("inhibitor-")?.parse().ok();
        files
            .filter_map(|file| pid(file.file_name().to_str()?))
            .collect()
    }

    /// Before it has told the plugin its pid: the parent of the backup.
    pub fn guardian(&self) -> Pid {
        let parent = |pid: &i32| stat(*pid)?[1].parse().ok();
        let pids = self.inhibitors();
        let guardian = pids.iter().filter_map(parent).find(|p| pids.contains(p));
        Pid::from_raw(guardian.unwrap())
    }

    /// In place, as sysfs does it: the guardian keeps the files open.
    pub fn heat(&self, cpu: i64, gpu: i64) {
        for (hwmon, temperature) in [(0, cpu), (1, gpu)] {
            let path = self.path(&format!("sys/class/hwmon/hwmon{hwmon}/temp1_input"));
            let mut options = OpenOptions::new();
            let file = options.write(true).create(true).truncate(false);
            let text = format!("{:06}\n", temperature * 1000);
            let file = file.open(path).unwrap();
            file.write_all_at(text.as_bytes(), 0).unwrap();
        }
    }

    /// Another program with the ports open.
    pub fn holder(&self, pid: u32, name: &str, command: &str) {
        self.scratch.write(&format!("proc/{pid}/comm"), name);
        self.scratch.write(&format!("proc/{pid}/cmdline"), command);
        let descriptors = self.path(&format!("proc/{pid}/fd"));
        std::fs::create_dir_all(&descriptors).unwrap();
        let _ = symlink(self.path("dev/port"), descriptors.join("7"));
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.scratch.0.join(path)
    }

    pub fn run(&self, name: &str) -> PathBuf {
        self.path("run/legiongo2companion-fan").join(name)
    }

    /// While the process is in no transaction; a stopped one really stands when this returns.
    pub fn send(&self, process: Pid, signal: Signal) -> nix::Result<()> {
        let ec = File::open(self.path("ec")).unwrap();
        ec.lock().unwrap();
        kill(process, signal)?;
        let stands = || stat(process.as_raw()).is_none_or(|stat| stat[0] == "T");
        assert!(signal != Signal::SIGSTOP || until(10.0, stands));
        Ok(())
    }

    /// Something else writes to the EC, under the same lock.
    pub fn poke(&self, at: u64, data: &[u8]) {
        let file = OpenOptions::new().write(true).open(self.path("ec"));
        let file = file.unwrap();
        file.lock().unwrap();
        file.write_all_at(data, at).unwrap();
    }

    pub fn poke_override(&self, rpm: u16) {
        self.poke(0xC6C8, &rpm.to_le_bytes());
    }

    /// What the backup does at 100 °C, whatever the temperature is; `owned`: the target it writes down.
    pub fn full_speed(&self, session: &str, owned: i64) {
        let file = OpenOptions::new().write(true).open(self.path("ec"));
        let file = file.unwrap();
        file.lock().unwrap();
        file.write_all_at(&4800u16.to_le_bytes(), 0xC6C8).unwrap();
        let session = self.run(session);
        let owned = format!(r#"{{"rpm": {owned}}}"#);
        std::fs::write(session.join("owned-target.json"), owned).unwrap();
        std::fs::write(session.join("hard-max"), "").unwrap();
    }

    /// How often the guardian has read the EC (modulo 256).
    pub fn looks(&self) -> u8 {
        std::fs::read(self.path("ec")).unwrap()[LOOKS as usize]
    }

    pub fn override_(&self) -> i64 {
        let ec = std::fs::read(self.path("ec")).unwrap();
        u16::from_le_bytes([ec[0xC6C8], ec[0xC6C9]]).into()
    }

    pub fn client(&self) -> Client {
        Client::new(self.host())
    }

    /// A session that is ready.
    #[track_caller]
    pub fn started(&self) -> Client {
        let client = self.client();
        client.start().unwrap();
        client
    }

    #[track_caller]
    pub fn running(&self) -> Client {
        self.running_at(&CURVE)
    }

    #[track_caller]
    pub fn running_at(&self, curve: &Curve) -> Client {
        let client = self.started();
        client.configure(true, curve).unwrap();
        client
    }

    /// A file of the sessions.
    pub fn json(&self, name: &str) -> Value {
        let data = std::fs::read(self.run(name)).unwrap_or_default();
        serde_json::from_slice(&data).unwrap_or_default()
    }

    /// Until the fan is with the firmware, the selectors are as they were and nobody owns anything any more.
    #[track_caller]
    pub fn freed(&self, seconds: f64) -> bool {
        let freed = until(seconds, || {
            fan_unowned(&self.root())
                && File::open(self.path("ec")).unwrap().try_lock().is_ok()
                && self.override_() == 0
        });
        if freed {
            assert_eq!(std::fs::read(self.path("ec")).unwrap()[..4], SELECTORS);
        }
        freed
    }

    /// The same, with the receipt that proves it.
    #[track_caller]
    pub fn released(&self, seconds: f64) -> Value {
        let freed = self.freed(seconds);
        let receipt = self.json("last.json");
        assert!(freed, "not released: {receipt}, {}", self.override_());
        assert_eq!(receipt["automatic"], true, "{receipt}");
        assert_eq!(receipt["active"], false, "{receipt}");
        assert!(!self.marked("slept-with-an-override"));
        receipt
    }

    pub fn no_fault(&self) {
        assert!(!self.run("last-fault.json").exists());
    }
}
