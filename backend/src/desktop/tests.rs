// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod random;

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use dk::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;

use super::{Bridge, Desktop, MAX_CLIENTS, RPC_LIMIT, new_token, same};
use crate::core::testing::{Fakes, run};
use crate::core::{Core, Module, Name, Source};

/// The started plugin and its bridge.
struct Served {
    plugin: Fakes,
    desktop: Desktop,
    bridge: Rc<Bridge>,
}

async fn served() -> Served {
    let plugin = Fakes::new();
    #[cfg(unix)]
    install::payload(&plugin.root, "one");
    plugin.core.start().await;
    let desktop = Desktop::new(&plugin.core.env);
    desktop.serve(&plugin.core).await;
    let bridge = desktop.bridge.lock().await.clone();
    Served {
        plugin,
        desktop,
        bridge: bridge.expect("it serves"),
    }
}

impl Served {
    async fn connect(&self) -> TcpStream {
        TcpStream::connect(&self.bridge.host).await.unwrap()
    }

    /// A request as the app sends it, with the headers in `change` set, or left out when empty.
    fn request(&self, body: &str, change: &[(&str, &str)]) -> String {
        let (length, token) = (
            body.len().to_string(),
            format!("Bearer {}", self.bridge.token),
        );
        let origin = format!("http://{}", self.bridge.host);
        let mut headers = vec![
            ("Host", &*self.bridge.host),
            ("Origin", &origin),
            ("Authorization", &token),
            ("Content-Type", "application/json"),
            ("Content-Length", &length),
        ];
        headers.retain(|(key, _)| !change.iter().any(|(changed, _)| changed == key));
        headers.extend(change.iter().filter(|(_, value)| !value.is_empty()));
        let headers = headers
            .iter()
            .map(|(key, value)| format!("{key}: {value}\r\n"));
        format!(
            "POST /rpc HTTP/1.1\r\n{}\r\n{body}",
            headers.collect::<String>()
        )
    }

    /// The status and the result, or the error's text.
    async fn send(&self, request: &str) -> (u16, Value) {
        let mut stream = self.connect().await;
        stream.write_all(request.as_bytes()).await.unwrap();
        answer(&mut stream).await
    }

    async fn call(&self, method: &str, args: Value) -> (u16, Value) {
        let body = json!({"method": method, "args": args}).to_string();
        self.send(&self.request(&body, &[])).await
    }

    /// The bridge's events and their reasons since the start.
    fn events(&self) -> Vec<String> {
        let records = self.plugin.core.env.diag.records().into_iter();
        let ours = records.filter(|r| r["component"] == "desktop");
        ours.map(|r| {
            let reason = r["context"]["reason"].as_str().unwrap_or_default();
            format!("{} {reason}", r["event"].as_str().unwrap())
                .trim()
                .to_owned()
        })
        .collect()
    }
}

async fn answer(stream: &mut TcpStream) -> (u16, Value) {
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(head.contains("Cache-Control: no-store\r\n"));
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let mut body: Value = serde_json::from_str(body).unwrap();
    let key = if status == 200 { "result" } else { "error" };
    (status, body[key].take())
}

