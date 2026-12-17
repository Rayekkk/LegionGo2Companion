// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The firmware images: which ones are accepted, and the file fwupd gets. Plain functions on bytes.
//!
//! An image counts only when Lenovo's pinned key signed it (RSA-3072, PSS, SHA-256, 32 bytes of salt), its signed footer
//! names the component, and its directory and checksums hold.

use dk::Error;
use dk::fs::sha256;

/// The class of a refusal written here; its text is for the user.
pub const FIRMWARE_ERROR: &str = "FirmwareError";

const SIGNATURE: usize = 384;
const DIRECTORY: usize = 192;
/// A directory, a footer and a signature.
pub const MIN_IMAGE: usize = SIGNATURE + DIRECTORY + 4;
/// More is never downloaded.
pub const MAX_IMAGE: usize = 1024 * 1024;
/// Lenovo's key as SubjectPublicKeyInfo: 24 bytes that say "RSA", then the PKCS#1 key.
const KEY: &[u8] = include_bytes!("lenovo-key.der");
const KEY_SHA256: &str = "93c6b74837c9d082c6914598baa877b0b4461f636a9be13661473d97571d520e";
const KEY_HEADER: usize = 24;

/// A refusal for the user.
pub fn refuse(text: impl Into<String>) -> Error {
    Error::new(FIRMWARE_ERROR, text).into_refusal()
}

/// What has firmware of its own, in the order it is shown and written: the pads are written through the receiver, so
/// that one restarts last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// The left pad.
    Left,
    /// The right pad.
    Right,
    /// The receiver in the console.
    Receiver,
}

/// Something for each [`Part`], in the order of [`Part::ALL`].
pub type Each<T> = [T; 3];

impl Part {
    /// All of them.
    pub const ALL: Each<Part> = [Part::Left, Part::Right, Part::Receiver];
    /// Their order in fwupd's container.
    pub const CONTAINER: Each<Part> = [Part::Receiver, Part::Left, Part::Right];

    /// Its name for the panel and the Desktop app.
    pub fn id(self) -> &'static str {
        match self {
            Part::Left => "left",
            Part::Right => "right",
            Part::Receiver => "receiver",
        }
    }

    /// Its name for the user.
    pub fn label(self) -> &'static str {
        match self {
            Part::Left => "Left controller",
            Part::Right => "Right controller",
            Part::Receiver => "Receiver",
        }
    }

    /// The signed bytes that say what an image is for.
    fn footer(self) -> [u8; 4] {
        match self {
            Part::Left => [5, 7, 0, 0],
            Part::Right => [6, 8, 0, 0],
            Part::Receiver => [1, 2, 0, 0],
        }
    }
}

/// A release of one component.
#[derive(Clone, Copy, Debug)]
pub struct Release {
    /// `260310A`: the date and a revision.
    pub version: &'static str,
    /// Its image's digest.
    pub sha256: &'static str,
}

/// Known releases, for each [`Part`]. Newer ones need no plugin update: the signature decides. An image carries no
/// version that can be verified, so these are the ones whose wrong label in the catalog is noticed.
pub const RELEASES: Each<Release> = [
    Release {
        version: "260310A",
        sha256: "0822e989fc9df6cb4e3ec38d5a6b468403998f56dd37abbcecbe3d9c0e12879b",
    },
    Release {
        version: "260310A",
        sha256: "664721020f1e6a7b38797c3877cbf457043f01c858d196481aeb34bf0afa0a1e",
    },
    Release {
        version: "260422A",
        sha256: "e26d0f9f64b8f8685260fa548f34f682e82f5f1ce20ae5686ee43939e3895e07",
    },
];

/// Whose images are accepted. Tests have a key and releases of their own.
#[derive(Clone)]
pub struct Trust {
    /// As SubjectPublicKeyInfo.
    pub key: Vec<u8>,
    /// Its digest.
    pub key_sha256: String,
    /// The known releases.
    pub releases: Each<Release>,
}

impl Trust {
    /// Lenovo's.
    pub fn lenovo() -> Self {
        Self {
            key: KEY.into(),
            key_sha256: KEY_SHA256.into(),
            releases: RELEASES,
        }
    }

    fn verify(&self, image: &[u8]) -> Result<(), Error> {
        let key = match sha256(&self.key) == self.key_sha256 {
            true => self.key.get(KEY_HEADER..).unwrap_or_default(),
            false => return Err(refuse("The trusted firmware key is invalid.")),
        };
        if !dk::net::cpu_supported() {
            // graviola ends the whole program there
            return Err(refuse("Signature verification could not complete."));
        }
        let key = graviola::signing::rsa::VerifyingKey::from_pkcs1_der(key)
            .map_err(|_| refuse("The trusted firmware key is invalid."))?;
        let (payload, signature) = image.split_at(image.len().saturating_sub(SIGNATURE));
        key.verify_pss_sha256(signature, payload)
            .map_err(|_| refuse("The Lenovo firmware signature is not valid."))
    }
}

/// An image that passed [`validate`]; nothing else makes one.
pub struct Image {
    part: Part,
    version: String,
    sha256: String,
    bytes: Vec<u8>,
}

