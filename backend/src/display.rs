// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The HDR brightness fix for games under gamescope (strips DisplayID 2.0 extensions from
//! gamescope's published EDID copy so DXVK reads the panel's CTA luminance instead of placeholders).

pub(crate) mod edid;

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dk::{Error, Map, Value, json};
use tokio::time::Instant;

use crate::core::device::processes;
use crate::core::root::read_text;
use crate::core::store::{Replace, write_file};
use crate::core::{Console, Device, Env, Fut, Module, Monitor, Op, Root, Store};
use crate::diag::{Key, shown};
use edid::{
    ATOM_EDID_PATH, ATOM_IS_EXTERNAL, MAX_FILE_BYTES, PendingWrite, RestoreAction, as_path,
    cta_max_luminance, detect_native_display_support, edid_restore_action, has_displayid,
    is_our_script, parse_prop_line, strip_displayid, valid_edid,
};

const GATE_INTERVAL: Duration = Duration::from_secs(2);
const WATCHER_RECOVERY: Duration = Duration::from_secs(30);
const ABSENT_PROBE_MAX: Duration = Duration::from_secs(32);
const CLEANUP_RETRY_MAX: Duration = Duration::from_secs(300);

const EDID_BACKUP_REL: &str = "var/lib/legiongo2companion/edid-original.bin";
/// Where 2.1.0 and earlier installed the display script; gamescope never reads it there.
const LEGACY_SCRIPTS_REL: &str = "root/.config/gamescope/scripts";
const SCRIPT_NAME: &str = "lenovo.legiongo2.oled.lua";
const DEFAULT_SETTINGS_KEYS: [&str; 3] =
    ["edid_fix", "edid_write_pending", "edid_patched_identity"];

/// Entry point for the unprivileged `display-io` helper process.
pub fn io(args: &[String]) -> i32 {
    edid::run_display_io(args, std::io::stdin())
}

#[derive(Clone, Debug)]
struct DisplayState {
    settings_error: String,
    steamos_update_needed: bool,
    edid_fix: bool,
    edid_patched: bool,
    edid_reason: String,
    edid_game_nits: f64,
}

impl Default for DisplayState {
    fn default() -> Self {
        Self {
            settings_error: String::new(),
            steamos_update_needed: false,
            edid_fix: true,
            edid_patched: false,
            edid_reason: "starting up".into(),
            edid_game_nits: 0.0,
        }
    }
}

impl DisplayState {
    fn to_json(&self) -> Value {
        json!({
            "settings_error": self.settings_error,
            "steamos_update_needed": self.steamos_update_needed,
            "edid_fix": self.edid_fix,
            "edid_patched": self.edid_patched,
            "edid_reason": self.edid_reason,
            "edid_game_nits": self.edid_game_nits,
        })
    }
}

fn round1(nits: f64) -> f64 {
    (nits * 10.0).round_ties_even() / 10.0
}

// ---------------------------------------------------------------------------
// Hardware/session seam (xprop, gamescope, file identity)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

/// Whose gamescope scripts to look after.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ScriptUser {
    config: PathBuf,
    uid: u32,
    gid: u32,
}

trait DisplayHw: Send + Sync {
    fn gamescope_running(&self, root: &Root) -> bool;
    fn display_candidates(&self, root: &Root) -> Vec<String>;
    fn run_xprop(
        &self,
        root: &Root,
        display: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Option<String>;
    fn display_owner(&self, root: &Root, display: &str) -> Option<u32>;
    fn is_safe_edid(&self, root: &Root, display: &str, path: &Path) -> bool;
    fn file_identity(&self, path: &Path) -> Result<FileIdentity, Error>;
    fn read_edid_file(&self, path: &Path) -> Result<(Vec<u8>, FileIdentity), Error>;
    fn overwrite_in_place(
        &self,
        path: &Path,
        expected: &[u8],
        replacement: &[u8],
        expected_id: Option<FileIdentity>,
    ) -> Result<RewriteStatus, Error>;
    /// The user gamescope runs as, else (Desktop Mode) the display's; `None`: not known yet.
    fn script_user(&self, root: &Root, display: &str) -> Option<ScriptUser>;
    fn script_io(&self, op: &str, user: &ScriptUser, leaf: &str, data: &[u8]) -> i32;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RewriteStatus {
    Written,
    Changed,
}

struct RealHw;

impl RealHw {
    fn open_regular(path: &Path, writable: bool) -> Result<std::fs::File, Error> {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(writable);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(
                nix::fcntl::OFlag::O_NOFOLLOW.bits()
                    | nix::fcntl::OFlag::O_NONBLOCK.bits()
                    | nix::fcntl::OFlag::O_NOCTTY.bits()
                    | nix::fcntl::OFlag::O_CLOEXEC.bits(),
            );
        }
        let file = opts.open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES as u64 {
            return Err(Error::os(Some(22), "not a bounded regular file"));
        }
        Ok(file)
    }

    fn read_capped(file: &mut std::fs::File) -> Result<Vec<u8>, Error> {
        let mut data = Vec::new();
        file.take((MAX_FILE_BYTES + 1) as u64)
            .read_to_end(&mut data)?;
        if data.len() > MAX_FILE_BYTES {
            return Err(Error::os(Some(27), "file exceeds the read limit"));
        }
        Ok(data)
    }

    fn meta_identity(meta: &std::fs::Metadata) -> FileIdentity {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            FileIdentity {
                device: meta.dev(),
                inode: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            FileIdentity {
                device: 1,
                inode: 1,
            }
        }
    }
}

impl DisplayHw for RealHw {
    fn gamescope_running(&self, root: &Root) -> bool {
        processes(root)
            .any(|dir| read_text(&dir.join("comm"), 64).is_ok_and(|c| c == "gamescope-wl"))
    }

