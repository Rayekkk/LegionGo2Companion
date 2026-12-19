// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The private, rotating event file and the thread that writes it.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, channel, sync_channel};
use std::time::Duration;

use dk::plugin::Level;
use dk::{Error, json};

use super::{ascii, now_utc};

/// The size of one file.
pub const MAX_BYTES: u64 = 1024 * 1024;
/// The newest first.
pub const FILES: [&str; 3] = ["events.jsonl", "events.jsonl.1", "events.jsonl.2"];
const QUEUE: usize = 256;
/// The class of a refused log folder or file.
const UNSAFE_LOG: &str = "UnsafeLogPath";

/// A bounded queue and the thread behind it: the caller never waits for the disk.
pub struct Writer {
    pub(super) queue: SyncSender<Option<String>>,
    pub(super) dropped: Arc<AtomicU64>,
    pub(super) ended: Receiver<()>,
}

impl Writer {
    /// The files of `folder`, which is made private; anything but the plugin's own plain files is refused.
    pub fn open(folder: &Path, session: String) -> Result<Self, Error> {
        let file = LogFile::open(folder)?;
        let (queue, lines) = sync_channel(QUEUE);
        let (end, ended) = channel();
        let dropped = Arc::new(AtomicU64::new(0));
        let lost = dropped.clone();
        std::thread::Builder::new()
            .name("diagnostics".into())
            .spawn(move || {
                write_all(file, &lines, &lost, &session);
                let _ = end.send(());
            })?;
        Ok(Self {
            queue,
            dropped,
            ended,
        })
    }

    /// Queue a line; a full queue loses it and counts it.
    pub fn emit(&self, line: String) {
        if let Err(TrySendError::Full(_)) = self.queue.try_send(Some(line)) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Write what is queued and end. A thread stuck on the disk is left behind after two seconds.
    pub fn close(self) {
        for _ in 0..100 {
            match self.queue.try_send(None) {
                Err(TrySendError::Full(_)) => std::thread::sleep(Duration::from_millis(10)),
                _ => break,
            }
        }
        let _ = self.ended.recv_timeout(Duration::from_secs(1));
    }
}

fn write_all(mut file: LogFile, lines: &Receiver<Option<String>>, lost: &AtomicU64, session: &str) {
    let mut failed = false;
    while let Ok(Some(line)) = lines.recv() {
        let count = lost.swap(0, Ordering::Relaxed);
        let mut wrote = Ok(());
        if count > 0 {
            let summary = json!({"time": now_utc(), "level": "warning", "component": "diagnostics",
                "event": "diagnostic_events_dropped", "context": {"count": count},
                "pid": std::process::id(), "session": session});
            wrote = file.write(&ascii(&summary));
        }
        wrote = wrote.and_then(|()| file.write(&line));
        match (wrote.is_err(), failed) {
            (true, false) => dk::plugin::log(
                Level::Warning,
                "Companion diagnostic file is unavailable; hardware controls continue.",
            ),
            (false, true) => {
                dk::plugin::log(Level::Info, "Companion diagnostic file is writable again.")
            }
            _ => {}
        }
        failed = wrote.is_err();
    }
}

/// The current file and its size; opened again after a failure.
struct LogFile {
    folder: PathBuf,
    file: Option<(std::fs::File, u64)>,
}

impl LogFile {
    fn open(folder: &Path) -> Result<Self, Error> {
        private_folder(folder)?;
        for name in FILES {
            match std::fs::symlink_metadata(folder.join(name)) {
                Ok(info) if !private_file(&info) => {
                    return Err(unsafe_log(
                        "Diagnostic log history is not a private regular file.",
                    ));
                }
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        let file = Some(open_append(&folder.join(FILES[0]))?);
        Ok(Self {
            folder: folder.to_owned(),
            file,
        })
    }

    /// The open file, taken out: what fails below leaves none, so the next line opens it again.
    fn take(&mut self) -> Result<(std::fs::File, u64), Error> {
        match self.file.take() {
            Some(file) => Ok(file),
            None => open_append(&self.folder.join(FILES[0])),
        }
    }

    fn write(&mut self, line: &str) -> Result<(), Error> {
        use std::io::Write;
        let data = format!("{line}\n");
        let length = data.len() as u64;
        let (mut file, mut size) = self.take()?;
        if size + length >= MAX_BYTES {
            drop(file);
            let path = |i: usize| self.folder.join(FILES[i]);
            match std::fs::rename(path(1), path(2)) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => std::fs::rename(path(0), path(1))?,
            }
            (file, size) = self.take()?;
        }
        file.write_all(data.as_bytes())?;
        self.file = Some((file, size + length));
        Ok(())
    }
}

fn unsafe_log(text: &str) -> Error {
    Error::new(UNSAFE_LOG, text)
}

#[cfg(unix)]
fn private_folder(folder: &Path) -> Result<(), Error> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(folder) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e.into()),
        _ => {}
    }
    let info = std::fs::symlink_metadata(folder)?;
    if !info.is_dir() {
        return Err(unsafe_log(
            "Diagnostic log directory is not a real directory.",
        ));
    }
    if info.uid() != nix::unistd::geteuid().as_raw() {
        return Err(unsafe_log(
            "Diagnostic log directory has an unexpected owner.",
        ));
    }
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(unix)]
fn private_file(info: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    info.is_file() && info.nlink() == 1 && info.uid() == nix::unistd::geteuid().as_raw()
}

#[cfg(unix)]
pub(super) fn open_append(path: &Path) -> Result<(std::fs::File, u64), Error> {
    use nix::fcntl::OFlag;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    let info = file.metadata()?;
    if !private_file(&info) {
        return Err(unsafe_log("Unsafe diagnostic log file."));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok((file, info.len()))
}

#[cfg(not(unix))]
fn private_folder(folder: &Path) -> Result<(), Error> {
    Ok(std::fs::create_dir_all(folder)?)
}

#[cfg(not(unix))]
fn private_file(info: &std::fs::Metadata) -> bool {
    info.is_file()
}

#[cfg(not(unix))]
fn open_append(path: &Path) -> Result<(std::fs::File, u64), Error> {
    let file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)?;
    let size = file.metadata()?.len();
    Ok((file, size))
}