impl Image {
    /// Its version.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Its digest.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

/// `260310A` as fwupd counts it, `0x0260310A`; anything that is not a date and a hex digit is refused.
pub fn version_number(version: &str) -> Result<u32, Error> {
    let bytes = version.as_bytes();
    if bytes.len() != 7
        || !bytes[..6].iter().all(u8::is_ascii_digit)
        || !bytes[6].is_ascii_hexdigit()
    {
        return Err(refuse("The installed controller version is not confirmed."));
    }
    let two = |at: usize| i64::from(bytes[at] - b'0') * 10 + i64::from(bytes[at + 1] - b'0');
    if !is_date(2000 + two(0), two(2), two(4)) {
        return Err(refuse("The controller version contains an invalid date."));
    }
    u32::from_str_radix(version, 16)
        .map_err(|_| refuse("The installed controller version is not confirmed."))
}

/// Whether the calendar has this day.
pub fn is_date(year: i64, month: i64, day: i64) -> bool {
    (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && dk::time::civil(dk::time::days(year, month, day)) == (year, month, day)
}

/// The bytes as an image of `part`, offered as `version`, or why not.
pub fn validate(trust: &Trust, part: Part, version: &str, bytes: Vec<u8>) -> Result<Image, Error> {
    version_number(version)?;
    if !(MIN_IMAGE..=MAX_IMAGE).contains(&bytes.len()) {
        return Err(refuse(
            "Firmware size is invalid or changed after validation.",
        ));
    }
    let digest = sha256(&bytes);
    let mislabelled = |r: &Release| r.sha256 == digest && r.version != version;
    if trust.releases.iter().any(mislabelled) {
        return Err(refuse(
            "Lenovo's catalog gives a known controller image a different version. Nothing was installed. Try again \
             later.",
        ));
    }
    let footer = bytes.len() - SIGNATURE - 4..bytes.len() - SIGNATURE;
    if bytes[footer] != part.footer() {
        return Err(refuse("Firmware belongs to a different component."));
    }
    trust.verify(&bytes)?;
    check_structure(&bytes[..bytes.len() - SIGNATURE])?;
    Ok(Image {
        part,
        version: version.to_owned(),
        sha256: digest,
        bytes,
    })
}

/// The images are lightly scrambled, each 32 bytes with a key made of their offset; the same again undoes it.
pub fn descramble(body: &[u8]) -> Vec<u8> {
    let mut out = body.to_vec();
    for (block, bytes) in out.chunks_mut(32).enumerate() {
        let mut state = 0xa80f ^ ((block as u32 * 8) as u16);
        for byte in bytes {
            *byte ^= state as u8;
            state = (state << 1) ^ if state & 0x8000 != 0 { 0x1021 } else { 0 };
        }
    }
    out
}

/// CRC-16/XMODEM, Python's `binascii.crc_hqx(data, 0)`.
pub fn crc(data: &[u8]) -> u16 {
    data.iter().fold(0u16, |crc, byte| {
        (0..8).fold(crc ^ (u16::from(*byte) << 8), |crc, _| {
            (crc << 1) ^ if crc & 0x8000 != 0 { 0x1021 } else { 0 }
        })
    })
}

/// The directory (six entries) and the two payloads it describes, of an image without its signature.
pub fn check_structure(body: &[u8]) -> Result<(), Error> {
    const NAMES: [&[u8]; 6] = [
        b"app_area_head",
        b"app.bin",
        b"cfg_tool.bin",
        b"VM",
        b"PRCT",
        b"BTIF",
    ];
    let body = descramble(body);
    let mut entries = vec![];
    for entry in body[..DIRECTORY].chunks(32) {
        let half = |at: usize| u16::from_le_bytes([entry[at], entry[at + 1]]);
        let word = |at: usize| half(at) as usize | (half(at + 2) as usize) << 16;
        if crc(&entry[2..]) != half(0) {
            return Err(refuse("Firmware directory checksum failed."));
        }
        let name = &entry[16..];
        let end = name.iter().rposition(|b| *b != 0xff).map_or(0, |i| i + 1);
        let name = name[..end].split(|b| *b == 0).next().unwrap_or_default();
        entries.push((name, word(4), word(8), half(2)));
    }
    if !entries.iter().map(|e| e.0).eq(NAMES) {
        return Err(refuse("Unsupported firmware directory layout."));
    }
    // the other entries describe regions of the flash, not payloads of the file
    let mut previous = DIRECTORY;
    for (_, address, size, checksum) in &entries[1..3] {
        let end = address + size;
        if *size == 0 || *address < previous || end > body.len() - 4 {
            return Err(refuse("Firmware payload bounds failed."));
        }
        if crc(&body[*address..end]) != *checksum {
            return Err(refuse("Firmware payload checksum failed."));
        }
        previous = end;
    }
    Ok(())
}

/// What fwupd's legion-hid plugin reads: the size and version of the receiver's, the left and the right image, then
/// the signed images as they are. It needs all three and writes the one whose footer names the device.
pub fn container(images: &Each<Image>) -> Result<Vec<u8>, Error> {
    if Part::ALL.iter().any(|p| images[*p as usize].part != *p) {
        return Err(refuse("All three verified controller images are required."));
    }
    let images = Part::CONTAINER.map(|part| &images[part as usize]);
    let mut out = vec![];
    for image in images {
        out.extend((image.bytes.len() as u32).to_le_bytes());
        out.extend(version_number(&image.version)?.to_le_bytes());
    }
    for image in images {
        out.extend(&image.bytes);
    }
    Ok(out)
}
