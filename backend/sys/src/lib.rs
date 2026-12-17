// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The only code of the backend that may be `unsafe`: system calls neither std nor nix wraps (mapping a piece of
//! `/dev/mem`, evdev's ioctls). One small function per call, each block with a SAFETY comment; what to read or write,
//! and whether this console allows it, is decided by the caller. Everything with a safe interface (EC ports through
//! `/dev/port`, hidraw, netlink, clocks) stays out of here.

use std::io;
use std::path::Path;

/// Read one byte at physical `address` through `dev_mem` (`/dev/mem`, `O_SYNC`, `PROT_READ`).
#[cfg(unix)]
pub fn read_mmio_u8(dev_mem: &Path, address: u64) -> io::Result<u8> {
    map_mmio(dev_mem, address, false, |ptr| {
        // SAFETY: `map_mmio` mapped at least `page_offset + 1` bytes readable at `ptr`, and
        // unmaps only after this closure returns. Volatile read is required for MMIO registers.
        unsafe { ptr.read_volatile() }
    })
}

/// Read `length` bytes at physical `base`, one byte at a time, through one read-only mapping of `dev_mem`
/// (`/dev/mem`, `O_SYNC`, `PROT_READ`). Refused unless they are at most 4 KiB within one page.
#[cfg(unix)]
pub fn read_mmio(dev_mem: &Path, base: u64, length: usize) -> io::Result<Vec<u8>> {
    const PAGE: u64 = 4096;
    let end = (base % PAGE).checked_add(length as u64);
    if length == 0 || end.is_none_or(|end| end > PAGE) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let last = base + (length as u64 - 1);
    map_mmio(dev_mem, last, false, |ptr| {
        let byte = |back: usize| {
            // SAFETY: `ptr` is the byte at `last`; `map_mmio` mapped everything from the start of its page, and
            // `back < length` bytes before it are still in that page (checked above). It unmaps only after this
            // closure returns. Volatile reads are required for MMIO registers.
            unsafe { ptr.sub(back).read_volatile() }
        };
        (0..length).rev().map(byte).collect()
    })
}

/// Read-modify-write a single bit (`mask`) at physical `address` through `dev_mem` (`/dev/mem`, `O_SYNC`).
///
/// Clears the bit when `clear_bit` is true, sets it otherwise. Returns `Ok(true)` if readback
/// confirms the bit; otherwise restores only our bit and returns `Ok(false)`.
#[cfg(unix)]
pub fn rmw_mmio_bit(dev_mem: &Path, address: u64, mask: u8, clear_bit: bool) -> io::Result<bool> {
    // shortcut: a read-modify-write of a byte the EC shares (Go 1 ECMM 0x52 also holds ACAP/LTHD/RGHD);
    // a bit the EC flips within these microseconds is written back stale and the readback only proves
    // the RAM. Fine for the beta; move to the BIOS's own ACPI method for the light if one is found.
    map_mmio(dev_mem, address, true, |ptr| {
        // SAFETY: `map_mmio` mapped at least `page_offset + 1` bytes read-write at `ptr`, and
        // unmaps only after this closure returns. Volatile accesses are required for MMIO registers.
        unsafe {
            let before = ptr.read_volatile();
            let target = if clear_bit {
                before & !mask
            } else {
                before | mask
            };
            if target != before {
                ptr.write_volatile(target);
            }
            let verify = ptr.read_volatile();
            if (verify & mask) == (target & mask) {
                return true;
            }
            // Restore only our bit, preserving any unrelated concurrent changes.
            let current = ptr.read_volatile();
            let rollback = if (before & mask) != 0 {
                current | mask
            } else {
                current & !mask
            };
            ptr.write_volatile(rollback);
            false
        }
    })
}

