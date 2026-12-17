// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The Desktop app's side of the plugin: a local HTTP bridge to the same calls the panel makes, and the app's files
//! ([`install`]).
//!
//! The small part of HTTP it knows takes one request per connection, from this computer only, with the token from the
//! session file. A client that leaves or waits too long never ends a call that was let in.

#[cfg(unix)]
mod install;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Duration;

use dk::{Error, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, oneshot};
use tokio::time::{sleep, timeout};

use crate::core::{Core, Env, Source, Stop};
use crate::diag::{Diag, Key};
use crate::report::Once;
use crate::report::logs::read_events;
use crate::rpcs::{self, Table};

const MAX_BODY: usize = 64 * 1024;
const MAX_HEADERS: usize = 8192;
/// Connections at once, and calls at once: a call can outlive its connection.
const MAX_CLIENTS: usize = 24;
const IO_LIMIT: Duration = Duration::from_secs(5);
const RPC_LIMIT: Duration = Duration::from_secs(150);
/// Between two tries to accept after one failed (no free file descriptors, say).
const ACCEPT_PAUSE: Duration = Duration::from_secs(1);

/// The calls the app may make, besides its own two.
fn allowed(method: &str) -> bool {
    static METHODS: OnceLock<Vec<String>> = OnceLock::new();
    let methods = METHODS.get_or_init(|| {
        let text = include_str!("../../desktop/native/rpc-methods.json");
        serde_json::from_str(text).expect("a list of names")
    });
    methods.iter().any(|name| name == method)
}

/// 43 characters of URL-safe base64, as the app expects, from the kernel's random numbers.
fn new_token() -> Result<String, Error> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut raw = [0; 43];
    #[cfg(unix)]
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut raw)?;
    #[cfg(not(unix))] // a development host, where no app connects
    raw.copy_from_slice(&dk::fs::token(22).as_bytes()[..43]);
    Ok(raw
        .map(|byte| ALPHABET[usize::from(byte & 63)] as char)
        .iter()
        .collect())
}

/// `secrets.compare_digest`: takes as long wherever they differ.
fn same(a: &str, b: &str) -> bool {
    let differ = a
        .bytes()
        .zip(b.bytes())
        .fold(0, |all, (a, b)| all | (a ^ b));
    a.len() == b.len() && differ == 0
}

/// The bridge and what it installed for the user.
pub struct Desktop {
    /// The running bridge. The lock is held while one starts or ends, so that its files are written and removed in order.
    bridge: Mutex<Option<Rc<Bridge>>>,
    #[cfg(unix)]
    install: Option<install::DesktopInstall>,
    diag: Diag,
}

impl Desktop {
    /// Nothing is opened before [`Desktop::start`].
    pub fn new(env: &Env) -> Self {
        Self {
            bridge: Mutex::default(),
            #[cfg(unix)]
            install: env
                .account
                .as_ref()
                .and_then(|account| install::DesktopInstall::new(env.plugin.clone(), account)),
            diag: env.diag.clone(),
        }
    }

    /// Serve the app: after the modules had their turn, also while a conflict keeps the plugin closed. Calls go through
    /// [`crate::rpcs::Table::answer`] with [`crate::core::Source::Desktop`]. A failure is logged, nothing more.
    pub async fn start(&self, core: &Rc<Core>) {
        // the tests of the core open no socket
        if core.env.root.path("") == std::path::Path::new("/") {
            self.serve(core).await;
        }
    }

    async fn serve(&self, core: &Rc<Core>) {
        let mut running = self.bridge.lock().await;
        if running.is_some() || core.closing().requested() {
            return;
        }
        match self.open(core).await {
            Ok(bridge) => *running = Some(bridge),
            Err(e) => {
                let failed = self.diag.event("desktop", "frontend_unavailable");
                failed.warning().error(&e).log();
            }
        }
    }

