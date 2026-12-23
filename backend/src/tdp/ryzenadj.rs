// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! RyzenAdj: one pinned binary in a folder only root can change, checked before every run.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use dk::Error;
use dk::net::Cancel;

use super::control::locked;
use super::hw::Applied;
use super::io::{Io, Ran};
use super::presets::{Mw, parse_ryzenadj_output};
use crate::core::root::Root;
use crate::core::work::Op;
use crate::diag::Key;

/// Not in the plugin's folder, which Decky deletes with every update.
pub(crate) const FOLDER: &str = "var/lib/legiongo2companion-tdp";
pub(crate) const BINARY_SHA256: &str =
    "18a61170efec95d2366355b9dd5c75a961a9e8008d42e3471f4f414a6faec471";
pub(crate) const CANCELLED: &str = "RyzenAdj download was cancelled";
pub(crate) const UNAVAILABLE: &str = "verified ryzenadj is unavailable";

/// How long all runs together may take once the plugin is stopping: each answers within milliseconds or hangs, and the
/// rest of the hardware has to be given back in the same 5 s.
const STOPPING: Duration = Duration::from_secs(2);
/// What each run gets even then, also the one a stop meets: cut short, it leaves only some of the limits.
const AT_LEAST: Duration = Duration::from_millis(500);

/// One RyzenAdj at a time in the whole process: it talks to the SMU.
static RUNNING: Mutex<()> = Mutex::new(());

