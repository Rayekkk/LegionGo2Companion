// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Minimal AML parser for verifying the power-button LED's ACPI OperationRegion and Field layout
//! from `/sys/firmware/acpi/tables/DSDT` before any `/dev/mem` access.

use std::io::Read;
use std::path::Path;

use dk::Error;

use crate::core::{Device, Root};

pub const DSDT_LIMIT: usize = 4 << 20;

const EXPECTED_FAMILY: &str = "Legion Go 8ASP2";
const EXPECTED_PRODUCT: &str = "83N0";
const EXPECTED_BOARD: &str = "LNVNB161216";

/// The power-button light is a 1-bit `field` at `bit` of byte `offset` in
/// `OperationRegion(region, SystemMemory, base)`. On every model 0 is on and 1 is off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerLedLayout {
    pub region: [u8; 4],
    pub base: u64,
    pub offset: u64,
    pub bit: u8,
    pub field: [u8; 4],
    pub beta: bool,
}

impl PowerLedLayout {
    pub const fn address(self) -> u64 {
        self.base + self.offset
    }

    pub const fn mask(self) -> u8 {
        1u8 << self.bit
    }
}

pub const POWER_LED_GO2: PowerLedLayout = PowerLedLayout {
    region: *b"ERAM",
    base: 0xFEEC_2300,
    offset: 0x10,
    bit: 6,
    field: *b"LPBL",
    beta: false,
};

pub const POWER_LED_GOS: PowerLedLayout = PowerLedLayout {
    region: *b"ERAM",
    base: 0xFE0B_0300,
    offset: 0x10,
    bit: 6,
    field: *b"LPBL",
    beta: true,
};

pub const POWER_LED_GO1: PowerLedLayout = PowerLedLayout {
    region: *b"ECMM",
    base: 0xFE0B_0300,
    offset: 0x52,
    bit: 5,
    field: *b"LEDP",
    beta: true,
};

/// The power-button light's model gate (DMI only); each use still proves the live DSDT layout.
pub fn power_led_layout(
    family: &str,
    product: &str,
    board: &str,
    device: &Device,
) -> Option<PowerLedLayout> {
    if (family, product, board) == (EXPECTED_FAMILY, EXPECTED_PRODUCT, EXPECTED_BOARD)
        || (family, product) == ("Legion Go 8AHP2", "83N1")
    {
        return Some(POWER_LED_GO2);
    }
    if !device.model.is_empty() && device.model == product {
        return match device.model.as_str() {
            "83L3" | "83N6" => Some(POWER_LED_GOS),
            "83E1" => Some(POWER_LED_GO1),
            _ => None,
        };
    }
    None
}

pub fn aml_pkglen(data: &[u8], i: usize) -> Option<(usize, usize)> {
    let lead = *data.get(i)? as usize;
    let extra = lead >> 6;
    if extra == 0 {
        return Some((lead & 0x3F, 1));
    }
    let mut value = lead & 0x0F;
    for k in 0..extra {
        let byte = *data.get(i + 1 + k)? as usize;
        value |= byte << (4 + 8 * k);
    }
    Some((value, 1 + extra))
}

pub fn aml_integer(data: &[u8], i: usize) -> Option<(u64, usize)> {
    let op = *data.get(i)?;
    match op {
        0x00 | 0x01 => Some((op as u64, 1)),
        0x0A => Some((*data.get(i + 1)? as u64, 2)),
        0x0B => {
            let b: [u8; 2] = data.get(i + 1..i + 3)?.try_into().ok()?;
            Some((u16::from_le_bytes(b) as u64, 3))
        }
        0x0C => {
            let b: [u8; 4] = data.get(i + 1..i + 5)?.try_into().ok()?;
            Some((u32::from_le_bytes(b) as u64, 5))
        }
        0x0E => {
            let b: [u8; 8] = data.get(i + 1..i + 9)?.try_into().ok()?;
            Some((u64::from_le_bytes(b), 9))
        }
        _ => None,
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|pos| from + pos)
}

