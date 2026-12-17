// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The EC's memory and the DSDT in the device report. The EC is never sent a command: its memory window is read
//! through a read-only mapping of `/dev/mem`, only where the live DSDT declares it and never beside the Fan module.

use std::collections::{BTreeSet, HashSet};
use std::io::Write;

use dk::Error;

use super::collect::{Context, Lines, reason};
use crate::rgb::aml::{aml_fields, aml_region};

/// The EC's RAM window as the family's DSDTs name it: ERAM (Go 2, Go S) or ECMM (Go 1).
const WINDOWS: [&[u8; 4]; 2] = [b"ERAM", b"ECMM"];
/// The Go 1's fan table and the EC's mailbox: read only inside that window's page. Other regions of the EC (GPIO,
/// CMOS, eSPI registers) are never read.
const EXTRA: [&[u8; 4]; 2] = [b"EFAN", b"SMA2"];
/// The AMD FCH's MMIO block, where the windows are (Go 2 0xFEEC2300, Go 1 and Go S 0xFE0B0300). A DSDT that places one
/// anywhere else (RAM, a PCI BAR) is not read.
const MMIO: std::ops::Range<u64> = 0xFE00_0000..0xFF00_0000;
const PAGE: u64 = 4096;
const TELEMETRY: [&str; 6] = [
    "ec_version",
    "rpm",
    "effective",
    "override",
    "ec_temperature",
    "power_mode",
];

/// Name, base and length of a region of the EC's memory.
pub(super) type Region = ([u8; 4], u64, u64);

/// What this DSDT declares of the EC's memory: its one RAM window and the [`EXTRA`] regions in the same page.
pub(super) fn ec_regions(data: &[u8]) -> Vec<Region> {
    let region = |name: &&[u8; 4]| aml_region(data, name).map(|(base, len)| (**name, base, len));
    let mut regions: Vec<Region> = WINDOWS.iter().filter_map(region).collect();
    let [(_, window, _)] = regions[..] else {
        return vec![];
    };
    let extra = EXTRA.iter().filter_map(region);
    regions.extend(extra.filter(|(_, base, _)| base / PAGE == window / PAGE));
    regions
}

/// Whether a field could hold something private: named like a serial number (BTSN, SNUM, SER*) or a unique id, or
/// wider than 32 bits (SMBus and battery buffers that can hold a serial or a name).
fn private(name: &[u8; 4], width: usize) -> bool {
    let has = |part: &[u8]| name.windows(part.len()).any(|w| w == part);
    width > 32 || has(b"SN") || has(b"SER") || has(b"UID")
}

/// A region's bytes, those of private fields blanked. `read` is called once, and only when every field is understood.
pub(super) fn ec_dump(
    data: &[u8],
    (name, base, length): Region,
    read: impl FnOnce(u64, usize) -> Result<Vec<u8>, Error>,
) -> Lines {
    let label = String::from_utf8_lossy(&name).into_owned();
    let Some(fields) = aml_fields(data, &name) else {
        return Ok(vec![format!(
            "{label}: skipped: its DSDT field map is not understood, so private fields cannot be blanked"
        )]);
    };
    let (mut hidden, mut blanked) = (HashSet::new(), BTreeSet::new());
    for (field, bit, width) in fields {
        if private(&field, width) {
            hidden.extend(bit / 8..(bit + width).div_ceil(8).min(length as usize));
            blanked.insert(String::from_utf8_lossy(&field).into_owned());
        }
    }
    let raw = read(base, length as usize)?;
    let blanked = match blanked.is_empty() {
        true => "none".to_owned(),
        false => Vec::from_iter(blanked).join(" "),
    };
    let mut lines = vec![format!(
        "{label} base=0x{base:X} length=0x{length:X}; blanked (--): {blanked}"
    )];
    for (row, bytes) in raw.chunks(16).enumerate() {
        let byte = |(i, byte): (usize, &u8)| match hidden.contains(&(row * 16 + i)) {
            true => "--".to_owned(),
            false => format!("{byte:02X}"),
        };
        let bytes: Vec<String> = bytes.iter().enumerate().map(byte).collect();
        lines.push(format!("  {label}+{:02X}: {}", row * 16, bytes.join(" ")));
    }
    Ok(lines)
}

