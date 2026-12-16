// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The Desktop app's connection (a local HTTP bridge to the same calls), its shortcuts and its launcher.

mod install;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use crate::core::{Core, Env, Source};
use crate::diag::shown;
use crate::report::logs::{MAX_EVENTS, read_events};
use crate::rpcs::{self, Table};
use install::{APP_ID, DesktopInstall};

const MAX_BODY: usize = 64 * 1024;
const MAX_HEADERS: usize = 8192;
const MAX_CLIENTS: usize = 24;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const RPC_TIMEOUT: Duration = Duration::from_secs(150);
const KDIALOG_TIMEOUT: Duration = Duration::from_secs(30);

const DESKTOP_RPC_ALLOWLIST_JSON: &str = include_str!("../../desktop/native/rpc-methods.json");

fn is_allowed_desktop_rpc(method: &str) -> bool {
    static ALLOWLIST: OnceLock<BTreeSet<String>> = OnceLock::new();
    let allowed = ALLOWLIST.get_or_init(|| {
        serde_json::from_str::<Vec<String>>(DESKTOP_RPC_ALLOWLIST_JSON)
            .expect("bundled desktop/native/rpc-methods.json is valid JSON")
            .into_iter()
            .collect()
    });
    allowed.contains(method)
}

const BASE64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Encode 32 bytes as 43-character URL-safe base64 without padding (matches `secrets.token_urlsafe(32)`
/// and `rpcclient.cpp`'s `^[A-Za-z0-9_-]{43}$` capability regex).
fn encode_base64url_32(raw: &[u8; 32]) -> String {
    let mut out = String::with_capacity(43);
    for chunk in raw.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64URL[((n >> 18) & 0x3F) as usize] as char);
        out.push(BASE64URL[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64URL[((n >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(BASE64URL[(n & 0x3F) as usize] as char);
        }
    }
    out
}

fn new_token() -> String {
    #[cfg(unix)]
    {
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let mut raw = [0u8; 32];
            if f.read_exact(&mut raw).is_ok() {
                return encode_base64url_32(&raw);
            }
        }
    }
    static FALLBACK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let hex = dk::fs::sha256(format!("desktop-{seq}-{now}-{}", std::process::id()).as_bytes());
    let mut raw = [0u8; 32];
    for (i, slot) in raw.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0);
    }
    encode_base64url_32(&raw)
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    if ab.len() != bb.len() {
        return false;
    }
    ab.iter()
        .zip(bb.iter())
        .fold(0u8, |acc, (&x, &y)| acc | (x ^ y))
        == 0
}

struct BridgeState {
    port: u16,
    token: String,
    closing: Arc<AtomicBool>,
    stop: Arc<Notify>,
    clients: Arc<AtomicUsize>,
}

/// The bridge and what it installed for the user.
pub struct Desktop {
    state: RefCell<Option<BridgeState>>,
    install: Option<DesktopInstall>,
}

impl Desktop {
    /// Nothing is opened before [`Desktop::start`].
    pub fn new(env: &Env) -> Self {
        let install = env.account.as_ref().and_then(|acc| {
            if acc.uid == 0 {
                return None;
            }
            DesktopInstall::new(env.plugin.clone(), acc.home.clone(), acc.uid, acc.gid).ok()
        });
        Self {
            state: RefCell::new(None),
            install,
        }
    }

    /// Serve the app: after the modules had their turn, also while a conflict keeps the plugin closed. Calls go through
    /// [`crate::rpcs::Table::answer`] with [`crate::core::Source::Desktop`]. A failure is logged, nothing more.
    pub async fn start(&self, core: &Rc<Core>) {
        if self.state.borrow().is_some() || core.closing().requested() {
            return;
        }
        // In test roots, skip binding a host TCP socket unless explicitly started in desktop tests.
        if core.env.root.path("") != std::path::Path::new("/") {
            return;
        }
        let listener = match TcpListener::bind(("127.0.0.1", 0)).await {
            Ok(l) => l,
            Err(exc) => {
                core.env
                    .diag
                    .event("desktop", "bridge_start_failed")
                    .warning()
                    .error(&dk::Error::from(exc))
                    .log();
                return;
            }
        };
        if core.closing().requested() {
            return;
        }
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        let token = new_token();
        let origin = format!("http://127.0.0.1:{port}");
        let closing = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(Notify::new());
        let clients = Arc::new(AtomicUsize::new(0));

        if let Some(ref i) = self.install {
            let i_clone = i.clone();
            let orig = origin.clone();
            let tok = token.clone();
            let diag = core.env.diag.clone();
            if let Err(exc) = dk::blocking(move || i_clone.install(&orig, &tok, Some(&diag))).await
            {
                core.env
                    .diag
                    .event("desktop", "install_failed")
                    .warning()
                    .error(&exc)
                    .log();
                return;
            }
            if core.closing().requested() {
                let i_rm = i.clone();
                let _ = dk::blocking(move || {
                    i_rm.remove(false);
                    Ok(())
                })
                .await;
                return;
            }
        }

        let table = Rc::new(rpcs::table(core));
        let core_c = core.clone();
        let tok_c = token.clone();
        let closing_c = closing.clone();
        let stop_c = stop.clone();
        let clients_c = clients.clone();
        tokio::task::spawn_local(async move {
            accept_loop(
                listener, port, tok_c, core_c, table, closing_c, stop_c, clients_c,
            )
            .await;
        });

        *self.state.borrow_mut() = Some(BridgeState {
            port,
            token,
            closing,
            stop,
            clients,
        });
    }

