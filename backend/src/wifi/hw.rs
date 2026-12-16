// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! System command, sysfs, iwd config, journal and flock access for Wi-Fi band policy.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use dk::Error;

use super::parse::{
    BAND_POLICY_JOURNAL_FILE, BAND_POLICY_LOCK_FILE, BAND_POLICY_RUNTIME_DIR,
    BAND_POLICY_STATE_DIR, IWD_MAIN_CONF, IwdSnapshot, edit_iwd_rank_modifier,
    iwd_rank_snapshot_from_str,
};
use crate::core::root::Root;

const MAX_FILE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub(crate) struct CmdResult {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
    pub returncode: i32,
}

impl CmdResult {
    pub(crate) fn ok(stdout: impl Into<String>) -> Self {
        Self {
            success: true,
            stdout: stdout.into(),
            stderr: String::new(),
            returncode: 0,
        }
    }

    pub(crate) fn fail(stderr: impl Into<String>) -> Self {
        Self {
            success: false,
            stdout: String::new(),
            stderr: stderr.into(),
            returncode: -1,
        }
    }
}

pub(crate) trait FileLockGuard: Send {}

pub(crate) trait WifiHw: Send + Sync {
    fn run_cmd(&self, cmd: &[&str], timeout: Duration, preserve_stdout: bool) -> CmdResult;
    fn detect_driver(&self, root: &Root, iface: &str) -> String;
    fn read_ifindex(&self, root: &Root, iface: &str) -> Option<u32>;
    fn read_operstate(&self, root: &Root, iface: &str) -> Option<String>;
    fn read_boot_id(&self, root: &Root) -> String;
    fn file_exists(&self, root: &Root, path: &str) -> bool;
    fn read_text(&self, root: &Root, path: &str) -> Result<Option<String>, Error>;
    fn write_text(&self, root: &Root, path: &str, content: &str, mode: u32) -> Result<(), Error>;
    fn remove_file(&self, root: &Root, path: &str) -> Result<(), Error>;
    fn iwd_snapshot(&self, root: &Root) -> IwdSnapshot;
    fn set_iwd_modifier(
        &self,
        root: &Root,
        value: Option<&str>,
        cleanup_created_rank: bool,
    ) -> Result<(), Error>;
    fn restore_iwd_modifier(&self, root: &Root, snapshot: &IwdSnapshot) -> Result<(), Error>;
    fn acquire_lock(&self, root: &Root, nonblocking: bool)
    -> Result<Box<dyn FileLockGuard>, Error>;
    fn watchdog_available(&self, root: &Root) -> bool;
    fn schedule_rollback(
        &self,
        root: &Root,
        unit: &str,
        delay_s: u64,
        journal_path: &str,
    ) -> CmdResult;
}

pub(crate) struct RealHw;

struct NoopLock;
impl FileLockGuard for NoopLock {}

#[cfg(unix)]
struct UnixLock(#[allow(dead_code)] nix::fcntl::Flock<fs::File>);
#[cfg(unix)]
impl FileLockGuard for UnixLock {}

fn run_sys_cmd(cmd: &[&str], timeout: Duration, preserve_stdout: bool) -> CmdResult {
    let Some((&bin, args)) = cmd.split_first() else {
        return CmdResult::fail("empty command");
    };
    let mut c = Command::new(bin);
    c.args(args)
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("LD_PRELOAD")
        // WIFI 3: C.UTF-8 keeps ASCII tool messages while preserving UTF-8 SSIDs intact.
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return CmdResult::fail(format!("Command not found: {bin}"));
        }
        Err(e) => return CmdResult::fail(e.to_string()),
    };
    let out_reader = crate::inputplumber::drain_pipe(child.stdout.take());
    let err_reader = crate::inputplumber::drain_pipe(child.stderr.take());
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = out_reader.join().unwrap_or_default();
                let stderr = err_reader.join().unwrap_or_default();
                return CmdResult {
                    success: status.success(),
                    stdout: if preserve_stdout {
                        stdout
                    } else {
                        stdout.trim().to_owned()
                    },
                    stderr: stderr.trim().to_owned(),
                    returncode: status.code().unwrap_or(-1),
                };
            }
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                drop(out_reader);
                drop(err_reader);
                return CmdResult::fail("Command timed out");
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(out_reader);
                drop(err_reader);
                return CmdResult::fail(e.to_string());
            }
        }
    }
}

