// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! A module's saved settings: one private JSON object per file, with the copy of the last good one.
//!
//! - [`Store::set`] changes memory only; [`Store::commit`] writes everything. A commit that fails puts the last saved
//!   state back, so a change the hardware refused can never reach the disk with the next one.
//! - A damaged file is replaced by its good copy (its bytes stay as `.corrupt-<time>`). Without a good copy the
//!   settings are lost, which is not a first install: [`Store::lost`] says so until a commit.
//! - Opening never fails. A store that cannot be read (a failing disk) refuses every use with a text for the user and
//!   is read again at each, so only its own module is affected. A good copy that cannot be put back (a full disk)
//!   is used from memory.
//! - A link in the place of the file or its folder closes the store for good: root never follows the desktop user's.
//!
//! Reads are from memory. `open`, `commit` and `replace` write: call them in [`super::Op::blocking`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use dk::fs::{Content, Format, Json, LAST_GOOD, Status, WriteOptions};
use dk::json::require_object;
use dk::{Error, Map, Value};

use crate::diag::{Diag, Key, shown};

/// The largest settings file.
pub const MAX_BYTES: usize = 1024 * 1024;
/// The class of a refused path.
pub const UNSAFE: &str = "UnsafeSettingsPath";
/// The class of a file that is not a JSON object.
pub const CORRUPT: &str = "CorruptSettings";
/// The class of settings that cannot be read right now.
const UNREADABLE: &str = "SettingsUnavailable";
/// The copy 2.4.0 and older kept: it becomes the good copy once.
const LEGACY_COPY: &str = ".bak";

type Object = Map<String, Value>;

/// One settings file. Clones share it.
#[derive(Clone)]
pub struct Store(Arc<Mutex<Inner>>);

struct Inner {
    diag: Diag,
    name: String,
    path: PathBuf,
    values: Object,
    saved: Object,
    state: State,
    /// Why every saved copy is lost; empty for new or recovered settings.
    lost: String,
}

enum State {
    Open,
    /// Not read yet, or the disk failed: the next use reads again.
    Unread,
    /// An unsafe path, for good.
    Blocked(String),
}

impl Store {
    /// `<folder>/<name>.json`, read now (blocking).
    pub fn open(diag: &Diag, folder: &Path, name: &str) -> Self {
        let leaf = leaf(&format!("{name}.json"));
        let mut inner = Inner {
            diag: diag.clone(),
            name: name.to_owned(),
            path: folder.join(format!("{name}.json")),
            values: Object::new(),
            saved: Object::new(),
            state: State::Unread,
            lost: String::new(),
        };
        match leaf.and_then(|_| plain_folder(folder)) {
            Err(error) if error.name() == UNSAFE || error.name() == "ValueError" => {
                inner.block(&error)
            }
            // a folder that cannot be made fails the read too, which reports it
            _ => drop(inner.ready()),
        }
        Self(Arc::new(Mutex::new(inner)))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The value under `key` as last set.
    pub fn get(&self, key: &str) -> Result<Option<Value>, Error> {
        let mut inner = self.lock();
        inner.ready()?;
        Ok(inner.values.get(key).cloned())
    }

    /// Everything, as last set.
    pub fn all(&self) -> Result<Object, Error> {
        let mut inner = self.lock();
        inner.ready()?;
        Ok(inner.values.clone())
    }

    /// Change a value in memory; [`Store::commit`] saves it.
    pub fn set(&self, key: &str, value: impl Into<Value>) -> Result<(), Error> {
        let mut inner = self.lock();
        inner.ready()?;
        inner.values.insert(key.to_owned(), value.into());
        Ok(())
    }

    /// Save every value (blocking). After an error the values are the last saved ones again.
    pub fn commit(&self) -> Result<(), Error> {
        let mut inner = self.lock();
        inner.ready()?;
        let values = inner.values.clone();
        inner.write(values)
    }

    /// Save `values` in place of everything (blocking). After an error nothing changed, also what was only set.
    pub fn replace(&self, values: Object) -> Result<(), Error> {
        let mut inner = self.lock();
        inner.ready()?;
        let unsaved = inner.values.clone();
        inner.write(values).inspect_err(|_| inner.values = unsaved)
    }

    /// Why all saved copies were lost, until the next commit; `None` for new or recovered settings.
    pub fn lost(&self) -> Option<String> {
        Some(self.lock().lost.clone()).filter(|lost| !lost.is_empty())
    }
}

fn options(validate: &dyn Fn(&Value) -> Result<(), String>) -> Json<'_> {
    Json {
        limit: MAX_BYTES,
        validate: Some(validate),
        no_links: Some(true),
        mode: Some(0o600),
        empty_is_missing: false, // this plugin alone writes its files: an empty one is damaged
        secret: false,
        format: Format {
            folder_mode: Some(0o755),
            ..Format::DK_FS
        },
    }
}

