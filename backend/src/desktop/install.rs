// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Desktop app artifact installation, session publication and safe uninstall.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dk::Error;
use serde_json::{Value, json};

use crate::diag::{Diag, Key};

pub(crate) const MARKER: &str = "LegionGo2Companion managed Desktop";
pub(crate) const APP_ID: &str = "legiongo2companion";
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
fn chown_if_root(path: &Path, uid: u32, gid: u32) -> Result<(), Error> {
    if nix::unistd::geteuid().is_root() {
        nix::unistd::chown(
            path,
            Some(nix::unistd::Uid::from_raw(uid)),
            Some(nix::unistd::Gid::from_raw(gid)),
        )
        .map_err(|e| Error::os(Some(e as i32), &format!("chown failed: {e}")))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn chown_if_root(_path: &Path, _uid: u32, _gid: u32) -> Result<(), Error> {
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct DesktopInstall {
    pub plugin_dir: PathBuf,
    pub home: PathBuf,
    pub uid: u32,
    pub gid: u32,
}

impl DesktopInstall {
    pub(crate) fn new(
        plugin_dir: PathBuf,
        home: PathBuf,
        uid: u32,
        gid: u32,
    ) -> Result<Self, Error> {
        let home_str = home.to_string_lossy();
        if home_str.bytes().any(|b| b < 32) {
            return Err(Error::refusal("Invalid Desktop home directory."));
        }
        Ok(Self {
            plugin_dir,
            home,
            uid,
            gid,
        })
    }

    fn private_dir(&self) -> PathBuf {
        self.home.join(".local/share").join(APP_ID)
    }

    fn is_ours(path: &Path) -> Result<Option<bool>, Error> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::from(e)),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(Error::refusal("Unexpected Desktop artifact."));
        }
        let data = fs::read(path)?;
        let prefix = &data[..data.len().min(4096)];
        Ok(Some(
            prefix.windows(MARKER.len()).any(|w| w == MARKER.as_bytes()),
        ))
    }

    fn ensure_dir(&self, dir: &Path, dir_mode: u32) -> Result<(), Error> {
        let rel = dir
            .strip_prefix(&self.home)
            .map_err(|_| Error::refusal("Unsafe Desktop installation directory."))?;
        let mut cur = self.home.clone();
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            return Err(Error::refusal("Unsafe Desktop installation directory."));
        }
        let parts: Vec<_> = rel.components().collect();
        for (idx, comp) in parts.iter().enumerate() {
            cur.push(comp);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(Error::refusal("Unsafe Desktop installation directory."));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&cur)?;
                    let mode = if idx + 1 == parts.len() {
                        dir_mode
                    } else {
                        0o755
                    };
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&cur, fs::Permissions::from_mode(mode));
                    }
                    #[cfg(not(unix))]
                    let _ = mode;
                    chown_if_root(&cur, self.uid, self.gid)?;
                }
                Err(e) => return Err(Error::from(e)),
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if dir_mode == 0o700 {
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(dir_mode));
                chown_if_root(dir, self.uid, self.gid)?;
            }
        }
        Ok(())
    }

    fn write_managed(
        &self,
        dir: &Path,
        filename: &str,
        content: &[u8],
        mode: u32,
        dir_mode: u32,
    ) -> Result<(), Error> {
        self.ensure_dir(dir, dir_mode)?;
        let target = dir.join(filename);
        if filename != APP_ID && Self::is_ours(&target)? == Some(false) {
            return Err(Error::refusal(
                "An unrecognized file occupies the Desktop app path.",
            ));
        }
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{filename}.{}.{seq}.tmp", std::process::id()));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode)
                .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
        }
        let mut file = opts.open(&tmp)?;
        if let Err(e) = file.write_all(content).and_then(|()| file.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(Error::from(e));
        }
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
        }
        #[cfg(not(unix))]
        let _ = mode;
        if let Err(e) = chown_if_root(&tmp, self.uid, self.gid) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(Error::from(e));
        }
        Ok(())
    }

    /// Install/refresh the Desktop app artifacts and session.json.
    ///
    /// DESK 1: `session.json` and the application launcher are written first; `.config/autostart`
    /// is written last as best-effort so an autostart failure never disables the Desktop app.
    pub(crate) fn install(
        &self,
        origin: &str,
        token: &str,
        diag: Option<&Diag>,
    ) -> Result<(), Error> {
        let bundle = self.plugin_dir.join("dist/desktop");
        let manifest_path = bundle.join("native-manifest.json");
        let manifest_text = fs::read_to_string(&manifest_path)?;
        let manifest: Value =
            serde_json::from_str(&manifest_text).map_err(|e| Error::refusal(e.to_string()))?;
        if manifest.get("platform").and_then(Value::as_str) != Some("linux-x86_64")
            || manifest.get("executable").and_then(Value::as_str) != Some(APP_ID)
        {
            return Err(Error::refusal("Unsupported native Desktop payload."));
        }
        let expected = manifest
            .pointer(&format!("/files/{APP_ID}/sha256"))
            .and_then(Value::as_str)
            .ok_or_else(|| Error::refusal("Unsupported native Desktop payload."))?;
        let exe_path = bundle.join(APP_ID);
        let data = fs::read(&exe_path)?;
        if data.len() < 6 || &data[..6] != b"\x7fELF\x02\x01" || dk::fs::sha256(&data) != expected {
            return Err(Error::refusal("Native Desktop payload checksum mismatch."));
        }

        let private = self.private_dir();
        let published = private.join(APP_ID);
        let already_same = fs::read(&published)
            .ok()
            .is_some_and(|cur| dk::fs::sha256(&cur) == expected);
        if !already_same {
            self.write_managed(&private, APP_ID, &data, 0o700, 0o700)?;
        }

        let runtime = json!({
            "managed_by": MARKER,
            "bundle": private.to_string_lossy(),
            "plugin": self.plugin_dir.to_string_lossy(),
            "executable_sha256": expected,
        });
        self.write_managed(
            &private,
            "runtime.json",
            runtime.to_string().as_bytes(),
            0o600,
            0o700,
        )?;

        let icon_src = self.plugin_dir.join("desktop/icon.svg");
        if let Ok(icon_bytes) = fs::read(&icon_src) {
            let mut icon = format!("<!-- {MARKER} -->\n").into_bytes();
            icon.extend_from_slice(&icon_bytes);
            self.write_managed(&private, "icon.svg", &icon, 0o600, 0o700)?;
        }

        let exe_cmd = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                self.plugin_dir
                    .join("bin/backend")
                    .to_string_lossy()
                    .into_owned()
            });
        let quoted = quote_desktop_exec(&exe_cmd);
        let icon_path = private.join("icon.svg").to_string_lossy().into_owned();
        let app_entry = format!(
            "# {MARKER} v1\n[Desktop Entry]\nType=Application\nName=Legion Go Companion\n\
             Comment=Desktop controls for the running Decky Companion backend\n\
             Exec=\"{quoted}\" desktop-launch\n\
             Icon={icon_path}\nTerminal=false\nCategories=Game;Settings;\nStartupNotify=true\n"
        );
        self.write_managed(
            &self.home.join(".local/share/applications"),
            &format!("{APP_ID}.desktop"),
            app_entry.as_bytes(),
            0o644,
            0o755,
        )?;

        // Always publish session.json before attempting optional autostart registration (DESK 1).
        let session = json!({
            "managed_by": MARKER,
            "origin": origin,
            "token": token,
        });
        self.write_managed(
            &private,
            "session.json",
            session.to_string().as_bytes(),
            0o600,
            0o700,
        )?;

        let autostart = format!(
            "# {MARKER} v1\n[Desktop Entry]\nType=Application\nName=Legion Go Companion\n\
             Exec=\"{quoted}\" desktop-launch --tray\n\
             Icon={icon_path}\nTerminal=false\nOnlyShowIn=KDE;\nNoDisplay=true\n"
        );
        if let Err(exc) = self.write_managed(
            &self.home.join(".config/autostart"),
            &format!("{APP_ID}.desktop"),
            autostart.as_bytes(),
            0o644,
            0o755,
        ) && let Some(d) = diag
        {
            d.event("desktop", "autostart_install_failed")
                .warning()
                .error(&exc)
                .with(Key::Outcome, "skipped")
                .log();
        }
        Ok(())
    }

    /// Remove session on close; on uninstall (which Decky also runs before every update),
    /// keep the private executable and runtime.json intact so an open Desktop app does not
    /// close and lose unsaved drafts during an update (DESK 2).
    pub(crate) fn remove(&self, uninstall: bool) {
        let private = self.private_dir();
        let mut targets: Vec<PathBuf> = vec![private.join("session.json")];
        if uninstall {
            targets.push(
                self.home
                    .join(".local/share/applications")
                    .join(format!("{APP_ID}.desktop")),
            );
            targets.push(
                self.home
                    .join(".config/autostart")
                    .join(format!("{APP_ID}.desktop")),
            );
        }
        for path in targets {
            if let Ok(Some(true)) = Self::is_ours(&path) {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn quote_desktop_exec(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '`' => out.push_str("\\`"),
            '$' => out.push_str("\\$"),
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out
}
