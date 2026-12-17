// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Pure EDID parsing/stripping, X property parsing, native profile detection, and the
//! unprivileged `display-io` helper process.

use std::path::Path;

use crate::core::Root;

pub const EDID_BLOCK: usize = 128;
pub const EDID_HEADER: [u8; 8] = [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];
pub const EXT_TAG_CTA: u8 = 0x02;
pub const EXT_TAG_DISPLAYID: u8 = 0x70;
pub const MAX_FILE_BYTES: usize = 32 * 1024;

pub const ATOM_EDID_PATH: &str = "GAMESCOPE_DISPLAY_EDID_PATH";
pub const ATOM_IS_EXTERNAL: &str = "GAMESCOPE_DISPLAY_IS_EXTERNAL";
pub const SYSTEM_SCRIPT_REL: &str =
    "usr/share/gamescope/scripts/00-gamescope/displays/lenovo.legiongo2.oled.lua";

pub const OLD_SCRIPT_SHA256: [&str; 2] = [
    "eea882283c9d3b13456aba526750393ad80b4cba96593741dbd3c393e982a13a", // pq
    "7c6781dfb699c042f654ab876a6e37bd224a0edb3f27f48d3a09b1c71ca29e04", // gamma22
];

pub fn valid_edid(data: &[u8]) -> bool {
    !data.is_empty() && data.len().is_multiple_of(EDID_BLOCK) && data.starts_with(&EDID_HEADER)
}

/// Peak luminance in nits from the CTA-861 HDR static metadata block, or `None`.
pub fn cta_max_luminance(edid: &[u8]) -> Option<f64> {
    for block in edid.as_chunks::<EDID_BLOCK>().0 {
        if block[0] != EXT_TAG_CTA {
            continue;
        }
        let dtd_start = block[2] as usize;
        if !(4..=EDID_BLOCK).contains(&dtd_start) {
            continue;
        }
        let mut j = 4usize;
        while j < dtd_start {
            let header = block[j];
            let tag = header >> 5;
            let size = (header & 0x1F) as usize;
            if size == 0 || j + size >= EDID_BLOCK {
                break;
            }
            if tag == 7 && size >= 4 && block[j + 1] == 6 {
                let code = block[j + 4];
                return if code != 0 {
                    Some(50.0 * 2.0f64.powf(f64::from(code) / 32.0))
                } else {
                    None
                };
            }
            j += 1 + size;
        }
    }
    None
}

pub fn has_displayid(edid: &[u8]) -> bool {
    edid.as_chunks::<EDID_BLOCK>()
        .0
        .iter()
        .skip(1)
        .any(|block| block[0] == EXT_TAG_DISPLAYID)
}

/// Remove every DisplayID extension (tag 0x70), updating extension count and base checksum.
pub fn strip_displayid(edid: &[u8]) -> Option<Vec<u8>> {
    if edid.len() < EDID_BLOCK * 2 || !edid.len().is_multiple_of(EDID_BLOCK) {
        return None;
    }
    let mut kept: Vec<&[u8]> = vec![&edid[..EDID_BLOCK]];
    let mut dropped = 0usize;
    for block in edid.as_chunks::<EDID_BLOCK>().0.iter().skip(1) {
        if block[0] == EXT_TAG_DISPLAYID {
            dropped += 1;
            continue;
        }
        kept.push(block);
    }
    if dropped == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(kept.len() * EDID_BLOCK);
    for block in &kept {
        out.extend_from_slice(block);
    }
    out[0x7E] = (kept.len() - 1) as u8;
    let sum: u32 = out[..0x7F].iter().map(|&b| u32::from(b)).sum();
    out[0x7F] = ((256 - (sum & 0xFF)) & 0xFF) as u8;
    Some(out)
}