impl Inner {
    fn event(&self, action: &str) -> crate::diag::Event {
        self.diag
            .event("settings", action)
            .with(Key::Store, self.name.as_str())
            .repeat()
    }

    fn block(&mut self, error: &Error) {
        self.event("unsafe_storage").failure().error(error).log();
        self.state = State::Blocked(error.message().to_owned());
    }

    /// The values are in memory, or the error every use answers.
    fn ready(&mut self) -> Result<(), Error> {
        match &self.state {
            State::Open => return Ok(()),
            State::Blocked(why) => return Err(Error::new(UNSAFE, why.clone()).into_refusal()),
            State::Unread => {}
        }
        let error = match self.read() {
            Ok(()) => {
                self.state = State::Open;
                return Ok(());
            }
            Err(error) => error,
        };
        if error.name() == UNSAFE {
            self.block(&error);
            return Err(error);
        }
        self.event("storage_read_failed")
            .warning()
            .error(&error)
            .log();
        Err(Error::new(
            UNREADABLE,
            format!("Saved settings could not be read: {}.", shown(&error)),
        )
        .into_refusal())
    }

    fn read(&mut self) -> Result<(), Error> {
        let legacy = self.adopt_legacy_copy();
        if let Err(error) = &legacy
            && error.name() == UNSAFE
        {
            return Err(error.clone());
        }
        let loaded = match dk::fs::load_json(
            &self.path,
            Value::Object(Object::new()),
            &options(&require_object),
        ) {
            Ok(loaded) => loaded,
            Err(error) if error.name() == dk::fs::UNSAFE_PATH => return Err(refused(error)),
            Err(error) => return self.read_only(error),
        };
        match loaded.status {
            Status::Recovered => self
                .event("backup_restored")
                .warning()
                .detail(&loaded.detail)
                .log(),
            Status::Lost => {
                self.event("primary_corrupt")
                    .warning()
                    .detail(&loaded.detail)
                    .log();
                self.lost = format!("No usable settings copy remains ({}).", loaded.detail);
            }
            Status::Ok | Status::Missing => {}
        }
        self.accept(loaded.value);
        Ok(())
    }

    fn accept(&mut self, value: Value) {
        if let Value::Object(values) = value {
            self.saved = values.clone();
            self.values = values;
        }
    }

    /// What can be used without writing anything, after `error`: the file, or when it is surely damaged or gone its
    /// copy. An unreadable file may be fine, so its copy is not used for it.
    fn read_only(&mut self, error: Error) -> Result<(), Error> {
        match load_object(&self.path) {
            Ok(Some(values)) => {
                self.event("storage_read_failed")
                    .warning()
                    .error(&error)
                    .log();
                self.accept(Value::Object(values));
                return Ok(());
            }
            Err(e) if e.name() != CORRUPT => return Err(error),
            _ => {}
        }
        for suffix in [LAST_GOOD, LEGACY_COPY] {
            if let Ok(Some(values)) = load_object(&suffixed(&self.path, suffix)) {
                self.event("backup_restored").warning().error(&error).log();
                self.accept(Value::Object(values));
                return Ok(());
            }
        }
        Err(error)
    }

    /// `<file>.bak` of 2.4.0 and older becomes the good copy, so a file damaged right after the update still has one;
    /// after a downgrade and an update again a newer good `.bak` replaces it. A damaged one never does.
    fn adopt_legacy_copy(&self) -> Result<(), Error> {
        let legacy = suffixed(&self.path, LEGACY_COPY);
        let copy = suffixed(&self.path, LAST_GOOD);
        let info = match std::fs::symlink_metadata(&legacy) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            info => info?,
        };
        if !info.is_file() {
            let name = format!("{}.json{LEGACY_COPY}", self.name);
            return Err(Error::new(UNSAFE, format!("{name} is not a regular file")).into_refusal());
        }
        if let Ok(current) = std::fs::symlink_metadata(&copy)
            && (current.modified()? >= info.modified()? || load_object(&legacy).is_err())
        {
            return Ok(());
        }
        Ok(std::fs::rename(&legacy, &copy)?)
    }

    fn write(&mut self, values: Object) -> Result<(), Error> {
        let value = Value::Object(values);
        let refreshed = match dk::fs::write_json(&self.path, &value, &options(&require_object)) {
            Ok(refreshed) => refreshed,
            Err(error) => {
                self.values = self.saved.clone();
                self.event("primary_commit_failed")
                    .failure()
                    .error(&error)
                    .log();
                return Err(match error.name() == dk::fs::UNSAFE_PATH {
                    true => refused(error),
                    false => error,
                });
            }
        };
        self.accept(value);
        self.lost.clear();
        // the change is saved either way: a copy that could not be written is not a failed change
        let outcome = if refreshed { "confirmed" } else { "failed" };
        let state = if refreshed { "True" } else { "False" };
        let event = self
            .diag
            .transition("settings", "backup_refresh", state)
            .with(Key::Store, self.name.as_str())
            .with(Key::Outcome, outcome)
            .baseline();
        match refreshed {
            true => event.log(),
            false => event.warning().log(),
        }
        Ok(())
    }
}

