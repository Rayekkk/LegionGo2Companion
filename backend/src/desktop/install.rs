// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Desktop app artifact installation, session publication and safe uninstall.

use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dk::Error;
use serde_json::{Value, json};

use crate::diag::{Diag, Key};

pub(crate) const MARKER: &str = "LegionGo2Companion managed Desktop";
const MANAGED_ENTRY_KEY: &str = "X-LegionGo2Companion-Managed=true";
pub(crate) const APP_ID: &str = "legiongo2companion";
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_ours_bytes(prefix: &[u8]) -> bool {
    prefix.windows(MARKER.len()).any(|w| w == MARKER.as_bytes())
        || prefix
            .windows(MANAGED_ENTRY_KEY.len())
            .any(|w| w == MANAGED_ENTRY_KEY.as_bytes())
}

#[derive(Clone, Debug)]
pub(crate) struct DesktopInstall {
    pub plugin_dir: PathBuf,
    pub home: PathBuf,
    pub uid: u32,
    pub gid: u32,
}

impl DesktopInstall {
    pub(crate) fn new(
        plugin_dir: PathBuf,
        home: PathBuf,
        uid: u32,
        gid: u32,
    ) -> Result<Self, Error> {
        let home_str = home.to_string_lossy();
        if home_str.bytes().any(|b| b < 32) {
            return Err(Error::refusal("Invalid Desktop home directory."));
        }
        Ok(Self {
            plugin_dir,
            home,
            uid,
            gid,
        })
    }

    fn private_dir(&self) -> PathBuf {
        self.home.join(".local/share").join(APP_ID)
    }

    #[cfg(unix)]
    fn check_dir_fd(&self, fd: &std::os::fd::OwnedFd) -> Result<(), Error> {
        use nix::sys::stat::{SFlag, fstat};
        let st = fstat(fd).map_err(|e| Error::os(Some(e as i32), &format!("fstat failed: {e}")))?;
        let ftype = SFlag::from_bits_truncate(st.st_mode);
        if !ftype.contains(SFlag::S_IFDIR) {
            return Err(Error::refusal("Unsafe Desktop installation directory."));
        }
        if nix::unistd::geteuid().is_root()
            && ((st.st_uid != 0 && st.st_uid != self.uid) || (st.st_mode & 0o022) != 0)
        {
            return Err(Error::refusal("Unsafe Desktop installation directory."));
        }
        Ok(())
    }

    #[cfg(unix)]
    fn open_dir_pinned(
        &self,
        dir: &Path,
        dir_mode: u32,
        create: bool,
    ) -> Result<std::os::fd::OwnedFd, Error> {
        use nix::errno::Errno;
        use nix::fcntl::{OFlag, open, openat};
        use nix::sys::stat::{Mode, fchmod, mkdirat};
        use nix::unistd::{Gid, Uid, fchown, geteuid};

        let rel = dir
            .strip_prefix(&self.home)
            .map_err(|_| Error::refusal("Unsafe Desktop installation directory."))?;
        let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let mut cur_fd = open(&self.home, dir_flags, Mode::empty()).map_err(|e| {
            if matches!(e, Errno::ELOOP | Errno::ENOTDIR) {
                Error::refusal("Unsafe Desktop installation directory.")
            } else {
                Error::os(Some(e as i32), &format!("open failed: {e}"))
            }
        })?;
        self.check_dir_fd(&cur_fd)?;

        let parts: Vec<&std::ffi::OsStr> = rel
            .components()
            .map(|c| match c {
                Component::Normal(name) => Ok(name),
                _ => Err(Error::refusal("Unsafe Desktop installation directory.")),
            })
            .collect::<Result<_, _>>()?;

        for (idx, comp) in parts.iter().enumerate() {
            let mode = if idx + 1 == parts.len() {
                dir_mode
            } else {
                0o755
            };
            let next_fd = match openat(&cur_fd, *comp, dir_flags, Mode::empty()) {
                Ok(fd) => {
                    self.check_dir_fd(&fd)?;
                    fd
                }
                Err(Errno::ENOENT) if create => {
                    match mkdirat(&cur_fd, *comp, Mode::from_bits_truncate(mode)) {
                        Ok(()) | Err(Errno::EEXIST) => {}
                        Err(e) => {
                            return Err(Error::os(Some(e as i32), &format!("mkdirat failed: {e}")));
                        }
                    }
                    let fd = openat(&cur_fd, *comp, dir_flags, Mode::empty()).map_err(|e| {
                        if matches!(e, Errno::ELOOP | Errno::ENOTDIR) {
                            Error::refusal("Unsafe Desktop installation directory.")
                        } else {
                            Error::os(Some(e as i32), &format!("openat failed: {e}"))
                        }
                    })?;
                    self.check_dir_fd(&fd)?;
                    let _ = fchmod(&fd, Mode::from_bits_truncate(mode));
                    if geteuid().is_root() {
                        fchown(
                            &fd,
                            Some(Uid::from_raw(self.uid)),
                            Some(Gid::from_raw(self.gid)),
                        )
                        .map_err(|e| Error::os(Some(e as i32), &format!("fchown failed: {e}")))?;
                    }
                    fd
                }
                Err(Errno::ELOOP | Errno::ENOTDIR) => {
                    return Err(Error::refusal("Unsafe Desktop installation directory."));
                }
                Err(e) => return Err(Error::os(Some(e as i32), &format!("openat failed: {e}"))),
            };
            cur_fd = next_fd;
        }

        if create && dir_mode == 0o700 {
            let _ = fchmod(&cur_fd, Mode::from_bits_truncate(dir_mode));
            if geteuid().is_root() {
                fchown(
                    &cur_fd,
                    Some(Uid::from_raw(self.uid)),
                    Some(Gid::from_raw(self.gid)),
                )
                .map_err(|e| Error::os(Some(e as i32), &format!("fchown failed: {e}")))?;
            }
        }
        Ok(cur_fd)
    }