fn running() -> MutexGuard<'static, ()> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The lock when it is free, for the device report: that never delays TDP.
pub(crate) fn if_free() -> Option<MutexGuard<'static, ()>> {
    match RUNNING.try_lock() {
        Ok(held) => Some(held),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// Whether `folder` holds the pinned binary and only root can change either.
pub(crate) fn verified(folder: &Path, sha256: &str) -> bool {
    let binary = folder.join("ryzenadj");
    ours(folder, true) && ours(&binary, false) && digest(&binary).is_ok_and(|found| found == sha256)
}

/// Whether `path` is a folder (or a file) that only we, root, can change, and no link.
fn ours(path: &Path, folder: bool) -> bool {
    let Ok(info) = fs::symlink_metadata(path) else {
        return false;
    };
    let kind = if folder {
        info.is_dir()
    } else {
        info.is_file()
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let me = nix::unistd::geteuid().as_raw();
        kind && info.uid() == me && info.mode() & 0o022 == 0
    }
    #[cfg(not(unix))]
    kind
}

fn digest(path: &Path) -> io::Result<String> {
    Ok(dk::fs::sha256(&fs::read(path)?))
}

/// The helper of this console.
#[derive(Clone)]
pub(crate) struct Ryzenadj {
    io: Arc<dyn Io>,
    folder: PathBuf,
    sha256: String,
    /// Shared with [`super::control::Control`].
    writes: Arc<AtomicU64>,
    /// When the time of a stop is over.
    ends: Arc<Mutex<Option<Instant>>>,
    /// No run before this moment of the clock.
    not_before: Arc<Mutex<Duration>>,
}

impl Ryzenadj {
    pub(crate) fn new(io: Arc<dyn Io>, root: &Root, sha256: &str, writes: Arc<AtomicU64>) -> Self {
        Self {
            io,
            folder: root.path(FOLDER),
            sha256: sha256.to_owned(),
            writes,
            ends: Arc::default(),
            not_before: Arc::default(),
        }
    }

    /// Every run, also `--info`, waits for this moment.
    pub(crate) fn hold_until(&self, at: Duration) {
        *locked(&self.not_before) = at;
    }

    pub(crate) fn folder(&self) -> &Path {
        &self.folder
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.folder.join("ryzenadj")
    }

    /// Whether the pinned binary is there. Asked before every run, not only when it is installed.
    pub(crate) fn verified(&self) -> bool {
        verified(&self.folder, &self.sha256)
    }

    /// Make the folder and take away a binary that is not the pinned one; refused when others can change the folder.
    pub(crate) fn prepare(&self) -> Result<(), Error> {
        let make = fs::DirBuilder::new();
        #[cfg(unix)]
        let make = {
            let mut make = make;
            std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
            make
        };
        if let Err(error) = make.create(&self.folder)
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(error.into());
        }
        if !ours(&self.folder, true) {
            return Err(Error::other(format!("unsafe RyzenAdj directory /{FOLDER}")));
        }
        match fs::remove_file(self.path()) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Put the binary of `archive` in place once its checksum is confirmed. Nothing is left behind otherwise.
    pub(crate) fn install(
        &self,
        op: &Op,
        archive: impl Read,
        cancel: &Cancel,
    ) -> Result<(), Error> {
        let new = self.folder.join(".ryzenadj-new");
        let result = self.unpack(archive, &new).and_then(|()| {
            if cancel.is_cancelled() {
                return Err(Error::other(CANCELLED));
            }
            Ok(fs::rename(&new, self.path())?)
        });
        if result.is_err() {
            let _ = fs::remove_file(&new);
        }
        result?;
        op.event("helper_installed")
            .with(Key::Source, "ryzenadj")
            .with(Key::Outcome, "verified")
            .log();
        Ok(())
    }

    fn unpack(&self, archive: impl Read, new: &Path) -> Result<(), Error> {
        let _ = fs::remove_file(new); // of a download the power ended
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o700);
        let mut file = options.open(new)?;
        if !unpack(flate2::read::GzDecoder::new(archive), "ryzenadj", &mut file)? {
            return Err(Error::other("ryzenadj binary not found inside tarball"));
        }
        drop(file); // Linux does not run a file that is open for writing
        #[cfg(unix)]
        fs::set_permissions(new, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        let found = digest(new)?;
        if found != self.sha256 {
            return Err(Error::other(format!(
                "ryzenadj binary checksum mismatch: got {found}, expected {}",
                self.sha256
            )));
        }
        Ok(())
    }

    /// What is left of the time of a stop, which begins with the first run that asks.
    fn left(&self) -> Duration {
        let now = Instant::now();
        let ends = *locked(&self.ends).get_or_insert(now + STOPPING);
        ends.saturating_duration_since(now).max(AT_LEAST)
    }

    fn run(&self, op: &Op, args: &[&str], limit: Duration) -> Result<Ran, Error> {
        let not_before = *locked(&self.not_before);
        let wait = not_before.saturating_sub(op.env.clock.now());
        if !wait.is_zero() {
            op.pause(wait)?;
        }
        let late = op.stopping();
        let limit = match late {
            true => limit.min(self.left()),
            false => {
                *locked(&self.ends) = None;
                limit
            }
        };
        let met = OnceCell::new();
        // a stop that meets a cleanup leaves it what a later run would get
        let stopped = || {
            (op.stopped() || !late && op.stopping()) && {
                let (met, rest) = met.get_or_init(|| {
                    let left = self.left();
                    let rest = if op.stopped() { AT_LEAST } else { left };
                    (Instant::now(), rest)
                });
                met.elapsed() >= *rest
            }
        };
        let ran = self.io.ryzenadj(&self.path(), args, limit, &stopped)?;
        if args != ["--info"] {
            self.writes.fetch_add(1, Ordering::SeqCst); // also one that was ended: it may have set some
        }
        if ran.code == -1 && ran.stderr == "timeout" {
            op.check()?;
            op.event("helper_timeout")
                .warning()
                .with(Key::Source, "ryzenadj")
                .with(Key::Stage, "execution")
                .with(Key::Count, args.len() as i64)
                .repeat()
                .log();
        }
        Ok(ran)
    }

    /// Whether it knows this processor. Only a definite answer counts: for one it does not know it ends at once,
    /// before it names the family or prints a limit. A table it cannot read (seen on Strix) still names the family and
    /// does not hinder writes; a timeout proves nothing.
    pub(crate) fn knows_cpu(&self, op: &Op) -> Result<bool, Error> {
        let _one = running();
        let ran = self.run(op, &["--info"], Duration::from_secs(3))?;
        Ok(ran.code <= 0
            || ran.stdout.contains("CPU Family")
            || !parse_ryzenadj_output(&ran.stdout).is_empty())
    }

    /// The limits that really apply, in watts, or nothing when it cannot say.
    pub(crate) fn info(&self, op: &Op) -> Result<BTreeMap<String, f64>, Error> {
        let _one = running();
        if !self.verified() {
            return Ok(BTreeMap::new());
        }
        let ran = self.run(op, &["--info"], Duration::from_secs(3))?;
        Ok(match ran.code {
            0 => parse_ryzenadj_output(&ran.stdout),
            _ => BTreeMap::new(),
        })
    }

    pub(crate) fn apply(&self, op: &Op, (spl, sppt, fppt): Mw) -> Result<Applied, Error> {
        self.write(
            op,
            &[
                &format!("--stapm-limit={spl}"),
                &format!("--slow-limit={sppt}"),
                &format!("--fast-limit={fppt}"),
            ],
        )
    }

    /// Without a platform profile this hands a Go 2 its limits back.
    pub(crate) fn max_performance(&self, op: &Op) -> Result<Applied, Error> {
        self.write(op, &["--max-performance"])
    }

    fn write(&self, op: &Op, args: &[&str]) -> Result<Applied, Error> {
        let _one = running();
        if !self.verified() {
            return Ok(Applied {
                code: Some(-1),
                ..Applied::fail(UNAVAILABLE)
            });
        }
        drop(op.firmware()?); // a stopped start writes nothing more, also not here
        let ran = self.run(op, args, Duration::from_secs(5))?;
        Ok(Applied {
            success: ran.code == 0,
            code: Some(ran.code),
            ..Applied::fail(ran.stderr)
        })
    }
}

/// Copy the first regular file called `name`, in any folder of a tar stream, to `out`; `false`: there is none.
/// shortcut: names longer than 100 bytes are not read, a pinned archive has none.
fn unpack(mut tar: impl Read, name: &str, out: &mut impl Write) -> io::Result<bool> {
    const BLOCK: u64 = 512;
    let mut header = [0; BLOCK as usize];
    loop {
        match tar.read_exact(&mut header) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            result => result?,
        }
        if header.iter().all(|byte| *byte == 0) {
            return Ok(false);
        }
        let field = |range: std::ops::Range<usize>| {
            let bytes = header[range]
                .split(|byte| *byte == 0)
                .next()
                .unwrap_or_default();
            String::from_utf8_lossy(bytes).trim().to_owned()
        };
        let size = u64::from_str_radix(&field(124..136), 8)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid tar header"))?;
        let regular = matches!(header[156], b'0' | 0);
        if regular && field(0..100).rsplit('/').next() == Some(name) {
            return match io::copy(&mut (&mut tar).take(size), out)? == size {
                true => Ok(true),
                false => Err(io::ErrorKind::UnexpectedEof.into()),
            };
        }
        io::copy(
            &mut (&mut tar).take(size.next_multiple_of(BLOCK)),
            &mut io::sink(),
        )?;
    }
}
