// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The report's file: a new one in the user's Desktop folder, theirs. Root opens that folder one step at a time,
//! never through a link, and requires every step inside the home folder to be the user's own.

use std::fs::File;
use std::io::{ErrorKind, Write};

use dk::Error;

use super::Account;

/// Save it; the file's path.
pub(super) fn save(text: &str, account: &Account) -> Result<String, Error> {
    let stamp: String = dk::time::now_iso()
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let (day, time) = stamp.split_at(8);
    let stem = format!("LegionGoCompanion-device-report-{day}-{time}");
    place(account, &stem, &|file| file.write_all(text.as_bytes()))
}

/// Make the first free name of `stem`.txt, `stem`-2.txt... with `create`.
fn named(
    stem: &str,
    mut create: impl FnMut(&str) -> std::io::Result<File>,
) -> Result<(String, File), Error> {
    for attempt in 1.. {
        let name = match attempt {
            1 => format!("{stem}.txt"),
            _ => format!("{stem}-{attempt}.txt"),
        };
        match create(&name) {
            Ok(file) => return Ok((name, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt < 10 => {}
            Err(e) => return Err(e.into()),
        }
    }
    unreachable!("the tenth attempt returns")
}

/// Create the file, fill it with `write` and give it to the user; a file that could not be finished is removed.
#[cfg(unix)]
pub(super) fn place(
    account: &Account,
    stem: &str,
    write: &dyn Fn(&mut File) -> std::io::Result<()>,
) -> Result<String, Error> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::{Mode, fchmod};
    use nix::unistd::{Gid, Uid, UnlinkatFlags, fchown, unlinkat};

    let (home_fd, home) = open_home(account)?;
    let folders = desktop(&home_fd, &home).unwrap_or_else(|| vec!["Desktop".into()]);
    let names: Vec<&str> = folders.iter().map(String::as_str).collect();
    let (uid, gid) = (account.uid, account.gid);
    let folder = dk::fs::open_directory(
        &names,
        Some(home_fd),
        Some(&|_| (0o700, uid, gid)),
        Some(&owned(
            uid,
            "The Desktop directory does not belong to the console user.",
        )),
    )?;
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let (name, mut file) = named(stem, |name| {
        let file = openat(&folder, name, flags, Mode::from_bits_truncate(0o600))?;
        Ok(file.into())
    })?;
    let finished = fchown(&file, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))
        .and_then(|()| fchmod(&file, Mode::from_bits_truncate(0o644)))
        .map_err(std::io::Error::from)
        .and_then(|()| write(&mut file))
        .and_then(|()| file.sync_all());
    if let Err(e) = finished {
        let _ = unlinkat(&folder, name.as_str(), UnlinkatFlags::NoRemoveDir);
        return Err(e.into());
    }
    Ok(format!("{home}/{}/{name}", names.join("/")))
}

#[cfg(unix)]
fn owned(uid: u32, refusal: &str) -> impl Fn(std::os::fd::BorrowedFd) -> Result<(), Error> {
    move |fd| match nix::sys::stat::fstat(fd)
        .map_err(std::io::Error::from)?
        .st_uid
        == uid
    {
        true => Ok(()),
        false => Err(Error::refusal(refusal)),
    }
}

/// The user's home folder and its path.
#[cfg(unix)]
fn open_home(account: &Account) -> Result<(std::os::fd::OwnedFd, String), Error> {
    if account.uid == 0 {
        return Err(Error::refusal(
            "The desktop user is unavailable; the file cannot be saved safely.",
        ));
    }
    let home = account.home.to_str().unwrap_or_default();
    let parts: Vec<&str> = home.split('/').skip(1).collect();
    let (Some((last, parents)), true) = (parts.split_last(), plain(home)) else {
        return Err(Error::refusal(
            "The console user's home directory could not be verified.",
        ));
    };
    let check = owned(
        account.uid,
        "The home directory does not belong to the console user.",
    );
    let parent = dk::fs::open_directory(parents, None, None, None)?;
    let fd = dk::fs::open_directory(&[last], Some(parent), None, Some(&check))?;
    Ok((fd, home.to_owned()))
}

/// Whether it is an absolute path below "/" without NUL and without empty, "." or ".." parts.
#[cfg(unix)]
fn plain(path: &str) -> bool {
    let mut parts = path.split('/');
    !path.contains('\0')
        && parts.next() == Some("")
        && parts.all(|part| !matches!(part, "" | "." | ".."))
}

/// `XDG_DESKTOP_DIR` of the user's `user-dirs.dirs` as the folders below home; `None`: none that can be used.
#[cfg(unix)]
fn desktop(home_fd: &std::os::fd::OwnedFd, home: &str) -> Option<Vec<String>> {
    use nix::fcntl::{OFlag, openat};
    use std::io::Read;

    let config = dk::fs::open_directory(&[".config"], home_fd.try_clone().ok(), None, None).ok()?;
    let flags = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let mode = nix::sys::stat::Mode::empty();
    let file: File = openat(&config, "user-dirs.dirs", flags, mode).ok()?.into();
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(8193).read_to_string(&mut text).ok()?;
    if text.len() > 8192 {
        return None;
    }
    let value = |line: &'_ str| {
        let value = line.trim().strip_prefix("XDG_DESKTOP_DIR=\"")?;
        let value = value.strip_suffix('"')?;
        (!value.contains('"')).then(|| value.to_owned())
    };
    let path = text.lines().find_map(value)?;
    let path = match path.strip_prefix("$HOME/") {
        Some(rest) => format!("{home}/{rest}"),
        None => path,
    };
    let inside = path.strip_prefix(home)?.strip_prefix('/')?;
    if path.contains(['$', '`', '\\']) || !plain(&path) {
        return None;
    }
    Some(inside.split('/').map(str::to_owned).collect())
}

/// Windows is a development host only: no owners, no links to fear.
#[cfg(not(unix))]
pub(super) fn place(
    account: &Account,
    stem: &str,
    write: &dyn Fn(&mut File) -> std::io::Result<()>,
) -> Result<String, Error> {
    let folder = account.home.join("Desktop");
    std::fs::create_dir_all(&folder)?;
    let (name, mut file) = named(stem, |name| File::create_new(folder.join(name)))?;
    let path = folder.join(name);
    if let Err(e) = write(&mut file) {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(e.into());
    }
    Ok(path.to_string_lossy().into_owned())
}