fn read_bounded_regular(path: &Path) -> Result<Option<String>, Error> {
    use std::io::Read;
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(
            (nix::fcntl::OFlag::O_NOFOLLOW
                | nix::fcntl::OFlag::O_NONBLOCK
                | nix::fcntl::OFlag::O_CLOEXEC)
                .bits(),
        );
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32) => {
            return Err(Error::new(
                "UnsafeSettingsPath",
                format!("path is not a regular file: {}", path.display()),
            ));
        }
        Err(e) => return Err(Error::from(e)),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::new(
            "UnsafeSettingsPath",
            format!("path is not a regular file: {}", path.display()),
        ));
    }
    let mut raw = Vec::new();
    file.by_ref()
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut raw)?;
    if raw.len() > MAX_FILE_BYTES {
        return Err(Error::new(
            "ValueError",
            format!("file exceeds the {MAX_FILE_BYTES}-byte safety limit"),
        ));
    }
    let text = String::from_utf8(raw)
        .map_err(|_| Error::new("UnicodeDecodeError", "file is not valid UTF-8"))?;
    Ok(Some(text))
}

fn atomic_write_regular(path: &Path, content: &str, mode: u32) -> Result<(), Error> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);

    if content.len() > MAX_FILE_BYTES {
        return Err(Error::refusal("refusing to write a file larger than 1 MiB"));
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(Error::new(
            "UnsafeSettingsPath",
            format!("refusing to write symlink: {}", path.display()),
        ));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let leaf = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{leaf}.{}.{seq}.tmp", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    let mut file = opts.open(&tmp)?;
    if let Err(e) = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
    {
        let _ = fs::remove_file(&tmp);
        return Err(Error::from(e));
    }
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = mode;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(Error::from(e));
    }
    #[cfg(unix)]
    if let Ok(dir_file) = fs::File::open(parent) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

impl WifiHw for RealHw {
    fn run_cmd(&self, cmd: &[&str], timeout: Duration, preserve_stdout: bool) -> CmdResult {
        run_sys_cmd(cmd, timeout, preserve_stdout)
    }

    fn detect_driver(&self, root: &Root, iface: &str) -> String {
        let p = root.path(&format!("sys/class/net/{iface}/device/driver/module"));
        if let Ok(target) = fs::canonicalize(&p)
            && let Some(name) = target.file_name().and_then(|s| s.to_str())
        {
            return name.to_owned();
        }
        let d = root.path(&format!("sys/class/net/{iface}/device/driver"));
        if let Ok(target) = fs::canonicalize(&d)
            && let Some(name) = target.file_name().and_then(|s| s.to_str())
        {
            return name.to_owned();
        }
        "unknown".into()
    }

    fn read_ifindex(&self, root: &Root, iface: &str) -> Option<u32> {
        fs::read_to_string(root.path(&format!("sys/class/net/{iface}/ifindex")))
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()
    }

    fn read_operstate(&self, root: &Root, iface: &str) -> Option<String> {
        fs::read_to_string(root.path(&format!("sys/class/net/{iface}/operstate")))
            .ok()
            .map(|s| s.trim().to_owned())
    }

    fn read_boot_id(&self, root: &Root) -> String {
        fs::read_to_string(root.path("proc/sys/kernel/random/boot_id"))
            .ok()
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    }

    fn file_exists(&self, root: &Root, path: &str) -> bool {
        root.path(path).is_file()
    }

    fn read_text(&self, root: &Root, path: &str) -> Result<Option<String>, Error> {
        read_bounded_regular(&root.path(path))
    }

    fn write_text(&self, root: &Root, path: &str, content: &str, mode: u32) -> Result<(), Error> {
        atomic_write_regular(&root.path(path), content, mode)
    }