fn refused(error: Error) -> Error {
    Error::new(UNSAFE, error.message()).into_refusal()
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn leaf(name: &str) -> Result<(), Error> {
    let plain = !name.is_empty()
        && name != ".json"
        && !name.starts_with("..")
        && !name.contains(['/', '\\', '\0']);
    match plain {
        true => Ok(()),
        false => Err(Error::new(
            "ValueError",
            "settings name must be one safe path component",
        )),
    }
}

/// A real folder, made when it is missing. Links above it are fine (`/home` may be one), itself it may not be one.
fn plain_folder(folder: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(folder)?;
    let info = std::fs::symlink_metadata(folder)?;
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    if info.is_symlink() {
        let text = format!("settings directory {name} is a symbolic link");
        return Err(Error::new(UNSAFE, text).into_refusal());
    }
    if !info.is_dir() {
        let text = format!("settings directory {name} is not a real directory");
        return Err(Error::new(UNSAFE, text).into_refusal());
    }
    Ok(())
}

/// A JSON object of a journal or of another program, never through a link and without writing anything; `None` when
/// there is no file (blocking).
pub fn load_object(path: &Path) -> Result<Option<Object>, Error> {
    let data = match dk::fs::read_bytes(path, MAX_BYTES, Some(true)) {
        Ok(data) => data,
        Err(e) if e.errno() == Some(2) => return Ok(None),
        Err(e) if e.name() == dk::fs::UNSAFE_PATH => return Err(refused(e)),
        Err(e) if e.name() == dk::json::DAMAGED => return Err(corrupt(&e)),
        Err(e) => return Err(e),
    };
    match dk::json::parse(&data, Some(&require_object)) {
        Ok(Value::Object(values)) => Ok(Some(values)),
        Ok(_) => Ok(None), // require_object lets only objects through
        Err(e) => Err(corrupt(&e)),
    }
}

fn corrupt(error: &Error) -> Error {
    let text = format!("invalid JSON settings: {}", error.message());
    Error::new(CORRUPT, text).into_refusal()
}

/// How [`write_file`] replaces a file.
#[derive(Clone, Copy, Debug, Default)]
pub struct Replace {
    /// A system file (`/etc/iwd/main.conf`): keep its mode and owner. Else it becomes private.
    pub keep_existing: bool,
    /// A recovery journal: a folder whose change cannot be confirmed on the disk is an error, not a warning.
    pub strict_sync: bool,
}

/// Replace a file at once, never through a link (blocking).
pub fn write_file(diag: &Diag, path: &Path, data: &[u8], how: Replace) -> Result<(), Error> {
    plain_folder(path.parent().unwrap_or(Path::new("")))?;
    let keep = how.keep_existing && std::fs::symlink_metadata(path).is_ok();
    let write = WriteOptions {
        mode: (!keep).then_some(0o600),
        no_links: Some(true),
        strict_sync: how.strict_sync,
        ..Default::default()
    };
    let confirmed =
        dk::fs::write_atomic(path, Content::Bytes(data), &write).map_err(|e| {
            match e.name() == dk::fs::UNSAFE_PATH {
                true => refused(e),
                false => e,
            }
        })?;
    if !confirmed {
        // the new content is in place and on the disk: an error would undo the hardware change it describes
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        diag.event("settings", "directory_durability_unconfirmed")
            .warning()
            .with(Key::Store, &*name)
            .repeat()
            .log();
    }
    Ok(())
}

/// [`write_file`] of a JSON object with an indent of 4, as the journals always had.
pub fn write_object(diag: &Diag, path: &Path, values: &Object, how: Replace) -> Result<(), Error> {
    let value = Value::Object(values.clone());
    let stored = dk::json::check_depth(&value);
    stored.map_err(|e| {
        Error::new(
            "ValueError",
            format!("settings cannot be stored: {}", shown(&e)),
        )
    })?;
    let data = dk::json::dumps(&value, Some(4)) + "\n";
    if data.len() > MAX_BYTES {
        return Err(Error::new(
            "ValueError",
            format!("settings exceed {MAX_BYTES} bytes"),
        ));
    }
    write_file(diag, path, data.as_bytes(), how)
}

#[cfg(test)]
mod tests;