    fn display_candidates(&self, root: &Root) -> Vec<String> {
        let dir = root.path("tmp/.X11-unix");
        let mut nums: Vec<String> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let n = name.strip_prefix('X')?;
                (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| format!(":{n}"))
            })
            .collect();
        nums.sort();
        if nums.is_empty() {
            vec![":0".into(), ":1".into()]
        } else {
            nums
        }
    }

    fn display_owner(&self, root: &Root, display: &str) -> Option<u32> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let num = display.rsplit_once(':')?.1.split('.').next()?;
            if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let meta = std::fs::metadata(root.path(&format!("tmp/.X11-unix/X{num}"))).ok()?;
            Some(meta.uid())
        }
        #[cfg(not(unix))]
        {
            let _ = (root, display);
            None
        }
    }

    fn run_xprop(
        &self,
        root: &Root,
        display: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Option<String> {
        #[cfg(unix)]
        {
            let bin = if Path::new("/usr/bin/xprop").exists() {
                "/usr/bin/xprop"
            } else {
                "xprop"
            };
            let mut cmd = std::process::Command::new(bin);
            cmd.args(args)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("DISPLAY", display)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
            if let Some(uid) = self.display_owner(root, display)
                && let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
            {
                cmd.env("HOME", &user.dir)
                    .env("USER", &user.name)
                    .env("LOGNAME", &user.name)
                    .env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"));
                if nix::unistd::geteuid().is_root() && uid != 0 {
                    use std::os::unix::process::CommandExt;
                    cmd.uid(uid).gid(user.gid.as_raw());
                }
            }
            let mut child = cmd.spawn().ok()?;
            let mut stdout = child.stdout.take()?;
            let reader = std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stdout.by_ref().take(1024 * 1024).read_to_end(&mut buf);
                buf
            });
            let deadline = std::time::Instant::now() + timeout;
            loop {
                match child.try_wait().ok()? {
                    Some(status) => {
                        let out = reader.join().ok()?;
                        if !status.success() {
                            return None;
                        }
                        return String::from_utf8(out).ok();
                    }
                    None if std::time::Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        drop(reader);
                        return None;
                    }
                    None => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (root, display, args, timeout);
            None
        }
    }

    fn is_safe_edid(&self, root: &Root, display: &str, path: &Path) -> bool {
        if !path.is_absolute() {
            return false;
        }
        let Ok(info) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if info.file_type().is_symlink() || !info.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let owner = info.uid();
            if let Some(gs_owner) = self.display_owner(root, display) {
                return owner == gs_owner;
            }
            let euid = nix::unistd::geteuid().as_raw();
            if euid == 0 { owner != 0 } else { owner == euid }
        }
        #[cfg(not(unix))]
        {
            let _ = (root, display);
            true
        }
    }

    fn file_identity(&self, path: &Path) -> Result<FileIdentity, Error> {
        let meta = std::fs::symlink_metadata(path)?;
        Ok(Self::meta_identity(&meta))
    }

    fn read_edid_file(&self, path: &Path) -> Result<(Vec<u8>, FileIdentity), Error> {
        let mut file = Self::open_regular(path, false)?;
        let id = Self::meta_identity(&file.metadata()?);
        let data = Self::read_capped(&mut file)?;
        Ok((data, id))
    }

    fn overwrite_in_place(
        &self,
        path: &Path,
        expected: &[u8],
        replacement: &[u8],
        expected_id: Option<FileIdentity>,
    ) -> Result<RewriteStatus, Error> {
        let mut file = Self::open_regular(path, true)?;
        let meta = file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let euid = nix::unistd::geteuid().as_raw();
            if euid == 0 && meta.uid() == 0 {
                return Ok(RewriteStatus::Changed);
            }
            if euid != 0 && meta.uid() != euid {
                return Ok(RewriteStatus::Changed);
            }
        }
        let opened_id = Self::meta_identity(&meta);
        if expected_id.is_some_and(|e| e != opened_id) {
            return Ok(RewriteStatus::Changed);
        }
        if Self::read_capped(&mut file)? != expected {
            return Ok(RewriteStatus::Changed);
        }
        let still_published = || {
            std::fs::symlink_metadata(path)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| Self::meta_identity(&m))
                == Some(opened_id)
        };
        if !still_published() {
            return Ok(RewriteStatus::Changed);
        }
        file.seek(SeekFrom::Start(0))?;
        file.write_all(replacement)?;
        file.set_len(replacement.len() as u64)?;
        file.sync_all()?;
        Ok(if still_published() {
            RewriteStatus::Written
        } else {
            RewriteStatus::Changed
        })
    }

    fn script_user(&self, root: &Root, display: &str) -> Option<ScriptUser> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::MetadataExt;
            let account = |uid| {
                nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
                    .ok()
                    .flatten()
            };
            let gamescope = processes(root)
                .find(|dir| read_text(&dir.join("comm"), 64).is_ok_and(|c| c == "gamescope-wl"));
            let (uid, config) = match gamescope {
                Some(process) => {
                    let mut environ = Vec::new();
                    std::fs::File::open(process.join("environ"))
                        .ok()?
                        .take(256 * 1024)
                        .read_to_end(&mut environ)
                        .ok()?;
                    // The XDG specification ignores a relative value, and so does gamescope.
                    let config = environ
                        .split(|b| *b == 0)
                        .filter_map(|entry| entry.strip_prefix(b"XDG_CONFIG_HOME="))
                        .map(|value| PathBuf::from(std::ffi::OsStr::from_bytes(value)))
                        .rfind(|path| path.is_absolute());
                    (std::fs::metadata(process).ok()?.uid(), config)
                }
                None => (self.display_owner(root, display)?, None),
            };
            let account = account(uid)?;
            Some(ScriptUser {
                config: config.unwrap_or_else(|| account.dir.join(".config")),
                uid,
                gid: account.gid.as_raw(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (root, display);
            None
        }
    }

    fn script_io(&self, op: &str, user: &ScriptUser, leaf: &str, data: &[u8]) -> i32 {
        #[cfg(unix)]
        {
            let Ok(exe) = std::env::current_exe() else {
                return 1;
            };
            let mut cmd = std::process::Command::new(exe);
            cmd.args(["display-io", op])
                .arg(&user.config)
                .arg(leaf)
                .current_dir("/")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if nix::unistd::geteuid().is_root() && user.uid != 0 {
                use std::os::unix::process::CommandExt;
                cmd.uid(user.uid).gid(user.gid);
            }
            let Ok(mut child) = cmd.spawn() else {
                return 1;
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(data);
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => return status.code().unwrap_or(1),
                    Ok(None) if std::time::Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return 1;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => return 1,
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (op, user, leaf, data);
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Module state & worker
// ---------------------------------------------------------------------------

struct Inner {
    store: Option<Store>,
    state: DisplayState,
    edid_original: Option<Vec<u8>>,
    edid_path: Option<PathBuf>,
    display: String,
    prop_cache: HashMap<String, String>,
    prop_cache_display: Option<String>,
    prop_cache_ready: bool,
    cleanup_done: bool,
    cleanup_retry_after: Duration,
    cleanup_retry_delay: Duration,
    session_retry_after: Duration,
    session_retry_delay: Duration,
}

impl Inner {
    fn new() -> Self {
        Self {
            store: None,
            state: DisplayState::default(),
            edid_original: None,
            edid_path: None,
            display: ":0".into(),
            prop_cache: HashMap::new(),
            prop_cache_display: None,
            prop_cache_ready: false,
            cleanup_done: false,
            cleanup_retry_after: Duration::ZERO,
            cleanup_retry_delay: GATE_INTERVAL,
            session_retry_after: Duration::ZERO,
            session_retry_delay: GATE_INTERVAL,
        }
    }

    fn store(&mut self, env: &Env) -> Store {
        let reopen = self.store.as_ref().is_none_or(|s| s.lost().is_some());
        if reopen {
            self.store = Some(Store::open(&env.diag, &env.settings, "display_settings"));
        }
        self.store.as_ref().unwrap().clone()
    }

    fn reset_edid_applied(&mut self, reason: impl Into<String>) {
        self.state.edid_patched = false;
        self.state.edid_game_nits = 0.0;
        self.state.edid_reason = reason.into();
    }
}

/// Display / EDID fix module.
pub struct Display {
    inner: Arc<Mutex<Inner>>,
    hw: Arc<dyn DisplayHw>,
    edid_lock: Arc<Mutex<()>>,
    monitors: RefCell<Vec<Monitor>>,
}

impl Display {
    /// Create the module.
    pub fn new(_env: &Env) -> Self {
        Self::with_hw(Arc::new(RealHw))
    }

    fn with_hw(hw: Arc<dyn DisplayHw>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new())),
            hw,
            edid_lock: Arc::new(Mutex::new(())),
            monitors: RefCell::new(Vec::new()),
        }
    }

    fn worker(&self) -> Worker {
        Worker {
            inner: self.inner.clone(),
            hw: self.hw.clone(),
            edid_lock: self.edid_lock.clone(),
        }
    }
}

/// A small regular file, never through a link; with `owner`, only that user's.
fn read_script(path: &Path, owner: Option<u32>) -> Option<Vec<u8>> {
    let mut file = RealHw::open_regular(path, false).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = file.metadata().ok()?.uid();
        if owner.is_some_and(|owner| owner != uid) {
            return None;
        }
    }
    #[cfg(not(unix))]
    let _ = owner;
    RealHw::read_capped(&mut file).ok()
}