#[test]
fn only_the_app_with_its_token_gets_in() {
    run(async {
        let app = served().await;
        let body = r#"{"method":"desktop_context","args":[]}"#;
        assert_eq!(app.send(&app.request(body, &[])).await.0, 200);
        let expired = "Session expired. Reopen Legion Go Companion.";
        let source = "Unexpected request source.";
        for (change, status, error) in [
            (("Authorization", "Bearer wrong"), 403, expired),
            (("Authorization", ""), 403, expired),
            (("Origin", "http://evil.example"), 403, expired),
            (("Origin", ""), 403, expired),
            (("Host", "evil:80"), 403, "Unexpected host."),
            (("Sec-Fetch-Site", "cross-site"), 403, source),
            (("Transfer-Encoding", "chunked"), 403, source),
            (("Content-Length", "65537"), 413, "Request too large."),
            (("Content-Length", "100000"), 413, "Request too large."),
            (("Content-Length", "+5"), 400, "Malformed request."),
            (("Content-Length", "1000000"), 400, "Malformed request."),
            (("Content-Type", "text/plain"), 400, "Malformed request."),
            (("host", "a"), 400, "Malformed request."), // twice
            (("X y", "a"), 400, "Malformed request."),
            (("X", "\u{e9}"), 400, "Malformed request."),
        ] {
            let answer = app.send(&app.request(body, &[change])).await;
            assert_eq!(answer, (status, json!(error)), "{change:?}");
        }
        let request = app.request(body, &[]);
        for (from, to, status) in [
            ("POST /rpc", "GET /rpc", 404),
            ("POST /rpc", "OPTIONS /rpc", 404),
            ("POST /rpc", "POST /", 404),
            ("POST /rpc", "POST /rpc?x", 403),
            ("HTTP/1.1", "HTTP/1.0", 400),
            ("POST /rpc HTTP/1.1", "POST /rpc", 400),
        ] {
            assert_eq!(app.send(&request.replace(from, to)).await.0, status, "{to}");
        }
        for body in [
            "{bad",
            "[]",
            r#"{"method":"get_caps"}"#,
            r#"{"method":"get_caps","args":[],"more":1}"#,
            r#"{"method":"get_caps","args":[NaN]}"#,
        ] {
            assert_eq!(app.send(&app.request(body, &[])).await.0, 400, "{body}");
        }
        assert!(!app.plugin.did().contains(&"tdp.get_caps".into()));
        let events: HashSet<String> = app.events().into_iter().collect();
        // one rejection a minute is written, whatever its reason
        let expected = ["malformed_request", "request_rejected session_or_origin"];
        assert_eq!(events, expected.map(str::to_owned).into());
        app.desktop.close().await;
    });
}

#[test]
fn a_body_may_come_in_parts_and_be_as_large_as_the_limit() {
    run(async {
        let app = served().await;
        let body = r#"{"method":"desktop_context","args":[]}"#;
        // longer than one read takes
        let long = format!("{body}{}", " ".repeat(4000));
        assert_eq!(app.send(&app.request(&long, &[])).await.0, 200);
        let length = |length: &str| {
            let request = app.request(body, &[("Content-Length", length)]);
            let (head, _) = request.split_once("\r\n\r\n").unwrap();
            app.bridge.headers(head.as_bytes())
        };
        assert_eq!(length("65536"), Ok(65536));
        assert_eq!(length("65537").unwrap_err().0, 413);
        app.desktop.close().await;
    });
}

#[test]
fn a_test_of_the_core_opens_no_bridge() {
    run(async {
        let app = served().await;
        app.desktop.close().await;
        app.desktop.start(&app.plugin.core).await;
        assert!(app.desktop.bridge.lock().await.is_none());
    });
}