#[cfg(unix)]
fn map_mmio<T>(
    dev_mem: &Path,
    address: u64,
    write: bool,
    f: impl FnOnce(*mut u8) -> T,
) -> io::Result<T> {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions and returns the system page size.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return Err(io::Error::last_os_error());
    }
    let page_size = page_size as u64;
    let map_base = address - (address % page_size);
    let page_offset = (address - map_base) as usize;
    let map_len = page_offset + 1;

    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(write)
        .custom_flags(libc::O_SYNC | libc::O_CLOEXEC);
    let file = opts.open(dev_mem)?;

    let prot = libc::PROT_READ | if write { libc::PROT_WRITE } else { 0 };
    // SAFETY: `file` is a valid open fd, `map_base` is page-aligned, `map_len >= 1`, and we check
    // against `MAP_FAILED` before dereferencing and always `munmap` before returning.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            map_len,
            prot,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            map_base as libc::off_t,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `page_offset < map_len` within the valid mapping `mapped`.
    let ptr = unsafe { (mapped as *mut u8).add(page_offset) };
    let out = f(ptr);
    // SAFETY: `mapped` and `map_len` are the exact pointer and length returned by `mmap`.
    unsafe {
        libc::munmap(mapped, map_len);
    }
    Ok(out)
}

/// Take over a descriptor the kernel gave this process by number: one it was started with (the number is in its
/// arguments) or one that came over a socket (`SCM_RIGHTS`). Once for each. It is closed on exec from here on.
#[cfg(unix)]
pub fn own_fd(fd: std::os::fd::RawFd) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    // SAFETY: F_SETFD takes any number and fails with EBADF when it is no open descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is open (checked above) and, as documented, nothing else here owns it.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// A descriptor of exactly this process: readable once it has ended, and never another one that got its pid.
#[cfg(target_os = "linux")]
pub fn pidfd_open(pid: u32) -> io::Result<std::os::fd::OwnedFd> {
    // SAFETY: pidfd_open takes two integers and touches no memory of ours.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    own_fd(fd as std::os::fd::RawFd)
}

/// SIGKILL to the process of a [`pidfd_open`]; `ESRCH` when it has ended and was reaped.
#[cfg(target_os = "linux")]
pub fn pidfd_kill(pidfd: std::os::fd::BorrowedFd) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let info = std::ptr::null::<libc::siginfo_t>();
    // SAFETY: the descriptor is open for the borrow; a null siginfo is allowed and means "as kill() would fill it".
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            info,
            0,
        )
    };
    match rc < 0 {
        true => Err(io::Error::last_os_error()),
        false => Ok(()),
    }
}

/// Unavailable on non-Unix platforms.
#[cfg(not(unix))]
pub fn read_mmio_u8(_dev_mem: &Path, _address: u64) -> io::Result<u8> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "MMIO is only supported on Linux",
    ))
}

/// Unavailable on non-Unix platforms.
#[cfg(not(unix))]
pub fn read_mmio(_dev_mem: &Path, _base: u64, _length: usize) -> io::Result<Vec<u8>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "MMIO is only supported on Linux",
    ))
}

/// Unavailable on non-Unix platforms.
#[cfg(not(unix))]
pub fn rmw_mmio_bit(
    _dev_mem: &Path,
    _address: u64,
    _mask: u8,
    _clear_bit: bool,
) -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "MMIO is only supported on Linux",
    ))
}

// ---------------------------------------------------------------------------
// evdev force-feedback (FF_RUMBLE)
// ---------------------------------------------------------------------------

const FF_RUMBLE: u16 = 0x50;
const EV_FF: u16 = 0x15;

/// Pack a Linux x86-64 `struct ff_effect` (48 bytes) for `FF_RUMBLE`.
pub fn pack_ff_effect(duration_ms: u16, magnitude: u16) -> [u8; 48] {
    let mut buf = [0u8; 48];
    buf[0..2].copy_from_slice(&FF_RUMBLE.to_le_bytes());
    buf[2..4].copy_from_slice(&(-1i16).to_le_bytes());
    // direction (4..6), trigger.button (6..8), trigger.interval (8..10) = 0
    buf[10..12].copy_from_slice(&duration_ms.to_le_bytes());
    // replay.delay (12..14) = 0, padding (14..16) = 0
    buf[16..18].copy_from_slice(&magnitude.to_le_bytes());
    buf[18..20].copy_from_slice(&magnitude.to_le_bytes());
    buf
}

