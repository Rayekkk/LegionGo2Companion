// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The way out of the module: programs, files, the lock shared with the guard, and the guard's own copy.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use dk::Error;
use dk::fs::{Content, WriteOptions};

use super::parse::{
    BAND_POLICY_JOURNAL_FILE, BAND_POLICY_LOCK_FILE, BAND_POLICY_RUNTIME_DIR,
    BAND_POLICY_STATE_DIR, IWD_MAIN_CONF, IwdSnapshot, WIFI_GUARD_FILE, edit_iwd_rank_modifier,
    iwd_rank_snapshot_from_str,
};
use crate::core::clock::Clock;
use crate::core::device::Console;
use crate::core::root::Root;
use crate::core::store::MAX_BYTES;
use crate::core::work::{Op, STOPPED, Stop};
use crate::diag::{Diag, Event};

/// What a program answered; one that did not run or did not end in time failed with the reason in `stderr`.
#[derive(Clone, Debug, Default)]
pub(super) struct CmdResult {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl CmdResult {
    pub(super) fn fail(stderr: impl Into<String>) -> Self {
        Self {
            stderr: stderr.into(),
            ..Self::default()
        }
    }
}

/// What a test replaces: other programs, and the two things only a running system has.
pub(super) trait Runner: Send + Sync {
    /// Run a program to its end, its time limit, or until `cancelled` says so.
    fn run(&self, cmd: &[&str], timeout: Duration, cancelled: &dyn Fn() -> bool) -> CmdResult;

    /// The kernel driver of a network interface ("unknown" when it cannot be told).
    fn driver(&self, root: &Root, iface: &str) -> String {
        ["device/driver/module", "device/driver"]
            .into_iter()
            .filter_map(|link| {
                fs::canonicalize(root.path(&format!("sys/class/net/{iface}/{link}"))).ok()
            })
            .find_map(|target| Some(target.file_name()?.to_str()?.to_owned()))
            .unwrap_or_else(|| "unknown".into())
    }

    /// This program, also when an update has already deleted its file.
    fn program(&self) -> Result<Vec<u8>, Error> {
        let running = Path::new("/proc/self/exe");
        match running.exists() {
            true => Ok(fs::read(running)?),
            false => Ok(fs::read(std::env::current_exe()?)?),
        }
    }
}

pub(super) struct System;

/// Kill it, and do not wait longer than a second for one that is stuck in the driver.
fn end(child: &mut Child) {
    let _ = child.kill();
    for _ in 0..50 {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Runner for System {
    fn run(&self, cmd: &[&str], timeout: Duration, cancelled: &dyn Fn() -> bool) -> CmdResult {
        // C.UTF-8 keeps the messages in English and the network names whole: in the C locale nmcli writes every other
        // letter as "?"
        let spawned = Command::new(cmd[0])
            .args(&cmd[1..])
            .env_clear()
            .envs(dk::process::system_env(&[("LC_ALL", "C.UTF-8")]))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return CmdResult::fail(format!("Command not found: {}", cmd[0]));
            }
            Err(e) => return CmdResult::fail(e.to_string()),
        };
        let out = crate::inputplumber::drain_pipe(child.stdout.take());
        let err = crate::inputplumber::drain_pipe(child.stderr.take());
        let deadline = Instant::now() + timeout;
        let mut status = None;
        loop {
            if status.is_none() {
                status = match child.try_wait() {
                    Ok(status) => status,
                    Err(e) => {
                        end(&mut child);
                        return CmdResult::fail(e.to_string());
                    }
                };
            }
            if let Some(status) = status
                && out.is_finished()
                && err.is_finished()
            {
                return CmdResult {
                    success: status.success(),
                    stdout: out.join().unwrap_or_default(),
                    stderr: err.join().unwrap_or_default().trim().to_owned(),
                };
            }
            let reason = match Instant::now() >= deadline {
                true => "Command timed out",
                false if cancelled() => "Command cancelled",
                false => {
                    std::thread::sleep(Duration::from_millis(15));
                    continue;
                }
            };
            end(&mut child);
            return CmdResult::fail(reason);
        }
    }
}

/// What the module remembers between its calls.
#[derive(Default)]
pub(super) struct Memory {
    pub console: Option<Console>,
    pub six_ghz_supported: Option<bool>,
    pub discovering: bool,
    pub seen: Option<Seen>,
}

/// The last high-band access points seen: one scan can miss what the one before it has just shown the user.
#[derive(Clone)]
pub(super) struct Seen {
    pub link: [String; 3],
    pub at: Duration,
    pub bands: [u32; 3],
}

/// How far a stop reaches into a piece of work.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stops {
    /// Anywhere: nothing was changed yet.
    Anywhere,
    /// Only a wait: what was started is finished, and the journal says how to go on.
    Waits,
    /// Nowhere: the connection is down and has to come back.
    Nowhere,
}

