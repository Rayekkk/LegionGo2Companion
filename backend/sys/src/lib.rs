// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The only code of the backend that may be `unsafe`: system calls neither std nor nix wraps (mapping a piece of
//! `/dev/mem`, the ioctls of evdev and uinput). One small function per call, each block with a SAFETY comment; what to read or write,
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
const EV_KEY: u16 = 0x01;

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

// ---------------------------------------------------------------------------
// uinput keyboard
// ---------------------------------------------------------------------------

/// A virtual keyboard with these key codes, made through `path` (`/dev/uinput`). It is there until the file is closed;
/// the kernel then releases what is still pressed. It repeats no key.
#[cfg(target_os = "linux")]
pub fn uinput_keyboard(path: &Path, name: &str, keys: &[u16]) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
    const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
    const UI_DEV_SETUP: libc::c_ulong = 0x405C_5503;
    const UI_DEV_CREATE: libc::c_ulong = 0x5501;
    /// Not Bluetooth: InputPlumber takes a virtual Bluetooth device over.
    const BUS_VIRTUAL: u16 = 6;
    const NAME: usize = 80;

    // `struct uinput_setup`: the bus and three ids of 2 bytes, the name with its end, the count of force effects
    let mut setup = [0u8; 92];
    if name.len() >= NAME {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    setup[0..2].copy_from_slice(&BUS_VIRTUAL.to_le_bytes());
    setup[8..8 + name.len()].copy_from_slice(name.as_bytes());

    let mut options = std::fs::File::options();
    options
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    let file = options.open(path)?;
    let done = |rc: libc::c_int| match rc < 0 {
        true => Err(io::Error::last_os_error()),
        false => Ok(()),
    };
    let set = |request: libc::c_ulong, bit: u16| {
        // SAFETY: `file` is open; both requests take a number by value.
        done(unsafe { libc::ioctl(file.as_raw_fd(), request as _, libc::c_int::from(bit)) })
    };
    set(UI_SET_EVBIT, EV_KEY)?;
    for key in keys {
        set(UI_SET_KEYBIT, *key)?;
    }
    // SAFETY: `file` is open and `setup` has the 92 bytes the kernel reads for UI_DEV_SETUP.
    done(unsafe { libc::ioctl(file.as_raw_fd(), UI_DEV_SETUP as _, setup.as_ptr()) })?;
    // SAFETY: `file` is open; UI_DEV_CREATE takes no argument.
    done(unsafe { libc::ioctl(file.as_raw_fd(), UI_DEV_CREATE as _, 0) })?;
    Ok(file)
}