/// Parse one line from `xprop` for watched atoms (`GAMESCOPE_DISPLAY_EDID_PATH`).
pub fn parse_prop_line(line: &str) -> Option<(&'static str, Option<String>)> {
    if let Some(rest) = line.strip_prefix(ATOM_EDID_PATH) {
        if rest.starts_with('(')
            && let Some((_, rhs)) = rest.split_once("= ")
        {
            return Some((ATOM_EDID_PATH, Some(rhs.trim().to_owned())));
        }
        if rest.starts_with(':') && rest.contains("not found") {
            return Some((ATOM_EDID_PATH, None));
        }
    }
    None
}

/// The quoted value of a UTF8_STRING property, or `None`.
pub fn as_path(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let mut parts = raw.split('"');
    let _ = parts.next()?;
    let val = parts.next()?;
    (!val.is_empty()).then(|| val.to_owned())
}

pub fn is_our_script(data: Option<&[u8]>) -> bool {
    let Some(bytes) = data else {
        return false;
    };
    if OLD_SCRIPT_SHA256.contains(&dk::fs::sha256(bytes).as_str()) {
        return true;
    }
    let lf = normalize_crlf(bytes);
    OLD_SCRIPT_SHA256.contains(&dk::fs::sha256(&lf).as_str())
}

fn normalize_crlf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingWrite {
    pub path: String,
    pub device: u64,
    pub inode: u64,
    pub partial_sha256: Option<String>,
    pub original_sha256: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreAction {
    Changed,
    Written,
    Rewrite,
    NotOurs,
    Unverified,
    Foreign,
}

impl RestoreAction {
    #[cfg(test)]
    pub fn as_str(self) -> &'static str {
        match self {
            RestoreAction::Changed => "changed",
            RestoreAction::Written => "written",
            RestoreAction::Rewrite => "rewrite",
            RestoreAction::NotOurs => "not_ours",
            RestoreAction::Unverified => "unverified",
            RestoreAction::Foreign => "foreign",
        }
    }
}

