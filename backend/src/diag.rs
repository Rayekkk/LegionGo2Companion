// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The event log (docs/LOGGING.md): what happened to the hardware and why, never a safety gate. Logging does not
//! block, cannot fail the operation it describes and never holds an argument, a setting, a name or a path.
//!
//! ```ignore
//! op.event("limits_applied").with(Key::Spl, 15).with(Key::Source, "wmi").log();
//! op.event("write_failed").warning().with(Key::Attribute, "ppt_pl1_spl").error(&error).repeat().log();
//! op.transition("reconcile", "failed").warning().error(&error).baseline().log(); // a state that is polled
//! ```
//!
//! Every field is a [`Key`]: one that does not exist does not compile, so none can be lost on the way to the file.
//! Errors: the class and errno; the text only of this plugin's own error classes (written here), never the system's.
//! The backend queues records to a private rotating file written by a thread of its own; the detached processes send
//! datagrams to the journal ([`Diag::worker`]).

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dk::plugin::Level as DeckyLevel;
use dk::{Error, Map, Value, json};
use regex_lite::Regex;

use crate::core::{Clock, Root};

mod file;

use file::Writer;
pub use file::{FILES, MAX_BYTES};

/// The log folder: root's own, outside `~/homebrew`, which Decky hands to the desktop user at every start.
pub const LOG_DIR: &str = "var/log/legiongo2companion";
/// The size of one record.
pub const MAX_RECORD: usize = 4096;
const EARLY: usize = 64;
const REMEMBERED: usize = 256;
const REPEAT: Duration = Duration::from_secs(60);

macro_rules! keys {
    ($($key:ident = $name:literal),* $(,)?) => {
        /// A field of an event.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[allow(dead_code, reason = "the reader also takes the fields only 2.5.0 wrote")]
        pub enum Key { $(#[doc = $name] $key),* }

        impl Key {
            /// Every field name there is (the reader accepts these).
            pub const NAMES: &[&str] = &[$($name),*];

            /// Its name in the file.
            pub fn name(self) -> &'static str {
                match self { $(Key::$key => $name),* }
            }
        }
    };
}

keys! {
    Operation = "operation", Stage = "stage", Outcome = "outcome", Reason = "reason", Scope = "scope",
    Attribute = "attribute", Store = "store", Phase = "phase", Component = "component", JobId = "job_id",
    WorkerId = "worker_id", Errno = "errno", Returncode = "returncode", DurationMs = "duration_ms",
    Pending = "pending", Enabled = "enabled", Restored = "restored", Source = "source", Count = "count",
    Retryable = "retryable", Supported = "supported", Version = "version", Code = "code", Status = "status",
    Bytes = "bytes", Repeated = "repeated", Kernel = "kernel", Python = "python", Architecture = "architecture",
    Model = "model", Bios = "bios", Ec = "ec", Steamos = "steamos", SteamosBuild = "steamos_build", Decky = "decky",
    Ready = "ready", Failed = "failed", Spl = "spl", Sppt = "sppt", Fppt = "fppt", Mode = "mode",
    Previous = "previous", Modules = "modules", Seconds = "seconds", Attempts = "attempts", Starting = "starting",
    NotApplicable = "not_applicable", Place = "place",
}

/// The fields that tell one repeated failure from another.
const IDENTITY: [Key; 7] = [
    Key::Store,
    Key::Attribute,
    Key::Operation,
    Key::Stage,
    Key::Scope,
    Key::Component,
    Key::Source,
];

/// How bad an event is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// What happened.
    Info,
    /// A problem the plugin goes on with.
    Warning,
    /// A failure.
    Error,
}

impl Level {
    /// Its name in the file.
    pub fn name(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warning => "warning",
            Level::Error => "error",
        }
    }
}

/// The value of a field: a scalar; what JSON cannot hold (NaN) leaves the field out.
pub struct Scalar(Option<Value>);