#[derive(Clone)]
struct Worker {
    inner: Arc<Mutex<Inner>>,
    hw: Arc<dyn DisplayHw>,
    edid_lock: Arc<Mutex<()>>,
}

impl Worker {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn require_store(&self, env: &Env) -> Result<Store, Error> {
        let store = self.lock().store(env);
        if let Some(lost) = store.lost() {
            let msg = format!(
                "Display settings could not be recovered. Restore a valid settings copy and restart Decky. {lost}"
            );
            self.lock().state.settings_error = msg.clone();
            return Err(Error::new("CorruptSettings", msg).into_refusal());
        }
        Ok(store)
    }

    fn store_settings(
        &self,
        env: &Env,
        updates: Map<String, Value>,
        required: bool,
    ) -> Result<(), Error> {
        let res = (|| -> Result<(), Error> {
            let store = self.require_store(env)?;
            let mut payload = store.all()?;
            for (k, v) in updates {
                payload.insert(k, v);
            }
            store.replace(payload)
        })();
        match res {
            Ok(()) => Ok(()),
            Err(exc) if exc.name() == "CorruptSettings" => Err(exc),
            Err(exc) if required => Err(Error::refusal(format!(
                "Could not save display recovery state: {}",
                shown(&exc)
            ))),
            Err(exc) => {
                env.diag
                    .event("display", "store_settings_failed")
                    .warning()
                    .error(&exc)
                    .repeat()
                    .log();
                Ok(())
            }
        }
    }

    fn drop_retired_settings(&self, env: &Env) -> Result<(), Error> {
        let store = self.require_store(env)?;
        let current = store.all()?;
        let kept: Map<String, Value> = current
            .iter()
            .filter(|(k, _)| DEFAULT_SETTINGS_KEYS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if kept != current {
            store.replace(kept)?;
        }
        Ok(())
    }

    fn refresh_native(&self, op: &Op) -> &'static str {
        let detection = detect_native_display_support(&op.env.root);
        op.transition("native_support", detection.status)
            .with(Key::Supported, detection.status == "supported")
            .with(Key::Reason, detection.reason)
            .baseline()
            .log();
        self.lock().state.steamos_update_needed = detection.status == "absent";
        detection.status
    }

    fn backup_path(env: &Env) -> PathBuf {
        env.root.path(EDID_BACKUP_REL)
    }

    fn old_backup_path(env: &Env) -> PathBuf {
        env.settings.join("edid-original.bin")
    }

    fn load_edid_backup(&self, env: &Env) -> Option<Vec<u8>> {
        let primary = Self::backup_path(env);
        // The copy of 2.3.0 and earlier lies in the settings folder, which Decky gives to the user: any owner will do.
        let read_valid = |p: &Path, private: bool| {
            let mut file = RealHw::open_regular(p, false).ok()?;
            #[cfg(unix)]
            if private {
                use std::os::unix::fs::MetadataExt;
                let us = nix::unistd::geteuid().as_raw();
                let dir = std::fs::symlink_metadata(p.parent()?).ok()?;
                if !dir.is_dir()
                    || dir.uid() != us
                    || dir.mode() & 0o077 != 0
                    || file.metadata().ok()?.uid() != us
                {
                    return None;
                }
            }
            #[cfg(not(unix))]
            let _ = private;
            let data = RealHw::read_capped(&mut file).ok()?;
            valid_edid(&data).then_some(data)
        };
        let mut data = read_valid(&primary, true);
        let old_path = Self::old_backup_path(env);
        if let Some(old) = read_valid(&old_path, false) {
            if data.is_none() {
                if self.save_edid_backup(env, &old) {
                    data = Some(old);
                } else {
                    return Some(old);
                }
            }
            if std::fs::canonicalize(&old_path).ok() != std::fs::canonicalize(&primary).ok() {
                let _ = std::fs::remove_file(&old_path);
            }
        }
        data
    }

    fn save_edid_backup(&self, env: &Env, data: &[u8]) -> bool {
        let primary = Self::backup_path(env);
        if let Some(dir) = primary.parent() {
            if std::fs::create_dir_all(dir).is_err() {
                return false;
            }
            #[cfg(unix)]
            {
                use nix::fcntl::OFlag;
                use nix::sys::stat::Mode;
                let Ok(fd) = nix::fcntl::open(
                    dir,
                    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                ) else {
                    return false;
                };
                let Ok(st) = nix::sys::stat::fstat(&fd) else {
                    return false;
                };
                if st.st_uid != nix::unistd::geteuid().as_raw() {
                    return false;
                }
                let _ = nix::sys::stat::fchmod(&fd, Mode::from_bits_truncate(0o700));
            }
        }
        write_file(&env.diag, &primary, data, Replace::default()).is_ok()
    }

