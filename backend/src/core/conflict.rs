// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Finds the three standalone plugins this one replaced: two programs on the same hardware would undo each other.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use dk::{Error, Value};

use crate::diag::{Diag, Key};

const MAX_MANIFEST: u64 = 65536;

/// The plugin a folder or manifest name stands for, however it is written.
fn predecessor(name: &str) -> Option<&'static str> {
    let plain: String = name
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    match plain.as_str() {
        "legotdp" => Some("LeGoTDP"),
        "legovibecontrol" => Some("LeGo Vibe Control"),
        "lego2brightnessfix" => Some("LeGo2 Brightness Fix"),
        _ => None,
    }
}

/// What a manifest said, and the file it was read from: inode, time, size.
type Known = ((u64, Option<SystemTime>, u64), Option<&'static str>);

/// The scan of the folder the plugins are in.
pub struct Conflicts {
    plugin: PathBuf,
    /// It runs every 5 s: opening every manifest each time would flood the journal where Decky's file watcher logs
    /// each open.
    manifests: HashMap<PathBuf, Known>,
}

impl Conflicts {
    /// For the plugin installed in `plugin`.
    pub fn new(plugin: &Path) -> Self {
        Self {
            plugin: plugin.to_owned(),
            manifests: HashMap::new(),
        }
    }

    /// The installed predecessors, sorted (blocking). A folder of that name counts, also an empty one or a link, and a
    /// manifest with that name in any other. Another plugin's broken manifest is logged and skipped; an error means
    /// the plugins' folder itself cannot be read.
    pub fn scan(&mut self, diag: &Diag) -> Result<Vec<&'static str>, Error> {
        let this = dk::fs::realpath(&self.plugin);
        let folder = self.plugin.parent().unwrap_or(Path::new("/")).to_owned();
        let mut found = BTreeSet::new();
        for entry in std::fs::read_dir(folder)? {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            match self.check(&path, &name, &this) {
                Ok(plugin) => found.extend(plugin),
                Err(error) => diag
                    .event("plugin", "sibling_manifest_unreadable")
                    .warning()
                    .error(&error)
                    .with(Key::Scope, &*name)
                    .with(Key::Outcome, "skipped")
                    .repeat()
                    .log(),
            }
        }
        Ok(found.into_iter().collect())
    }

    fn check(
        &mut self,
        path: &Path,
        name: &str,
        this: &Path,
    ) -> Result<Option<&'static str>, Error> {
        if dk::fs::realpath(path) == this {
            return Ok(None);
        }
        let link = std::fs::symlink_metadata(path)?.is_symlink();
        let folder = path.is_dir();
        match predecessor(name) {
            Some(plugin) if link || folder => Ok(Some(plugin)),
            _ if folder => self.manifest(&path.join("plugin.json")),
            _ => Ok(None),
        }
    }

    fn manifest(&mut self, path: &Path) -> Result<Option<&'static str>, Error> {
        let info = match std::fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.manifests.remove(path);
                return Ok(None);
            }
            info => info?,
        };
        if !info.is_file() {
            return Err(invalid("A plugin manifest is not a regular file."));
        }
        let version = (inode(&info), info.modified().ok(), info.len());
        if let Some((known, plugin)) = self.manifests.get(path)
            && *known == version
        {
            return Ok(*plugin);
        }
        let plugin = read_name(path)?.and_then(|name| predecessor(&name));
        self.manifests.insert(path.to_owned(), (version, plugin));
        Ok(plugin)
    }
}

fn read_name(path: &Path) -> Result<Option<String>, Error> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits()); // a FIFO put there must not hang the scan
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("A plugin manifest is not a regular file."));
    }
    let mut data = vec![];
    file.take(MAX_MANIFEST + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_MANIFEST {
        return Err(invalid("A plugin manifest is too large to verify safely."));
    }
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data);
    match serde_json::from_slice(data) {
        Ok(Value::Object(manifest)) => Ok(manifest
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned)),
        Ok(_) => Err(invalid("A plugin manifest is not a JSON object.")),
        Err(_) => Err(invalid("A plugin manifest is not valid JSON.")),
    }
}

fn invalid(text: &str) -> Error {
    Error::new("InvalidManifest", text)
}

#[cfg(unix)]
fn inode(info: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(info)
}