macro_rules! scalars {
    ($($t:ty),*) => {$(
        impl From<$t> for Scalar {
            fn from(value: $t) -> Self {
                Self(Some(Value::from(value)))
            }
        }
    )*};
}
scalars!(bool, i32, i64, u32, u64, usize);

impl From<f64> for Scalar {
    fn from(value: f64) -> Self {
        Self(value.is_finite().then(|| Value::from(value)))
    }
}

impl From<&str> for Scalar {
    fn from(value: &str) -> Self {
        Self(Some(Value::from(safe_text(value, 256))))
    }
}

impl From<String> for Scalar {
    fn from(value: String) -> Self {
        value.as_str().into()
    }
}

impl<T: Into<Scalar>> From<Option<T>> for Scalar {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self(Some(Value::Null)), Into::into)
    }
}

/// Text without what could be private: defence in depth, not a permission to log arguments or settings.
pub fn safe_text(text: &str, limit: usize) -> String {
    static RULES: OnceLock<Vec<(Regex, &str)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        let rules = [
            (r#"(?i)https?://[^\s<>"']+"#, "[url]"),
            (r"(?i)Bearer\s+\S+", "Bearer [redacted]"),
            (
                r"(?i)\b(password|passwd|psk|token|secret|authorization|cookie|ssid|serial|uuid|app_?id)\b\s*[:=]\s*[^\r\n]+",
                "${1}=[redacted]",
            ),
            (
                r#"(?:[A-Za-z]:[\\/]|/(?:home|Users|root)/)[^\s"']+"#,
                "[private-path]",
            ),
            (r"\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b", "[address]"),
            (
                r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b",
                "[id]",
            ),
        ];
        rules.map(|(rule, with)| (Regex::new(rule).expect("a constant"), with))
            .into()
    });
    let mut text: String = text.chars().take(4096).collect();
    for (rule, with) in rules {
        text = rule.replace_all(&text, *with).into_owned();
    }
    let plain = |c: char| if c.is_control() { ' ' } else { c };
    text.chars().map(plain).take(limit).collect()
}

/// Where in the code: a library's file from its own folder on, as the path before it names the user of the computer that
/// built the program.
fn place(file: &str, line: u32) -> String {
    let file = file.replace('\\', "/");
    let mut folders = ["/registry/src/", "/git/checkouts/", "/rustc/"].iter();
    let library = folders.find_map(|folder| file.split_once(folder)?.1.split_once('/'));
    let file = match library {
        Some((_, rest)) => rest,
        None if file.starts_with('/') || file.contains(':') => {
            file.rsplit('/').next().unwrap_or_default()
        }
        None => &file,
    };
    format!("{file}:{line}")
}

/// An error's text for the panel: the system's description without the path it names (the event logs the rest).
pub fn shown(error: &Error) -> String {
    match error.is_os() && error.errno().is_none() && !error.message().is_empty() {
        true => error.message().to_owned(),
        false => error.shown(),
    }
}

