// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Where the system's files are, and reading small ones.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dk::Error;

/// The folder every path of `/sys`, `/dev`, `/proc`, `/run`, `/etc` and `/var` starts from: `/`, or a test's folder.
#[derive(Clone)]
pub struct Root(Arc<Path>);

impl Root {
    /// The system's.
    pub fn system() -> Self {
        Self(Path::new("/").into())
    }

    /// A folder that stands in for `/`.
    #[cfg(test)]
    pub fn at(folder: &Path) -> Self {
        Self(folder.into())
    }

    /// `root.path("sys/class/dmi/id")`; a leading slash is allowed.
    pub fn path(&self, path: &str) -> PathBuf {
        self.0.join(path.trim_start_matches('/'))
    }

    /// [`read_text`] of a sysfs attribute (512 bytes at most).
    pub fn text(&self, path: &str) -> Result<String, Error> {
        read_text(&self.path(path), 512)
    }
}

/// A small ASCII attribute without the space around it. Never through a link in its last part, only of a regular
/// file, and an error when it is longer than `limit`.
pub fn read_text(path: &Path, limit: u64) -> Result<String, Error> {
    use std::io::Read;
    let subject = || format!("sysfs attribute {}", path.display());
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::os(
            None,
            &format!("{} changed during access.", subject()),
        ));
    }
    let mut data = vec![];
    file.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(Error::os(
            None,
            &format!("{} returned an oversized value.", subject()),
        ));
    }
    match String::from_utf8(data) {
        Ok(text) if text.is_ascii() => Ok(text.trim().to_owned()),
        _ => Err(Error::new(
            "UnicodeDecodeError",
            format!("{} is not ASCII.", subject()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testing::Scratch;

    #[test]
    fn an_attribute_is_read_up_to_its_limit_and_never_cut() {
        let root = Scratch::new();
        root.write("attribute", "abc\n");
        let read = |limit| read_text(&root.0.join("attribute"), limit);
        assert_eq!(read(5).unwrap(), "abc");
        assert_eq!(read(4).unwrap(), "abc");
        for limit in [3, 1] {
            let error = read(limit).unwrap_err();
            assert!(error.message().contains("oversized"), "{limit}: {error}");
        }
        root.write("attribute", "83N0\u{e9}\n");
        assert_eq!(read(512).unwrap_err().name(), "UnicodeDecodeError");
    }
}
