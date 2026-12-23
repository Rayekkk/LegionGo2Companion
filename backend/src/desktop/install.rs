// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The Desktop app in the user's home folder: a private copy of the program, its launcher and icon, the session file
//! it connects with, and its entries in the menu and the autostart.
//!
//! Root writes there one folder at a time, never through a link, only into folders that nobody else can change. Every
//! file of ours carries [`MARKER`]; a file without it is the user's and stays. The program cannot carry it: its fixed
//! name in our private folder is the claim.

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use dk::fs::{Content, WriteOptions, open_directory, sha256};
use dk::{Error, Value, json};
use nix::errno::Errno;
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{Mode, fchmod, fstat};
use nix::unistd::{UnlinkatFlags, unlinkat};

use crate::core::Account;
use crate::diag::{Diag, Key};

const MARKER: &str = "LegionGo2Companion managed Desktop";
/// Says the same in a menu entry: an editor that rewrites the entry drops comments but keeps keys.
const MANAGED_KEY: &str = "X-LegionGo2Companion-Managed=true";
/// The program's file name, its folder's, and its entries'.
const APP: &str = "legiongo2companion";
const PRIVATE: &str = ".local/share/legiongo2companion";
const MENU: &str = ".local/share/applications";
const AUTOSTART: &str = ".config/autostart";
const ENTRY: &str = "legiongo2companion.desktop";

/// Where the app comes from and whose it is.
#[derive(Clone)]
pub(super) struct DesktopInstall {
    plugin: PathBuf,
    home: String,
    uid: u32,
    gid: u32,
}

impl DesktopInstall {
    /// `None`: no user whose home folder could hold it.
    pub fn new(plugin: PathBuf, account: &Account) -> Option<Self> {
        let home = account.home.to_str()?;
        let usable = account.uid != 0 && home.starts_with('/') && !home.contains(char::is_control);
        usable.then(|| Self {
            plugin,
            home: home.to_owned(),
            uid: account.uid,
            gid: account.gid,
        })
    }

    /// A folder below home; with `create`, a missing one is made for the user.
    fn folder(&self, relative: &str, create: bool) -> Result<OwnedFd, Error> {
        let safe = |fd: BorrowedFd| match self.safe(&stat(fd)?) {
            true => Ok(()),
            false => Err(Error::refusal("Unsafe Desktop installation directory.")),
        };
        let make = |part: &str| {
            let mode = if part == APP { 0o700 } else { 0o755 };
            (mode, self.uid, self.gid)
        };
        let home: Vec<&str> = self
            .home
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        let (last, parents) = home.split_last().ok_or(Error::os(Some(2), ""))?;
        let above = open_directory(parents, None, None, None)?;
        let home = open_directory(&[last], Some(above), None, Some(&safe))?;
        let parts: Vec<&str> = relative.split('/').collect();
        let create: Option<dk::fs::Create> = if create { Some(&make) } else { None };
        let fd = open_directory(&parts, Some(home), create, Some(&safe))?;
        if relative == PRIVATE {
            fchmod(&fd, Mode::S_IRWXU).map_err(os)?;
        }
        Ok(fd)
    }

    /// Root's or the user's, and nobody else can change it.
    pub(super) fn safe(&self, info: &nix::sys::stat::FileStat) -> bool {
        (info.st_uid == 0 || info.st_uid == self.uid) && info.st_mode & 0o022 == 0
    }

    /// Replace `name` in `folder`, unless the file there is not ours.
    fn write(&self, folder: &str, name: &str, content: &[u8]) -> Result<(), Error> {
        let fd = self.folder(folder, true)?;
        if name != APP && ours(&fd, name)? == Some(false) {
            return Err(Error::refusal(
                "An unrecognized file occupies the Desktop app path.",
            ));
        }
        let options = WriteOptions {
            mode: Some(if name == APP { 0o700 } else { 0o600 }),
            owner: Some((self.uid, self.gid)),
            strict_sync: true,
            ..WriteOptions::default()
        };
        dk::fs::write_atomic_in(fd.as_fd(), name, Content::Bytes(content), &options)?;
        Ok(())
    }

