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