pub fn edid_restore_action(
    current: &[u8],
    original: &[u8],
    identity: (u64, u64),
    pending: Option<&PendingWrite>,
    owned: Option<(u64, u64)>,
) -> RestoreAction {
    if let Some(p) = pending
        && identity != (p.device, p.inode)
    {
        return RestoreAction::Changed;
    }
    if current == original {
        return RestoreAction::Written;
    }
    if strip_displayid(original).as_deref() == Some(current) {
        return match owned {
            None => RestoreAction::Rewrite,
            Some(o) if o == identity => RestoreAction::Rewrite,
            Some(_) => RestoreAction::NotOurs,
        };
    }
    if let Some(p) = pending {
        let digest = dk::fs::sha256(current);
        return if p.partial_sha256.as_deref() == Some(digest.as_str()) {
            RestoreAction::Rewrite
        } else {
            RestoreAction::Unverified
        };
    }
    RestoreAction::Foreign
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeSupport {
    pub status: &'static str,
    pub reason: &'static str,
}

pub fn detect_native_display_support(root: &Root) -> NativeSupport {
    let path = root.path(SYSTEM_SCRIPT_REL);
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_file() => NativeSupport {
            status: "supported",
            reason: "system_profile_present",
        },
        Ok(_) => NativeSupport {
            status: "inconclusive",
            reason: "system_profile_not_file",
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => NativeSupport {
            status: "absent",
            reason: "system_profile_missing",
        },
        Err(_) => NativeSupport {
            status: "inconclusive",
            reason: "system_profile_inaccessible",
        },
    }
}

// ---------------------------------------------------------------------------
// `display-io write|unlink <config dir> <file name>`
// ---------------------------------------------------------------------------

/// Write (the contents from `input`) or remove a gamescope display script as the session user (`display-io`).
/// Exit 0 on success, 2 when there is nothing to remove, 1 on any other failure.
pub fn run_display_io(args: &[String], input: impl std::io::Read) -> i32 {
    if args.len() != 3 || !matches!(args[0].as_str(), "write" | "unlink") {
        return 1;
    }
    let op = args[0].as_str();
    let base = &args[1];
    let leaf = &args[2];
    if !Path::new(base).is_absolute()
        || matches!(leaf.as_str(), "" | "." | "..")
        || Path::new(leaf).file_name().and_then(|n| n.to_str()) != Some(leaf.as_str())
        || base.contains('\0')
        || leaf.contains('\0')
    {
        return 1;
    }
    #[cfg(unix)]
    {
        use std::io::Read;
        match op {
            "write" => {
                let mut data = Vec::new();
                if input
                    .take((MAX_FILE_BYTES + 1) as u64)
                    .read_to_end(&mut data)
                    .is_err()
                    || data.len() > MAX_FILE_BYTES
                {
                    return 1;
                }
                match unix_script_write(Path::new(base), leaf, &data) {
                    Ok(()) => 0,
                    Err(_) => 1,
                }
            }
            "unlink" => match unix_script_unlink(Path::new(base), leaf) {
                Ok(()) => 0,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => 2,
                Err(_) => 1,
            },
            _ => 1,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (op, base, leaf, input);
        1
    }
}

#[cfg(unix)]
fn unix_scripts_dir(base: &Path, create: bool) -> std::io::Result<std::os::fd::OwnedFd> {
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::{Mode, mkdirat};
    use std::os::fd::AsFd;

    if create {
        std::fs::create_dir_all(base)?;
    }
    let mut fd = open(
        base,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    for sub in ["gamescope", "scripts"] {
        if create {
            match mkdirat(fd.as_fd(), sub, Mode::from_bits_truncate(0o755)) {
                Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                Err(e) => return Err(e.into()),
            }
        }
        fd = openat(
            fd.as_fd(),
            sub,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
    }
    Ok(fd)
}

#[cfg(unix)]
fn unix_script_write(base: &Path, leaf: &str, data: &[u8]) -> std::io::Result<()> {
    use nix::fcntl::{AtFlags, OFlag, openat, renameat};
    use nix::sys::stat::{Mode, fchmod, fstatat};
    use nix::unistd::{UnlinkatFlags, fsync, unlinkat};
    use std::io::Write;
    use std::os::fd::AsFd;

    let dir = unix_scripts_dir(base, true)?;
    match fstatat(dir.as_fd(), leaf, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) if (st.st_mode & libc_s_ifmt()) == libc_s_ifreg() => {}
        Ok(_) => {
            return Err(std::io::Error::other(format!(
                "{leaf} is not a regular file"
            )));
        }
        Err(nix::errno::Errno::ENOENT) => {}
        Err(e) => return Err(e.into()),
    }
    let temp = format!(".{leaf}.{}.tmp", std::process::id());
    let out_fd = openat(
        dir.as_fd(),
        temp.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o644),
    )
    .map_err(std::io::Error::from)?;
    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::from(out_fd);
        fchmod(file.as_fd(), Mode::from_bits_truncate(0o644)).map_err(std::io::Error::from)?;
        file.write_all(data)?;
        file.sync_all()?;
        renameat(dir.as_fd(), temp.as_str(), dir.as_fd(), leaf).map_err(std::io::Error::from)?;
        fsync(dir.as_fd()).map_err(std::io::Error::from)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = unlinkat(dir.as_fd(), temp.as_str(), UnlinkatFlags::NoRemoveDir);
    }
    write_res
}

#[cfg(unix)]
fn unix_script_unlink(base: &Path, leaf: &str) -> std::io::Result<()> {
    use nix::unistd::{UnlinkatFlags, unlinkat};
    use std::os::fd::AsFd;

    let dir = unix_scripts_dir(base, false)?;
    unlinkat(dir.as_fd(), leaf, UnlinkatFlags::NoRemoveDir).map_err(std::io::Error::from)
}

#[cfg(unix)]
const fn libc_s_ifmt() -> u32 {
    0o170000
}

#[cfg(unix)]
const fn libc_s_ifreg() -> u32 {
    0o100000
}