/// Pack a Linux x86-64 `struct input_event` (24 bytes) for `EV_FF`.
pub fn pack_input_event(sec: i64, usec: i64, effect_id: i16, value: i32) -> [u8; 24] {
    let mut buf = [0u8; 24];
    buf[0..8].copy_from_slice(&sec.to_le_bytes());
    buf[8..16].copy_from_slice(&usec.to_le_bytes());
    buf[16..18].copy_from_slice(&EV_FF.to_le_bytes());
    buf[18..20].copy_from_slice(&(effect_id as u16).to_le_bytes());
    buf[20..24].copy_from_slice(&value.to_le_bytes());
    buf
}

/// Check whether `node` (`/dev/input/eventN`) advertises `FF_RUMBLE` via `EVIOCGBIT(EV_FF, 32)`.
#[cfg(unix)]
pub fn evdev_has_rumble(node: &Path) -> io::Result<bool> {
    use std::fs::File;
    use std::os::fd::AsRawFd;

    const EVIOCGBIT_FF: libc::c_ulong = 0x8020_4535;
    let file = File::open(node)?;
    let mut bits = [0u8; 32];
    // SAFETY: `file` is a valid open fd and `bits` is a 32-byte writable buffer matching EVIOCGBIT_FF.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGBIT_FF as _, bits.as_mut_ptr()) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let idx = (FF_RUMBLE / 8) as usize;
    let mask = 1u8 << (FF_RUMBLE % 8);
    Ok((bits[idx] & mask) != 0)
}

