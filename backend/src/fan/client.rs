// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The plugin's side of the guardian: starts one, sends it curves, and believes that the fan is back with the firmware
//! only from its last packet or from the receipt it left. Everything here blocks for seconds at most.

use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use dk::{Error, Map, Value, json};
use nix::errno::Errno;

use super::ec::{Ec, FAULT, TIMED_OUT, fault, pause, platform_check, retry};
use super::hw::{
    Channel, Console, Host, Sensors, check_owners, fan_unowned, last_session, monotonic, own_fan,
    settle, sleep, unproven,
};
use super::policy::Curve;
use super::{Hardware, Watchdog, measured_readings};
use crate::diag::Diag;

const LOST: &str = "Fan watchdog connection lost; recovery is being checked.";

/// The fan of the console the plugin runs on.
pub fn console() -> Arc<dyn Hardware> {
    Arc::new(Local(Arc::new(Console)))
}

/// The fan of this computer, through guardians started by `Host`.
pub struct Local(pub Arc<dyn Host>);

impl Hardware for Local {
    fn now(&self) -> f64 {
        monotonic()
    }

    fn platform(&self) -> Result<bool, Error> {
        Ok(platform_check(&self.0.root())?.0.beta)
    }

    fn last_session(&self) -> Map<String, Value> {
        last_session(&self.0.root())
    }

    fn unproven(&self) -> bool {
        unproven(&self.0.root())
    }

    fn read_automatic(&self, diag: &Diag) -> Value {
        read_automatic(&*self.0, diag).unwrap_or_else(|error| {
            let reason = error.message();
            json!({"valid": false, "error": reason, "ownership": {"blocked": true, "state": "unavailable",
                "reason": reason, "checked_at": monotonic()}})
        })
    }

    fn watchdog(&self) -> Arc<dyn Watchdog> {
        Arc::new(Client::new(self.0.clone()))
    }
}

/// One look without a session, an inhibitor or a write of the override. It holds the owner's lock until the ports are
/// closed again, so no session (also of another plugin, also one that is recovering) runs beside it.
fn read_automatic(host: &dyn Host, diag: &Diag) -> Result<Value, Error> {
    let started = monotonic();
    let root = host.root();
    platform_check(&root)?;
    let _owner = own_fan(&root)?;
    match check_owners(&root) {
        Err(error) if error.name() == FAULT => {
            let reason = error.message();
            return Ok(
                json!({"valid": false, "error": reason, "ownership": {"blocked": true,
                "state": "foreign_owner", "reason": reason, "checked_at": monotonic()}}),
            );
        }
        // a scan that was too slow says nothing about an owner
        scan => scan?,
    }
    let temperatures = Sensors::open(&root).and_then(|mut sensors| sensors.read());
    let status = Ec::new(host.ports()?, diag, None).transaction(Ec::status)?;
    if status.override_ == 0 {
        settle(&root); // whoever gave the fan back
    }
    let temperatures = temperatures.and_then(|read| match monotonic() - started > 0.75 {
        true => Err(fault("Passive fan reading exceeded its time budget.")),
        false => Ok(read),
    });
    let temperatures = match temperatures {
        // what a killed session left is to be released without a temperature too
        Err(error) if status.override_ != 0 => {
            let reason = error.message();
            return Ok(
                json!({"valid": false, "error": reason, "ownership": {"blocked": true,
                "state": "external_override", "reason": reason, "checked_at": monotonic()}}),
            );
        }
        read => read?,
    };
    let mut sample = status.to_map();
    sample.insert("temperatures".into(), temperatures.to_json());
    sample.insert("sampled_at".into(), started.into());
    let mut result = measured_readings(&sample, "passive", monotonic());
    // nobody owns the fan, so an override is what a killed session left; the start of a session releases it
    let state = match status.override_ {
        0 => "firmware_auto",
        _ => "external_override",
    };
    result["ownership"] = json!({"blocked": false, "state": state, "override": status.override_,
        "checked_at": monotonic(), "reason": ""});
    Ok(result)
}

/// One guardian, for one session.
pub struct Client {
    host: Arc<dyn Host>,
    /// Held through every exchange.
    io: Mutex<Io>,
    /// Apart from `io`: a stop closes it beside a running exchange.
    channel: Mutex<Option<Arc<Channel>>>,
    seen: Mutex<Map<String, Value>>,
    timeout: Mutex<Option<Error>>,
    stop: AtomicBool,
}

