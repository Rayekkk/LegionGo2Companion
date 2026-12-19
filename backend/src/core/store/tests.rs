// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod random;

use super::*;
use crate::core::testing::{Scratch, env};
use dk::json;

const FILE: &str = "settings/rgb.json";
const GOOD: &str = "settings/rgb.json.last-good";
const OLD: &str = "settings/rgb.json.bak";

fn open(root: &Scratch) -> (Store, Diag) {
    let diag = env(root).diag;
    (Store::open(&diag, &root.0.join("settings"), "rgb"), diag)
}

fn names(root: &Scratch) -> Vec<String> {
    let entries = std::fs::read_dir(root.0.join("settings")).unwrap();
    entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[test]
fn set_stays_in_memory_until_commit_and_a_new_store_creates_its_folder() {
    let root = Scratch::new();
    let (store, _) = open(&root);
    assert_eq!(store.get("hue").unwrap(), None);
    assert!(store.lost().is_none(), "a first install lost nothing");
    store.set("hue", 120).unwrap();
    assert!(!root.0.join(FILE).exists());
    store.commit().unwrap();
    assert_eq!(root.read(FILE), "{\n \"hue\": 120\n}\n");
    let again = open(&root).0;
    assert_eq!(again.all().unwrap()["hue"], 120);
}

#[test]
fn a_failed_commit_takes_the_values_back() {
    let root = Scratch::new();
    let (store, diag) = open(&root);
    store.set("hue", 1).unwrap();
    store.commit().unwrap();
    std::fs::remove_dir_all(root.0.join("settings")).unwrap();
    root.write("settings", "not a folder");
    store.set("hue", 2).unwrap();
    assert!(store.commit().is_err());
    assert_eq!(store.get("hue").unwrap(), Some(json!(1)));
    store.set("hue", 3).unwrap();
    assert!(store.replace(Object::new()).is_err());
    assert_eq!(store.get("hue").unwrap(), Some(json!(3)));
    let record = diag.find("primary_commit_failed").unwrap();
    assert_eq!(record["context"]["store"], "rgb");
}

#[test]
fn a_damaged_file_is_kept_aside_and_the_good_copy_used() {
    for damaged in [
        "",
        "{",
        "[]",
        "\0\0\0\0",
        &("[".repeat(3000) + &"]".repeat(3000)),
    ] {
        let root = Scratch::new();
        root.write(FILE, damaged);
        root.write(GOOD, r#"{"hue": 7}"#);
        let (store, diag) = open(&root);
        assert_eq!(store.get("hue").unwrap(), Some(json!(7)), "{damaged:.9}");
        assert!(store.lost().is_none());
        assert!(diag.find("backup_restored").is_some());
        let kept = names(&root).iter().any(|n| n.contains(".corrupt-"));
        assert_eq!(kept, !damaged.is_empty());
        assert!(root.read(FILE).contains('7'));
    }
}

#[test]
fn lost_settings_are_not_a_first_install() {
    let root = Scratch::new();
    root.write(FILE, "{");
    root.write(GOOD, "{");
    let (store, _) = open(&root);
    assert!(
        store
            .lost()
            .unwrap()
            .starts_with("No usable settings copy remains (")
    );
    assert_eq!(store.all().unwrap(), Object::new());
    store.set("hue", 1).unwrap();
    store.commit().unwrap();
    assert!(store.lost().is_none());
}

#[test]
fn the_old_copy_is_taken_over_unless_a_newer_good_one_exists() {
    let root = Scratch::new();
    root.write(FILE, "{");
    root.write(OLD, r#"{"hue": 5}"#);
    assert_eq!(open(&root).0.get("hue").unwrap(), Some(json!(5)));
    assert!(!root.0.join(OLD).exists());

    let root = Scratch::new();
    root.write(FILE, "{");
    root.write(GOOD, r#"{"hue": 6}"#);
    root.write(OLD, "{"); // damaged: it never replaces a good copy, however new
    assert_eq!(open(&root).0.get("hue").unwrap(), Some(json!(6)));
}

#[cfg(unix)] // Windows cannot tell a folder from a file it may not read
#[test]
fn one_unsafe_store_answers_errors_and_touches_nothing() {
    let root = Scratch::new();
    std::fs::create_dir_all(root.0.join(FILE)).unwrap();
    let (store, diag) = open(&root);
    let error = store.get("hue").unwrap_err();
    assert_eq!(error.name(), UNSAFE);
    assert!(error.is_refusal());
    assert!(store.set("hue", 1).is_err() && store.commit().is_err());
    assert!(diag.find("unsafe_storage").is_some());
    for name in ["../x", "a/b", "", "..", "a\\b"] {
        let store = Store::open(&diag, &root.0.join("settings"), name);
        assert!(store.get("a").is_err(), "{name}");
    }
}

/// The good copy works from memory when the disk takes nothing, and a later use or commit works again.
#[cfg(unix)]
#[test]
fn a_full_disk_does_not_stop_a_store_with_a_good_copy() {
    use std::os::unix::fs::PermissionsExt;
    if nix::unistd::geteuid().is_root() {
        return; // root writes everywhere
    }
    let root = Scratch::new();
    let folder = root.0.join("settings");
    let mode =
        |mode| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    root.write(FILE, "\0\0\0\0");
    root.write(GOOD, r#"{"hue": 7}"#);
    mode(0o500);
    let (store, _) = open(&root);
    assert_eq!(store.get("hue").unwrap(), Some(json!(7)));
    store.set("hue", 8).unwrap();
    assert!(store.commit().is_err());
    assert_eq!(store.get("hue").unwrap(), Some(json!(7)));
    mode(0o755);
    store.set("hue", 8).unwrap();
    store.commit().unwrap();
    assert!(root.read(FILE).contains('8'));
}

/// What cannot be read now is an error with a text for the user, and is read again at the next use.
#[cfg(unix)]
#[test]
fn an_unreadable_file_fails_only_until_it_can_be_read() {
    use std::os::unix::fs::PermissionsExt;
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let root = Scratch::new();
    root.write(FILE, r#"{"hue": 7}"#);
    root.write(GOOD, r#"{"hue": 6}"#);
    let mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(root.0.join(FILE), mode).unwrap()
    };
    mode(0);
    let (store, _) = open(&root);
    let error = store.get("hue").unwrap_err();
    assert_eq!(
        error.message(),
        "Saved settings could not be read: Permission denied."
    );
    mode(0o600);
    assert_eq!(store.get("hue").unwrap(), Some(json!(7)));
}

#[cfg(unix)]
#[test]
fn files_are_private_and_links_are_never_followed() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    let root = Scratch::new();
    let diag = env(&root).diag;
    let mode = |path: &str| std::fs::metadata(root.0.join(path)).unwrap().mode() & 0o777;
    let (store, _) = open(&root);
    store.set("a", 1).unwrap();
    store.commit().unwrap();
    assert_eq!((mode(FILE), mode(GOOD)), (0o600, 0o600));

    root.write("etc/main.conf", "old");
    let conf = root.0.join("etc/main.conf");
    std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o644)).unwrap();
    let keep = Replace {
        keep_existing: true,
        ..Replace::default()
    };
    write_file(&diag, &conf, b"new", keep).unwrap();
    assert_eq!(
        (mode("etc/main.conf"), root.read("etc/main.conf").as_str()),
        (0o644, "new")
    );
    write_file(&diag, &conf, b"x", Replace::default()).unwrap();
    assert_eq!(mode("etc/main.conf"), 0o600);

    root.write("victim.json", r#"{"a": 1}"#);
    let link = root.0.join("etc/link.json");
    symlink(root.0.join("victim.json"), &link).unwrap();
    assert!(write_file(&diag, &link, b"x", Replace::default()).is_err());
    assert_eq!(load_object(&link).unwrap_err().name(), UNSAFE);
    assert_eq!(root.read("victim.json"), r#"{"a": 1}"#);

    symlink(root.0.join("settings"), root.0.join("linked")).unwrap();
    let store = Store::open(&diag, &root.0.join("linked"), "rgb");
    assert_eq!(store.get("a").unwrap_err().name(), UNSAFE);
}

#[cfg(unix)]
#[test]
fn a_settings_folder_that_is_a_link_is_never_used() {
    let root = Scratch::new();
    std::fs::create_dir(root.0.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(root.0.join("elsewhere"), root.0.join("settings")).unwrap();
    let (store, diag) = open(&root);
    assert_eq!(store.set("hue", 1).unwrap_err().name(), UNSAFE);
    assert_eq!(store.commit().unwrap_err().name(), UNSAFE);
    let path = root.0.join("settings/journal.json");
    let error = write_file(&diag, &path, b"{}", Replace::default()).unwrap_err();
    assert_eq!(error.name(), UNSAFE);
    assert!(names(&root).is_empty());
}

#[test]
fn journals_keep_their_format() {
    let root = Scratch::new();
    let diag = env(&root).diag;
    let path = root.0.join("var/lib/x/journal.json");
    assert!(load_object(&path).unwrap().is_none());
    let values = json!({"b": [1, 2.0], "ż": null});
    let strict = Replace {
        strict_sync: true,
        ..Replace::default()
    };
    write_object(&diag, &path, values.as_object().unwrap(), strict).unwrap();
    let text = root.read("var/lib/x/journal.json");
    assert_eq!(
        text,
        "{\n    \"b\": [\n        1,\n        2.0\n    ],\n    \"ż\": null\n}\n"
    );
    assert_eq!(Value::Object(load_object(&path).unwrap().unwrap()), values);
    root.write("var/lib/x/journal.json", "[]");
    assert_eq!(load_object(&path).unwrap_err().name(), CORRUPT);
}
