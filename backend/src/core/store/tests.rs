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

#[test]
fn of_two_good_copies_the_newer_one_is_used() {
    use std::time::{Duration, SystemTime};
    let now = SystemTime::now();
    for (age_of_old, hue) in [(60, 6), (0, 5)] {
        let root = Scratch::new();
        root.write(FILE, "{");
        for (path, hue, age) in [(GOOD, 6, 30), (OLD, 5, age_of_old)] {
            root.write(path, &json!({ "hue": hue }).to_string());
            let file = std::fs::File::options().write(true).open(root.0.join(path));
            let time = now - Duration::from_secs(age);
            file.unwrap().set_modified(time).unwrap();
        }
        assert_eq!(open(&root).0.get("hue").unwrap(), Some(json!(hue)));
    }
}

#[test]
fn an_old_copy_that_is_no_file_closes_the_store() {
    let root = Scratch::new();
    root.write(FILE, r#"{"hue": 7}"#);
    std::fs::create_dir(root.0.join(OLD)).unwrap();
    let (store, _) = open(&root);
    assert_eq!(store.get("hue").unwrap_err().name(), UNSAFE);
    assert_eq!(store.commit().unwrap_err().name(), UNSAFE);
}

#[test]
fn a_folder_that_could_not_be_made_is_made_later() {
    let root = Scratch::new();
    root.write("data", "a file");
    let folder = root.0.join("data/settings");
    let store = Store::open(&env(&root).diag, &folder, "rgb");
    std::fs::remove_file(root.0.join("data")).unwrap();
    store.set("hue", 1).unwrap();
    store.commit().unwrap();
    assert!(root.read("data/settings/rgb.json").contains('1'));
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

/// The file is surely damaged and its good copy cannot be read: the copy of 2.4.0 is all there is.
#[cfg(unix)]
#[test]
fn the_old_copy_helps_when_the_good_one_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    if nix::unistd::geteuid().is_root() {
        return; // root reads everything
    }
    let root = Scratch::new();
    root.write(FILE, "{");
    root.write(OLD, r#"{"hue": 5}"#);
    root.write(GOOD, r#"{"hue": 6}"#);
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    let good = std::fs::File::options()
        .write(true)
        .open(root.0.join(GOOD))
        .unwrap();
    good.set_modified(later).unwrap(); // newer than the old copy, which therefore stays
    let closed = std::fs::Permissions::from_mode(0o000);
    good.set_permissions(closed).unwrap();
    let (store, diag) = open(&root);
    assert_eq!(store.get("hue").unwrap(), Some(json!(5)));
    assert!(diag.find("backup_restored").is_some());
    assert_eq!(root.read(FILE), "{", "nothing was written");
}

/// The name leaves no room for that of the good copy.
#[cfg(unix)]
#[test]
fn a_file_that_can_have_no_good_copy_is_used_itself() {
    let root = Scratch::new();
    let name = "x".repeat(245);
    root.write(&format!("settings/{name}.json"), r#"{"hue": 7}"#);
    root.write(&format!("settings/{name}.json.bak"), r#"{"hue": 5}"#);
    let store = Store::open(&env(&root).diag, &root.0.join("settings"), &name);
    assert_eq!(store.get("hue").unwrap(), Some(json!(7)));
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
    root.write("elsewhere/rgb.json.bak", "{}");
    std::os::unix::fs::symlink(root.0.join("elsewhere"), root.0.join("settings")).unwrap();
    let (store, diag) = open(&root);
    assert_eq!(store.set("hue", 1).unwrap_err().name(), UNSAFE);
    assert_eq!(store.commit().unwrap_err().name(), UNSAFE);
    let path = root.0.join("settings/journal.json");
    let error = write_file(&diag, &path, b"{}", Replace::default()).unwrap_err();
    assert_eq!(error.name(), UNSAFE);
    assert_eq!(names(&root), ["rgb.json.bak"]);
}

/// Only the files in it are private.
#[cfg(unix)]
#[test]
fn a_settings_folder_made_again_stays_readable() {
    use std::os::unix::fs::PermissionsExt;
    let root = Scratch::new();
    let (store, _) = open(&root);
    let folder = root.0.join("settings");
    std::fs::remove_dir_all(&folder).unwrap();
    store.set("hue", 1).unwrap();
    store.commit().unwrap();
    let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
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

#[test]
fn a_journal_is_written_and_read_up_to_its_limit() {
    let root = Scratch::new();
    let diag = env(&root).diag;
    let path = root.0.join("var/journal.json");
    let journal = |text: &str| Object::from_iter([("a".to_owned(), json!(text))]);
    let write = |values: &Object| write_object(&diag, &path, values, Replace::default());
    write(&journal("")).unwrap();
    let room = MAX_BYTES - root.read("var/journal.json").len();
    let largest = journal(&"x".repeat(room));
    write(&largest).unwrap();
    assert!(load_object(&path).unwrap() == Some(largest));
    let refused = write(&journal(&"x".repeat(room + 1))).unwrap_err();
    let text = format!("settings exceed {MAX_BYTES} bytes");
    assert_eq!(refused.message(), text);
    assert_eq!(root.read("var/journal.json").len(), MAX_BYTES);
    root.write("var/journal.json", &" ".repeat(MAX_BYTES + 1));
    let error = load_object(&path).unwrap_err();
    assert_eq!(error.name(), CORRUPT);
    assert!(error.is_refusal());
}

#[test]
fn a_failed_write_says_whether_its_path_is_unsafe() {
    use dk::fs::fault;
    let root = Scratch::new();
    let diag = env(&root).diag;
    root.write("var/journal.json", "{}");
    let path = root.0.join("var/journal.json");
    fault::fail_after_bytes(0, fault::ENOSPC);
    let full = write_file(&diag, &path, b"[]", Replace::default());
    fault::clear();
    let full = full.unwrap_err();
    assert_eq!(full.errno(), Some(fault::ENOSPC));
    assert_ne!(full.name(), UNSAFE);
    assert_eq!(root.read("var/journal.json"), "{}");
    let folder = root.0.join("var/folder");
    std::fs::create_dir(&folder).unwrap();
    let error = write_file(&diag, &folder, b"", Replace::default()).unwrap_err();
    assert!(error.name() == UNSAFE && error.is_refusal(), "{error}");

    let (store, _) = open(&root);
    store.set("hue", 1).unwrap();
    fault::fail_after_bytes(0, fault::ENOSPC);
    let full = store.commit();
    fault::clear();
    let full = full.unwrap_err();
    assert_eq!(full.errno(), Some(fault::ENOSPC));
    assert_ne!(full.name(), UNSAFE);
    std::fs::create_dir(root.0.join(FILE)).unwrap();
    let error = store.commit().unwrap_err();
    assert!(error.name() == UNSAFE && error.is_refusal(), "{error}");
}

/// The file is in place, but the disk did not confirm its folder.
#[cfg(unix)]
#[test]
fn an_unconfirmed_folder_is_an_error_for_a_journal_only() {
    use dk::fs::fault;
    let root = Scratch::new();
    let path = root.0.join("var/journal.json");
    let write = |data: &[u8], strict_sync| {
        let diag = env(&root).diag;
        let how = Replace {
            strict_sync,
            ..Replace::default()
        };
        let written = write_file(&diag, &path, data, how);
        (written, diag.find("directory_durability_unconfirmed"))
    };
    let (written, event) = write(b"1", false);
    assert!(written.is_ok() && event.is_none());
    fault::record();
    write(b"1", true).0.unwrap();
    let steps = fault::steps();
    let last = steps.len() - 1;
    assert_eq!(steps[last], fault::Step::SyncFolder);
    fault::fail_at_step(last, fault::EIO);
    let (written, event) = write(b"2", false);
    assert!(written.is_ok());
    assert_eq!(event.unwrap()["context"]["store"], "journal.json");
    fault::fail_at_step(last, fault::EIO);
    let (written, _) = write(b"3", true);
    fault::clear();
    assert_eq!(written.unwrap_err().errno(), Some(fault::EIO));
}
