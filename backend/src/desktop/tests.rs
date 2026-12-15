// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use std::fs;
use std::path::Path;

use serde_json::json;

use super::install::{APP_ID, DesktopInstall};
use crate::core::testing::Scratch;

fn seed_bundle(plugin_dir: &Path) -> (Vec<u8>, String) {
    let bundle = plugin_dir.join("dist/desktop");
    fs::create_dir_all(&bundle).unwrap();
    let mut binary = b"\x7fELF\x02\x01".to_vec();
    binary.extend_from_slice(b"fake-desktop-app-payload");
    let digest = dk::fs::sha256(&binary);
    fs::write(bundle.join(APP_ID), &binary).unwrap();
    let manifest = json!({
        "platform": "linux-x86_64",
        "executable": APP_ID,
        "files": {
            APP_ID: { "sha256": digest }
        }
    });
    fs::write(bundle.join("native-manifest.json"), manifest.to_string()).unwrap();
    (binary, digest)
}

#[test]
fn autostart_failure_never_disables_desktop_app_or_session() {
    let scratch = Scratch::new();
    let plugin_dir = scratch.root().path("plugin");
    let home = scratch.root().path("home/deck");
    fs::create_dir_all(&home).unwrap();
    let _ = seed_bundle(&plugin_dir);

    // Plant an unrecognized (non-managed) file at .config/autostart/legiongo2companion.desktop.
    let autostart_dir = home.join(".config/autostart");
    fs::create_dir_all(&autostart_dir).unwrap();
    let autostart_file = autostart_dir.join(format!("{APP_ID}.desktop"));
    fs::write(&autostart_file, "[Desktop Entry]\nName=User Custom\n").unwrap();

    // DESK 1: install() succeeds and publishes session.json + app launcher despite autostart conflict.
    let inst = DesktopInstall::new(plugin_dir, home.clone(), 1000, 1000).unwrap();
    inst.install("http://127.0.0.1:42424", "secret-token", None)
        .unwrap();

    let session_path = home.join(".local/share").join(APP_ID).join("session.json");
    assert!(session_path.is_file());
    let session: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&session_path).unwrap()).unwrap();
    assert_eq!(session["origin"], json!("http://127.0.0.1:42424"));
    assert_eq!(session["token"], json!("secret-token"));
    // Unrecognized autostart file was left untouched.
    assert_eq!(
        fs::read_to_string(&autostart_file).unwrap(),
        "[Desktop Entry]\nName=User Custom\n"
    );
}

#[test]
fn uninstall_keeps_private_binary_and_runtime_for_open_desktop_app_across_updates() {
    let scratch = Scratch::new();
    let plugin_dir = scratch.root().path("plugin");
    let home = scratch.root().path("home/deck");
    fs::create_dir_all(&home).unwrap();
    let _ = seed_bundle(&plugin_dir);

    let inst = DesktopInstall::new(plugin_dir, home.clone(), 1000, 1000).unwrap();
    inst.install("http://127.0.0.1:42424", "token-1", None)
        .unwrap();

    let private = home.join(".local/share").join(APP_ID);
    assert!(private.join(APP_ID).is_file());
    assert!(private.join("runtime.json").is_file());
    assert!(private.join("session.json").is_file());

    // DESK 2: Decky calls uninstall before every update. Private binary & runtime.json stay
    // intact so an open Desktop app does not exit and lose unsaved drafts.
    inst.remove(true);
    assert!(private.join(APP_ID).is_file());
    assert!(private.join("runtime.json").is_file());
    assert!(!private.join("session.json").exists());
    assert!(
        !home
            .join(".local/share/applications")
            .join(format!("{APP_ID}.desktop"))
            .exists()
    );
}