    fn forget_edid_baseline(&self, env: &Env) -> bool {
        let primary = Self::backup_path(env);
        if let Err(err) = std::fs::remove_file(&primary)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return false;
        }
        self.lock().edid_original = None;
        let mut map = Map::new();
        map.insert("edid_patched_identity".into(), Value::Null);
        let _ = self.store_settings(env, map, false);
        true
    }

    fn read_pending(&self, env: &Env) -> Option<PendingWrite> {
        let store = self.lock().store(env);
        let raw = store.get("edid_write_pending").ok()??;
        let obj = raw.as_object()?;
        if obj.get("schema").and_then(Value::as_i64) != Some(1) {
            return None;
        }
        Some(PendingWrite {
            path: obj.get("path")?.as_str()?.to_owned(),
            device: obj.get("device")?.as_u64()?,
            inode: obj.get("inode")?.as_u64()?,
            partial_sha256: obj
                .get("partial_sha256")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            original_sha256: obj.get("original_sha256")?.as_str()?.to_owned(),
        })
    }

    fn has_raw_pending(&self, env: &Env) -> bool {
        let store = self.lock().store(env);
        matches!(store.get("edid_write_pending"), Ok(Some(v)) if !v.is_null())
    }

    fn owned_identity(&self, env: &Env) -> Option<(u64, u64)> {
        let store = self.lock().store(env);
        let raw = store.get("edid_patched_identity").ok()??;
        let obj = raw.as_object()?;
        Some((obj.get("device")?.as_u64()?, obj.get("inode")?.as_u64()?))
    }

    /// This start of the console; empty when it cannot be read.
    fn boot_id(env: &Env) -> String {
        read_text(&env.root.path("proc/sys/kernel/random/boot_id"), 64).unwrap_or_default()
    }

    /// The start in which the EDID was patched; `None`: not recorded (by 2.5.0 and earlier).
    fn patched_boot(&self, env: &Env) -> Option<String> {
        let store = self.lock().store(env);
        let raw = store.get("edid_patched_identity").ok()??;
        Some(raw.get("boot_id")?.as_str()?.to_owned())
    }

    /// Record which file holds our bytes, and since which start.
    fn own(&self, env: &Env, id: FileIdentity) -> Result<(), Error> {
        let identity = json!({
            "device": id.device,
            "inode": id.inode,
            "boot_id": Self::boot_id(env),
        });
        let map = Map::from_iter([("edid_patched_identity".to_owned(), identity)]);
        self.store_settings(env, map, true)
    }

    fn clear_pending(&self, op: &Op) -> bool {
        if !self.has_raw_pending(&op.env) {
            return true;
        }
        let mut map = Map::new();
        map.insert("edid_write_pending".into(), Value::Null);
        match self.store_settings(&op.env, map, true) {
            Ok(()) => {
                op.transition("edid_recovery_store", "ready")
                    .with(Key::Store, "display_settings")
                    .with(Key::Pending, false)
                    .log();
                true
            }
            Err(exc) => {
                Self::log_unsaved(op, "clear", &exc);
                false
            }
        }
    }

    /// What puts the EDID back could not be saved.
    fn log_unsaved(op: &Op, stage: &str, exc: &Error) {
        op.transition("edid_recovery_store", "deferred")
            .warning()
            .error(exc)
            .with(Key::Store, "display_settings")
            .with(Key::Stage, stage)
            .with(Key::Pending, true)
            .log();
    }

    fn log_unwritten(op: &Op, stage: &str, exc: &Error) {
        op.event("edid_write_failed")
            .failure()
            .error(exc)
            .with(Key::Stage, stage)
            .repeat()
            .log();
    }

    fn pick_display(&self, env: &Env) -> bool {
        let mut best: Option<(String, (bool, usize))> = None;
        for cand in self.hw.display_candidates(&env.root) {
            let Some(out) = self
                .hw
                .run_xprop(&env.root, &cand, &["-root"], Duration::from_secs(5))
            else {
                continue;
            };
            let count = out.lines().filter(|l| l.starts_with("GAMESCOPE")).count();
            let control = out
                .lines()
                .any(|l| l.starts_with(&format!("{ATOM_IS_EXTERNAL}(")));
            let score = (control, count);
            if score > (false, 0) && best.as_ref().is_none_or(|(_, b)| score > *b) {
                best = Some((cand, score));
            }
        }
        let Some((chosen, _)) = best else {
            return false;
        };
        let mut inner = self.lock();
        if inner.display != chosen {
            inner.display = chosen;
            inner.prop_cache.clear();
            inner.prop_cache_display = None;
            inner.prop_cache_ready = false;
        }
        true
    }

    fn read_props_uncached(&self, env: &Env, display: &str) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let Some(text) = self.hw.run_xprop(
            &env.root,
            display,
            &["-root", ATOM_EDID_PATH],
            Duration::from_secs(3),
        ) else {
            return out;
        };
        for line in text.lines() {
            if let Some((name, Some(val))) = parse_prop_line(line) {
                out.insert(name.to_owned(), val);
            }
        }
        out
    }

    fn session_props(&self, env: &Env) -> HashMap<String, String> {
        let now = env.clock.now();
        let (cached, retry_after, display) = {
            let inner = self.lock();
            let cached = if inner.prop_cache_ready
                && inner.prop_cache_display.as_deref() == Some(inner.display.as_str())
            {
                Some(inner.prop_cache.clone())
            } else {
                None
            };
            (cached, inner.session_retry_after, inner.display.clone())
        };
        if now < retry_after && cached.is_none() && !self.hw.gamescope_running(&env.root) {
            return HashMap::new();
        }
        let mut props = cached.unwrap_or_else(|| self.read_props_uncached(env, &display));
        if props.is_empty() {
            if now < retry_after {
                return HashMap::new();
            }
            self.lock().session_retry_after = now + GATE_INTERVAL;
            if !self.pick_display(env) {
                if !self.hw.gamescope_running(&env.root) {
                    let mut inner = self.lock();
                    let delay = inner.session_retry_delay;
                    inner.session_retry_after = now + delay;
                    inner.session_retry_delay = (delay * 2).min(ABSENT_PROBE_MAX);
                }
                return HashMap::new();
            }
            let display = self.lock().display.clone();
            props = self.read_props_uncached(env, &display);
            if props.is_empty() {
                return HashMap::new();
            }
        }
        let mut inner = self.lock();
        inner.session_retry_delay = GATE_INTERVAL;
        if let Some(p) = as_path(props.get(ATOM_EDID_PATH).map(String::as_str)) {
            inner.edid_path = Some(PathBuf::from(p));
        }
        props
    }

    fn cleanup_old_display_fix(&self, op: &Op) -> bool {
        let now = op.env.clock.now();
        if now < self.lock().cleanup_retry_after {
            return false;
        }
        let status = self.refresh_native(op);
        if !matches!(status, "supported" | "absent") {
            return false;
        }
        match self.remove_old_scripts(op, status == "absent") {
            Ok(None) => false, // gamescope's user is not known yet
            Ok(Some(outcome)) => {
                if outcome != "nothing to remove" {
                    op.event("old_script_cleanup")
                        .with(Key::Outcome, outcome)
                        .log();
                }
                true
            }
            Err(exc) => {
                op.event("old_script_cleanup_failed")
                    .warning()
                    .error(&exc)
                    .repeat()
                    .log();
                // Each attempt starts a helper process as gamescope's user.
                self.bump_cleanup_backoff(now);
                false
            }
        }
    }

    /// Remove the display script 2.3.0 and earlier installed: what was done, or `None` to ask again.
    /// `restore` (no native profile, SteamOS 3.8) puts back the user's own script that was kept as .backup; with the
    /// native profile it would override SteamOS, so it stays where it is.
    fn remove_old_scripts(&self, op: &Op, restore: bool) -> Result<Option<&'static str>, Error> {
        let display = self.lock().display.clone();
        let Some(user) = self.hw.script_user(&op.env.root, &display) else {
            return Ok(None);
        };
        let scripts = user.config.join("gamescope/scripts");
        let backup_name = format!("{SCRIPT_NAME}.backup");

        let legacy = op.env.root.path(LEGACY_SCRIPTS_REL);
        if legacy != scripts {
            for leaf in [SCRIPT_NAME, &backup_name] {
                let path = legacy.join(leaf);
                if is_our_script(read_script(&path, None).as_deref()) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }

        let installed = scripts.join(SCRIPT_NAME);
        // What the user does not own got there through a link or from someone else: not theirs, nor ours.
        let read = |leaf: &str| read_script(&scripts.join(leaf), Some(user.uid));
        let unlink = |leaf: &str, data: &[u8]| {
            if read(leaf).as_deref() != Some(data) {
                let text = "the file changed while it was being removed";
                return Err(Error::os(Some(11), text));
            }
            match self.script_io(op, "unlink", &user, leaf, &[]) {
                0 | 2 => Ok(()),
                _ => Err(Error::os(Some(5), "could not remove the file")),
            }
        };

        let current = read(SCRIPT_NAME);
        if current.is_none() && std::fs::symlink_metadata(&installed).is_ok() {
            return Ok(Some("kept an unreadable display script"));
        }
        if current.is_some() && !is_our_script(current.as_deref()) {
            return Ok(Some("kept a third-party display script"));
        }
        let mut saved = read(&backup_name);
        if is_our_script(saved.as_deref()) {
            unlink(&backup_name, &saved.take().unwrap_or_default())?;
        }
        if restore && let Some(saved) = saved {
            if self.script_io(op, "write", &user, SCRIPT_NAME, &saved) != 0 {
                let text = "could not restore the previous display script";
                return Err(Error::os(Some(5), text));
            }
            unlink(&backup_name, &saved)?;
            return Ok(Some("restored the previous display script"));
        }
        if let Some(current) = current {
            unlink(SCRIPT_NAME, &current)?;
            return Ok(Some("removed the old display script"));
        }
        Ok(Some("nothing to remove"))
    }

    fn script_io(&self, op: &Op, what: &str, user: &ScriptUser, leaf: &str, data: &[u8]) -> i32 {
        let code = self.hw.script_io(what, user, leaf, data);
        if !matches!(code, 0 | 2) {
            op.event("script_io_failed")
                .failure()
                .with(Key::Operation, what)
                .with(Key::Returncode, code)
                .repeat()
                .log();
        }
        code
    }

    fn bump_cleanup_backoff(&self, now: Duration) {
        let mut inner = self.lock();
        let delay = inner.cleanup_retry_delay;
        inner.cleanup_retry_after = now + delay;
        inner.cleanup_retry_delay = (delay * 2).min(CLEANUP_RETRY_MAX);
    }

    fn rewrite_with_journal(
        &self,
        op: &Op,
        path: &Path,
        expected: &[u8],
        replacement: &[u8],
        expected_id: Option<FileIdentity>,
    ) -> RewriteStatusOrFail {
        let display = self.lock().display.clone();
        if !self.hw.is_safe_edid(&op.env.root, &display, path) {
            return RewriteStatusOrFail::Failed;
        }
        let Ok(id) = self.hw.file_identity(path) else {
            return RewriteStatusOrFail::Failed;
        };
        if expected_id.is_some_and(|e| e != id) {
            return RewriteStatusOrFail::Changed;
        }
        let prev_pending = self
            .lock()
            .store(&op.env)
            .get("edid_write_pending")
            .ok()
            .flatten()
            .filter(|v| !v.is_null());
        let orig_bytes = self
            .lock()
            .edid_original
            .clone()
            .unwrap_or_else(|| expected.to_vec());
        let pending_val = json!({
            "schema": 1,
            "path": path.to_string_lossy(),
            "device": id.device,
            "inode": id.inode,
            "partial_sha256": Value::Null,
            "original_sha256": dk::fs::sha256(&orig_bytes),
        });
        let mut map = Map::new();
        map.insert("edid_write_pending".into(), pending_val.clone());
        if let Err(exc) = self.store_settings(&op.env, map, true) {
            Self::log_unsaved(op, "intent", &exc);
            return RewriteStatusOrFail::Failed;
        }
        match self
            .hw
            .overwrite_in_place(path, expected, replacement, Some(id))
        {
            Ok(RewriteStatus::Written) => {
                self.clear_pending(op);
                RewriteStatusOrFail::Written
            }
            Ok(RewriteStatus::Changed) => {
                self.clear_pending(op);
                RewriteStatusOrFail::Changed
            }
            Err(exc) => {
                Self::log_unwritten(op, "write", &exc);
                // Attempt rollback to expected bytes on the same inode.
                if let Ok((cur, cur_id)) = self.hw.read_edid_file(path)
                    && cur_id == id
                {
                    let undone = self.hw.overwrite_in_place(path, &cur, expected, Some(id));
                    if let Err(exc) = &undone {
                        Self::log_unwritten(op, "rollback", exc);
                    }
                    if undone == Ok(RewriteStatus::Written) {
                        if let Some(prev) = prev_pending {
                            let mut map = Map::new();
                            map.insert("edid_write_pending".into(), prev);
                            if let Err(exc) = self.store_settings(&op.env, map, true) {
                                Self::log_unsaved(op, "previous", &exc);
                            }
                        } else {
                            self.clear_pending(op);
                        }
                        return RewriteStatusOrFail::Failed;
                    }
                    // The failed rollback wrote too: the proof is of what is in the file now.
                    if let Ok((left, left_id)) = self.hw.read_edid_file(path)
                        && left_id == id
                    {
                        let mut p = pending_val;
                        p["partial_sha256"] = json!(dk::fs::sha256(&left));
                        let map = Map::from_iter([("edid_write_pending".to_owned(), p)]);
                        if let Err(exc) = self.store_settings(&op.env, map, true) {
                            Self::log_unsaved(op, "partial", &exc);
                        }
                    }
                }
                RewriteStatusOrFail::Failed
            }
        }
    }

    fn edid_restore(&self, op: &Op) -> bool {
        let _guard = self.edid_lock.lock().unwrap_or_else(|e| e.into_inner());

        // Self-sufficient restore: load backup and discover path if not yet populated.
        if self.lock().edid_original.is_none()
            && let Some(loaded) = self.load_edid_backup(&op.env)
        {
            self.lock().edid_original = Some(loaded);
        }
        let mut pending = self.read_pending(&op.env);
        let mut raw_pending = self.has_raw_pending(&op.env);
        if self.lock().edid_path.is_none() {
            self.session_props(&op.env);
            if self.lock().edid_path.is_none()
                && let Some(ref p) = pending
                && Path::new(&p.path).is_absolute()
                && !std::fs::symlink_metadata(&p.path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                self.lock().edid_path = Some(PathBuf::from(&p.path));
            }
        }

        let mut original = self.lock().edid_original.clone();
        let path = self.lock().edid_path.clone();

        if let Some(ref p) = pending
            && Path::new(&p.path).is_absolute()
            && path.as_deref() != Some(Path::new(&p.path))
        {
            match std::fs::symlink_metadata(&p.path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    op.transition("edid_recovery", "target_gone")
                        .with(Key::Pending, false)
                        .log();
                    if !(self.forget_edid_baseline(&op.env) && self.clear_pending(op)) {
                        return false;
                    }
                    pending = None;
                    raw_pending = false;
                    original = None;
                }
                _ => {}
            }
        }

        if raw_pending {
            let valid_pending = pending.as_ref().is_some_and(|p| {
                path.as_deref() == Some(Path::new(&p.path))
                    && original
                        .as_deref()
                        .is_some_and(|orig| p.original_sha256 == dk::fs::sha256(orig))
            });
            if !valid_pending {
                self.lock().reset_edid_applied(
                    "EDID write recovery is pending; original bytes were preserved",
                );
                op.transition("edid_recovery", "invalid_proof")
                    .warning()
                    .with(Key::Pending, true)
                    .log();
                return false;
            }
        }

        let Some(original) = original else {
            self.lock().reset_edid_applied("turned off");
            return true;
        };
        let Some(path) = path else {
            let boot = Self::boot_id(&op.env);
            let gone = match self.patched_boot(&op.env) {
                // A copy of an earlier version says nothing about its age: let go as that version did, but keep it.
                None => true,
                // The patched file belonged to the session of an earlier start.
                Some(then) if ![&then, &boot].iter().any(|id| id.is_empty()) && then != boot => {
                    self.forget_edid_baseline(&op.env)
                }
                Some(_) => false,
            };
            // Patched in this start: a missing path means "unknown", not "restored".
            self.lock().reset_edid_applied(match gone {
                true => "turned off",
                false => "gamescope publishes no EDID path; restoration will retry",
            });
            return gone;
        };

        if let Err(e) = std::fs::symlink_metadata(&path)
            && e.kind() == std::io::ErrorKind::NotFound
        {
            self.lock()
                .reset_edid_applied("turned off, EDID path disappeared");
            return self.clear_pending(op);
        }

        let display = self.lock().display.clone();
        if !self.hw.is_safe_edid(&op.env.root, &display, &path) {
            self.lock()
                .reset_edid_applied("refusing an unsafe EDID path; original not restored");
            op.transition("edid_recovery", "unsafe_path")
                .warning()
                .with(Key::Pending, true)
                .log();
            return false;
        }

        let (current, id) = match self.hw.read_edid_file(&path) {
            Ok(pair) => pair,
            Err(e) if e.errno() == Some(dk::ENOENT) => {
                self.lock()
                    .reset_edid_applied("turned off, EDID path disappeared");
                return self.clear_pending(op);
            }
            Err(exc) => {
                self.lock().reset_edid_applied(
                    "could not read the published EDID; restoration will retry",
                );
                op.transition("edid_recovery", "read_failed")
                    .warning()
                    .error(&exc)
                    .with(Key::Pending, true)
                    .log();
                return false;
            }
        };

        let owned = self.owned_identity(&op.env);
        let action = edid_restore_action(
            &current,
            &original,
            (id.device, id.inode),
            pending.as_ref(),
            owned,
        );
        if action == RestoreAction::NotOurs && !self.forget_edid_baseline(&op.env) {
            return false;
        }
        if matches!(action, RestoreAction::NotOurs | RestoreAction::Foreign) {
            op.transition("edid_recovery", "foreign")
                .with(Key::Pending, false)
                .log();
            self.lock()
                .reset_edid_applied("turned off, display EDID changed");
            return true;
        }
        if action == RestoreAction::Unverified {
            self.lock().reset_edid_applied(
                "Partial EDID ownership is unverified; original bytes were preserved",
            );
            op.transition("edid_recovery", "ownership_unverified")
                .warning()
                .with(Key::Pending, true)
                .log();
            return false;
        }

        let result = match action {
            RestoreAction::Rewrite => {
                self.rewrite_with_journal(op, &path, &current, &original, Some(id))
            }
            RestoreAction::Written => RewriteStatusOrFail::Written,
            RestoreAction::Changed => RewriteStatusOrFail::Changed,
            _ => RewriteStatusOrFail::Failed,
        };

        match result {
            RewriteStatusOrFail::Written => {
                if !self.clear_pending(op) {
                    self.lock()
                        .reset_edid_applied("EDID restored; recovery metadata cleanup will retry");
                    return false;
                }
                let _ = self.forget_edid_baseline(&op.env);
                self.lock().reset_edid_applied("turned off");
                op.transition("edid_recovery", "restored")
                    .with(Key::Restored, true)
                    .with(Key::Pending, false)
                    .log();
                true
            }
            RewriteStatusOrFail::Changed => {
                if !self.clear_pending(op) {
                    return false;
                }
                self.lock()
                    .reset_edid_applied("EDID changed while it was being restored");
                true
            }
            RewriteStatusOrFail::Failed => {
                let mut inner = self.lock();
                inner.state.edid_patched = true;
                inner.state.edid_reason = "could not restore the original EDID; retrying".into();
                op.transition("edid_recovery", "restore_failed")
                    .warning()
                    .with(Key::Pending, true)
                    .log();
                false
            }
        }
    }

    fn edid_pass(&self, op: &Op) {
        let _guard = self.edid_lock.lock().unwrap_or_else(|e| e.into_inner());
        if op.stopped() {
            return;
        }
        if !self.lock().state.edid_fix {
            drop(_guard);
            let _ = self.edid_restore(op);
            return;
        }

        self.session_props(&op.env);
        if self.has_raw_pending(&op.env) {
            drop(_guard);
            if !self.edid_restore(op) {
                return;
            }
            let _re = self.edid_lock.lock().unwrap_or_else(|e| e.into_inner());
            if op.stopped() || !self.lock().state.edid_fix {
                return;
            }
            self.edid_pass_locked(op);
            return;
        }
        self.edid_pass_locked(op);
    }

    fn edid_pass_locked(&self, op: &Op) {
        let (path, display) = {
            let inner = self.lock();
            (inner.edid_path.clone(), inner.display.clone())
        };
        let Some(path) = path else {
            self.lock()
                .reset_edid_applied("gamescope publishes no EDID path");
            return;
        };
        if !self.hw.is_safe_edid(&op.env.root, &display, &path) {
            self.lock()
                .reset_edid_applied("refusing an unsafe EDID path");
            op.transition("edid_recovery", "unsafe_path")
                .warning()
                .with(Key::Pending, true)
                .log();
            return;
        }
        let (data, id) = match self.hw.read_edid_file(&path) {
            Ok(pair) => pair,
            Err(exc) => {
                self.lock().reset_edid_applied("EDID file unreadable");
                op.transition("edid_recovery", "read_failed")
                    .warning()
                    .error(&exc)
                    .with(Key::Pending, true)
                    .log();
                return;
            }
        };

        if !has_displayid(&data) {
            let mut ours = self
                .lock()
                .edid_original
                .as_deref()
                .and_then(strip_displayid);
            let owned = self.owned_identity(&op.env);
            if ours.as_deref() == Some(data.as_slice())
                && owned.is_some_and(|o| o != (id.device, id.inode))
                && self.forget_edid_baseline(&op.env)
            {
                ours = None;
            }
            let applied = ours.as_deref() == Some(data.as_slice());
            if applied && owned.is_some() && self.patched_boot(&op.env).is_none() {
                let _ = self.own(&op.env, id); // patched by an earlier version, in this start
            }
            let nits = cta_max_luminance(&data).map(round1).unwrap_or(0.0);
            {
                let mut inner = self.lock();
                inner.state.edid_patched = applied;
                inner.state.edid_game_nits = nits;
                inner.state.edid_reason = if applied {
                    "applied, games read the panel's real values".into()
                } else {
                    "nothing to fix on this display".into()
                };
            }
            op.transition(
                "edid_recovery",
                if applied { "applied" } else { "unnecessary" },
            )
            .with(Key::Pending, false)
            .log();
            return;
        }

        let Some(nits) = cta_max_luminance(&data) else {
            self.lock()
                .reset_edid_applied("CTA block carries no luminance, leaving the EDID alone");
            return;
        };
        let Some(patched) = strip_displayid(&data) else {
            self.lock()
                .reset_edid_applied("EDID has an unexpected layout");
            return;
        };
        if self
            .hw
            .read_edid_file(&path)
            .ok()
            .map(|(b, _)| b)
            .as_deref()
            != Some(data.as_slice())
        {
            self.lock()
                .reset_edid_applied("EDID changed while it was being checked");
            return;
        }

        self.lock().edid_original = Some(data.clone());
        if !self.save_edid_backup(&op.env, &data) {
            self.lock()
                .reset_edid_applied("could not save the original EDID");
            self.lock().edid_original = None;
            op.transition("edid_recovery", "backup_failed")
                .warning()
                .with(Key::Stage, "backup")
                .with(Key::Pending, true)
                .log();
            return;
        }
        if let Err(exc) = self.own(&op.env, id) {
            self.lock()
                .reset_edid_applied("could not save the original EDID");
            Self::log_unsaved(op, "identity", &exc);
            return;
        }

        match self.rewrite_with_journal(op, &path, &data, &patched, Some(id)) {
            RewriteStatusOrFail::Written => {
                let mut inner = self.lock();
                inner.state.edid_patched = true;
                inner.state.edid_game_nits = round1(nits);
                inner.state.edid_reason = "applied, games read the panel's real values".into();
                op.transition("edid_recovery", "applied")
                    .with(Key::Pending, false)
                    .log();
            }
            RewriteStatusOrFail::Changed => {
                self.lock()
                    .reset_edid_applied("EDID changed while it was being written");
            }
            RewriteStatusOrFail::Failed => {
                self.lock()
                    .reset_edid_applied("could not write the EDID file");
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RewriteStatusOrFail {
    Written,
    Changed,
    Failed,
}

async fn gate_loop(op: Op, worker: Worker) -> Result<(), Error> {
    loop {
        let w = worker.clone();
        let _ = op
            .blocking(move |op| {
                if !w.lock().cleanup_done && w.cleanup_old_display_fix(op) {
                    w.lock().cleanup_done = true;
                }
                w.edid_pass(op);
                Ok(())
            })
            .await;
        op.sleep(GATE_INTERVAL).await?;
    }
}

#[cfg(target_os = "linux")]
async fn watch_properties(op: Op, worker: Worker) -> Result<(), Error> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lost_at: Option<Instant> = None;
    let mut probe_after = Instant::now();
    let mut delay = GATE_INTERVAL;

    loop {
        op.check()?;
        let now = Instant::now();
        if now < probe_after {
            let w = worker.clone();
            let running = op
                .blocking(move |op| Ok(w.hw.gamescope_running(&op.env.root)))
                .await
                .unwrap_or(false);
            if !running {
                op.sleep(GATE_INTERVAL).await?;
                continue;
            }
        }
        let w = worker.clone();
        let picked = op
            .blocking(move |op| Ok(w.pick_display(&op.env)))
            .await
            .unwrap_or(false);
        if !picked {
            lost_at = None;
            {
                let mut inner = worker.lock();
                inner.prop_cache.clear();
                inner.prop_cache_display = None;
                inner.prop_cache_ready = false;
            }
            probe_after = Instant::now() + delay;
            delay = (delay * 2).min(ABSENT_PROBE_MAX);
            op.sleep(GATE_INTERVAL).await?;
            continue;
        }
        delay = GATE_INTERVAL;
        let display = worker.lock().display.clone();
        let w = worker.clone();
        let d = display.clone();
        let initial = op
            .blocking(move |op| Ok(w.read_props_uncached(&op.env, &d)))
            .await
            .unwrap_or_default();
        {
            let mut inner = worker.lock();
            inner.prop_cache = initial.clone();
            inner.prop_cache_display = Some(display.clone());
            inner.prop_cache_ready = !initial.is_empty();
        }

        let w = worker.clone();
        let d = display.clone();
        let (bin, owner_env) = op
            .blocking(move |op| {
                let bin = if Path::new("/usr/bin/xprop").exists() {
                    "/usr/bin/xprop"
                } else {
                    "xprop"
                };
                let owner = w.hw.display_owner(&op.env.root, &d).and_then(|uid| {
                    nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
                        .ok()
                        .flatten()
                        .map(|u| (uid, u.gid.as_raw(), u.dir, u.name))
                });
                Ok((bin, owner))
            })
            .await?;
        let mut cmd = tokio::process::Command::new(bin);
        cmd.args(["-spy", "-root", ATOM_EDID_PATH])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &display)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        if let Some((uid, gid, dir, name)) = owner_env {
            cmd.env("HOME", &dir)
                .env("USER", &name)
                .env("LOGNAME", &name)
                .env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"));
            if nix::unistd::geteuid().is_root() && uid != 0 {
                cmd.uid(uid).gid(gid);
            }
        }
        if let Ok(mut child) = cmd.spawn()
            && let Some(stdout) = child.stdout.take()
        {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                tokio::select! {
                    line = lines.next_line() => {
                        match line {
                            Ok(Some(text)) => {
                                lost_at = None;
                                if let Some((name, val)) = parse_prop_line(text.trim()) {
                                    let mut inner = worker.lock();
                                    if inner.prop_cache_display.as_deref() == Some(display.as_str()) {
                                        match val {
                                            Some(v) => { inner.prop_cache.insert(name.to_owned(), v); }
                                            None => { inner.prop_cache.remove(name); }
                                        }
                                        inner.prop_cache_ready = true;
                                    }
                                }
                            }
                            _ => break,
                        }
                    }
                    _ = op.sleep(Duration::from_secs(60)) => {
                        if op.stopped() {
                            break;
                        }
                    }
                }
            }
            let _ = child.kill().await;
        }
        {
            let mut inner = worker.lock();
            if inner.prop_cache_display.as_deref() == Some(display.as_str()) {
                inner.prop_cache.clear();
                inner.prop_cache_display = None;
                inner.prop_cache_ready = false;
            }
        }
        let first_lost = *lost_at.get_or_insert_with(Instant::now);
        if first_lost.elapsed() >= WATCHER_RECOVERY {
            op.event("property_watcher_disconnected")
                .warning()
                .repeat()
                .log();
        }
        op.sleep(Duration::from_millis(500)).await?;
    }
}

