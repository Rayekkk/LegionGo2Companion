// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use super::install::{APP_ID, DesktopInstall};
use super::{accept_loop, ct_eq, new_token, validate_launch_dir};
use crate::core::Core;
use crate::core::testing::{Scratch, env, run};
use crate::rpcs;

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
fn app_shortcut_conflict_never_disables_session_and_launch_py_is_installed() {
    let scratch = Scratch::new();
    let plugin_dir = scratch.root().path("plugin");
    let home = scratch.root().path("home/deck");
    fs::create_dir_all(&home).unwrap();
    let _ = seed_bundle(&plugin_dir);
    fs::create_dir_all(plugin_dir.join("desktop")).unwrap();
    fs::write(
        plugin_dir.join("desktop/launch.py"),
        "#!/usr/bin/env python3\n# LegionGo2Companion managed Desktop launcher v1\n",
    )
    .unwrap();

    // Plant an unrecognized file at .local/share/applications/legiongo2companion.desktop.
    let apps_dir = home.join(".local/share/applications");
    fs::create_dir_all(&apps_dir).unwrap();
    let app_file = apps_dir.join(format!("{APP_ID}.desktop"));
    fs::write(&app_file, "[Desktop Entry]\nName=User App\n").unwrap();

    let inst = DesktopInstall::new(plugin_dir, home.clone(), 1000, 1000).unwrap();
    inst.install("http://127.0.0.1:42424", "secret-token", None)
        .unwrap();

    let private = home.join(".local/share").join(APP_ID);
    assert!(private.join("session.json").is_file());
    assert!(private.join("launch.py").is_file());
    let autostart_text = fs::read_to_string(
        home.join(".config/autostart")
            .join(format!("{APP_ID}.desktop")),
    )
    .unwrap();
    assert!(autostart_text.contains("/usr/bin/python3"));
    assert!(autostart_text.contains("X-LegionGo2Companion-Managed=true"));
    assert_eq!(
        fs::read_to_string(&app_file).unwrap(),
        "[Desktop Entry]\nName=User App\n"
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

#[test]
fn token_generation_and_constant_time_compare() {
    let t1 = new_token();
    let t2 = new_token();
    // Must match rpcclient.cpp's `^[A-Za-z0-9_-]{43}$` capability regex.
    let is_valid_cap = |s: &str| {
        s.len() == 43
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    assert!(is_valid_cap(&t1), "bad token: {t1}");
    assert!(is_valid_cap(&t2), "bad token: {t2}");
    assert_ne!(t1, t2);
    assert!(ct_eq(&t1, &t1));
    assert!(!ct_eq(&t1, &t2));
    assert!(!ct_eq(&t1, "short"));
}

#[test]
fn launch_validates_runtime_json_checksum_and_session_arg() {
    let scratch = Scratch::new();
    let plugin_dir = scratch.root().path("plugin");
    let home = scratch.root().path("home/deck");
    fs::create_dir_all(&home).unwrap();
    let _ = seed_bundle(&plugin_dir);

    let inst = DesktopInstall::new(plugin_dir, home.clone(), 1000, 1000).unwrap();
    inst.install("http://127.0.0.1:42424", "tok", None).unwrap();

    let private = home.join(".local/share").join(APP_ID);
    let argv = validate_launch_dir(&private, true).unwrap();
    assert_eq!(argv.len(), 4);
    assert_eq!(argv[0], private.join(APP_ID).to_string_lossy());
    assert_eq!(argv[1], "--backend-session");
    assert_eq!(argv[2], private.join("session.json").to_string_lossy());
    assert_eq!(argv[3], "--tray");

    // Tampering with the installed binary is rejected.
    fs::write(private.join(APP_ID), b"\x7fELF\x02\x01tampered").unwrap();
    let err = validate_launch_dir(&private, false).unwrap_err();
    assert!(err.contains("changed"));
}

async fn send_raw(port: u16, req: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let json: Value = serde_json::from_str(body).unwrap();
    (status, json)
}

#[test]
fn http_bridge_serves_desktop_context_logs_and_enforces_security_headers() {
    run(async {
        let scratch = Scratch::new();
        scratch.write("proc/1234/comm", "gamescope-wl\n");
        let e = env(&scratch);
        let core = Core::new(e, Vec::new());
        let table = Rc::new(rpcs::table(&core));

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = new_token();
        let closing = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(Notify::new());
        let clients = Arc::new(AtomicUsize::new(0));

        let c_loop = core.clone();
        let t_loop = table.clone();
        let tok_loop = token.clone();
        let cl_loop = closing.clone();
        let st_loop = stop.clone();
        let cnt_loop = clients.clone();
        tokio::task::spawn_local(async move {
            accept_loop(
                listener, port, tok_loop, c_loop, t_loop, cl_loop, st_loop, cnt_loop,
            )
            .await;
        });

        let post = |body: &str, tok: &str, origin: &str, host: &str, sfs: &str| {
            format!(
                "POST /rpc HTTP/1.1\r\n\
                 Host: {host}\r\n\
                 Origin: {origin}\r\n\
                 Authorization: Bearer {tok}\r\n\
                 Sec-Fetch-Site: {sfs}\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        let host = format!("127.0.0.1:{port}");
        let origin = format!("http://127.0.0.1:{port}");

        // 1. desktop_context returns exact Backend.qml contract: {app_id: string, gamescope: bool}
        let body = r#"{"method":"desktop_context","args":[]}"#;
        let (st, res) = send_raw(port, &post(body, &token, &origin, &host, "same-origin")).await;
        assert_eq!(st, 200);
        assert!(res["result"]["app_id"].is_string());
        assert_eq!(res["result"]["gamescope"], json!(true));

        // 2. desktop_get_logs returns structured log snapshot matching logviewer.cpp
        let body = r#"{"method":"desktop_get_logs","args":[]}"#;
        let (st, res) = send_raw(port, &post(body, &token, &origin, &host, "same-origin")).await;
        assert_eq!(st, 200);
        assert!(res["result"]["events"].is_array());
        assert!(res["result"]["warnings"].is_array());
        assert!(res["result"]["available_sources"].is_array());

        // 2b. QAM-only RPCs (not in rpc-methods.json allowlist) are rejected in Desktop Mode
        for denied in [
            r#"{"method":"set_active_app","args":["12345"]}"#,
            r#"{"method":"is_ready","args":[]}"#,
        ] {
            let (st, res) =
                send_raw(port, &post(denied, &token, &origin, &host, "same-origin")).await;
            assert_eq!(st, 409);
            assert!(
                res["error"]
                    .as_str()
                    .unwrap()
                    .contains("not available in Desktop Mode")
            );
        }

        // 2c. Signed Content-Length (+5) is rejected as malformed
        let plus_req = format!(
            "POST /rpc HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\n\
             Authorization: Bearer {token}\r\nContent-Type: application/json\r\n\
             Content-Length: +5\r\n\r\nhello"
        );
        let (st, _) = send_raw(port, &plus_req).await;
        assert_eq!(st, 400);

        // 3. Wrong Bearer token -> 403
        let (st, _) = send_raw(port, &post(body, "wrong", &origin, &host, "same-origin")).await;
        assert_eq!(st, 403);

        // 4. Wrong Origin -> 403
        let (st, _) = send_raw(
            port,
            &post(body, &token, "http://evil.example", &host, "same-origin"),
        )
        .await;
        assert_eq!(st, 403);

        // 5. Wrong Host -> 403
        let (st, _) = send_raw(port, &post(body, &token, &origin, "evil:80", "same-origin")).await;
        assert_eq!(st, 403);

        // 6. Cross-site Sec-Fetch-Site -> 403
        let (st, _) = send_raw(port, &post(body, &token, &origin, &host, "cross-site")).await;
        assert_eq!(st, 403);

        // 7. GET /rpc -> 404
        let get_req = format!("GET /rpc HTTP/1.1\r\nHost: {host}\r\n\r\n");
        let (st, _) = send_raw(port, &get_req).await;
        assert_eq!(st, 404);

        // 8. Oversized Content-Length -> 413
        let big_req = format!(
            "POST /rpc HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\n\
             Authorization: Bearer {token}\r\nContent-Type: application/json\r\n\
             Content-Length: 999999\r\n\r\n"
        );
        let (st, _) = send_raw(port, &big_req).await;
        assert_eq!(st, 413);

        // 9. Malformed JSON -> 400
        let (st, _) = send_raw(port, &post("{bad", &token, &origin, &host, "same-origin")).await;
        assert_eq!(st, 400);

        closing.store(true, Ordering::SeqCst);
        stop.notify_waiters();
    });
}

#[test]
fn uninstall_after_close_still_removes_shortcuts_and_keeps_private_binary() {
    run(async {
        let scratch = Scratch::new();
        let mut e = env(&scratch);
        let home = scratch.root().path("home/deck");
        fs::create_dir_all(&home).unwrap();
        let _ = seed_bundle(&e.plugin);
        e.account = Some(crate::core::Account {
            name: "deck".into(),
            home: home.clone(),
            uid: 1000,
            gid: 1000,
        });

        let desktop = super::Desktop::new(&e);
        desktop
            .install
            .as_ref()
            .unwrap()
            .install("http://127.0.0.1:42424", &new_token(), None)
            .unwrap();

        let private = home.join(".local/share").join(APP_ID);
        let app_shortcut = home
            .join(".local/share/applications")
            .join(format!("{APP_ID}.desktop"));
        let autostart = home
            .join(".config/autostart")
            .join(format!("{APP_ID}.desktop"));
        assert!(private.join("session.json").is_file());
        assert!(app_shortcut.is_file());
        assert!(autostart.is_file());

        // close() removes only session.json; shortcuts remain.
        desktop.close().await;
        assert!(!private.join("session.json").exists());
        assert!(app_shortcut.is_file());

        // uninstall() called AFTER close() must still remove both shortcuts while keeping the binary.
        desktop.uninstall().await;
        assert!(!app_shortcut.exists());
        assert!(!autostart.exists());
        assert!(private.join(APP_ID).is_file());
        assert!(private.join("runtime.json").is_file());
    });
}