#[derive(Default)]
struct Io {
    process: Option<Child>,
    sequence: i64,
    last_intent_at: f64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn text<'a>(state: &'a Map<String, Value>, key: &str) -> &'a str {
    state.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn disconnected(error: &Error) -> bool {
    let lost = [Errno::ECONNRESET, Errno::EPIPE, Errno::ENOTCONN];
    lost.iter().any(|e| error.errno() == Some(*e as i32))
}

/// Wait for a process of ours; `false`: it still runs.
fn ended(process: &mut Child, seconds: f64) -> bool {
    let deadline = monotonic() + seconds;
    loop {
        match process.try_wait() {
            Ok(None) if monotonic() < deadline => sleep(0.02),
            Ok(None) => return false,
            _ => return true,
        }
    }
}

impl Client {
    pub fn new(host: Arc<dyn Host>) -> Self {
        let state = json!({"active": false, "automatic": false, "error": ""});
        Self {
            host,
            io: Mutex::default(),
            channel: Mutex::default(),
            seen: Mutex::new(state.as_object().cloned().unwrap_or_default()),
            timeout: Mutex::default(),
            stop: AtomicBool::new(false),
        }
    }

    pub(super) fn channel(&self) -> Option<Arc<Channel>> {
        lock(&self.channel).clone()
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn kind(&self) -> String {
        text(&lock(&self.seen), "kind").to_owned()
    }

    /// The guardian's error, else this text.
    fn error_or(&self, other: &str) -> String {
        match text(&lock(&self.seen), "error") {
            "" => other.to_owned(),
            error => error.to_owned(),
        }
    }

    fn released(&self) -> bool {
        let seen = lock(&self.seen);
        seen.get("automatic") == Some(&json!(true)) && text(&seen, "kind") == "closed"
    }

    fn disconnect(&self) {
        *lock(&self.channel) = None;
        // a ready or telemetry packet from before proves nothing about what happened since
        if self.kind() != "closed" {
            let error = self.error_or(LOST);
            let mut seen = lock(&self.seen);
            seen.insert("kind".into(), json!("disconnected"));
            seen.insert("active".into(), json!(false));
            seen.insert("automatic".into(), json!(false));
            seen.insert("error".into(), json!(error));
        }
    }

    fn accept(&self, raw: &[u8]) -> Result<(), Error> {
        let packet: Value =
            serde_json::from_slice(raw).map_err(|e| Error::new(dk::INVALID, e.to_string()))?;
        let mut seen = lock(&self.seen);
        *seen = accepted(text(&seen, "session"), packet)?;
        Ok(())
    }

    /// Take what has come, waiting this long for the first packet.
    fn receive(&self, seconds: f64) -> Result<(), Error> {
        let Some(channel) = self.channel() else {
            return Err(fault(self.error_or("Fan watchdog is disconnected.")));
        };
        let mut reset = false;
        if channel.readable(seconds)? {
            for _ in 0..16 {
                match channel.receive() {
                    Ok(Some(raw)) => {
                        self.accept(&raw)?;
                        if self.kind() == "closed" {
                            return Ok(()); // a later reset does not hide it
                        }
                    }
                    Ok(None) => {
                        self.disconnect();
                        break;
                    }
                    // Linux can report the reset before the last packet, which still waits in the queue
                    Err(e) if e.errno() == Some(Errno::ECONNRESET as i32) => reset = true,
                    Err(e) if e.errno() == Some(Errno::EAGAIN as i32) => break,
                    Err(e) => return Err(e),
                }
            }
        }
        if reset && self.kind() != "closed" {
            self.disconnect();
        }
        Ok(())
    }

    fn send(&self, value: &Value) -> Result<(), Error> {
        let channel = self.channel().filter(|_| !self.over());
        let Some(channel) = channel else {
            let text = "Fan watchdog stopped; firmware automatic recovery required.";
            return Err(fault(self.error_or(text)));
        };
        match channel.send(value) {
            Err(error) if disconnected(&error) => {
                // its last packet may still be there to read
                self.receive(0.0)?;
                self.disconnect();
                let text = "Fan watchdog connection lost; recovery required.";
                Err(fault(self.error_or(text)))
            }
            sent => sent,
        }
    }

    fn over(&self) -> bool {
        matches!(self.kind().as_str(), "closed" | "disconnected")
    }

    fn check(&self) -> Result<(), Error> {
        match self.over() {
            true => Err(fault(self.error_or("Fan watchdog stopped."))),
            false => Ok(()),
        }
    }

    /// Until it is ready; a new BIOS/EC pair is tested before that.
    fn wait_ready(&self, io: &mut Io) -> Result<(), Error> {
        let deadline = monotonic() + 3.0 + self.host.times().self_test;
        while monotonic() < deadline {
            // looked at before its last packet, which says why
            let gone = io.process.as_mut().is_none_or(|p| ended(p, 0.0));
            self.receive(0.1)?;
            match self.kind().as_str() {
                // telemetry follows ready at once, so one look may see both
                "ready" | "telemetry" => return Ok(()),
                "closed" => {
                    // it says itself how its failure counts
                    let error = self.error_or("Fan watchdog did not start.");
                    return Err(match text(&lock(&self.seen), "outcome") {
                        "pause" => pause(error),
                        "retry" => retry(error),
                        _ => fault(error),
                    });
                }
                _ => {}
            }
            // its backup kills it when it fails first; the connection can be gone a moment before the process is
            if gone || self.over() {
                return Err(retry("Fan watchdog exited before it was ready."));
            }
        }
        let text = "Fan watchdog readiness timed out.";
        Err(Error::new(TIMED_OUT, text))
    }

    fn spawn(&self, io: &mut Io) -> Result<(), Error> {
        let (ours, its) = Channel::pair()?;
        let mut command = self.host.program("fan-guardian", &["0".into()]);
        command
            .env_clear()
            .envs(dk::process::system_env(&[]))
            .stdin(Stdio::from(its.0))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        *lock(&self.channel) = Some(Arc::new(ours));
        io.process = Some(command.spawn()?);
        Ok(())
    }

    /// The receipt of exactly this session, written after our last command.
    fn recover_receipt(&self, last_intent_at: f64) -> bool {
        let receipt = last_session(&self.host.root());
        let mut seen = lock(&self.seen);
        match recovered(&seen, receipt, last_intent_at, monotonic()) {
            Some(state) => {
                *seen = state;
                true
            }
            None => false,
        }
    }
}

/// A packet that may replace what is known, for the session known so far ("": none yet).
pub fn accepted(session: &str, packet: Value) -> Result<Map<String, Value>, Error> {
    let invalid = || fault("Invalid fan watchdog status; recovery required.");
    let Value::Object(packet) = packet else {
        return Err(invalid());
    };
    let flag = |key: &str| packet.get(key).and_then(Value::as_bool);
    let kind = text(&packet, "kind");
    let (Some(active), Some(automatic)) = (flag("active"), flag("automatic")) else {
        return Err(invalid());
    };
    let error = packet.get("error").and_then(Value::as_str);
    let Some(error) =
        error.filter(|_| ["ready", "configured", "telemetry", "closed"].contains(&kind))
    else {
        return Err(invalid());
    };
    let its = text(&packet, "session");
    if !session.is_empty() && its != session {
        return Err(fault("Fan watchdog session changed; recovery required."));
    }
    // a start can be refused before there is a session
    let refused = kind == "closed" && !active && !automatic && !error.is_empty();
    if session.is_empty() && !its.starts_with("session-") && !refused {
        return Err(fault("Missing fan watchdog session; recovery required."));
    }
    let number = |key: &str| packet.get(key).and_then(Value::as_i64);
    let confirmed =
        number("override") == Some(0) && number("automatic_reads") == Some(3) && !its.is_empty();
    if kind == "closed" && (active || automatic && !confirmed) {
        return Err(fault("Fan recovery readback was not confirmed."));
    }
    Ok(packet)
}

/// What is known once a receipt proves the release; `None`: it does not.
pub fn recovered(
    seen: &Map<String, Value>,
    receipt: Map<String, Value>,
    last_intent_at: f64,
    now: f64,
) -> Option<Map<String, Value>> {
    let session = text(seen, "session");
    let state = receipt.get("state")?.as_object()?;
    let at = receipt.get("monotonic")?.as_f64()?;
    let number = |key: &str| state.get(key).and_then(Value::as_i64);
    let proves = !session.is_empty()
        && text(&receipt, "session") == session
        && last_intent_at <= at
        && at <= now
        && receipt.get("automatic") == Some(&json!(true))
        && receipt.get("active") == Some(&json!(false))
        && number("override") == Some(0)
        && number("automatic_reads") == Some(3);
    if !proves {
        return None;
    }
    // its reason says more than a lost connection, but nothing else is replaced
    let (error, reason) = (text(seen, "error"), text(&receipt, "reason"));
    let error = match (error.is_empty() || error == LOST) && !reason.is_empty() {
        true => reason,
        false => error,
    };
    let mut known = seen.clone();
    known.extend(state.clone());
    for (key, value) in [
        ("kind", json!("closed")),
        ("active", json!(false)),
        ("automatic", json!(true)),
        ("target", json!(0)),
        ("stop_verified", json!(false)),
        ("error", json!(error)),
        (
            "outcome",
            receipt.get("outcome").cloned().unwrap_or_default(),
        ),
    ] {
        known.insert(key.into(), value);
    }
    Some(known)
}

impl Watchdog for Client {
    fn start(&self) -> Result<(), Error> {
        let mut io = lock(&self.io);
        if io.process.is_some() || self.stopping() {
            return Err(fault("A fresh fan session is required."));
        }
        let started = self.spawn(&mut io).and_then(|()| {
            // a stop that came before the channel was there
            match self.stopping() {
                true => Err(fault("Fan watchdog is closing.")),
                false => self.wait_ready(&mut io),
            }
        });
        if started.is_err() {
            self.stop.store(true, Ordering::SeqCst);
            *lock(&self.channel) = None;
            if let Some(process) = &mut io.process {
                ended(process, 4.0); // if not, the backup keeps the fan until it is released
            }
        }
        started
    }