/// A key goes down (1) or up (0) and the report ends: two Linux x86-64 `struct input_event`, for one write. The kernel
/// fills in the time.
pub fn key_event(code: u16, value: i32) -> [u8; 48] {
    let mut buf = [0u8; 48];
    buf[16..18].copy_from_slice(&EV_KEY.to_le_bytes());
    buf[18..20].copy_from_slice(&code.to_le_bytes());
    buf[20..24].copy_from_slice(&value.to_le_bytes());
    // the second one, EV_SYN with SYN_REPORT, is all zeros
    buf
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

    /// The kernel's flags of an open descriptor.
    #[cfg(target_os = "linux")]
    fn flags(fd: &str) -> libc::c_int {
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).unwrap();
        let flags = info.lines().find_map(|line| line.strip_prefix("flags:"));
        libc::c_int::from_str_radix(flags.unwrap().trim(), 8).unwrap()
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_memory_is_opened_for_uncached_access() {
        let memory = Memory::new("sync");
        memory.1.set_len(1).unwrap();
        let opened = map_mmio(&memory.0, 0, false, |_| {
            let mut open = std::fs::read_dir("/proc/self/fd").unwrap().flatten();
            // The test's own descriptor of the file is open for writing too.
            open.find_map(|fd| {
                let ours = std::fs::read_link(fd.path()).is_ok_and(|file| file == memory.0);
                let flags = ours.then(|| flags(fd.file_name().to_str().unwrap()))?;
                (flags & libc::O_ACCMODE == libc::O_RDONLY).then_some(flags)
            })
        });
        let wanted = libc::O_SYNC | libc::O_CLOEXEC;
        assert_eq!(opened.unwrap().unwrap() & wanted, wanted);
    }

    /// An EC that answers the first change of a byte with a value of its own: the writer is run one instruction at a
    /// time, and the EC looks at the byte after each.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mod ec {
        use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, Ordering::SeqCst};

        static BYTE: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
        static BEFORE: AtomicU8 = AtomicU8::new(0);
        static ANSWER: AtomicU8 = AtomicU8::new(0);
        static ANSWERED: AtomicBool = AtomicBool::new(false);

        extern "C" fn step(_signal: libc::c_int) {
            // SAFETY: `beside` gets a mapped byte and nothing steps after it returned.
            let byte = unsafe { AtomicU8::from_ptr(BYTE.load(SeqCst)) };
            if byte.load(SeqCst) != BEFORE.load(SeqCst) && !ANSWERED.swap(true, SeqCst) {
                byte.store(ANSWER.load(SeqCst), SeqCst);
            }
        }

        /// Run `work` beside the EC. For one test: the state is the process's.
        pub fn beside<T>(byte: *mut u8, before: u8, answer: u8, work: impl FnOnce() -> T) -> T {
            // SAFETY: the caller's pointer is to a mapped byte.
            unsafe { byte.write_volatile(before) };
            BYTE.store(byte, SeqCst);
            BEFORE.store(before, SeqCst);
            ANSWER.store(answer, SeqCst);
            ANSWERED.store(false, SeqCst);
            let handler = step as extern "C" fn(libc::c_int);
            // SAFETY: the handler only touches atomics; the trap flag is this thread's and is cleared again.
            let out = unsafe {
                libc::signal(libc::SIGTRAP, handler as libc::sighandler_t);
                std::arch::asm!("pushfq", "or qword ptr [rsp], 0x100", "popfq");
                let out = work();
                std::arch::asm!("pushfq", "and qword ptr [rsp], -0x101", "popfq");
                out
            };
            assert!(ANSWERED.load(SeqCst), "the byte was never written");
            out
        }
    }

    #[test]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn a_bit_the_ec_takes_back_is_reported_and_its_other_bits_stay() {
        const MASK: u8 = 0x20;
        let memory = Memory::new("refused");
        memory.1.set_len(0x2000).unwrap();
        let address = 0x1052;
        // The EC puts our bit back as it was and changes others at the same moment.
        for (clear, before, answer) in [(true, 0xA5, 0xE6), (false, 0x5A, 0x99)] {
            assert_eq!(before & MASK, answer & MASK);
            let done = map_mmio(&memory.0, address, true, |byte| {
                let change = || rmw_mmio_bit(&memory.0, address, MASK, clear);
                ec::beside(byte, before, answer, change)
            });
            assert!(!done.unwrap().unwrap(), "clear: {clear}");
            assert_eq!(memory.at(address), [0, answer, 0], "clear: {clear}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_descriptor_taken_over_is_closed_on_exec_and_a_closed_one_refused() {
        use std::os::fd::{AsRawFd, IntoRawFd};
        let file = File::open("/dev/null").unwrap().into_raw_fd();
        // SAFETY: F_SETFD of a descriptor this test owns.
        assert_eq!(unsafe { libc::fcntl(file, libc::F_SETFD, 0) }, 0);
        assert_eq!(flags(&file.to_string()) & libc::O_CLOEXEC, 0);
        let owned = own_fd(file).unwrap();
        assert_eq!(owned.as_raw_fd(), file);
        assert_ne!(flags(&file.to_string()) & libc::O_CLOEXEC, 0);
        assert_eq!(own_fd(-1).unwrap_err().raw_os_error(), Some(libc::EBADF));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn exactly_the_opened_process_is_killed_and_only_while_it_runs() {
        use std::os::fd::AsFd;
        use std::os::unix::process::ExitStatusExt;
        let mut child = std::process::Command::new("sleep").arg("60").spawn();
        let child = child.as_mut().unwrap();
        let opened = pidfd_open(child.id());
        let killed = opened.as_ref().map(|fd| pidfd_kill(fd.as_fd()));
        if !matches!(killed, Ok(Ok(()))) {
            child.kill().unwrap();
        }
        // Not killed by the call above: this would wait a minute and see no signal.
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
        killed.unwrap().unwrap();
        let gone = pidfd_kill(opened.unwrap().as_fd()).unwrap_err();
        assert_eq!(gone.raw_os_error(), Some(libc::ESRCH));
        // Above the kernel's highest pid.
        let nobody = pidfd_open(i32::MAX as u32).unwrap_err();
        assert_eq!(nobody.raw_os_error(), Some(libc::ESRCH));
    }

    /// A rumble node of the test: its ioctls are answered here as evdev would, the events go to an ordinary file. Only
    /// for the thread that has one; no input device of this machine is ever opened.
    #[cfg(target_os = "linux")]
    mod evdev {
        use std::cell::RefCell;

        pub const HAS: u32 = 0x8020_4535;
        pub const ID: u32 = 0x8008_4502;
        pub const UPLOAD: u32 = 0x4030_4580;
        pub const REMOVE: u32 = 0x4004_4581;
        pub const EVENTS: u32 = 0x4004_5564;
        pub const KEYS: u32 = 0x4004_5565;
        pub const SETUP: u32 = 0x405C_5503;
        pub const CREATE: u32 = 0x5501;

        #[derive(Default)]
        pub struct Driver {
            pub ids: [u16; 4],
            pub bits: [u8; 32],
            /// The id an uploaded effect gets.
            pub effect: i16,
            pub fails: Option<u32>,
            pub uploaded: Vec<[u8; 48]>,
            pub removed: Vec<usize>,
            /// What was asked of uinput: the request, and its number or the bytes it points to.
            pub asked: Vec<(u32, Vec<u8>)>,
        }

        thread_local! {
            pub static DRIVER: RefCell<Option<Driver>> = const { RefCell::new(None) };
        }

        /// In the place of libc's, for the whole test program.
        #[unsafe(no_mangle)]
        extern "C" fn ioctl(
            fd: libc::c_int,
            request: libc::Ioctl,
            arg: *mut libc::c_void,
        ) -> libc::c_int {
            let answer = DRIVER.try_with(|driver| {
                let mut driver = driver.borrow_mut();
                let driver = driver.as_mut()?;
                let request = request as u32;
                if driver.fails == Some(request) {
                    // SAFETY: errno is this thread's.
                    unsafe { *libc::__errno_location() = libc::ENODEV };
                    return Some(-1);
                }
                // SAFETY: the sizes are those in the request numbers; REMOVE, EVENTS and KEYS take a number.
                unsafe {
                    match request {
                        HAS => arg.cast::<[u8; 32]>().write_unaligned(driver.bits),
                        ID => arg.cast::<[u16; 4]>().write_unaligned(driver.ids),
                        UPLOAD => {
                            let effect = arg.cast::<[u8; 48]>();
                            let mut bytes = effect.read_unaligned();
                            driver.uploaded.push(bytes);
                            bytes[2..4].copy_from_slice(&driver.effect.to_le_bytes());
                            effect.write_unaligned(bytes);
                        }
                        REMOVE => driver.removed.push(arg as usize),
                        EVENTS | KEYS => {
                            let number = arg as usize as u32;
                            driver.asked.push((request, number.to_le_bytes().to_vec()));
                        }
                        SETUP => {
                            let bytes = arg.cast::<[u8; 92]>().read_unaligned();
                            driver.asked.push((request, bytes.to_vec()));
                        }
                        CREATE => driver.asked.push((request, vec![])),
                        _ => return None,
                    }
                }
                Some(if request == HAS { 32 } else { 0 })
            });
            match answer {
                Ok(Some(answer)) => answer,
                // SAFETY: the caller's own arguments, for the kernel.
                _ => unsafe { libc::syscall(libc::SYS_ioctl, fd, request, arg) as libc::c_int },
            }
        }

        /// Do this with the driver behind every node; what it did.
        pub fn with<T>(driver: Driver, work: impl FnOnce() -> T) -> (T, Driver) {
            DRIVER.set(Some(driver));
            let out = work();
            (out, DRIVER.take().unwrap())
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn only_the_rumble_bit_says_a_node_has_rumble() {
        let node = Memory::new("has");
        let has = |bits: [u8; 32], fails| {
            let driver = evdev::Driver {
                bits,
                fails,
                ..Default::default()
            };
            evdev::with(driver, || evdev_has_rumble(&node.0)).0
        };
        let mut rumble = [0; 32];
        rumble[10] = 1;
        assert!(has(rumble, None).unwrap());
        assert!(has([0xFF; 32], None).unwrap());
        assert!(!has([0; 32], None).unwrap());
        let others = rumble.map(|bits| !bits);
        assert!(!has(others, None).unwrap());
        let failed = has(rumble, Some(evdev::HAS)).unwrap_err();
        assert_eq!(failed.raw_os_error(), Some(libc::ENODEV));
        // No input device at all: the kernel itself answers.
        assert!(evdev_has_rumble(&node.0).is_err());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_test_rumble_is_uploaded_played_stopped_and_removed() {
        for effect in [0, 1, 7] {
            let node = Memory::new("play");
            let driver = evdev::Driver {
                ids: [3, 0x17EF, 0x61EB, 1],
                effect,
                ..Default::default()
            };
            let play = || evdev_play_rumble(&node.0, 0x17EF, 0x61EB, 30, 0xA8F5);
            let start = std::time::Instant::now();
            let (played, driver) = evdev::with(driver, play);
            played.unwrap();
            assert!(start.elapsed() >= std::time::Duration::from_millis(30));
            let mut wanted = [0; 48];
            wanted[..4].copy_from_slice(&[0x50, 0, 0xFF, 0xFF]); // FF_RUMBLE, a new effect
            wanted[10] = 30;
            wanted[16..20].copy_from_slice(&[0xF5, 0xA8, 0xF5, 0xA8]);
            assert_eq!(driver.uploaded, [wanted]);
            assert_eq!(driver.removed, [effect as usize]);

            let events = std::fs::read(&node.0).unwrap();
            assert_eq!(events.len(), 48);
            assert_eq!(events[16..24], [0x15, 0, effect as u8, 0, 1, 0, 0, 0]);
            assert_eq!(events[40..48], [0x15, 0, effect as u8, 0, 0, 0, 0, 0]);
            assert_ne!(events[..8], [0; 8], "its time");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_test_rumble_refused_at_any_step_says_so_and_leaves_nothing_behind() {
        let ids = [3, 0x17EF, 0x61EB, 1];
        let play = |node: &Path, ids, effect, fails| {
            let driver = evdev::Driver {
                ids,
                effect,
                fails,
                ..Default::default()
            };
            let play = || evdev_play_rumble(node, 0x17EF, 0x61EB, 1, 1);
            let (played, driver) = evdev::with(driver, play);
            (played.unwrap_err(), driver)
        };
        let node = Memory::new("refuse");
        let sent = || std::fs::read(&node.0).unwrap().len();
        for other in [[3, 0x046D, 0x61EB, 1], [3, 0x17EF, 0x61EC, 1]] {
            let (error, driver) = play(&node.0, other, 1, None);
            assert!(error.to_string().contains("endpoint changed"), "{error}");
            assert!(driver.uploaded.is_empty());
        }
        for step in [evdev::ID, evdev::UPLOAD] {
            let (error, driver) = play(&node.0, ids, 1, Some(step));
            assert_eq!(error.raw_os_error(), Some(libc::ENODEV));
            assert!(driver.removed.is_empty());
        }
        let (error, _) = play(&node.0, ids, -1, None);
        assert!(error.to_string().contains("rejected"), "{error}");
        assert_eq!(sent(), 0);

        // The pad went away while it played, or takes no event: the effect is removed all the same.
        let (error, _) = play(&node.0, ids, 1, Some(evdev::REMOVE));
        assert_eq!(error.raw_os_error(), Some(libc::ENODEV));
        assert_eq!(sent(), 48);
        let (error, driver) = play(Path::new("/dev/full"), ids, 4, None);
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(driver.removed, [4]);

        let link = node.0.with_extension("link");
        std::os::unix::fs::symlink(&node.0, &link).unwrap();
        let (error, driver) = play(&link, ids, 1, None);
        std::fs::remove_file(&link).unwrap();
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        assert!(driver.uploaded.is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_keyboard_has_its_keys_and_name_before_it_is_made() {
        use std::os::fd::AsRawFd;
        let node = Memory::new("uinput");
        let make = |fails| {
            let driver = evdev::Driver {
                fails,
                ..Default::default()
            };
            evdev::with(driver, || uinput_keyboard(&node.0, "Test keys", &[1, 300]))
        };
        let (made, driver) = make(None);
        let mut setup = vec![0; 92];
        setup[0] = 6; // BUS_VIRTUAL
        setup[8..17].copy_from_slice(b"Test keys");
        let wanted = [
            (evdev::EVENTS, vec![1, 0, 0, 0]), // EV_KEY alone: no repeat
            (evdev::KEYS, vec![1, 0, 0, 0]),
            (evdev::KEYS, vec![44, 1, 0, 0]),
            (evdev::SETUP, setup),
            (evdev::CREATE, vec![]),
        ];
        assert_eq!(driver.asked, wanted);
        let flags = flags(&made.unwrap().as_raw_fd().to_string());
        let wanted = libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let seen = libc::O_ACCMODE | libc::O_NONBLOCK | libc::O_CLOEXEC;
        assert_eq!(flags & seen, wanted);

        for step in [evdev::EVENTS, evdev::KEYS, evdev::SETUP, evdev::CREATE] {
            let (made, driver) = make(Some(step));
            assert_eq!(made.unwrap_err().raw_os_error(), Some(libc::ENODEV));
            assert!(
                driver
                    .asked
                    .iter()
                    .all(|(asked, _)| *asked != evdev::CREATE)
            );
        }
        let long = "x".repeat(80);
        let refused = uinput_keyboard(&node.0, &long, &[1]).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_key_event_ends_its_report() {
        for (code, value, bytes) in [
            (30, 1, [1, 0, 30, 0, 1, 0, 0, 0]),
            (300, 0, [1, 0, 44, 1, 0, 0, 0, 0]),
        ] {
            let event = key_event(code, value);
            assert_eq!(event[16..24], bytes);
            assert_eq!((&event[..16], &event[24..]), (&[0; 16][..], &[0; 24][..]));
        }
    }
}