#[cfg(not(unix))]
fn inode(_info: &std::fs::Metadata) -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testing::random::{any_json, cases, damage};
    use crate::core::testing::{Scratch, env, vectors};
    use proptest::prelude::*;

    #[test]
    fn names_are_recognized_as_in_2_5_0() {
        for case in vectors("predecessors") {
            let name = case["name"].as_str().unwrap();
            assert_eq!(predecessor(name), case["plugin"].as_str(), "{name}");
        }
    }

    struct Plugins(Scratch, Conflicts, Diag);

    impl Plugins {
        fn new() -> Self {
            let root = Scratch::new();
            root.write(
                "plugins/LegionGo2Companion/plugin.json",
                r#"{"name": "Legion Go 2 Companion"}"#,
            );
            let conflicts = Conflicts::new(&root.0.join("plugins/LegionGo2Companion"));
            let diag = env(&root).diag;
            Self(root, conflicts, diag)
        }

        fn add(&self, folder: &str, manifest: &str) {
            self.0
                .write(&format!("plugins/{folder}/plugin.json"), manifest);
        }

        fn scan(&mut self) -> Vec<&'static str> {
            self.1.scan(&self.2).unwrap()
        }
    }

    #[test]
    fn only_the_three_predecessors_count_also_renamed_or_half_installed() {
        let mut plugins = Plugins::new();
        plugins.add("DeckyLS", r#"{"name": "DeckyLS"}"#);
        plugins.add("WiFi Optimizer", r#"{"name": "WiFi Optimizer"}"#);
        assert!(plugins.scan().is_empty());
        plugins.add("something", "\u{feff}{\"name\": \"LeGo2 Brightness-Fix\"}");
        std::fs::create_dir(plugins.0.0.join("plugins/lego_tdp")).unwrap();
        std::fs::create_dir(plugins.0.0.join("settings")).unwrap();
        std::fs::create_dir(plugins.0.0.join("settings/LeGo Vibe Control")).unwrap();
        assert_eq!(plugins.scan(), ["LeGo2 Brightness Fix", "LeGoTDP"]);
        plugins.0.write("plugins/LeGoVibeControl", "a file");
        assert_eq!(plugins.scan().len(), 2);
    }

    #[test]
    fn a_broken_manifest_of_another_plugin_is_logged_and_hides_no_conflict() {
        let mut plugins = Plugins::new();
        plugins.add("broken", "{");
        plugins.add("deep", &("[".repeat(5000) + &"]".repeat(5000)));
        plugins.add("large", &format!("{{\"a\": \"{}\"}}", "x".repeat(70000)));
        plugins.add("list", "[]");
        std::fs::create_dir_all(plugins.0.0.join("plugins/folder/plugin.json")).unwrap();
        plugins.add("unnamed", "{}");
        assert!(plugins.scan().is_empty());
        let logged = plugins.2.records();
        assert_eq!(logged.len(), 5);
        assert!(logged.iter().all(|r| r["context"]["outcome"] == "skipped"));
        plugins.add("zz", r#"{"name": "legotdp"}"#);
        assert_eq!(plugins.scan(), ["LeGoTDP"]);
        assert_eq!(plugins.2.records().len(), 5, "repeats are kept back");
    }

    /// Only one that is not there is passed over in silence.
    #[cfg(unix)]
    #[test]
    fn a_manifest_that_cannot_be_looked_at_is_logged() {
        let mut plugins = Plugins::new();
        plugins.add("loop", "{}");
        let manifest = plugins.0.0.join("plugins/loop/plugin.json");
        std::fs::remove_file(&manifest).unwrap();
        std::os::unix::fs::symlink(&manifest, &manifest).unwrap();
        assert!(plugins.scan().is_empty());
        let logged = plugins.2.find("sibling_manifest_unreadable").unwrap();
        assert_eq!(logged["context"]["scope"], "loop");
    }

    #[test]
    fn a_manifest_is_read_again_only_after_it_changed() {
        let mut plugins = Plugins::new();
        plugins.add("other", r#"{"name": "LeGoTDP"}"#);
        assert_eq!(plugins.scan(), ["LeGoTDP"]);
        // the cached answer is used: what it says is replaced by hand
        for (_, plugin) in plugins.1.manifests.values_mut() {
            *plugin = None;
        }
        assert!(plugins.scan().is_empty());
        plugins.add("other", r#"{"name": "LeGo Vibe Control"}"#);
        assert_eq!(plugins.scan(), ["LeGo Vibe Control"]);
        std::fs::remove_file(plugins.0.0.join("plugins/other/plugin.json")).unwrap();
        assert!(plugins.scan().is_empty());
    }

    #[test]
    fn what_is_no_plugin_is_passed_over_without_a_warning() {
        let mut plugins = Plugins::new();
        plugins.0.write("plugins/notes.txt", "a file");
        std::fs::create_dir(plugins.0.0.join("plugins/empty")).unwrap();
        assert!(plugins.scan().is_empty());
        assert!(plugins.2.records().is_empty());
    }

    #[test]
    fn a_manifest_is_read_up_to_its_limit() {
        let mut plugins = Plugins::new();
        let name = r#"{"name": "LeGoTDP"}"#;
        let manifest = |size: usize| name.to_owned() + &" ".repeat(size - name.len());
        plugins.add("other", &manifest(MAX_MANIFEST as usize));
        assert_eq!(plugins.scan(), ["LeGoTDP"]);
        assert!(plugins.2.records().is_empty());
        plugins.add("other", &manifest(MAX_MANIFEST as usize + 1));
        assert!(plugins.scan().is_empty());
        let logged = plugins.2.find("sibling_manifest_unreadable").unwrap();
        assert_eq!(logged["context"]["scope"], "other");
    }

    /// An unpacked plugin keeps the times of its archive.
    #[cfg(unix)]
    #[test]
    fn another_file_of_the_same_size_and_time_is_read() {
        let mut plugins = Plugins::new();
        let folder = plugins.0.0.join("plugins/other");
        let (old, new) = (folder.join("plugin.json"), folder.join("new.json"));
        plugins.add("other", r#"{"name": "Another"}"#);
        assert!(plugins.scan().is_empty());
        std::fs::write(&new, r#"{"name": "LeGoTDP"}"#).unwrap();
        let time = std::fs::metadata(&old).unwrap().modified().unwrap();
        let file = std::fs::File::options().write(true).open(&new).unwrap();
        file.set_modified(time).unwrap();
        std::fs::rename(&new, &old).unwrap();
        assert_eq!(plugins.scan(), ["LeGoTDP"]);
    }

    #[test]
    fn a_folder_that_cannot_be_listed_is_an_error() {
        let root = Scratch::new();
        let mut conflicts = Conflicts::new(&root.0.join("missing/plugin"));
        assert!(conflicts.scan(&env(&root).diag).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_plugin_scans_the_plugins_next_to_the_link() {
        use std::os::unix::fs::symlink;
        let root = Scratch::new();
        root.write("source/LegionGo2Companion/plugin.json", "{}");
        root.write("source/LeGoTDP/plugin.json", "{}");
        std::fs::create_dir(root.0.join("installed")).unwrap();
        let link = root.0.join("installed/LegionGo2Companion");
        symlink(root.0.join("source/LegionGo2Companion"), &link).unwrap();
        let diag = env(&root).diag;
        assert!(Conflicts::new(&link).scan(&diag).unwrap().is_empty());
        symlink("/nowhere", root.0.join("installed/LeGo Vibe Control")).unwrap();
        assert_eq!(
            Conflicts::new(&link).scan(&diag).unwrap(),
            ["LeGo Vibe Control"]
        );
    }

    proptest! {
        #![proptest_config(cases(48))]

        /// Other plugins write these: a broken one hides neither a predecessor nor makes one up.
        #[test]
        fn any_manifest_beside_a_predecessors_changes_nothing(
            any in any_json(), damage in damage(), junk in prop::collection::vec(any::<u8>(), 0..40), name in "[a-z]{1,9}"
        ) {
            let mut plugins = Plugins::new();
            plugins.add("renamed", "\u{feff}{\"name\": \"LeGo_TDP\"}");
            let other = dk::json!({"name": name, "any": any}).to_string();
            let manifests = [other.clone().into_bytes(), damage.of(other.as_bytes()), junk, any.to_string().into_bytes()];
            for (number, manifest) in manifests.iter().enumerate() {
                plugins.add(&format!("other{number}"), "");
                let path = plugins.0.0.join(format!("plugins/other{number}/plugin.json"));
                std::fs::write(path, manifest).unwrap();
            }
            prop_assert_eq!(plugins.scan(), ["LeGoTDP"]);
        }
    }
}