/// Play a bounded `FF_RUMBLE` test effect on `node` after verifying `EVIOCGID` on the opened fd.
/// Always stops and removes the uploaded effect before returning.
#[cfg(unix)]
pub fn evdev_play_rumble(
    node: &Path,
    want_vendor: u16,
    want_product: u16,
    duration_ms: u16,
    magnitude: u16,
) -> io::Result<()> {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const EVIOCGID: libc::c_ulong = 0x8008_4502;
    const EVIOCSFF: libc::c_ulong = 0x4030_4580;
    const EVIOCRMFF: libc::c_ulong = 0x4004_4581;

    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    let mut file = opts.open(node)?;
    let fd = file.as_raw_fd();

    let mut id_buf = [0u16; 4];
    // SAFETY: `fd` is open and `id_buf` is 8 bytes matching `struct input_id` for EVIOCGID.
    if unsafe { libc::ioctl(fd, EVIOCGID as _, id_buf.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if id_buf[1] != want_vendor || id_buf[2] != want_product {
        return Err(io::Error::other(
            "The rumble endpoint changed; reopen Vibration and try again.",
        ));
    }

    let mut effect = pack_ff_effect(duration_ms, magnitude);
    // SAFETY: `fd` is open and `effect` is a 48-byte `struct ff_effect` for EVIOCSFF.
    if unsafe { libc::ioctl(fd, EVIOCSFF as _, effect.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let effect_id = i16::from_le_bytes([effect[2], effect[3]]);
    if effect_id < 0 {
        return Err(io::Error::other(format!(
            "Driver rejected FF effect (id={effect_id})"
        )));
    }

    let now_event = |value: i32| {
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        pack_input_event(
            dur.as_secs() as i64,
            dur.subsec_micros() as i64,
            effect_id,
            value,
        )
    };

    let play_res = (|| -> io::Result<()> {
        file.write_all(&now_event(1))?;
        std::thread::sleep(Duration::from_millis(u64::from(duration_ms)));
        Ok(())
    })();

    let _ = file.write_all(&now_event(0));
    // SAFETY: `EVIOCRMFF` takes the uploaded effect id by value as an integer argument.
    let rm_rc = unsafe { libc::ioctl(fd, EVIOCRMFF as _, effect_id as libc::c_int) };
    play_res?;
    if rm_rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Unavailable on non-Unix platforms.
#[cfg(not(unix))]
pub fn evdev_has_rumble(_node: &Path) -> io::Result<bool> {
    Ok(false)
}

/// Unavailable on non-Unix platforms.
#[cfg(not(unix))]
pub fn evdev_play_rumble(
    _node: &Path,
    _want_vendor: u16,
    _want_product: u16,
    _duration_ms: u16,
    _magnitude: u16,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Force feedback is only supported on Linux",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::unix::fs::{FileExt, PermissionsExt};
    use std::path::PathBuf;

    /// A sparse file in the place of /dev/mem, removed afterwards.
    struct Memory(PathBuf, File);

    impl Memory {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("legion-sys-{}-{name}", std::process::id()));
            let mut options = File::options();
            let file = options.read(true).write(true).create(true).truncate(true);
            let file = file.open(&path).unwrap();
            Self(path, file)
        }

        fn at(&self, address: u64) -> [u8; 3] {
            let mut bytes = [0; 3];
            self.1.read_exact_at(&mut bytes, address - 1).unwrap();
            bytes
        }
    }

    impl Drop for Memory {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn one_byte_is_read_at_the_exact_address() {
        let memory = Memory::new("read");
        // Within a page, its first and last bytes, and above 4 GiB.
        for address in [0xFEEC_2310, 0xFEEC_2000, 0xFEEC_2FFF, 0x1_0000_0001] {
            memory.1.write_all_at(&[1, 2, 3], address - 1).unwrap();
            assert_eq!(read_mmio_u8(&memory.0, address).unwrap(), 2, "{address:#x}");
            assert_eq!(memory.at(address), [1, 2, 3]);
        }
        assert!(read_mmio_u8(&memory.0.with_extension("none"), 1).is_err());
    }

    #[test]
    fn only_the_asked_bit_changes() {
        let memory = Memory::new("bit");
        for address in [0xFEEC_2310, 0xFEEC_2FFF] {
            for mask in [0x40, 0x20, 0x01, 0x80] {
                for before in [0x00, 0xFF, 0xA5, 0x5A] {
                    memory.1.write_all_at(&[7, before, 9], address - 1).unwrap();
                    let change = |clear| rmw_mmio_bit(&memory.0, address, mask, clear).unwrap();
                    // Asked twice: the second finds it done.
                    for _ in 0..2 {
                        assert!(change(true));
                        assert_eq!(memory.at(address), [7, before & !mask, 9]);
                    }
                    for _ in 0..2 {
                        assert!(change(false));
                        assert_eq!(memory.at(address), [7, before | mask, 9]);
                    }
                }
            }
        }
    }

    #[test]
    fn a_block_is_read_in_order_within_one_page_and_never_written() {
        let path = std::env::temp_dir().join(format!("legion-sys-{}", std::process::id()));
        let memory: Vec<u8> = (0..0x3000u32).map(|i| (i * 7 + i / 256) as u8).collect();
        std::fs::write(&path, &memory).unwrap();
        // opening it for writing would fail (unless root)
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert_eq!(
            read_mmio(&path, 0x2300, 0xFF).unwrap(),
            memory[0x2300..0x23FF]
        );
        assert_eq!(
            read_mmio(&path, 0x1000, 0x1000).unwrap(),
            memory[0x1000..0x2000]
        );
        for (base, length) in [(0x2300, 0), (0x2F80, 0x81), (0x1000, 0x1001), (u64::MAX, 2)] {
            let refused = read_mmio(&path, base, length).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        }
        assert_eq!(std::fs::read(&path).unwrap(), memory);
        std::fs::remove_file(&path).unwrap();
    }
}