    /// Whether the private copy is this program, the user's and only theirs to run.
    fn published(&self, expected: &str) -> Result<bool, Error> {
        let Some(mut file) = open(&self.folder(PRIVATE, true)?, APP)? else {
            return Ok(false);
        };
        let info = file.metadata()?;
        if !info.is_file() || info.uid() != self.uid || info.mode() & 0o7777 != 0o700 {
            return Ok(false);
        }
        let mut data = vec![];
        file.read_to_end(&mut data)?;
        Ok(sha256(&data) == expected)
    }

    /// The plugin's program and its checksum.
    fn program(&self) -> Result<(Vec<u8>, String), Error> {
        let unsupported = || Error::refusal("Unsupported native Desktop payload.");
        let bundle = self.plugin.join("dist/desktop");
        let manifest = std::fs::read(bundle.join("native-manifest.json"))?;
        let manifest: Value = serde_json::from_slice(&manifest).map_err(|_| unsupported())?;
        if manifest["platform"] != "linux-x86_64" || manifest["executable"] != APP {
            return Err(unsupported());
        }
        let expected = manifest["files"][APP]["sha256"].as_str();
        let expected = expected.ok_or_else(unsupported)?.to_owned();
        let folder = File::open(&bundle)?.into();
        let mut file = open(&folder, APP)?.ok_or(Error::os(Some(2), ""))?;
        if !file.metadata()?.is_file() || !self.safe(&stat(file.as_fd())?) {
            return Err(Error::refusal("Unsafe native Desktop executable."));
        }
        let mut data = vec![];
        file.read_to_end(&mut data)?;
        if !data.starts_with(b"\x7fELF\x02\x01") || sha256(&data) != expected {
            return Err(Error::refusal("Native Desktop payload checksum mismatch."));
        }
        Ok((data, expected))
    }

    /// Install or refresh the app and say where the plugin listens.
    pub fn install(&self, origin: &str, token: &str, diag: &Diag) -> Result<(), Error> {
        let (program, checksum) = self.program()?;
        // The app runs a copy of its own: Decky's update writes over the plugin's files, and a running program cannot
        // be written to. An unchanged copy stays, so a restart of the plugin leaves an open app alone.
        if !self.published(&checksum)? {
            self.write(PRIVATE, APP, &program)?;
        }
        let private = format!("{}/{PRIVATE}", self.home);
        let runtime = json!({
            "managed_by": MARKER,
            "bundle": private,
            "plugin": self.plugin.to_string_lossy(),
            "executable_sha256": checksum,
        });
        self.write(PRIVATE, "runtime.json", runtime.to_string().as_bytes())?;
        let source = self.plugin.join("desktop");
        let launcher = std::fs::read(source.join("launch.py"))?;
        self.write(PRIVATE, "launch.py", &launcher)?;
        let mut icon = format!("<!-- {MARKER} -->\n").into_bytes();
        icon.extend(std::fs::read(source.join("icon.svg"))?);
        self.write(PRIVATE, "icon.svg", &icon)?;
        let session = json!({"managed_by": MARKER, "origin": origin, "token": token});
        self.write(PRIVATE, "session.json", session.to_string().as_bytes())?;

        // the app works without its entries: a file of the user's in their place does not take the app away
        let exec = format!(
            "/usr/bin/python3 \"{}\"",
            quoted(&format!("{private}/launch.py"))
        );
        let entry = |comment: &str, exec: &str, more: &str| {
            format!(
                "# {MARKER} v1\n[Desktop Entry]\nType=Application\nName=Legion Go Companion\n{comment}Exec={exec}\n\
                 Icon={private}/icon.svg\nTerminal=false\n{more}\n{MANAGED_KEY}\n"
            )
        };
        let menu = entry(
            "Comment=Desktop controls for the running Decky Companion backend\n",
            &exec,
            "Categories=Game;Settings;\nStartupNotify=true",
        );
        // deliberate: added without asking. It runs in Desktop Mode only, opens no window, does almost nothing while
        // hidden, and "Show tray icon" turns it off; without it few people would find the app.
        let tray = format!("{exec} --tray");
        let autostart = entry("", &tray, "OnlyShowIn=KDE;\nNoDisplay=true");
        for (folder, entry, event) in [
            (MENU, menu, "app_shortcut_install_failed"),
            (AUTOSTART, autostart, "autostart_install_failed"),
        ] {
            if let Err(e) = self.write(folder, ENTRY, entry.as_bytes()) {
                let failed = diag.event("desktop", event).warning().error(&e);
                failed.with(Key::Outcome, "skipped").log();
            }
        }
        Ok(())
    }