/// One piece of Wi-Fi work: the paths, the clock, the log and the signals that end it.
#[derive(Clone)]
pub(super) struct Net {
    pub root: Root,
    pub clock: Clock,
    pub diag: Diag,
    /// The folder of `wifi_settings.json`.
    pub settings: PathBuf,
    /// The installed plugin; the guard runs without one.
    pub plugin: Option<PathBuf>,
    pub memory: Arc<Mutex<Memory>>,
    pub runner: Arc<dyn Runner>,
    op: Option<Op>,
    cut: Option<Stop>,
    stops: Stops,
}

/// The lock held by everything that changes the network; dropping it frees it.
pub(super) struct LockFile(
    #[cfg(unix)]
    #[expect(dead_code, reason = "held for its Drop, which frees the lock")]
    nix::fcntl::Flock<fs::File>,
);

impl Net {
    /// The work of a call or a start.
    pub(super) fn of(op: &Op, memory: &Arc<Mutex<Memory>>, runner: &Arc<dyn Runner>) -> Self {
        Self {
            root: op.env.root.clone(),
            clock: op.env.clock.clone(),
            diag: op.diag.clone(),
            settings: op.env.settings.clone(),
            plugin: Some(op.env.plugin.clone()),
            memory: memory.clone(),
            runner: runner.clone(),
            op: Some(op.clone()),
            cut: None,
            stops: Stops::Anywhere,
        }
    }

    /// The guard's, which nothing stops.
    pub(super) fn guard(root: Root, clock: Clock, diag: Diag, runner: Arc<dyn Runner>) -> Self {
        Self {
            root,
            clock,
            diag,
            settings: PathBuf::new(),
            plugin: None,
            memory: Arc::default(),
            runner,
            op: None,
            cut: None,
            stops: Stops::Nowhere,
        }
    }

    /// The monitor's, which `cut` ends too.
    pub(super) fn cut_by(self, cut: &Stop) -> Self {
        Self {
            cut: Some(cut.clone()),
            ..self
        }
    }

    /// From the first change on: programs run to their end.
    pub(super) fn changing(&self) -> Self {
        let stops = match self.stops {
            Stops::Anywhere => Stops::Waits,
            other => other,
        };
        Self {
            stops,
            ..self.clone()
        }
    }

    /// From the moment the connection is dropped: a stop does not leave the console without Wi-Fi.
    pub(super) fn finishing(&self) -> Self {
        Self {
            stops: Stops::Nowhere,
            ..self.clone()
        }
    }

    fn stop_came(&self) -> bool {
        self.op.as_ref().is_some_and(Op::stopped) || self.cut.as_ref().is_some_and(Stop::requested)
    }

    pub(super) fn stopped(&self) -> bool {
        self.stops != Stops::Nowhere && self.stop_came()
    }

    pub(super) fn check(&self) -> Result<(), Error> {
        match self.stopped() {
            true => Err(Error::new(STOPPED, "Companion is stopping.").into_refusal()),
            false => Ok(()),
        }
    }

    /// Wait between two steps; `Err` as soon as a stop ends this work.
    pub(super) fn wait(&self, time: Duration) -> Result<(), Error> {
        const SLICE: Duration = Duration::from_millis(50);
        let until = self.clock.now() + time;
        loop {
            self.check()?;
            let left = until.saturating_sub(self.clock.now());
            if left.is_zero() {
                return Ok(());
            }
            self.clock.wait(match self.clock.is_fake() {
                true => left,
                false => left.min(SLICE),
            });
        }
    }