impl Module for Display {
    fn applicable<'a>(&'a self, _env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        Box::pin(async move { Ok(device.console == Some(Console::Go2)) })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let w = worker.clone();
            let edid_fix = match op
                .blocking(move |op| {
                    let store = w.require_store(&op.env)?;
                    let val = store
                        .get("edid_fix")?
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    let _ = w.drop_retired_settings(&op.env);
                    let orig = w.load_edid_backup(&op.env);
                    let mut inner = w.lock();
                    inner.state.settings_error.clear();
                    inner.state.edid_fix = val;
                    inner.edid_original = orig;
                    inner.cleanup_retry_after = Duration::ZERO;
                    inner.cleanup_retry_delay = GATE_INTERVAL;
                    Ok(val)
                })
                .await
            {
                Ok(val) => val,
                Err(exc) => {
                    worker.lock().state.settings_error = format!(
                        "Display settings are unavailable; the module was not started. {}",
                        shown(&exc)
                    );
                    op.event("settings_unavailable").failure().error(&exc).log();
                    return Err(exc);
                }
            };
            let _ = edid_fix;
            op.check()?;
            let w = worker.clone();
            op.blocking(move |op| {
                let _ = w.pick_display(&op.env);
                if op.check().is_err() {
                    return Err(Error::new(
                        crate::core::work::STOPPED,
                        "Display stopped while starting.",
                    )
                    .into_refusal());
                }
                let done = w.cleanup_old_display_fix(op);
                w.lock().cleanup_done = done;
                if op.check().is_err() {
                    return Err(Error::new(
                        crate::core::work::STOPPED,
                        "Display stopped while starting.",
                    )
                    .into_refusal());
                }
                w.edid_pass(op);
                Ok(())
            })
            .await?;
            op.check()?;
            let mut mons = self.monitors.borrow_mut();
            if mons.is_empty() {
                let w = worker.clone();
                mons.push(op.monitor(move |op| gate_loop(op, w)));
                #[cfg(target_os = "linux")]
                {
                    let w = worker.clone();
                    mons.push(op.monitor(move |op| watch_properties(op, w)));
                }
            }
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        let worker = self.worker();
        Box::pin(async move {
            match rpc {
                "display_get_state" => {
                    op.blocking(move |op| {
                        let _ = worker.require_store(&op.env);
                        worker.refresh_native(op);
                        Ok(worker.lock().state.to_json())
                    })
                    .await
                }
                "display_set_edid_fix" => {
                    let Some(Value::Bool(enabled)) = args.first() else {
                        return Err(Error::refusal("enabled must be a boolean"));
                    };
                    let enabled = *enabled;
                    op.blocking(move |op| {
                        let store = worker.require_store(&op.env)?;
                        store.set("edid_fix", enabled)?;
                        store.commit()?;
                        worker.lock().state.edid_fix = enabled;
                        if enabled {
                            worker.edid_pass(op);
                        } else {
                            let _ = worker.edid_restore(op);
                        }
                        Ok(worker.lock().state.to_json())
                    })
                    .await
                }
                _ => Err(Error::refusal(format!("Unknown display call: {rpc}"))),
            }
        })
    }

    fn unload(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let handles = std::mem::take(&mut *self.monitors.borrow_mut());
            for handle in handles {
                handle.stop().await;
            }
            let _ = op
                .blocking(move |op| {
                    let _ = worker.require_store(&op.env);
                    let _ = worker.edid_restore(op);
                    Ok(())
                })
                .await;
            Ok(())
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        self.unload(op)
    }

    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let handles = std::mem::take(&mut *self.monitors.borrow_mut());
            for handle in handles {
                handle.stop().await;
            }
            let restored = op.blocking(move |op| Ok(worker.edid_restore(op))).await?;
            if !restored {
                return Err(Error::refusal(
                    "Display restoration could not be confirmed. Retry cleanup in Gaming Mode.",
                ));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