    /// Take the session file away; with `uninstall` everything of ours. One that fails does not keep the others.
    pub fn remove(&self, uninstall: bool) -> Result<(), Error> {
        let mut files = vec![(PRIVATE, "session.json")];
        if uninstall {
            // the program first: an open app takes its absence for an update, not for a lost registration
            files
                .extend([APP, "runtime.json", "launch.py", "icon.svg"].map(|name| (PRIVATE, name)));
            files.extend([(MENU, ENTRY), (AUTOSTART, ENTRY)]);
        }
        let mut result = Ok(());
        for (folder, name) in files {
            result = result.and(self.remove_file(folder, name));
        }
        if uninstall && let Some(share) = found(self.folder(".local/share", false))? {
            // fails while it holds a file that is not ours
            let _ = unlinkat(&share, APP, UnlinkatFlags::RemoveDir);
        }
        result
    }

    fn remove_file(&self, folder: &str, name: &str) -> Result<(), Error> {
        let Some(fd) = found(self.folder(folder, false))? else {
            return Ok(());
        };
        let ours = ours(&fd, name)?;
        if ours == Some(true) || (ours.is_some() && name == APP) {
            unlinkat(&fd, name, UnlinkatFlags::NoRemoveDir).map_err(os)?;
        }
        Ok(())
    }
}

fn os(e: Errno) -> Error {
    Error::os(Some(e as i32), "")
}

fn stat(fd: BorrowedFd) -> Result<nix::sys::stat::FileStat, Error> {
    fstat(fd).map_err(os)
}

/// `None`: it does not exist.
fn found<T>(result: Result<T, Error>) -> Result<Option<T>, Error> {
    match result {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.errno() == Some(Errno::ENOENT as i32) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Open a file to read, never a link and never waiting on a pipe; `None`: there is none.
fn open(folder: &OwnedFd, name: &str) -> Result<Option<File>, Error> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let fd = openat(folder, name, flags, Mode::empty()).map_err(os);
    Ok(found(fd)?.map(File::from))
}

/// Whether the file carries our mark; `None`: there is none.
fn ours(folder: &OwnedFd, name: &str) -> Result<Option<bool>, Error> {
    let Some(file) = open(folder, name)? else {
        return Ok(None);
    };
    if !file.metadata()?.is_file() {
        return Err(Error::refusal("Unexpected Desktop artifact."));
    }
    let mut start = vec![];
    file.take(4096).read_to_end(&mut start)?;
    let start = String::from_utf8_lossy(&start);
    Ok(Some(start.contains(MARKER) || start.contains(MANAGED_KEY)))
}

/// A path inside the quotes of an entry's `Exec`: no shell, but quoting and field codes of its own.
fn quoted(path: &str) -> String {
    let mut out = String::new();
    for c in path.chars() {
        match c {
            '\\' | '"' | '`' | '$' => out.push('\\'),
            '%' => out.push('%'),
            _ => {}
        }
        out.push(c);
    }
    out
}