#[test]
fn the_app_makes_only_its_calls_and_gets_the_state_or_the_error() {
    run(async {
        let app = served().await;
        let tdp = app.plugin.module(Name::Tdp);
        tdp.on("get_caps", |_, _| async { Ok(json!({"min": 5})) });
        assert_eq!(
            app.call("get_caps", json!([])).await,
            (200, json!({"min": 5}))
        );
        tdp.fails("get_caps", "TDP is busy.");
        assert_eq!(
            app.call("get_caps", json!([])).await,
            (409, json!("TDP is busy."))
        );
        assert!(app.events().is_empty()); // the core logs a module's refusal
        let hidden = json!("RPC is not available in Desktop Mode.");
        for method in ["set_active_app", "is_ready", "_unload", "nothing", ""] {
            assert_eq!(
                app.call(method, json!([])).await,
                (409, hidden.clone()),
                "{method}"
            );
        }
        // the app's own two take no arguments
        assert_eq!(app.call("desktop_context", json!([1])).await.1, hidden);
        assert_eq!(app.call("desktop_get_logs", json!([1])).await.1, hidden);
        let invalid = (409, json!("Invalid RPC request."));
        assert_eq!(app.call("get_caps", json!(vec![1; 13])).await, invalid);
        assert_ne!(app.call("get_caps", json!(vec![1; 12])).await, invalid);
        assert_eq!(app.call("get_caps", json!({})).await, invalid);
        let request = app.request(r#"{"method":5,"args":[]}"#, &[]);
        assert_eq!(app.send(&request).await, invalid);
        assert_eq!(app.call("get_caps", json!([1, 2, 3])).await.0, 409);
        assert!(app.events().iter().all(|event| event == "rpc_rejected"));
        tdp.on("get_caps", |_, _| async { panic!("expected in this test") });
        let (status, _) = app.call("get_caps", json!([])).await;
        assert!([409, 500].contains(&status));
        app.desktop.close().await;
    });
}

#[test]
fn the_app_learns_the_game_the_panel_reported() {
    run(async {
        let app = served().await;
        app.plugin.root.write("proc/55/comm", "reaper\n");
        let (_, context) = app.call("desktop_context", json!([])).await;
        assert_eq!(context["gamescope"], json!(false));
        app.plugin.root.write("proc/1234/comm", "gamescope-wl\n");
        app.plugin.root.write(
            "proc/55/cmdline",
            "/x/reaper\0SteamLaunch\0AppId=70\0--\0game",
        );
        let (status, context) = app.call("desktop_context", json!([])).await;
        assert_eq!((status, &context["gamescope"]), (200, &json!(true)));
        let scanned = crate::core::active_app::scan(&app.plugin.root.root());
        assert_eq!(context["app_id"], json!(scanned));
        let panel = app
            .plugin
            .core
            .call(Source::Decky, "set_active_app", vec![json!("620")]);
        assert_eq!(panel.await.unwrap()["ok"], json!(true));
        let (_, context) = app.call("desktop_context", json!([])).await;
        assert_eq!(context["app_id"], json!("620"));
        // a conflict closes the plugin: there is no game to set anything for
        let other = app.plugin.root.0.join("plugins/LeGoTDP");
        std::fs::create_dir(other).unwrap();
        tokio::time::sleep(Duration::from_secs(6)).await; // scanned every five
        assert_eq!(app.plugin.core.status()["blocked"], json!(true));
        assert_eq!(app.plugin.core.reported_game().as_deref(), Some("620"));
        let (_, context) = app.call("desktop_context", json!([])).await;
        assert_eq!(context["app_id"], json!(""));
        app.desktop.close().await;
    });
}

#[test]
fn the_app_reads_the_log_until_the_plugin_stops() {
    run(async {
        let app = served().await;
        let (status, log) = app.call("desktop_get_logs", json!([])).await;
        assert_eq!(status, 200);
        for key in ["events", "warnings", "available_sources"] {
            assert!(log[key].is_array(), "{key}");
        }
        app.plugin.core.closing().request();
        let stopping = "Companion is stopping. Reconnect after startup.";
        let answer = app.call("desktop_get_logs", json!([])).await;
        assert_eq!(answer, (409, json!(stopping)));
        app.desktop.close().await;
    });
}

#[test]
fn only_the_plugin_on_the_real_system_opens_its_bridge() {
    run(async {
        for real in [true, false] {
            let plugin = Fakes::new();
            #[cfg(unix)]
            install::payload(&plugin.root, "one");
            let mut env = plugin.core.env.clone();
            if real {
                env.root = crate::core::root::Root::system();
            }
            let modules = plugin.modules.iter().map(|m| m.clone() as Rc<dyn Module>);
            let core = Core::new(env, modules.collect());
            let desktop = Desktop::new(&core.env);
            desktop.start(&core).await;
            assert_eq!(desktop.bridge.lock().await.is_some(), real);
            desktop.close().await;
        }
    });
}

#[test]
fn a_slow_client_is_told_and_one_that_leaves_holds_nothing() {
    run(async {
        let app = served().await;
        let request = app.request(r#"{"method":"get_caps","args":[]}"#, &[]);
        for part in [10, request.len() - 2] {
            let mut stream = app.connect().await;
            stream.write_all(&request.as_bytes()[..part]).await.unwrap();
            let (status, text) = answer(&mut stream).await; // five paused seconds
            let late = "Request timed out. Refresh before retrying a change.";
            assert_eq!((status, text), (408, json!(late)));
        }
        let endless = "x".repeat(super::MAX_HEADERS);
        assert_eq!(app.send(&endless).await.0, 400);
        assert_eq!(app.events(), ["request_deadline", "malformed_request"]);
        // the headers may take up all they are allowed, and no more
        let body = r#"{"method":"desktop_context","args":[]}"#;
        let empty = app.request(body, &[("X-Pad", "x")]).len() - body.len() - 1;
        for (over, status) in [(0, 200), (1, 400)] {
            let pad = "x".repeat(super::MAX_HEADERS + over - empty);
            let request = app.request(body, &[("X-Pad", &pad)]);
            assert_eq!(app.send(&request).await.0, status, "{over}");
        }
        // as many connections as it takes, and the next is closed at once
        let mut clients = vec![];
        for _ in 0..MAX_CLIENTS {
            clients.push(app.connect().await);
        }
        while app.bridge.clients.get() < MAX_CLIENTS {
            tokio::task::yield_now().await;
        }
        let mut more = app.connect().await;
        assert!(!matches!(more.read(&mut [0; 9]).await, Ok(1..)));
        assert_eq!(app.events().last().unwrap(), "client_capacity_rejected");
        drop(clients);
        while app.bridge.clients.get() > 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(app.call("desktop_context", json!([])).await.0, 200);
        app.desktop.close().await;
    });
}

#[test]
fn calls_go_on_without_their_client_and_only_so_many_at_once() {
    run(async {
        let app = served().await;
        let (go, done) = (Rc::new(Semaphore::new(0)), Rc::new(Cell::new(0)));
        let script = (go.clone(), done.clone());
        // a call the core does not queue, so that all of them run at once
        app.plugin
            .module(Name::Fan)
            .on("fan_get_state", move |_, _| {
                let (go, done) = script.clone();
                async move {
                    go.acquire().await.unwrap().forget();
                    done.set(done.get() + 1);
                    Ok(json!({}))
                }
            });
        let app = Rc::new(app);
        let calls: Vec<_> = (0..MAX_CLIENTS)
            .map(|_| {
                let app = app.clone();
                tokio::task::spawn_local(async move { app.call("fan_get_state", json!([])).await })
            })
            .collect();
        for call in calls {
            assert_eq!(call.await.unwrap().0, 408); // after RPC_LIMIT
        }
        assert_eq!((app.bridge.operations.get(), done.get()), (MAX_CLIENTS, 0));
        let refused = app.call("desktop_context", json!([])).await;
        let many = "Too many pending requests. Wait and refresh.";
        assert_eq!(refused, (429, json!(many)));
        assert_eq!(
            app.events(),
            ["rpc_deadline", "operation_capacity_rejected"]
        );
        // the end of the bridge does not end them either
        app.desktop.close().await;
        go.add_permits(MAX_CLIENTS);
        tokio::time::sleep(RPC_LIMIT).await;
        assert_eq!((app.bridge.operations.get(), done.get()), (0, MAX_CLIENTS));
    });
}

#[test]
fn the_end_of_the_bridge_ends_its_connections_at_once() {
    run(async {
        let app = served().await;
        let mut idle = app.connect().await;
        while app.bridge.clients.get() == 0 {
            tokio::task::yield_now().await;
        }
        let before = tokio::time::Instant::now();
        app.desktop.close().await;
        assert!(!matches!(idle.read(&mut [0; 9]).await, Ok(1..)));
        assert!(before.elapsed() < Duration::from_secs(1));
        assert!(app.desktop.bridge.lock().await.is_none());
        let late = TcpStream::connect(&app.bridge.host).await;
        assert!(late.is_err());
        // nothing starts again while the plugin stops
        app.plugin.core.closing().request();
        app.desktop.serve(&app.plugin.core).await;
        assert!(app.desktop.bridge.lock().await.is_none());
    });
}

#[test]
fn every_token_is_new_and_compared_whole() {
    let (a, b) = (new_token().unwrap(), new_token().unwrap());
    for token in [&a, &b] {
        // what the app accepts
        let legal = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
        assert!(token.len() == 43 && token.chars().all(legal), "{token}");
    }
    assert_ne!(a, b);
    assert!(same(&a, &a) && same("", ""));
    assert!(!same("ab", "ba") && !same("aabb", "bbaa")); // differences that cancel out
    for other in [&*b, "", &a[1..], &a[..42], &format!("{a}x")] {
        assert!(!same(&a, other));
    }
}

#[cfg(unix)]
mod install {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::PathBuf;

    use super::*;
    use crate::core::Account;
    use crate::core::testing::{Scratch, env};
    use crate::desktop::install::DesktopInstall;

    const APP: &str = "legiongo2companion";
    const PLUGIN: &str = "plugins/LegionGo2Companion";
    const PRIVATE: &str = "home/deck/.local/share/legiongo2companion";
    const MENU: &str = "home/deck/.local/share/applications/legiongo2companion.desktop";
    const AUTOSTART: &str = "home/deck/.config/autostart/legiongo2companion.desktop";
    const ORIGIN: &str = "http://127.0.0.1:42424";

    /// The app's part of a plugin package.
    pub fn payload(root: &Scratch, build: &str) {
        let program = format!("\x7fELF\x02\x01{build}");
        let files = json!({APP: {"sha256": dk::fs::sha256(program.as_bytes())}});
        let manifest = json!({"platform": "linux-x86_64", "executable": APP, "files": files});
        root.write(&format!("{PLUGIN}/dist/desktop/{APP}"), &program);
        root.write(
            &format!("{PLUGIN}/dist/desktop/native-manifest.json"),
            &manifest.to_string(),
        );
        let launcher = include_str!("../../../desktop/launch.py");
        root.write(&format!("{PLUGIN}/desktop/launch.py"), launcher);
        root.write(&format!("{PLUGIN}/desktop/icon.svg"), "<svg/>");
    }

    pub struct Home {
        pub root: Scratch,
        env: crate::core::Env,
    }

    impl Home {
        pub fn new() -> Self {
            let root = Scratch::new();
            payload(&root, "one");
            let env = env(&root);
            Self { root, env }
        }
        fn account(&self) -> &Account {
            self.env.account.as_ref().unwrap()
        }
        fn app(&self) -> DesktopInstall {
            DesktopInstall::new(self.env.plugin.clone(), self.account()).unwrap()
        }
        pub fn install(&self) -> Result<(), dk::Error> {
            self.app().install(ORIGIN, "secret-token", &self.env.diag)
        }
        fn path(&self, path: &str) -> PathBuf {
            self.root.0.join(path)
        }
        /// Every file below home.
        pub fn files(&self) -> Vec<String> {
            let home = self.path("home/deck");
            let (mut folders, mut files) = (vec![home.clone()], vec![]);
            while let Some(folder) = folders.pop() {
                for entry in fs::read_dir(folder).unwrap().flatten() {
                    match entry.file_type().unwrap().is_dir() {
                        true => folders.push(entry.path()),
                        false => files.push(entry.path()),
                    }
                }
            }
            let short = |file: PathBuf| file.strip_prefix(&home).unwrap().display().to_string();
            let mut files: Vec<String> = files.into_iter().map(short).collect();
            files.sort();
            files
        }
        fn mode(&self, path: &str, mode: u32) {
            fs::set_permissions(self.path(path), Permissions::from_mode(mode)).unwrap();
        }
    }

    #[test]
    fn the_app_gets_a_private_copy_a_launcher_entries_and_the_session() {
        let home = Home::new();
        home.install().unwrap();
        let private = home.path(PRIVATE);
        let files = [APP, "icon.svg", "launch.py", "runtime.json", "session.json"];
        let mut all: Vec<String> = files.map(|f| format!(".local/share/{APP}/{f}")).into();
        all.push(format!(".config/autostart/{APP}.desktop"));
        all.push(format!(".local/share/applications/{APP}.desktop"));
        all.sort();
        assert_eq!(home.files(), all);
        let account = home.account();
        let check = |path: &std::path::Path, mode: u32| {
            let info = fs::metadata(path).unwrap();
            let is = (info.uid(), info.gid(), info.mode() & 0o7777);
            assert_eq!(is, (account.uid, account.gid, mode), "{path:?}");
        };
        check(&private, 0o700);
        check(&private.join(APP), 0o700);
        for file in &files[1..] {
            check(&private.join(file), 0o600); // only the user reads the token
        }
        let json = |name: &str| -> Value {
            serde_json::from_slice(&fs::read(private.join(name)).unwrap()).unwrap()
        };
        let session = json("session.json");
        assert_eq!(
            (&session["origin"], &session["token"]),
            (&json!(ORIGIN), &json!("secret-token"))
        );
        let runtime = json("runtime.json");
        let program = fs::read(private.join(APP)).unwrap();
        assert_eq!(
            runtime["executable_sha256"],
            json!(dk::fs::sha256(&program))
        );
        assert_eq!(runtime["bundle"], json!(private.to_str()));
        assert_eq!(runtime["plugin"], json!(home.env.plugin.to_str()));
        let exec = format!("Exec=/usr/bin/python3 \"{}/launch.py\"", private.display());
        let menu = home.root.read(MENU);
        assert!(menu.contains(&format!("{exec}\n")) && menu.contains("StartupNotify=true"));
        let autostart = home.root.read(AUTOSTART);
        assert!(autostart.contains(&format!("{exec} --tray\n")));
        assert!(autostart.contains("OnlyShowIn=KDE;\nNoDisplay=true\n"));
        assert!(!format!("{:?}", home.env.diag.records()).contains("secret-token"));
    }

    #[test]
    fn a_home_with_special_characters_is_quoted_and_a_useless_one_refused() {
        let home = Home::new();
        let mut account = home.account().clone();
        account.home = home.path("home/a\"b$c`d\\e%f");
        fs::create_dir(&account.home).unwrap();
        let app = DesktopInstall::new(home.env.plugin.clone(), &account).unwrap();
        app.install(ORIGIN, "t", &home.env.diag).unwrap();
        let menu = account
            .home
            .join(".local/share/applications/legiongo2companion.desktop");
        let menu = fs::read_to_string(menu).unwrap();
        assert!(
            menu.contains("/home/a\\\"b\\$c\\`d\\\\e%%f/.local/share/"),
            "{menu}"
        );
        for (path, uid) in [("/home/a\nb", 1000), ("home/deck", 1000), ("/root", 0)] {
            (account.home, account.uid) = (path.into(), uid);
            assert!(DesktopInstall::new(home.env.plugin.clone(), &account).is_none());
        }
    }

    #[test]
    fn an_unchanged_copy_stays_and_any_other_is_replaced() {
        let home = Home::new();
        let copy = home.path(PRIVATE).join(APP);
        let install = || {
            home.install().unwrap();
            let info = fs::metadata(&copy).unwrap();
            assert_eq!(info.mode() & 0o7777, 0o700);
            info.ino()
        };
        // held open, so that its number is not used again
        let held = |_: &()| fs::File::open(&copy).unwrap();
        let first = install();
        let _first = held(&());
        assert_eq!(install(), first); // an open app is left alone
        home.mode(&format!("{PRIVATE}/{APP}"), 0o755);
        let second = install();
        let _second = held(&());
        assert_ne!(second, first);
        fs::write(&copy, "changed").unwrap();
        let third = install();
        let _third = held(&());
        assert_ne!(third, second);
        payload(&home.root, "two");
        assert_ne!(install(), third);
        assert!(fs::read(&copy).unwrap().ends_with(b"two"));
        fs::remove_file(&copy).unwrap();
        symlink(home.path(PLUGIN).join("dist/desktop").join(APP), &copy).unwrap();
        assert!(home.install().is_err()); // never through a link
    }

    #[test]
    fn a_pipe_in_the_place_of_the_copy_is_refused_unread() {
        use nix::sys::stat::Mode;
        let home = Home::new();
        home.install().unwrap();
        let copy = home.path(PRIVATE).join(APP);
        fs::remove_file(&copy).unwrap();
        nix::unistd::mkfifo(&copy, Mode::S_IRWXU).unwrap();
        // nobody at its other end, unless the install waits for one
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let end = copy.clone();
        let rescue = std::thread::spawn(move || {
            let waited = finished.recv_timeout(Duration::from_secs(30)).is_err();
            waited.then(|| fs::OpenOptions::new().read(true).write(true).open(end))
        });
        let refused = home.install().unwrap_err();
        assert_eq!(refused.name(), dk::fs::UNSAFE_PATH, "{refused}");
        let _ = done.send(());
        assert!(rescue.join().unwrap().is_none(), "it waited");
        // held open, so that a read would find no end
        let mut open = fs::OpenOptions::new();
        let _pipe = open.read(true).write(true).open(&copy).unwrap();
        let refused = home.install().unwrap_err();
        assert_eq!(refused.name(), dk::fs::UNSAFE_PATH, "{refused}");
    }

    #[test]
    fn a_folder_is_safe_only_as_roots_or_the_users() {
        let home = Home::new();
        let (app, user) = (home.app(), home.account().uid);
        let mut info = nix::sys::stat::stat(&home.path("home/deck")).unwrap();
        info.st_mode = 0o40755;
        for (owner, safe) in [(0, true), (user, true), (user + 1, false)] {
            info.st_uid = owner;
            assert_eq!(app.safe(&info), safe, "{owner}");
        }
    }

    #[test]
    fn only_the_folder_with_the_token_is_closed_to_others() {
        let home = Home::new();
        let mode = |path: &str| fs::metadata(home.path(path)).unwrap().mode() & 0o777;
        home.install().unwrap();
        for path in [".local", ".local/share", ".config", ".config/autostart"] {
            assert_eq!(mode(&format!("home/deck/{path}")), 0o755, "{path}");
        }
        home.mode(PRIVATE, 0o755);
        home.install().unwrap();
        assert_eq!(mode(PRIVATE), 0o700);
        assert_eq!(mode("home/deck/.local/share/applications"), 0o755);
    }

    /// No file is said to be there when the disk may not have kept it.
    #[test]
    fn a_disk_that_fails_at_any_step_is_told() {
        use dk::fs::fault;
        let home = Home::new();
        fault::record();
        home.install().unwrap();
        let steps = fault::steps();
        fault::clear();
        assert!(steps.contains(&fault::Step::SyncFolder));
        for (k, step) in steps.iter().enumerate() {
            let home = Home::new();
            fault::fail_at_step(k, fault::EIO);
            let result = home.install();
            fault::clear();
            let skipped = ["app_shortcut_install_failed", "autostart_install_failed"];
            let logged = skipped.iter().any(|e| home.env.diag.find(e).is_some());
            assert!(result.is_err() || logged, "{k}: {step:?}");
            home.install().unwrap();
        }
    }

    #[test]
    #[ignore = "needs root, to give files away"]
    fn owners_a_file_of_roots_becomes_the_users_again() {
        use std::os::unix::fs::chown;
        let home = Home::new();
        home.install().unwrap();
        let user = home.account().uid;
        assert_ne!(user, 0);
        let files = [APP, "session.json"].map(|name| home.path(PRIVATE).join(name));
        for file in &files {
            chown(file, Some(0), Some(0)).unwrap();
        }
        home.install().unwrap(); // else the app could not read its token
        for file in &files {
            let info = fs::metadata(file).unwrap();
            assert_eq!((info.uid(), info.gid()), (user, home.account().gid));
        }
    }

    #[test]
    fn a_damaged_or_unsafe_program_is_not_published() {
        let home = Home::new();
        let program = format!("{PLUGIN}/dist/desktop/{APP}");
        let refused = |text: &str| {
            let refused = home.install().unwrap_err();
            assert_eq!((refused.message(), home.files()), (text, vec![]));
        };
        home.mode(&program, 0o666);
        refused("Unsafe native Desktop executable.");
        home.mode(&program, 0o755);
        home.root.write(&program, "\x7fELF\x02\x01other");
        refused("Native Desktop payload checksum mismatch.");
        let manifest = format!("{PLUGIN}/dist/desktop/native-manifest.json");
        home.root.write(&manifest, "{}");
        refused("Unsupported native Desktop payload.");
        for (key, other) in [("platform", "linux-aarch64"), ("executable", "other")] {
            payload(&home.root, "one");
            let mut changed: Value = serde_json::from_str(&home.root.read(&manifest)).unwrap();
            changed[key] = json!(other);
            home.root.write(&manifest, &changed.to_string());
            refused("Unsupported native Desktop payload.");
        }
        payload(&home.root, "one");
        fs::rename(home.path(&program), home.path("elsewhere")).unwrap();
        symlink(home.path("elsewhere"), home.path(&program)).unwrap();
        assert!(home.install().is_err() && home.files().is_empty());
    }

    #[test]
    fn root_follows_no_link_and_no_folder_others_can_change() {
        let home = Home::new();
        fs::create_dir(home.path("outside")).unwrap();
        symlink(home.path("outside"), home.path("home/deck/.local")).unwrap();
        assert!(home.install().is_err() && home.app().remove(true).is_err());
        assert_eq!(fs::read_dir(home.path("outside")).unwrap().count(), 0);
        fs::remove_file(home.path("home/deck/.local")).unwrap();
        fs::create_dir(home.path("home/deck/.local")).unwrap();
        home.mode("home/deck/.local", 0o777);
        let refused = home.install().unwrap_err();
        assert_eq!(refused.message(), "Unsafe Desktop installation directory.");
        home.mode("home/deck/.local", 0o755);
        home.install().unwrap();
    }

    #[test]
    fn a_file_of_the_users_stays_and_never_takes_the_app_away() {
        for (entry, event) in [
            (MENU, "app_shortcut_install_failed"),
            (AUTOSTART, "autostart_install_failed"),
        ] {
            let home = Home::new();
            let theirs = "[Desktop Entry]\nName=Mine\n";
            home.root.write(entry, theirs);
            home.install().unwrap();
            assert!(home.path(PRIVATE).join("session.json").is_file());
            assert!(home.env.diag.find(event).is_some());
            home.app().remove(true).unwrap();
            assert_eq!(home.root.read(entry), theirs);
            assert_eq!(home.files().len(), 1);
        }
        let home = Home::new();
        home.root.write(&format!("{PRIVATE}/session.json"), "{}");
        let refused = home.install().unwrap_err();
        assert!(refused.message().starts_with("An unrecognized file"));
    }

    #[test]
    fn a_stop_removes_the_session_and_an_uninstall_everything() {
        let home = Home::new();
        home.app().remove(true).unwrap(); // nothing there, nothing made
        assert_eq!(fs::read_dir(home.path("home/deck")).unwrap().count(), 0);
        home.install().unwrap();
        let mut left = home.files();
        home.app().remove(false).unwrap();
        left.retain(|file| !file.ends_with("session.json"));
        assert_eq!(home.files(), left);
        home.app().remove(true).unwrap();
        assert!(home.files().is_empty() && !home.path(PRIVATE).exists());
        // an entry an editor rewrote is still ours; what the user put beside the app is not
        home.install().unwrap();
        let entry: String = home.root.read(MENU);
        let entry = entry.lines().filter(|line| !line.starts_with('#'));
        let entry: Vec<&str> = entry.collect();
        home.root.write(MENU, &entry.join("\n"));
        home.root.write(&format!("{PRIVATE}/notes.txt"), "mine");
        home.app().remove(true).unwrap();
        assert_eq!(home.files(), [format!(".local/share/{APP}/notes.txt")]);
    }

    #[test]
    fn one_file_that_cannot_be_removed_keeps_no_other() {
        run(async {
            let plugin = Fakes::new();
            payload(&plugin.root, "one");
            let desktop = Desktop::new(&plugin.core.env);
            desktop.serve(&plugin.core).await;
            let runtime = plugin.root.0.join(PRIVATE).join("runtime.json");
            fs::remove_file(&runtime).unwrap();
            fs::create_dir(&runtime).unwrap();
            desktop.uninstall().await;
            let left = fs::read_dir(plugin.root.0.join(PRIVATE)).unwrap();
            assert_eq!(left.count(), 1);
            assert!(!plugin.root.0.join(MENU).exists() && !plugin.root.0.join(AUTOSTART).exists());
            let event = plugin.core.env.diag.find("cleanup_failed").unwrap();
            assert_eq!(event["context"]["stage"], json!("uninstall"));
        });
    }

    #[test]
    fn a_start_and_a_stop_at_once_leave_no_session() {
        run(async {
            let plugin = Fakes::new();
            payload(&plugin.root, "one");
            let desktop = Desktop::new(&plugin.core.env);
            let session = plugin.root.0.join(PRIVATE).join("session.json");
            tokio::join!(desktop.serve(&plugin.core), desktop.close());
            assert!(!session.exists() && desktop.bridge.lock().await.is_none());
            tokio::join!(desktop.serve(&plugin.core), desktop.serve(&plugin.core));
            let token = desktop.bridge.lock().await.as_ref().unwrap().token.clone();
            assert!(fs::read_to_string(&session).unwrap().contains(&token)); // started once
            desktop.close().await;
            desktop.uninstall().await; // as Decky stops it, also before an update
            assert!(!plugin.root.0.join(PRIVATE).exists());
        });
    }

    #[test]
    fn without_its_files_there_is_no_bridge() {
        run(async {
            let plugin = Fakes::new();
            let desktop = Desktop::new(&plugin.core.env);
            desktop.serve(&plugin.core).await;
            assert!(desktop.bridge.lock().await.is_none());
            assert!(plugin.core.env.diag.find("frontend_unavailable").is_some());
        });
    }

    #[test]
    fn the_shipped_launcher_carries_our_mark_where_it_is_looked_for() {
        let launcher = include_str!("../../../desktop/launch.py");
        assert!(launcher.find("LegionGo2Companion managed Desktop") < Some(4000));
    }
}