/// A string in the quotes the panel's messages have always used (single, or double when it holds a single quote
/// and no double one), with the usual escapes.
pub(crate) fn quoted(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Whether an error's class is this plugin's (or DeckyKit's) own, so its text was written there.
fn ours(error: &Error) -> bool {
    const FOREIGN: [&str; 14] = [
        "AttributeError",
        dk::args::BAD_ARGUMENTS,
        "EOFError",
        "Exception",
        "IndexError",
        "KeyError",
        "MemoryError",
        "NotConfirmed", // an answer's text, which can quote nmcli and so name a network
        "OSError",
        "OverflowError",
        "PanicException",
        "RuntimeError",
        "TypeError",
        "ValueError",
    ];
    let name = error.name();
    name == dk::fs::UNSAFE_PATH
        || !(error.is_os() || FOREIGN.contains(&name) || name.starts_with("Unicode"))
}

fn name(value: &str) -> &str {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
    match (1..=64).contains(&value.len()) && value.chars().all(plain) {
        true => value,
        false => "unknown",
    }
}

/// `2026-12-15T10:11:12.123+00:00`: seconds since 1970 as the log writes them, so that text order is time order.
pub(crate) fn stamp(seconds: i64, millis: u32) -> String {
    let seconds = dk::time::iso(seconds);
    format!("{}.{millis:03}+00:00", seconds.trim_end_matches('Z'))
}

fn now_utc() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    stamp(now.as_secs() as i64, now.subsec_millis())
}

/// JSON on one line of plain ASCII, as the files always had.
fn ascii(value: &Value) -> String {
    let mut out = String::new();
    for c in value.to_string().chars() {
        match c.is_ascii() {
            true => out.push(c),
            false => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out
}

/// The record as a line of at most [`MAX_RECORD`] bytes: long texts are cut, then fields left out, the last first.
fn encode(mut record: Map<String, Value>) -> String {
    let text = |record: &Map<String, Value>| ascii(&Value::Object(record.clone()));
    let line = text(&record);
    if line.len() <= MAX_RECORD {
        return line;
    }
    record.insert("truncated".into(), json!(true));
    if let Some(Value::Object(context)) = record.get_mut("context") {
        for value in context.values_mut() {
            if let Value::String(text) = value {
                *text = text.chars().take(64).collect();
            }
        }
    }
    loop {
        let line = text(&record);
        if line.len() <= MAX_RECORD {
            return line;
        }
        let context = record.get_mut("context").and_then(Value::as_object_mut);
        if context.is_none_or(|context| context.pop_last().is_none()) {
            let class = record.get("error").and_then(|e| e.get("type")).cloned();
            let class = class.unwrap_or_else(|| json!("DiagnosticTextTruncated"));
            record.insert("error".into(), json!({"type": class}));
            return text(&record);
        }
    }
}

trait PopLast {
    fn pop_last(&mut self) -> Option<Value>;
}

impl PopLast for Map<String, Value> {
    fn pop_last(&mut self) -> Option<Value> {
        let last = self.keys().next_back()?.clone();
        self.shift_remove(&last)
    }
}

/// What is remembered about a repeated event or a polled state.
struct Seen {
    key: String,
    /// The state logged last (transitions).
    value: String,
    at: Duration,
    /// How often it came since it was logged.
    count: u64,
}

enum Sink {
    /// Not configured yet: the last few records wait for the file.
    Early(VecDeque<(String, Level)>),
    File(Writer),
    /// `SYSLOG_IDENTIFIER`.
    Journal(String),
    Closed,
}

struct Shared {
    root: Root,
    clock: Clock,
    session: String,
    sink: Mutex<Sink>,
    seen: Mutex<VecDeque<Seen>>,
    /// Every record, for tests.
    #[cfg(test)]
    written: Mutex<Vec<String>>,
}

/// The event log, and the operation it is used in. Clones share the log.
#[derive(Clone)]
pub struct Diag {
    shared: Arc<Shared>,
    source: Arc<str>,
    /// The RPC these events belong to: its id and name.
    operation: Option<(Arc<str>, Arc<str>)>,
}

impl Diag {
    /// The backend's; records wait in memory until [`Diag::open`].
    pub fn new(root: &Root, clock: &Clock) -> Self {
        Self {
            shared: Arc::new(Shared {
                root: root.clone(),
                clock: clock.clone(),
                session: dk::fs::token(6),
                sink: Mutex::new(Sink::Early(VecDeque::new())),
                seen: Mutex::default(),
                #[cfg(test)]
                written: Mutex::default(),
            }),
            source: "backend".into(),
            operation: None,
        }
    }

    /// A detached process: every record goes to the journal as `legiongo2companion-<component>`.
    pub fn worker(root: &Root, clock: &Clock, component: &str) -> Self {
        let mut diag = Self::new(root, clock);
        *diag.sink() = Sink::Journal(identifier(component));
        diag.source = "worker".into();
        diag
    }

    /// This log inside one RPC: its events carry one id, the RPC's name and where the call came from.
    pub fn operation(&self, source: &str, rpc: &str) -> Self {
        Self {
            shared: self.shared.clone(),
            source: name(source).into(),
            operation: Some((dk::fs::token(6).into(), rpc.into())),
        }
    }

    /// Something finite that happened.
    pub fn event(&self, component: &str, action: &str) -> Event {
        Event {
            diag: self.clone(),
            component: component.to_owned(),
            action: action.to_owned(),
            level: Level::Info,
            error: None,
            repeat: false,
            state: None,
            baseline: false,
            fields: vec![],
        }
    }

    /// A state that is looked at again and again: logged when it changes, and once a minute while it is bad.
    pub fn transition(&self, component: &str, action: &str, state: &str) -> Event {
        Event {
            state: Some(state.to_owned()),
            ..self.event(component, action)
        }
    }

    /// Start writing to the file (blocking; once). When it cannot be used, records go to the journal.
    pub fn open(&self) {
        let opened = Writer::open(&self.shared.root.path(LOG_DIR), self.shared.session.clone());
        let mut sink = self.sink();
        let Sink::Early(early) = &mut *sink else {
            return;
        };
        let early = std::mem::take(early);
        let failed = match opened {
            Ok(writer) => {
                *sink = Sink::File(writer);
                None
            }
            Err(error) => {
                *sink = Sink::Journal(identifier("backend"));
                Some(error)
            }
        };
        drop(sink);
        for (text, level) in early {
            self.emit(text, level);
        }
        if let Some(error) = failed {
            let reason = match ours(&error) {
                true => error.message().to_owned(),
                false => format!("{}: {}", error.name(), error.shown()),
            };
            let reason = safe_text(&reason, 160);
            dk::plugin::log(
                DeckyLevel::Warning,
                &format!(
                    "Companion diagnostic file could not start ({reason}); events go to the system journal."
                ),
            );
            self.event("diagnostics", "file_sink_unavailable")
                .warning()
                .error(&error)
                .log();
        }
    }

    /// From now on a panic anywhere in this process leaves its file and line here. Not its message, which may hold a
    /// path or a secret: that stays with the handler there was before.
    pub fn note_panics(&self) {
        let (diag, before) = (self.clone(), std::panic::take_hook());
        std::panic::set_hook(Box::new(move |panic| {
            let place = panic.location().map(|at| place(at.file(), at.line()));
            let event = diag.event("runtime", "panicked").failure();
            event.with(Key::Place, place).log();
            before(panic);
        }));
    }

    /// Write what is queued and end the file's thread (blocking, two seconds at most).
    pub fn close(&self) {
        let sink = std::mem::replace(&mut *self.sink(), Sink::Closed);
        if let Sink::File(writer) = sink {
            writer.close();
        }
    }

    /// Uninstall runs after the plugin stopped and its file was closed: its records go to the journal.
    pub fn reopen(&self) {
        let mut sink = self.sink();
        if matches!(*sink, Sink::Closed) {
            *sink = Sink::Journal(identifier("backend"));
        }
    }

    fn sink(&self) -> MutexGuard<'_, Sink> {
        self.shared.sink.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, text: String, level: Level) {
        #[cfg(test)]
        self.shared.written.lock().unwrap().push(text.clone());
        match &mut *self.sink() {
            Sink::Early(early) => {
                if early.len() == EARLY {
                    early.pop_front();
                }
                early.push_back((text, level));
            }
            Sink::File(writer) => writer.emit(text),
            Sink::Journal(identifier) => journal(&self.shared.root, identifier, &text, level),
            Sink::Closed => {}
        }
    }

    /// Whether a record is news: 0 for a new one, else how often it came since it was logged; `None`: keep it back.
    fn news(&self, key: String, value: String, healthy: bool, baseline: bool) -> Option<u64> {
        let now = self.shared.clock.now();
        let mut seen = self.shared.seen.lock().unwrap_or_else(|e| e.into_inner());
        let previous = seen
            .iter()
            .position(|s| s.key == key)
            .and_then(|i| seen.remove(i));
        let mut entry = Seen {
            key,
            value,
            at: now,
            count: 0,
        };
        let news = match previous {
            None if baseline && healthy => None,
            Some(old) if old.value == entry.value => {
                if healthy || now.saturating_sub(old.at) < REPEAT {
                    entry.at = old.at;
                    entry.count = old.count + 1;
                    None
                } else {
                    Some(old.count + 1)
                }
            }
            _ => Some(0),
        };
        seen.push_back(entry);
        if seen.len() > REMEMBERED {
            seen.pop_front();
        }
        news
    }
}

/// One record being made; [`Event::log`] writes it.
#[must_use = "an event is written by .log()"]
pub struct Event {
    diag: Diag,
    component: String,
    action: String,
    level: Level,
    error: Option<Value>,
    repeat: bool,
    state: Option<String>,
    baseline: bool,
    fields: Vec<(Key, Value)>,
}

impl Event {
    /// A field; given again it is replaced.
    pub fn with(mut self, key: Key, value: impl Into<Scalar>) -> Self {
        if let Scalar(Some(value)) = value.into() {
            self.fields.push((key, value));
        }
        self
    }

    /// It is a warning.
    pub fn warning(mut self) -> Self {
        self.level = Level::Warning;
        self
    }

    /// It is an error.
    pub fn failure(mut self) -> Self {
        self.level = Level::Error;
        self
    }

    /// The error that caused it.
    pub fn error(mut self, error: &Error) -> Self {
        let mut details = Map::new();
        details.insert("type".into(), json!(error.name()));
        if let Some(errno) = error.errno() {
            details.insert("errno".into(), json!(errno));
        }
        if ours(error) {
            details.insert("message".into(), json!(safe_text(error.message(), 160)));
        }
        self.error = Some(Value::Object(details));
        self
    }

    /// What went wrong, in words of this code (never another program's output).
    pub fn detail(mut self, text: &str) -> Self {
        if !text.is_empty() {
            self.error = Some(json!({"message": safe_text(text, 512)}));
        }
        self
    }

    /// The same failure again within a minute is counted, not written.
    pub fn repeat(mut self) -> Self {
        self.repeat = true;
        self
    }

    /// A transition only: a first healthy state is the baseline, not news.
    pub fn baseline(mut self) -> Self {
        self.baseline = true;
        self
    }

    /// Write it.
    pub fn log(self) {
        let diag = &self.diag;
        let mut context = Map::new();
        context.insert(Key::Source.name().into(), json!(&*diag.source));
        let rpc = diag.operation.as_ref().map(|(_, rpc)| &**rpc);
        context.insert(Key::Operation.name().into(), json!(rpc));
        for (key, value) in self.fields {
            context.insert(key.name().into(), value);
        }
        let mut identity = format!("{} {}", self.component, self.action);
        for key in IDENTITY {
            let value = context.get(key.name()).unwrap_or(&Value::Null);
            identity.push_str(&format!(" {value}"));
        }
        let error = self.error.unwrap_or_default();
        if let Some(state) = self.state {
            // an error's text may name a varying detail: only its class and errno make it another state
            let value = format!("{state} {} {}", error["type"], error["errno"]);
            let healthy = self.level == Level::Info;
            let key = format!("state {identity}");
            let Some(count) = diag.news(key, value, healthy, self.baseline) else {
                return;
            };
            if count > 0 {
                context.insert(Key::Repeated.name().into(), json!(count));
            }
            context.insert(Key::Status.name().into(), json!(safe_text(&state, 256)));
        }
        let mut suppressed = 0;
        if self.repeat {
            let key = format!("repeat {identity} {} {error}", self.level.name());
            match diag.news(key, String::new(), false, false) {
                Some(count) => suppressed = count.saturating_sub(1),
                None => return,
            }
        }
        let mut record = Map::new();
        record.insert("time".into(), json!(now_utc()));
        record.insert("level".into(), json!(self.level.name()));
        record.insert("component".into(), json!(name(&self.component)));
        record.insert("event".into(), json!(name(&self.action)));
        record.insert("pid".into(), json!(std::process::id()));
        record.insert("session".into(), json!(diag.shared.session));
        if let Some((id, _)) = &diag.operation {
            record.insert("operation_id".into(), json!(&**id));
        }
        record.insert("context".into(), Value::Object(context));
        if !error.is_null() {
            record.insert("error".into(), error);
        }
        if suppressed > 0 {
            record.insert("suppressed".into(), json!(suppressed));
        }
        diag.emit(encode(record), self.level);
    }
}

fn identifier(component: &str) -> String {
    format!("legiongo2companion-{}", name(component))
}

/// One datagram to journald, never waiting for it; a lost one is a lost record. A fresh socket each time also
/// survives a restart of journald.
#[cfg(unix)]
fn journal(root: &Root, identifier: &str, text: &str, level: Level) {
    let priority = match level {
        Level::Error => 3,
        Level::Warning => 4,
        Level::Info => 6,
    };
    let data = format!("SYSLOG_IDENTIFIER={identifier}\nPRIORITY={priority}\nMESSAGE={text}\n");
    if let Ok(socket) = std::os::unix::net::UnixDatagram::unbound()
        && socket.set_nonblocking(true).is_ok()
    {
        let _ = socket.send_to(data.as_bytes(), root.path("run/systemd/journal/socket"));
    }
}

#[cfg(not(unix))]
fn journal(_root: &Root, _identifier: &str, _text: &str, _level: Level) {}

/// Delete all but the newest `keep` of Decky's text logs in `folder` (it makes one per start and never prunes them),
/// never the one in use. The folder belongs to the desktop user: no link is followed, also not one put in its place
/// meanwhile.
#[cfg(target_os = "linux")]
pub fn rotate_decky_logs(
    folder: &Path,
    current: Option<&Path>,
    keep: usize,
) -> Result<usize, Error> {
    use nix::fcntl::{OFlag, open};
    use std::os::fd::AsRawFd;
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let Ok(opened) = open(folder, flags, nix::sys::stat::Mode::empty()) else {
        return Ok(0);
    };
    let folder = std::path::PathBuf::from(format!("/proc/self/fd/{}", opened.as_raw_fd()));
    let mut files = vec![];
    for entry in std::fs::read_dir(&folder)?.flatten() {
        // of the entry itself, not of what a link points to
        if let Ok(info) = entry.metadata()
            && info.is_file()
            && entry.file_name().as_encoded_bytes().ends_with(b".log")
        {
            files.push((info.modified()?, entry.file_name()));
        }
    }
    files.sort();
    let old = files.len().saturating_sub(keep);
    let current = current.and_then(Path::file_name);
    let gone = files[..old]
        .iter()
        .filter(|(_, name)| Some(name.as_os_str()) != current)
        .filter(|(_, name)| std::fs::remove_file(folder.join(name)).is_ok());
    Ok(gone.count())
}

#[cfg(not(target_os = "linux"))]
pub fn rotate_decky_logs(_: &Path, _: Option<&Path>, _: usize) -> Result<usize, Error> {
    Ok(0)
}

#[cfg(test)]
impl Diag {
    /// The records written so far, for tests.
    pub fn records(&self) -> Vec<Value> {
        let written = self.shared.written.lock().unwrap();
        let records = written
            .iter()
            .map(|text| serde_json::from_str(text).unwrap());
        records.collect()
    }

    /// The first record of this event, for tests.
    pub fn find(&self, event: &str) -> Option<Value> {
        self.records().into_iter().find(|r| r["event"] == event)
    }
}

#[cfg(test)]
mod tests;