    pub(super) fn memory(&self) -> MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn event(&self, action: &str) -> Event {
        self.diag.event("wifi", action)
    }

    /// Run a program with its output as it is.
    pub(super) fn run_raw(&self, cmd: &[&str], timeout: Duration) -> CmdResult {
        let cancelled = || self.stops == Stops::Anywhere && self.stop_came();
        match cancelled() {
            true => CmdResult::fail("Command cancelled"),
            false => self.runner.run(cmd, timeout, &cancelled),
        }
    }

    /// Run a program; the space around its output is dropped.
    pub(super) fn run(&self, cmd: &[&str], seconds: u64) -> CmdResult {
        let mut result = self.run_raw(cmd, Duration::from_secs(seconds));
        result.stdout = result.stdout.trim().to_owned();
        result
    }

    pub(super) fn is_file(&self, path: &str) -> bool {
        self.root.path(path).is_file()
    }

    pub(super) fn ifindex(&self, iface: &str) -> Option<u64> {
        let path = format!("sys/class/net/{iface}/ifindex");
        self.root.text(&path).ok()?.parse().ok()
    }

    pub(super) fn operstate(&self, iface: &str) -> Option<String> {
        let path = format!("sys/class/net/{iface}/operstate");
        self.root.text(&path).ok()
    }

    pub(super) fn boot_id(&self) -> String {
        let id = self.root.text("proc/sys/kernel/random/boot_id");
        id.unwrap_or_default()
    }