    async fn open(&self, core: &Rc<Core>) -> Result<Rc<Bridge>, Error> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let bridge = Rc::new(Bridge {
            host: format!("127.0.0.1:{}", listener.local_addr()?.port()),
            token: new_token()?,
            table: rpcs::table(core),
            core: core.clone(),
            stop: Stop::default(),
            clients: Rc::default(),
            operations: Rc::default(),
            logs: Once::default(),
        });
        #[cfg(unix)]
        if let Some(install) = self.install.clone() {
            let origin = format!("http://{}", bridge.host);
            let (token, diag) = (bridge.token.clone(), self.diag.clone());
            dk::blocking(move || install.install(&origin, &token, &diag)).await?;
        }
        tokio::task::spawn_local(bridge.clone().accept(listener));
        Ok(bridge)
    }

    /// The plugin stops: end the bridge and remove the session file. The calls it let in go on; the core waits for them.
    pub async fn close(&self) {
        self.end(false).await;
    }

    /// The plugin is uninstalled, also before every update: remove the app too. An open one waits for an update to
    /// bring it back before it closes.
    pub async fn uninstall(&self) {
        self.end(true).await;
    }

    async fn end(&self, uninstall: bool) {
        let mut running = self.bridge.lock().await;
        if let Some(bridge) = running.take() {
            bridge.stop.request();
        }
        #[cfg(unix)]
        if let Some(install) = self.install.clone()
            && let Err(e) = dk::blocking(move || install.remove(uninstall)).await
        {
            let failed = self.diag.event("desktop", "cleanup_failed").warning();
            let stage = if uninstall { "uninstall" } else { "unload" };
            failed.with(Key::Stage, stage).error(&e).log();
        }
        #[cfg(not(unix))]
        let _ = uninstall;
    }
}

/// Counts one while it lives.
struct Counted(Rc<Cell<usize>>);

