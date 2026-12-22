// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The edge to the machine.

use std::fs::File;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use dk::Error;
use dk::net::{Cancel, Options, Redirects};

use crate::inputplumber::drain_pipe;

/// RyzenAdj 0.19.0 as its authors built it. A new version needs both checksums (the binary's is in `ryzenadj.rs`).
pub(crate) const ARCHIVE_URL: &str = "https://github.com/FlyGoat/RyzenAdj/releases/download/v0.19.0/ryzenadj-manylinux_2_28-x86_64.tar.gz";
pub(crate) const ARCHIVE_SHA256: &str =
    "d04547f111c6af3e40d3f210468adb884561618ddade0b640d90e50c88d03444";
pub(crate) const ARCHIVE_LIMIT: usize = 48 * 1024 * 1024;
const ARCHIVE_TIME: Duration = Duration::from_secs(120);
pub(crate) const ARCHIVE_HOSTS: [&str; 3] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
/// How long an ended program may take to be gone.
const KILL_TIME: Duration = Duration::from_secs(2);

/// Everything TDP does to the machine goes through here, as it does it: single files, RyzenAdj's command line and its
/// archive. Tests put a scripted console behind it.
pub(crate) trait Io: Send + Sync {
    /// A small file without the space around it.
    fn read_text(&self, path: &Path) -> io::Result<String>;
    fn write_text(&self, path: &Path, value: &str) -> io::Result<()>;
    fn exists(&self, path: &Path) -> bool;
    /// Run RyzenAdj at `binary`, at most `limit` and until `stopped`.
    fn ryzenadj(
        &self,
        binary: &Path,
        args: &[&str],
        limit: Duration,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Ran, Error>;
    /// RyzenAdj's archive, its checksum confirmed, as a file without a name in `folder`.
    fn archive<'a>(
        &'a self,
        folder: &'a Path,
        cancel: Cancel,
    ) -> Pin<Box<dyn Future<Output = Result<File, Error>> + 'a>>;
}

/// What a program said; `code` is -1 when it was ended: it took too long, or a stop came.
#[derive(Clone, Debug, Default)]
pub(crate) struct Ran {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The console itself.
pub(crate) struct RealIo;

/// The download's limits: GitHub answers a release file with a redirect to its storage, and nowhere else.
pub(crate) fn archive_options(cancel: Cancel) -> Options<'static> {
    let storage = ARCHIVE_HOSTS[1..].iter().map(|host| (*host).to_owned());
    Options {
        redirects: Redirects::To(storage.collect()),
        deadline: ARCHIVE_TIME,
        cancel: Some(cancel),
        limit: ARCHIVE_LIMIT,
        ..Options::hosts(&ARCHIVE_HOSTS)
    }
}

impl Io for RealIo {
    fn read_text(&self, path: &Path) -> io::Result<String> {
        Ok(std::fs::read_to_string(path)?.trim().to_owned())
    }

    fn write_text(&self, path: &Path, value: &str) -> io::Result<()> {
        std::fs::write(path, value)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn ryzenadj(
        &self,
        binary: &Path,
        args: &[&str],
        limit: Duration,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Ran, Error> {
        let mut child = Command::new(binary)
            .args(args)
            .env_clear()
            .envs(dk::process::system_env(&[("LC_ALL", "C")]))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (stdout, stderr) = (
            drain_pipe(child.stdout.take()),
            drain_pipe(child.stderr.take()),
        );
        let mut ended = |limit: Duration,
                         stopped: &dyn Fn() -> bool|
         -> io::Result<Option<std::process::ExitStatus>> {
            let end = Instant::now() + limit;
            loop {
                let status = child.try_wait()?;
                if status.is_some() {
                    return Ok(status);
                }
                if Instant::now() >= end || stopped() {
                    let _ = child.kill();
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        };
        let Some(status) = ended(limit, stopped)? else {
            // a process stuck in the kernel is left behind: its pipes must not be waited for
            let _ = ended(KILL_TIME, &|| false);
            return Ok(Ran {
                code: -1,
                stdout: String::new(),
                stderr: "timeout".into(),
            });
        };
        Ok(Ran {
            code: status.code().unwrap_or(-1),
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        })
    }

    fn archive<'a>(
        &'a self,
        folder: &'a Path,
        cancel: Cancel,
    ) -> Pin<Box<dyn Future<Output = Result<File, Error>> + 'a>> {
        Box::pin(async move {
            let options = archive_options(cancel);
            let file = dk::net::spool(ARCHIVE_URL, folder, Some(ARCHIVE_SHA256), &options, None);
            Ok(file.await?)
        })
    }
}