    /// A small text file, never through a link; `None` when there is none.
    pub(super) fn read_text(&self, path: &str) -> Result<Option<String>, Error> {
        match dk::fs::read_bytes(&self.root.path(path), MAX_BYTES, Some(true)) {
            Ok(data) => String::from_utf8(data)
                .map(Some)
                .map_err(|_| Error::new("UnicodeDecodeError", "file is not valid UTF-8")),
            Err(e) if e.errno() == Some(2) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Replace `/etc/iwd/main.conf`, which keeps its mode and owner.
    fn write_iwd_conf(&self, text: &str) -> Result<(), Error> {
        let options = WriteOptions {
            no_links: Some(true),
            strict_sync: true,
            ..Default::default()
        };
        let path = self.root.path(IWD_MAIN_CONF);
        dk::fs::write_atomic(&path, Content::Bytes(text.as_bytes()), &options).map(drop)
    }

    fn remove(&self, path: &str) -> Result<(), Error> {
        match fs::remove_file(self.root.path(path)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// The band keys of iwd's configuration now; a link or an unreadable file is "ambiguous".
    pub(super) fn iwd_snapshot(&self) -> IwdSnapshot {
        match self.read_text(IWD_MAIN_CONF) {
            Ok(Some(text)) => iwd_rank_snapshot_from_str(&text, true, false),
            Ok(None) => iwd_rank_snapshot_from_str("", false, false),
            Err(_) => iwd_rank_snapshot_from_str("", true, true),
        }
    }

    /// Set or remove the 2.4 GHz modifier, leaving every other line as it is.
    pub(super) fn set_iwd_modifier(
        &self,
        value: Option<&str>,
        cleanup_created_rank: bool,
    ) -> Result<(), Error> {
        let path = self.root.path(IWD_MAIN_CONF);
        if fs::symlink_metadata(&path).is_ok_and(|info| info.is_symlink()) {
            return Err(Error::refusal(
                "Refusing to modify a symlinked iwd main.conf",
            ));
        }
        let found = self.read_text(IWD_MAIN_CONF)?;
        let before = found.as_deref().unwrap_or_default();
        match edit_iwd_rank_modifier(before, found.is_some(), value, cleanup_created_rank)? {
            Some(after) if after == before => Ok(()),
            Some(after) => self.write_iwd_conf(&after),
            None => self.remove(IWD_MAIN_CONF),
        }
    }

    /// Put the modifier back as `snapshot` has it; a file that held nothing else goes away or becomes empty again.
    pub(super) fn restore_iwd_modifier(&self, snapshot: &IwdSnapshot) -> Result<(), Error> {
        let empty = snapshot.empty_file_content.as_deref();
        if empty.is_some_and(|text| !text.trim().is_empty()) {
            return Err(Error::refusal(
                "Refusing to recreate iwd main.conf with saved content",
            ));
        }
        let value = snapshot
            .modifier_present
            .then_some(snapshot.modifier_value.as_str());
        self.set_iwd_modifier(value, !snapshot.rank_section_present)?;
        if !snapshot.file_exists {
            let left = self.read_text(IWD_MAIN_CONF)?;
            if left.is_some_and(|text| text.trim().is_empty()) {
                self.remove(IWD_MAIN_CONF)?;
            }
        } else if let Some(empty) = empty
            && !self.root.path(IWD_MAIN_CONF).exists()
        {
            self.write_iwd_conf(empty)?;
        }
        Ok(())
    }

    /// The lock between the plugin and the guard; `None`: the other one still has it after `limit`.
    pub(super) fn lock(&self, limit: Duration) -> Result<Option<LockFile>, Error> {
        self.private_folder(BAND_POLICY_RUNTIME_DIR)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{Flock, FlockArg, OFlag};
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(OFlag::O_NOFOLLOW.bits())
                .open(self.root.path(BAND_POLICY_LOCK_FILE))?;
            let until = self.clock.now() + limit;
            loop {
                match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
                    Ok(held) => return Ok(Some(LockFile(held))),
                    Err((_, nix::errno::Errno::EWOULDBLOCK)) if self.clock.now() >= until => {
                        return Ok(None);
                    }
                    Err((back, nix::errno::Errno::EWOULDBLOCK)) => file = back,
                    Err((_, e)) => return Err(Error::os(Some(e as i32), "band policy lock")),
                }
                self.wait(Duration::from_millis(250))?;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (limit, BAND_POLICY_LOCK_FILE);
            Ok(Some(LockFile()))
        }
    }

    /// Make a folder only this user can enter; a link or someone else's folder is refused.
    pub(super) fn private_folder(&self, path: &str) -> Result<PathBuf, Error> {
        let folder = self.root.path(path);
        fs::create_dir_all(&folder)?;
        let info = fs::symlink_metadata(&folder)?;
        if !info.is_dir() {
            return Err(Error::refusal("Recovery directory is not a real directory"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if info.uid() != nix::unistd::geteuid().as_raw() {
                return Err(Error::refusal("Recovery directory has an unexpected owner"));
            }
            if info.mode() & 0o777 != 0o700 {
                fs::set_permissions(&folder, fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(folder)
    }

    /// Copy this program to where an update does not delete it, and check what arrived.
    pub(super) fn install_guard(&self) -> Result<(), Error> {
        self.private_folder(BAND_POLICY_STATE_DIR)?;
        let program = self.runner.program()?;
        let sum = dk::fs::sha256(&program);
        let path = self.root.path(WIFI_GUARD_FILE);
        let installed = || dk::fs::sha256_file(&path).is_ok_and(|found| found == sum);
        if installed() {
            return Ok(());
        }
        let options = WriteOptions {
            mode: Some(0o700),
            no_links: Some(true),
            strict_sync: true,
            ..Default::default()
        };
        dk::fs::write_atomic(&path, Content::Bytes(&program), &options)?;
        match installed() {
            true => Ok(()),
            false => Err(Error::refusal("The rollback guard was not copied whole.")),
        }
    }

    pub(super) fn remove_guard(&self) -> Result<(), Error> {
        self.remove(WIFI_GUARD_FILE)
    }

    /// Delete the journal for good.
    pub(super) fn remove_journal(&self) -> Result<(), Error> {
        self.remove(BAND_POLICY_JOURNAL_FILE)?;
        #[cfg(unix)]
        fs::File::open(self.root.path(BAND_POLICY_STATE_DIR))?.sync_all()?;
        Ok(())
    }
}