    fn remove_file(&self, root: &Root, path: &str) -> Result<(), Error> {
        match fs::remove_file(root.path(path)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::from(e)),
        }
    }

    fn iwd_snapshot(&self, root: &Root) -> IwdSnapshot {
        let p = root.path(IWD_MAIN_CONF);
        if let Ok(meta) = fs::symlink_metadata(&p)
            && meta.file_type().is_symlink()
        {
            return iwd_rank_snapshot_from_str("", true, true);
        }
        match read_bounded_regular(&p) {
            Ok(Some(text)) => iwd_rank_snapshot_from_str(&text, true, false),
            Ok(None) => iwd_rank_snapshot_from_str("", false, false),
            Err(_) => iwd_rank_snapshot_from_str("", true, true),
        }
    }

    fn set_iwd_modifier(
        &self,
        root: &Root,
        value: Option<&str>,
        cleanup_created_rank: bool,
    ) -> Result<(), Error> {
        let p = root.path(IWD_MAIN_CONF);
        if let Ok(meta) = fs::symlink_metadata(&p)
            && meta.file_type().is_symlink()
        {
            return Err(Error::refusal(
                "Refusing to modify a symlinked iwd main.conf",
            ));
        }
        let (orig, existed) = match read_bounded_regular(&p)? {
            Some(t) => (t, true),
            None => (String::new(), false),
        };
        match edit_iwd_rank_modifier(&orig, existed, value, cleanup_created_rank)? {
            Some(updated) if updated == orig => Ok(()),
            Some(updated) => atomic_write_regular(&p, &updated, 0o644),
            None => self.remove_file(root, IWD_MAIN_CONF),
        }
    }

    fn restore_iwd_modifier(&self, root: &Root, snapshot: &IwdSnapshot) -> Result<(), Error> {
        if let Some(empty) = &snapshot.empty_file_content
            && !empty.trim().is_empty()
        {
            return Err(Error::refusal(
                "Refusing to recreate iwd main.conf with saved content",
            ));
        }
        let val = snapshot
            .modifier_present
            .then_some(snapshot.modifier_value.as_str());
        self.set_iwd_modifier(root, val, !snapshot.rank_section_present)?;
        if snapshot.file_exists {
            if let Some(empty) = &snapshot.empty_file_content
                && !self.file_exists(root, IWD_MAIN_CONF)
            {
                self.write_text(root, IWD_MAIN_CONF, empty, 0o644)?;
            }
        } else if let Ok(Some(rem)) = self.read_text(root, IWD_MAIN_CONF)
            && rem.trim().is_empty()
        {
            let _ = self.remove_file(root, IWD_MAIN_CONF);
        }
        Ok(())
    }

    fn acquire_lock(
        &self,
        root: &Root,
        nonblocking: bool,
    ) -> Result<Box<dyn FileLockGuard>, Error> {
        let dir = root.path(BAND_POLICY_RUNTIME_DIR);
        fs::create_dir_all(&dir)?;
        let lock_path = root.path(BAND_POLICY_LOCK_FILE);
        #[cfg(unix)]
        {
            use nix::fcntl::{Flock, FlockArg, OFlag};
            use nix::sys::stat::Mode;
            use std::os::unix::fs::OpenOptionsExt;
            let dir_fd = nix::fcntl::open(
                &dir,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| Error::os(Some(e as i32), &format!("lock dir unsafe: {e}")))?;
            let _ = nix::sys::stat::fchmod(&dir_fd, Mode::from_bits_truncate(0o700));
            let file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).bits())
                .open(&lock_path)?;
            let arg = if nonblocking {
                FlockArg::LockExclusiveNonblock
            } else {
                FlockArg::LockExclusive
            };
            let flocked = Flock::lock(file, arg).map_err(|(_, e)| {
                Error::os(Some(e as i32), &format!("band policy lock busy: {e}"))
            })?;
            Ok(Box::new(UnixLock(flocked)))
        }
        #[cfg(not(unix))]
        {
            let _ = (lock_path, nonblocking);
            Ok(Box::new(NoopLock))
        }
    }

    fn watchdog_available(&self, root: &Root) -> bool {
        root.path("/usr/bin/systemd-run").is_file()
    }

    fn schedule_rollback(
        &self,
        _root: &Root,
        unit: &str,
        delay_s: u64,
        journal_path: &str,
    ) -> CmdResult {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_else(|| "/usr/bin/false".into());
        let unit_arg = format!("--unit={unit}");
        let active_arg = format!("--on-active={delay_s}s");
        self.run_cmd(
            &[
                "/usr/bin/systemd-run",
                "--quiet",
                "--collect",
                &unit_arg,
                &active_arg,
                "--timer-property=AccuracySec=1s",
                &exe,
                "wifi-guard",
                "--rollback-band-policy",
                journal_path,
            ],
            Duration::from_secs(8),
            false,
        )
    }
}

pub(crate) fn journal_path_for(root: &Root) -> String {
    let dir = root.path(BAND_POLICY_STATE_DIR);
    let _ = fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use nix::fcntl::OFlag;
        use nix::sys::stat::Mode;
        if let Ok(fd) = nix::fcntl::open(
            &dir,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            let _ = nix::sys::stat::fchmod(&fd, Mode::from_bits_truncate(0o700));
        }
    }
    BAND_POLICY_JOURNAL_FILE.to_owned()
}