    #[cfg(unix)]
    fn is_ours_in_dir(
        dir_fd: &std::os::fd::OwnedFd,
        filename: &str,
    ) -> Result<Option<bool>, Error> {
        use nix::errno::Errno;
        use nix::fcntl::{OFlag, openat};
        use nix::sys::stat::{Mode, SFlag, fstat};

        let fd = match openat(
            dir_fd,
            filename,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(Errno::ELOOP) => return Err(Error::refusal("Unexpected Desktop artifact.")),
            Err(e) => return Err(Error::os(Some(e as i32), &format!("openat failed: {e}"))),
        };
        let st =
            fstat(&fd).map_err(|e| Error::os(Some(e as i32), &format!("fstat failed: {e}")))?;
        if !SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFREG) {
            return Err(Error::refusal("Unexpected Desktop artifact."));
        }
        let mut buf = Vec::new();
        fs::File::from(fd).take(4096).read_to_end(&mut buf)?;
        Ok(Some(is_ours_bytes(&buf)))
    }

    #[cfg(unix)]
    fn read_regular_in_dir(dir_fd: &std::os::fd::OwnedFd, filename: &str) -> Option<Vec<u8>> {
        use nix::fcntl::{OFlag, openat};
        use nix::sys::stat::{Mode, SFlag, fstat};

        let fd = openat(
            dir_fd,
            filename,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let st = fstat(&fd).ok()?;
        if !SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFREG) {
            return None;
        }
        let mut buf = Vec::new();
        fs::File::from(fd).read_to_end(&mut buf).ok()?;
        Some(buf)
    }

    #[cfg(not(unix))]
    fn is_ours(path: &Path) -> Result<Option<bool>, Error> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::from(e)),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(Error::refusal("Unexpected Desktop artifact."));
        }
        let mut buf = Vec::new();
        fs::File::open(path)?.take(4096).read_to_end(&mut buf)?;
        Ok(Some(is_ours_bytes(&buf)))
    }

    #[cfg(not(unix))]
    fn ensure_dir(&self, dir: &Path) -> Result<(), Error> {
        let rel = dir
            .strip_prefix(&self.home)
            .map_err(|_| Error::refusal("Unsafe Desktop installation directory."))?;
        let mut cur = self.home.clone();
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            return Err(Error::refusal("Unsafe Desktop installation directory."));
        }
        for comp in rel.components() {
            match comp {
                Component::Normal(name) => cur.push(name),
                _ => return Err(Error::refusal("Unsafe Desktop installation directory.")),
            }
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(Error::refusal("Unsafe Desktop installation directory."));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&cur)?;
                }
                Err(e) => return Err(Error::from(e)),
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn write_managed(
        &self,
        dir: &Path,
        filename: &str,
        content: &[u8],
        mode: u32,
        dir_mode: u32,
    ) -> Result<(), Error> {
        use nix::fcntl::{OFlag, openat, renameat};
        use nix::sys::stat::{Mode, fchmod};
        use nix::unistd::{Gid, Uid, UnlinkatFlags, fchown, geteuid, unlinkat};

        let dir_fd = self.open_dir_pinned(dir, dir_mode, true)?;
        if filename != APP_ID && Self::is_ours_in_dir(&dir_fd, filename)? == Some(false) {
            return Err(Error::refusal(
                "An unrecognized file occupies the Desktop app path.",
            ));
        }
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{filename}.{}.{seq}.tmp", std::process::id());
        let fd = openat(
            &dir_fd,
            tmp_name.as_str(),
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(mode),
        )
        .map_err(|e| Error::os(Some(e as i32), &format!("openat failed: {e}")))?;

        let mut file = fs::File::from(fd);
        let write_res = file
            .write_all(content)
            .and_then(|()| file.sync_all())
            .map_err(Error::from)
            .and_then(|()| {
                fchmod(&file, Mode::from_bits_truncate(mode))
                    .map_err(|e| Error::os(Some(e as i32), &format!("fchmod failed: {e}")))?;
                if geteuid().is_root() {
                    fchown(
                        &file,
                        Some(Uid::from_raw(self.uid)),
                        Some(Gid::from_raw(self.gid)),
                    )
                    .map_err(|e| Error::os(Some(e as i32), &format!("fchown failed: {e}")))?;
                }
                Ok(())
            });
        drop(file);
        if let Err(e) = write_res {
            let _ = unlinkat(&dir_fd, tmp_name.as_str(), UnlinkatFlags::NoRemoveDir);
            return Err(e);
        }
        if let Err(e) = renameat(&dir_fd, tmp_name.as_str(), &dir_fd, filename) {
            let _ = unlinkat(&dir_fd, tmp_name.as_str(), UnlinkatFlags::NoRemoveDir);
            return Err(Error::os(Some(e as i32), &format!("renameat failed: {e}")));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn write_managed(
        &self,
        dir: &Path,
        filename: &str,
        content: &[u8],
        _mode: u32,
        _dir_mode: u32,
    ) -> Result<(), Error> {
        self.ensure_dir(dir)?;
        let target = dir.join(filename);
        if filename != APP_ID && Self::is_ours(&target)? == Some(false) {
            return Err(Error::refusal(
                "An unrecognized file occupies the Desktop app path.",
            ));
        }
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{filename}.{}.{seq}.tmp", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        if let Err(e) = file.write_all(content).and_then(|()| file.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(Error::from(e));
        }
        drop(file);
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(Error::from(e));
        }
        Ok(())
    }

    /// Install/refresh the Desktop app artifacts and session.json.
    ///
    /// DESK 1: `session.json` is written before any `.desktop` entry, and both the application
    /// shortcut and `.config/autostart` are best-effort so a conflict never disables the app.
    pub(crate) fn install(
        &self,
        origin: &str,
        token: &str,
        diag: Option<&Diag>,
    ) -> Result<(), Error> {
        let bundle = self.plugin_dir.join("dist/desktop");
        let manifest_path = bundle.join("native-manifest.json");
        let manifest_text = fs::read_to_string(&manifest_path)?;
        let manifest: Value =
            serde_json::from_str(&manifest_text).map_err(|e| Error::refusal(e.to_string()))?;
        if manifest.get("platform").and_then(Value::as_str) != Some("linux-x86_64")
            || manifest.get("executable").and_then(Value::as_str) != Some(APP_ID)
        {
            return Err(Error::refusal("Unsupported native Desktop payload."));
        }
        let expected = manifest
            .pointer(&format!("/files/{APP_ID}/sha256"))
            .and_then(Value::as_str)
            .ok_or_else(|| Error::refusal("Unsupported native Desktop payload."))?;
        let exe_path = bundle.join(APP_ID);
        let data = fs::read(&exe_path)?;
        if data.len() < 6 || &data[..6] != b"\x7fELF\x02\x01" || dk::fs::sha256(&data) != expected {
            return Err(Error::refusal("Native Desktop payload checksum mismatch."));
        }

        let private = self.private_dir();
        #[cfg(unix)]
        let already_same = self
            .open_dir_pinned(&private, 0o700, true)
            .ok()
            .and_then(|dir_fd| Self::read_regular_in_dir(&dir_fd, APP_ID))
            .is_some_and(|cur| dk::fs::sha256(&cur) == expected);
        #[cfg(not(unix))]
        let already_same = fs::symlink_metadata(private.join(APP_ID))
            .ok()
            .is_some_and(|m| !m.file_type().is_symlink() && m.is_file())
            && fs::read(private.join(APP_ID))
                .ok()
                .is_some_and(|cur| dk::fs::sha256(&cur) == expected);
        if !already_same {
            self.write_managed(&private, APP_ID, &data, 0o700, 0o700)?;
        }

        let runtime = json!({
            "managed_by": MARKER,
            "bundle": private.to_string_lossy(),
            "plugin": self.plugin_dir.to_string_lossy(),
            "executable_sha256": expected,
        });
        self.write_managed(
            &private,
            "runtime.json",
            runtime.to_string().as_bytes(),
            0o600,
            0o700,
        )?;

        let icon_src = self.plugin_dir.join("desktop/icon.svg");
        if let Ok(icon_bytes) = fs::read(&icon_src) {
            let mut icon = format!("<!-- {MARKER} -->\n").into_bytes();
            icon.extend_from_slice(&icon_bytes);
            self.write_managed(&private, "icon.svg", &icon, 0o600, 0o700)?;
        }

        // Install launch.py into private_dir when shipped so Qt auto-relaunch works (DESK 2).
        let launch_src = self.plugin_dir.join("desktop/launch.py");
        let exec_cmd = if fs::symlink_metadata(&launch_src)
            .ok()
            .is_some_and(|m| !m.file_type().is_symlink() && m.is_file())
            && let Ok(launch_bytes) = fs::read(&launch_src)
        {
            self.write_managed(&private, "launch.py", &launch_bytes, 0o700, 0o700)?;
            let launch_dst = quote_desktop_exec(&private.join("launch.py").to_string_lossy());
            format!("/usr/bin/python3 \"{launch_dst}\"")
        } else {
            let exe_cmd = std::env::current_exe()
                .ok()
                .map(|p| {
                    let s = p.to_string_lossy().into_owned();
                    s.strip_suffix(" (deleted)").unwrap_or(&s).to_owned()
                })
                .unwrap_or_else(|| {
                    self.plugin_dir
                        .join("bin/backend")
                        .to_string_lossy()
                        .into_owned()
                });
            let quoted = quote_desktop_exec(&exe_cmd);
            format!("\"{quoted}\" desktop-launch")
        };

        // Always publish session.json before attempting optional .desktop entries (DESK 1).
        let session = json!({
            "managed_by": MARKER,
            "origin": origin,
            "token": token,
        });
        self.write_managed(
            &private,
            "session.json",
            session.to_string().as_bytes(),
            0o600,
            0o700,
        )?;

        let icon_path = private.join("icon.svg").to_string_lossy().into_owned();
        let app_entry = format!(
            "# {MARKER} v1\n[Desktop Entry]\nType=Application\nName=Legion Go Companion\n\
             Comment=Desktop controls for the running Decky Companion backend\n\
             Exec={exec_cmd}\n\
             Icon={icon_path}\nTerminal=false\nCategories=Game;Settings;\nStartupNotify=true\n\
             {MANAGED_ENTRY_KEY}\n"
        );
        if let Err(exc) = self.write_managed(
            &self.home.join(".local/share/applications"),
            &format!("{APP_ID}.desktop"),
            app_entry.as_bytes(),
            0o644,
            0o755,
        ) && let Some(d) = diag
        {
            d.event("desktop", "app_shortcut_install_failed")
                .warning()
                .error(&exc)
                .with(Key::Outcome, "skipped")
                .log();
        }

        let autostart = format!(
            "# {MARKER} v1\n[Desktop Entry]\nType=Application\nName=Legion Go Companion\n\
             Exec={exec_cmd} --tray\n\
             Icon={icon_path}\nTerminal=false\nOnlyShowIn=KDE;\nNoDisplay=true\n\
             {MANAGED_ENTRY_KEY}\n"
        );
        if let Err(exc) = self.write_managed(
            &self.home.join(".config/autostart"),
            &format!("{APP_ID}.desktop"),
            autostart.as_bytes(),
            0o644,
            0o755,
        ) && let Some(d) = diag
        {
            d.event("desktop", "autostart_install_failed")
                .warning()
                .error(&exc)
                .with(Key::Outcome, "skipped")
                .log();
        }
        Ok(())
    }

    /// Remove session on close; on uninstall (which Decky also runs before every update),
    /// keep the private executable and runtime.json intact so an open Desktop app does not
    /// close and lose unsaved drafts during an update (DESK 2).
    pub(crate) fn remove(&self, uninstall: bool) {
        let private = self.private_dir();
        let desktop_name = format!("{APP_ID}.desktop");
        let mut targets: Vec<(PathBuf, &str)> = vec![(private, "session.json")];
        if uninstall {
            targets.push((self.home.join(".local/share/applications"), &desktop_name));
            targets.push((self.home.join(".config/autostart"), &desktop_name));
        }
        for (dir, filename) in targets {
            #[cfg(unix)]
            {
                use nix::unistd::{UnlinkatFlags, unlinkat};
                if let Ok(dir_fd) = self.open_dir_pinned(&dir, 0o755, false)
                    && let Ok(Some(true)) = Self::is_ours_in_dir(&dir_fd, filename)
                {
                    let _ = unlinkat(&dir_fd, filename, UnlinkatFlags::NoRemoveDir);
                }
            }
            #[cfg(not(unix))]
            {
                let path = dir.join(filename);
                if let Ok(Some(true)) = Self::is_ours(&path) {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
}

fn quote_desktop_exec(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '`' => out.push_str("\\`"),
            '$' => out.push_str("\\$"),
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out
}