    /// The plugin stops: end the bridge and remove the session file.
    pub async fn close(&self) {
        if let Some(s) = self.state.borrow_mut().take() {
            s.closing.store(true, Ordering::SeqCst);
            s.stop.notify_waiters();
        }
        if let Some(inst) = self.install.clone() {
            let _ = dk::blocking(move || {
                inst.remove(false);
                Ok(())
            })
            .await;
        }
    }

    /// The plugin is uninstalled: remove the shortcuts too, keeping the running binary intact (DESK 2).
    pub async fn uninstall(&self) {
        if let Some(s) = self.state.borrow_mut().take() {
            s.closing.store(true, Ordering::SeqCst);
            s.stop.notify_waiters();
        }
        if let Some(inst) = self.install.clone() {
            let _ = dk::blocking(move || {
                inst.remove(true);
                Ok(())
            })
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn accept_loop(
    listener: TcpListener,
    port: u16,
    token: String,
    core: Rc<Core>,
    table: Rc<Table>,
    closing: Arc<AtomicBool>,
    stop: Arc<Notify>,
    clients: Arc<AtomicUsize>,
) {
    loop {
        let stream = tokio::select! {
            _ = stop.notified() => return,
            res = listener.accept() => match res {
                Ok((s, _)) => s,
                Err(_) => continue,
            }
        };
        if closing.load(Ordering::SeqCst) {
            return;
        }
        if clients.load(Ordering::SeqCst) >= MAX_CLIENTS {
            core.env
                .diag
                .event("desktop", "client_capacity_rejected")
                .warning()
                .repeat()
                .log();
            drop(stream);
            continue;
        }
        clients.fetch_add(1, Ordering::SeqCst);
        let tok = token.clone();
        let c = core.clone();
        let t = table.clone();
        let cl = closing.clone();
        let cnt = clients.clone();
        tokio::task::spawn_local(async move {
            handle_client(stream, port, &tok, &c, &t, &cl).await;
            cnt.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

async fn handle_client(
    mut stream: TcpStream,
    port: u16,
    token: &str,
    core: &Rc<Core>,
    table: &Rc<Table>,
    closing: &AtomicBool,
) {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_deadline = tokio::time::Instant::now() + READ_TIMEOUT;
    let header_end = loop {
        match tokio::time::timeout_at(header_deadline, stream.read(&mut tmp)).await {
            Ok(Ok(0)) => return,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_header_end(&buf) {
                    if pos > MAX_HEADERS {
                        let _ =
                            send_json(&mut stream, 400, &json!({"error": "Malformed request."}))
                                .await;
                        return;
                    }
                    break pos;
                }
                if buf.len() > MAX_HEADERS {
                    let _ =
                        send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
                    return;
                }
            }
            Ok(Err(_)) => return,
            Err(_) => {
                let _ = send_json(
                    &mut stream,
                    408,
                    &json!({"error": "Request timed out. Refresh before retrying a change."}),
                )
                .await;
                return;
            }
        }
    };

    let Ok(header_text) = std::str::from_utf8(&buf[..header_end]) else {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    };
    let mut lines = header_text.split("\r\n");
    let Some(req_line) = lines.next() else {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    };
    let parts: Vec<&str> = req_line.split(' ').collect();
    if parts.len() != 3 || parts[2] != "HTTP/1.1" {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    }
    let (verb, path) = (parts[0], parts[1]);

    let mut headers = BTreeMap::new();
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
            return;
        };
        let key = k.to_ascii_lowercase();
        if key.is_empty() || key.chars().any(char::is_whitespace) || headers.contains_key(&key) {
            let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
            return;
        }
        headers.insert(key, v.trim().to_owned());
    }

    let expected_host = format!("127.0.0.1:{port}");
    if headers.get("host").map(String::as_str) != Some(expected_host.as_str()) {
        let _ = send_json(&mut stream, 403, &json!({"error": "Unexpected host."})).await;
        return;
    }
    if headers.contains_key("transfer-encoding")
        || path.contains('?')
        || path.contains('#')
        || !matches!(
            headers.get("sec-fetch-site").map(String::as_str),
            None | Some("same-origin" | "none")
        )
    {
        let _ = send_json(
            &mut stream,
            403,
            &json!({"error": "Unexpected request source."}),
        )
        .await;
        return;
    }
    let len_str = headers
        .get("content-length")
        .map(String::as_str)
        .unwrap_or("0");
    if len_str.is_empty() || len_str.len() > 6 || !len_str.bytes().all(|b| b.is_ascii_digit()) {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    }
    let Ok(content_len) = len_str.parse::<usize>() else {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    };
    if content_len > MAX_BODY {
        let _ = send_json(&mut stream, 413, &json!({"error": "Request too large."})).await;
        return;
    }
    if verb != "POST" || path != "/rpc" {
        let _ = send_json(&mut stream, 404, &json!({"error": "Not found."})).await;
        return;
    }
    let expected_origin = format!("http://127.0.0.1:{port}");
    let expected_auth = format!("Bearer {token}");
    let auth_ok = headers
        .get("authorization")
        .is_some_and(|v| ct_eq(v, &expected_auth));
    if headers.get("origin").map(String::as_str) != Some(expected_origin.as_str()) || !auth_ok {
        let _ = send_json(
            &mut stream,
            403,
            &json!({"error": "Session expired. Reopen Legion Go Companion."}),
        )
        .await;
        return;
    }
    if headers.get("content-type").map(String::as_str) != Some("application/json")
        || content_len == 0
    {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    }

    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    let body_deadline = tokio::time::Instant::now() + READ_TIMEOUT;
    while body.len() < content_len {
        match tokio::time::timeout_at(body_deadline, stream.read(&mut tmp)).await {
            Ok(Ok(0)) => {
                let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
                return;
            }
            Ok(Ok(n)) => body.extend_from_slice(&tmp[..n]),
            Ok(Err(_)) => return,
            Err(_) => {
                let _ = send_json(
                    &mut stream,
                    408,
                    &json!({"error": "Request timed out. Refresh before retrying a change."}),
                )
                .await;
                return;
            }
        }
    }
    body.truncate(content_len);

    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    };
    let Some(obj) = payload.as_object() else {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    };
    if obj.len() != 2 || !obj.contains_key("method") || !obj.contains_key("args") {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    }
    let (Some(method), Some(args)) = (
        obj.get("method").and_then(Value::as_str),
        obj.get("args").and_then(Value::as_array),
    ) else {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    };
    if args.len() > 12 {
        let _ = send_json(&mut stream, 400, &json!({"error": "Malformed request."})).await;
        return;
    }
    if closing.load(Ordering::SeqCst) {
        let _ = send_json(
            &mut stream,
            409,
            &json!({"error": "Desktop connection closed. Reopen the app after Decky starts."}),
        )
        .await;
        return;
    }

    let dispatched =
        tokio::time::timeout(RPC_TIMEOUT, dispatch(core, table, method, args.clone())).await;
    match dispatched {
        Ok(Ok(result)) => {
            let _ = send_json(&mut stream, 200, &json!({"result": result})).await;
        }
        Ok(Err(msg)) => {
            let cut: String = msg.chars().take(1000).collect();
            let _ = send_json(&mut stream, 409, &json!({"error": cut})).await;
        }
        Err(_) => {
            let _ = send_json(
                &mut stream,
                408,
                &json!({"error": "Request timed out. Refresh before retrying a change."}),
            )
            .await;
        }
    }
}

async fn dispatch(
    core: &Rc<Core>,
    table: &Rc<Table>,
    method: &str,
    args: Vec<Value>,
) -> Result<Value, String> {
    if method == "desktop_get_logs" && args.is_empty() {
        let log_dir = core.env.root.path("var/log/legiongo2companion");
        let snap = dk::blocking(move || Ok(read_events(&log_dir, MAX_EVENTS).to_json()))
            .await
            .map_err(|e| shown(&e))?;
        return Ok(snap);
    }
    if method == "desktop_context" && args.is_empty() {
        let guard_blocked = match table.answer(Source::Desktop, "get_version", vec![]) {
            Some(fut) => match fut.await {
                Ok(v) => {
                    let state = v.get("state").unwrap_or(&v);
                    state.get("blocked") == Some(&Value::Bool(true))
                        || state
                            .get("error")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                }
                Err(_) => true,
            },
            None => false,
        };
        let root = core.env.root.clone();
        let (app_id, gamescope) = dk::blocking(move || {
            let app = if guard_blocked {
                String::new()
            } else {
                crate::core::active_app::scan(&root)
            };
            let gs = crate::core::device::processes(&root).any(|dir| {
                crate::core::root::read_text(&dir.join("comm"), 64)
                    .is_ok_and(|c| c == "gamescope-wl")
            });
            Ok((app, gs))
        })
        .await
        .map_err(|e| shown(&e))?;
        return Ok(json!({
            "app_id": app_id,
            "gamescope": gamescope,
        }));
    }
    if !is_allowed_desktop_rpc(method) {
        return Err("RPC is not available in Desktop Mode.".into());
    }
    let Some(answer) = table.answer(Source::Desktop, method, args) else {
        return Err("RPC is not available in Desktop Mode.".into());
    };
    let value = answer.await?;
    if let Some(obj) = value.as_object()
        && let Some(Value::Bool(ok)) = obj.get("ok")
    {
        if *ok {
            return Ok(obj.get("state").cloned().unwrap_or(Value::Null));
        }
        let err = obj
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Companion couldn't complete this. Try again.");
        return Err(err.to_owned());
    }
    Ok(value)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn send_json(stream: &mut TcpStream, status: u16, data: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(data).unwrap_or_else(|_| b"{}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} Response\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\r\n",
        body.len()
    );
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&body).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))?
}

fn read_private_json(path: &Path) -> Result<Value, String> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("Could not open Desktop configuration: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|_| "Invalid Desktop file permissions.".to_owned())?;
    if !meta.is_file() || meta.len() > 4096 {
        return Err("Invalid Desktop file permissions.".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != nix::unistd::geteuid().as_raw() || (meta.mode() & 0o077) != 0 {
            return Err("Invalid Desktop file permissions.".to_owned());
        }
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(4097)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Could not read Desktop configuration: {e}"))?;
    let val: Value =
        serde_json::from_slice(&buf).map_err(|_| "Invalid Desktop configuration.".to_owned())?;
    if !val.is_object() {
        return Err("Invalid Desktop configuration.".to_owned());
    }
    Ok(val)
}

pub(crate) fn validate_launch_dir(dir: &Path, tray: bool) -> Result<Vec<String>, String> {
    let config = read_private_json(&dir.join("runtime.json"))?;
    let bundle = config
        .get("bundle")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| "Invalid native application location.".to_owned())?;
    let expected = config
        .get("executable_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let valid_sha = expected.len() == 64
        && expected
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !bundle.is_absolute() || !valid_sha {
        return Err("Invalid native application location.".to_owned());
    }
    let executable = bundle.join(APP_ID);
    let meta = fs::symlink_metadata(&executable)
        .map_err(|_| "Native application is missing.".to_owned())?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("Native application is missing.".to_owned());
    }
    let bytes = fs::read(&executable).map_err(|_| "Native application is missing.".to_owned())?;
    if dk::fs::sha256(&bytes) != expected {
        return Err(
            "Native application changed. Restart Companion to refresh its registration.".to_owned(),
        );
    }
    let mut argv = vec![
        executable.to_string_lossy().into_owned(),
        "--backend-session".to_owned(),
        dir.join("session.json").to_string_lossy().into_owned(),
    ];
    if tray {
        argv.push("--tray".to_owned());
    }
    Ok(argv)
}

fn show_launch_error(message: &str) -> i32 {
    let shown_gui = match Command::new("kdialog").args(["--error", message]).spawn() {
        Ok(mut child) => {
            let deadline = Instant::now() + KDIALOG_TIMEOUT;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break true,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            break true;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => break false,
                }
            }
        }
        Err(_) => false,
    };
    if !shown_gui {
        eprintln!("{message}");
    }
    1
}

/// Opens the native app as the desktop user (`desktop-launch [--tray]`).
pub fn launch(args: &[String]) -> i32 {
    let tray = args.iter().any(|a| a == "--tray");
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/deck"));
    let dir = home.join(".local/share").join(APP_ID);
    let argv = match validate_launch_dir(&dir, tray) {
        Ok(a) => a,
        Err(msg) => {
            return show_launch_error(&format!(
                "Start Decky and Legion Go Companion, then reopen this app.\n{msg}"
            ));
        }
    };
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => show_launch_error(&format!(
            "Start Decky and Legion Go Companion, then reopen this app.\n{e}"
        )),
    }
}