impl Counted {
    /// `None`: there are [`MAX_CLIENTS`] already.
    fn new(count: &Rc<Cell<usize>>) -> Option<Self> {
        (count.get() < MAX_CLIENTS).then(|| {
            count.set(count.get() + 1);
            Self(count.clone())
        })
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

/// A status and the error's text.
type Refusal = (u16, String);

fn malformed() -> Refusal {
    (400, "Malformed request.".into())
}

fn late<T>(_: T) -> Refusal {
    (
        408,
        "Request timed out. Refresh before retrying a change.".into(),
    )
}

/// One run of the bridge.
struct Bridge {
    host: String,
    token: String,
    core: Rc<Core>,
    table: Table,
    /// Ends the connections, not the calls.
    stop: Stop,
    clients: Rc<Cell<usize>>,
    operations: Rc<Cell<usize>>,
    logs: Once<Result<Value, Error>>,
}

impl Bridge {
    fn warn(&self, event: &str) -> crate::diag::Event {
        warning(&self.core.env.diag, event)
    }

    async fn accept(self: Rc<Self>, listener: TcpListener) {
        loop {
            let stream = tokio::select! {
                () = self.stop.wait() => return,
                stream = listener.accept() => stream,
            };
            match stream {
                Ok((stream, _)) => {
                    let Some(client) = Counted::new(&self.clients) else {
                        self.warn("client_capacity_rejected").log();
                        continue;
                    };
                    let me = self.clone();
                    tokio::task::spawn_local(async move {
                        let _client = client;
                        tokio::select! {
                            () = me.stop.wait() => {}
                            () = me.client(stream) => {}
                        }
                    });
                }
                Err(e) => {
                    self.warn("accept_failed").error(&e.into()).log();
                    tokio::select! {
                        () = self.stop.wait() => return,
                        () = sleep(ACCEPT_PAUSE) => {}
                    }
                }
            }
        }
    }

    async fn client(self: &Rc<Self>, mut stream: TcpStream) {
        let answer = match self.request(&mut stream).await {
            Ok((method, args)) => self.operation(method, args).await,
            Err((status, text)) => {
                match status {
                    400 => self.warn("malformed_request").log(),
                    408 => self.warn("request_deadline").log(),
                    _ => {}
                }
                Err((status, text))
            }
        };
        let (status, body) = match answer {
            Ok(result) => (200, json!({"result": result})),
            Err((status, text)) => (status, json!({"error": text})),
        };
        let body = body.to_string();
        let answer = format!(
            "HTTP/1.1 {status} Response\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\
             Connection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
             Cross-Origin-Resource-Policy: same-origin\r\n\r\n{body}",
            body.len()
        );
        // a client that went away gets no answer
        let _ = timeout(IO_LIMIT, async {
            stream.write_all(answer.as_bytes()).await?;
            stream.shutdown().await
        })
        .await;
    }

    /// Read a request; its method and arguments, of any type.
    async fn request(&self, stream: &mut TcpStream) -> Result<(Value, Value), Refusal> {
        let mut data = vec![];
        let end = timeout(IO_LIMIT, async {
            loop {
                if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    return (at + 4 <= MAX_HEADERS).then_some(at);
                }
                if data.len() >= MAX_HEADERS || !matches!(stream.read_buf(&mut data).await, Ok(1..))
                {
                    return None;
                }
            }
        });
        let end = end.await.map_err(late)?.ok_or_else(malformed)?;
        let mut body = data.split_off(end + 4);
        data.truncate(end);
        let length = self.headers(&data)?;
        let whole = timeout(IO_LIMIT, async {
            while body.len() < length {
                if !matches!(stream.read_buf(&mut body).await, Ok(1..)) {
                    return None;
                }
            }
            Some(())
        });
        whole.await.map_err(late)?.ok_or_else(malformed)?;
        let body = serde_json::from_slice(&body[..length]).map_err(|_| malformed())?;
        match body {
            Value::Object(mut body) if body.len() == 2 => {
                match (body.remove("method"), body.remove("args")) {
                    (Some(method), Some(args)) => Ok((method, args)),
                    _ => Err(malformed()),
                }
            }
            _ => Err(malformed()),
        }
    }

    /// Check all that comes before the body; its length.
    fn headers(&self, data: &[u8]) -> Result<usize, Refusal> {
        let text = std::str::from_utf8(data)
            .ok()
            .filter(|text| text.is_ascii());
        let mut lines = text.ok_or_else(malformed)?.split("\r\n");
        let first: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
        let &[verb, path, "HTTP/1.1"] = first.as_slice() else {
            return Err(malformed());
        };
        let mut headers = BTreeMap::new();
        for line in lines {
            let (key, value) = line.split_once(':').ok_or_else(malformed)?;
            let usable = !key.is_empty() && !key.contains(char::is_whitespace);
            if !usable
                || headers
                    .insert(key.to_ascii_lowercase(), value.trim())
                    .is_some()
            {
                return Err(malformed());
            }
        }
        let header = |key: &str| headers.get(key).copied();
        let rejected = |reason: &str| {
            self.warn("request_rejected")
                .with(Key::Reason, reason)
                .log()
        };
        if header("host") != Some(&self.host) {
            rejected("host");
            return Err((403, "Unexpected host.".into()));
        }
        if header("transfer-encoding").is_some()
            || path.contains(['?', '#'])
            || !matches!(
                header("sec-fetch-site"),
                None | Some("same-origin" | "none")
            )
        {
            return Err((403, "Unexpected request source.".into()));
        }
        let length = header("content-length").unwrap_or("0");
        if length.len() > 6 || !length.bytes().all(|digit| digit.is_ascii_digit()) {
            return Err(malformed());
        }
        let length = length.parse().map_err(|_| malformed())?;
        if length > MAX_BODY {
            return Err((413, "Request too large.".into()));
        }
        if (verb, path) != ("POST", "/rpc") {
            return Err((404, "Not found.".into()));
        }
        let ours = header("origin") == Some(&format!("http://{}", self.host));
        let token = format!("Bearer {}", self.token);
        if !ours || !same(header("authorization").unwrap_or_default(), &token) {
            rejected("session_or_origin");
            let text = "Session expired. Reopen Legion Go Companion.";
            return Err((403, text.into()));
        }
        if header("content-type") != Some("application/json") || length == 0 {
            return Err(malformed());
        }
        Ok(length)
    }

    /// Make the call. It goes on, and counts, also when its client is gone.
    async fn operation(self: &Rc<Self>, method: Value, args: Value) -> Result<Value, Refusal> {
        let Some(operation) = Counted::new(&self.operations) else {
            self.warn("operation_capacity_rejected").log();
            let text = "Too many pending requests. Wait and refresh.";
            return Err((429, text.into()));
        };
        let name = method
            .as_str()
            .filter(|name| allowed(name) || ["desktop_context", "desktop_get_logs"].contains(name));
        let diag = &self.core.env.diag;
        let diag = diag.operation("desktop", name.unwrap_or("unavailable"));
        let (tx, rx) = oneshot::channel();
        let me = self.clone();
        tokio::task::spawn_local(async move {
            let _operation = operation;
            let _ = tx.send(me.dispatch(method, args).await);
        });
        match timeout(RPC_LIMIT, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(e))) => {
                if !e.is_refusal() {
                    warning(&diag, "rpc_rejected").error(&e).log();
                }
                Err((409, e.message().chars().take(1000).collect()))
            }
            Ok(Err(_)) => {
                let failed = diag.event("desktop", "dispatch_failed").failure();
                failed.repeat().log();
                let text = "The backend could not complete this request. Refresh its state.";
                Err((500, text.into()))
            }
            Err(e) => {
                let event = warning(&diag, "rpc_deadline");
                event.with(Key::Outcome, "refresh_required").log();
                Err(late(e))
            }
        }
    }

    /// Answer with the state; an error that is no refusal is the app's mistake.
    async fn dispatch(&self, method: Value, args: Value) -> Result<Value, Error> {
        let wrong = |text: &str| Error::new("ValueError", text);
        let (Value::String(method), Value::Array(args)) = (method, args) else {
            return Err(wrong("Invalid RPC request."));
        };
        if args.len() > 12 {
            return Err(wrong("Invalid RPC request."));
        }
        match method.as_str() {
            "desktop_context" if args.is_empty() => return self.context().await,
            "desktop_get_logs" if args.is_empty() => return self.read_logs().await,
            _ => {}
        }
        let answer = Some(&method).filter(|method| allowed(method));
        let answer = answer.and_then(|method| self.table.answer(Source::Desktop, method, args));
        let Some(answer) = answer else {
            return Err(wrong("RPC is not available in Desktop Mode."));
        };
        let mut answer = answer.await.map_err(|text| wrong(&text))?;
        if answer["ok"] == true {
            return Ok(answer["state"].take());
        }
        let text = answer["error"].as_str().filter(|text| !text.is_empty());
        Err(Error::refusal(
            text.unwrap_or("Companion couldn't complete this. Try again."),
        ))
    }

    /// What the app cannot see itself: the running game, and whether Game Mode draws the screen.
    async fn context(&self) -> Result<Value, Error> {
        let status = self
            .core
            .call(Source::Desktop, "get_version", vec![])
            .await?;
        let status = &status["state"];
        let blocked =
            status["blocked"] == true || status["error"].as_str().is_some_and(|e| !e.is_empty());
        let reported = match blocked {
            true => Some(String::new()),
            false => self.core.reported_game(),
        };
        let root = self.core.env.root.clone();
        dk::blocking(move || {
            let app = reported.unwrap_or_else(|| crate::core::active_app::scan(&root));
            let gamescope = crate::core::device::processes(&root).any(|process| {
                crate::core::root::read_text(&process.join("comm"), 64)
                    .is_ok_and(|name| name == "gamescope-wl")
            });
            Ok(json!({"app_id": app, "gamescope": gamescope}))
        })
        .await
    }

    /// The newest events, also while modules are off; readers at once share one read.
    async fn read_logs(&self) -> Result<Value, Error> {
        if self.core.closing().requested() {
            let text = "Companion is stopping. Reconnect after startup.";
            return Err(Error::refusal(text));
        }
        let folder = self.core.env.root.path(crate::diag::LOG_DIR);
        self.logs
            .run(dk::blocking(move || Ok(read_events(&folder).to_json())))
            .await
    }
}

/// One failure of this kind a minute is enough.
fn warning(diag: &Diag, event: &str) -> crate::diag::Event {
    diag.event("desktop", event).warning().repeat()
}