/// `(base, length)` of the unique `OperationRegion(region, SystemMemory, constant, constant)`.
pub fn aml_region(data: &[u8], region: &[u8; 4]) -> Option<(u64, u64)> {
    let mut opcode = [0u8; 6];
    opcode[0] = 0x5B;
    opcode[1] = 0x80;
    opcode[2..6].copy_from_slice(region);
    let start = find_bytes(data, &opcode, 0)?;
    if find_bytes(data, &opcode, start + 1).is_some() {
        return None;
    }
    let i = start + 6;
    if *data.get(i)? != 0x00 {
        return None;
    }
    let (base, size) = aml_integer(data, i + 1)?;
    let (length, _) = aml_integer(data, i + 1 + size)?;
    Some((base, length))
}

/// `(name, bit_offset, bit_width)` of every named field across every `Field(region)`; `None` when
/// an unknown AML element makes offsets uncertain or a `Field` names `region` through a path.
pub fn aml_fields(data: &[u8], region: &[u8; 4]) -> Option<Vec<([u8; 4], usize, usize)>> {
    let mut found = Vec::new();
    let mut start = find_bytes(data, &[0x5B, 0x81], 0);
    while let Some(pos) = start {
        let Some((package, count)) = aml_pkglen(data, pos + 2) else {
            break;
        };
        let name = pos + 2 + count;
        let first = *data.get(name)?;
        if matches!(first, b'\\' | b'^' | b'.' | b'/') {
            let mut p = name;
            while matches!(data.get(p), Some(b'\\' | b'^')) {
                p += 1;
            }
            let (segments, p) = match *data.get(p)? {
                0x2E => (2usize, p + 1),
                0x2F => (*data.get(p + 1)? as usize, p + 2),
                0x00 => (0usize, p),
                _ => (1usize, p),
            };
            if segments > 0 {
                let tail_start = p + 4 * segments - 4;
                let tail_end = p + 4 * segments;
                if data.get(tail_start..tail_end) == Some(region.as_slice()) {
                    return None;
                }
            }
        } else if data.get(name..name + 4) == Some(region.as_slice()) {
            let end = pos + 2 + package;
            if end > data.len() {
                return None;
            }
            let mut p = name + 5;
            let mut bit = 0usize;
            while p < end {
                let op = *data.get(p)?;
                if op == 0x00 {
                    let (width, cnt) = aml_pkglen(data, p + 1)?;
                    bit += width;
                    p += 1 + cnt;
                } else if op == 0x01 {
                    p += 3;
                } else if op == 0x03 {
                    p += 4;
                } else if (0x41..=0x5A).contains(&op) || op == 0x5F {
                    let fname: [u8; 4] = data.get(p..p + 4)?.try_into().ok()?;
                    let (width, cnt) = aml_pkglen(data, p + 4)?;
                    found.push((fname, bit, width));
                    bit += width;
                    p += 4 + cnt;
                } else {
                    return None;
                }
            }
            if p != end {
                return None;
            }
        }
        start = find_bytes(data, &[0x5B, 0x81], pos + 2);
    }
    Some(found)
}

/// Verify that `data` is a DSDT defining `layout` at the exact expected region, base, offset and bit.
pub fn power_led_layout_ok(data: &[u8], layout: PowerLedLayout) -> bool {
    if data.len() < 8 || &data[..4] != b"DSDT" {
        return false;
    }
    let declared_len = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    if declared_len != data.len() {
        return false;
    }
    let Some((base, length)) = aml_region(data, &layout.region) else {
        return false;
    };
    if base != layout.base || length <= layout.offset {
        return false;
    }
    let Some(fields) = aml_fields(data, &layout.region) else {
        return false;
    };
    let matches: Vec<(usize, usize)> = fields
        .into_iter()
        .filter(|(name, _, _)| *name == layout.field)
        .map(|(_, bit, width)| (bit, width))
        .collect();
    matches == [(layout.offset as usize * 8 + layout.bit as usize, 1)]
}

/// Read `/sys/firmware/acpi/tables/DSDT` under `root`, never through a final symlink, capped past `DSDT_LIMIT`.
pub fn read_dsdt(root: &Root) -> Result<Vec<u8>, Error> {
    let path = root.path("sys/firmware/acpi/tables/DSDT");
    read_dsdt_path(&path, DSDT_LIMIT)
}

pub fn read_dsdt_path(path: &Path, limit: usize) -> Result<Vec<u8>, Error> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(
            nix::fcntl::OFlag::O_NOFOLLOW.bits() | nix::fcntl::OFlag::O_CLOEXEC.bits(),
        );
    }
    let file = opts.open(path)?;
    let mut data = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut data)?;
    Ok(data)
}