/// The section "EC memory (read-only)".
pub(super) fn memory(context: &Context) -> Lines {
    let facts = &context.facts;
    if facts.device["console"].is_null() {
        return Ok(vec!["skipped: not a Legion Go console".into()]);
    }
    if facts.fan_is_on() {
        // the Fan module alone uses the EC: only what it read itself
        let telemetry = facts.fan.as_ref().ok().map(|fan| &fan["telemetry"]);
        let reading = |key: &&str| {
            let value = telemetry?.get(*key)?;
            Some(format!("{key}={}", dk::py::str_of(value)))
        };
        let readings: Vec<String> = TELEMETRY.iter().filter_map(reading).collect();
        let readings = match readings.is_empty() {
            true => "none (no Fan Control session)".into(),
            false => readings.join(" "),
        };
        return Ok(vec![
            "skipped: the Fan module is on, so the report reads no EC memory beside it".into(),
            format!("Fan Control's last EC readings: {readings}"),
        ]);
    }
    let data = context.dsdt()?;
    let regions = ec_regions(data);
    if regions.is_empty() {
        return Ok(vec![
            "skipped: the DSDT declares no EC memory window (ERAM or ECMM)".into(),
        ]);
    }
    let mut lines = vec![];
    for region in regions {
        let (name, base, length) = region;
        let name = String::from_utf8_lossy(&name);
        if !(1..=256).contains(&length) || base % PAGE + length > PAGE {
            lines.push(format!("{name}: skipped: unexpected size 0x{length:X}"));
        } else if !MMIO.contains(&base) {
            lines.push(format!(
                "{name}: skipped: unexpected address 0x{base:X}, outside the EC's MMIO block"
            ));
        } else {
            match ec_dump(data, region, |base, length| context.memory(base, length)) {
                Ok(dump) => lines.extend(dump),
                Err(e) => lines.push(format!("{name}: unavailable: {}", reason(&e))),
            }
        }
    }
    lines.push(
        "Not read: EC registers outside these DSDT regions (such as the Go 2 fan registers); reading them needs EC \
         port transactions."
            .into(),
    );
    Ok(lines)
}

pub(super) const DSDT_BEGIN: &str = "-----BEGIN DSDT (zlib, base64)-----";
pub(super) const DSDT_END: &str = "-----END DSDT-----";

/// The live DSDT, compressed and in base64. It is added after the privacy filter, which could break the base64 (random
/// text can contain "ssid" or the user's name) and has nothing to remove: the DSDT is the BIOS's ACPI code, the same on
/// every console with that BIOS apart from addresses patched in at boot. Serial numbers are in SMBIOS, MAC addresses
/// and user names in the system, none of them in this table.
pub(super) fn dsdt(context: &Context) -> Lines {
    let data = context.dsdt()?;
    let mut zlib = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::best());
    zlib.write_all(data)?;
    let mut lines = vec![
        format!(
            "size: {} bytes, sha256: {}",
            data.len(),
            dk::fs::sha256(data)
        ),
        "Restore it as DSDT.aml (then: iasl -d DSDT.aml):".into(),
        format!(
            "python3 -c \"import sys,base64,zlib;t=open(sys.argv[1]).read();t=t.split('{DSDT_BEGIN}')[-1]\
             .split('{DSDT_END}')[0];open('DSDT.aml','wb').write(zlib.decompress(base64.b64decode(t)))\" <report file>"
        ),
        DSDT_BEGIN.into(),
    ];
    lines.extend(zlib.finish()?.chunks(57).map(base64)); // 76 characters
    lines.push(DSDT_END.into());
    Ok(lines)
}

fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or_default());
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            let digit = DIGITS[(bits >> (18 - 6 * i)) as usize & 63];
            out.push(if i <= chunk.len() { digit as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_is_the_standard_one() {
        for (data, text) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(super::base64(data.as_bytes()), text);
        }
        assert_eq!(super::base64(&[0xFB, 0xFF, 0xFE]), "+//+");
    }
}