    fn pump(&self) -> Result<(), Error> {
        let _io = lock(&self.io);
        self.check()?;
        self.receive(0.0)?;
        self.check()
    }

    fn configure(&self, enabled: bool, curve: &Curve) -> Result<(), Error> {
        let mut io = lock(&self.io);
        if self.stopping() {
            return Err(fault(self.error_or("Fan watchdog is closing.")));
        }
        self.check()?;
        self.receive(0.0)?;
        io.sequence += 1;
        io.last_intent_at = monotonic();
        self.send(
            &json!({"op": "configure", "enabled": enabled, "curve": curve, "revision": io.sequence}),
        )?;
        let deadline = monotonic() + 2.0;
        while monotonic() < deadline {
            self.receive(0.1)?;
            self.check()?;
            let seen = lock(&self.seen);
            if seen.get("revision") == Some(&json!(io.sequence)) {
                let flag = |key: &str| seen.get(key) == Some(&json!(true));
                return match flag("active") == enabled && (enabled || flag("automatic")) {
                    true => Ok(()),
                    false => Err(fault("Fan intent was not confirmed by EC readback.")),
                };
            }
        }
        // the end of the connection makes the guardian release the fan
        let text = "Fan configuration readback timed out; control withdrawn.";
        let error = Error::new(TIMED_OUT, text);
        *lock(&self.timeout) = Some(error.clone());
        self.disconnect();
        Err(error)
    }

    fn snapshot(&self) -> Map<String, Value> {
        lock(&self.seen).clone()
    }

    fn connected(&self) -> bool {
        self.channel().is_some()
    }

    fn timeout(&self) -> Option<Error> {
        lock(&self.timeout).clone()
    }

    fn withdraw(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(channel) = self.channel() {
            let _ = channel.finish(); // close() proves the release
        }
    }

    fn close(&self) -> Result<(), Error> {
        self.stop.store(true, Ordering::SeqCst);
        let mut io = lock(&self.io);
        let last_intent_at = io.last_intent_at;
        let Some(process) = &mut io.process else {
            return Ok(()); // never started
        };
        let mut failed = None;
        let channel = self.channel();
        let drained = channel.is_some();
        if let Some(channel) = channel {
            if let Err(error) = channel.finish()
                && !disconnected(&error)
            {
                failed = Some(error);
            }
            let deadline = monotonic() + 4.0;
            while self.connected() && monotonic() < deadline && self.kind() != "closed" {
                if let Err(error) = self.receive(0.1) {
                    failed.get_or_insert(error);
                    break;
                }
            }
            *lock(&self.channel) = None;
        }
        // after a timeout of ours nothing above waited for the release and the backup's end (about 3 s)
        let exited = ended(process, if drained { 1.0 } else { 4.0 });
        let deadline = monotonic() + 4.0;
        while !self.released() && monotonic() < deadline {
            // asked before the receipt is read: whoever could still write one has ended by then
            let last_look = exited && fan_unowned(&self.host.root());
            if self.recover_receipt(last_intent_at) || last_look {
                break;
            }
            sleep(0.05);
        }
        if !exited {
            return Err(fault("Independent EC recovery is still running."));
        }
        if !self.released() {
            let text = "Firmware automatic readback is pending.";
            return Err(fault(self.error_or(text)));
        }
        match failed {
            Some(error) => Err(fault(format!(
                "Fan communication cleanup failed: {}",
                error.message()
            ))),
            None => Ok(()),
        }
    }

    fn gone(&self) -> bool {
        let mut io = lock(&self.io);
        io.process.as_mut().is_none_or(|p| ended(p, 0.0))
    }

    fn returncode(&self) -> Option<i32> {
        use std::os::unix::process::ExitStatusExt;
        let status = lock(&self.io).process.as_mut()?.try_wait().ok()??;
        status.code().or(status.signal().map(|signal| -signal))
    }
}
