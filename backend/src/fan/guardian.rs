// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The process that drives the fan. It knows nothing about Decky, the panel or the network, and has neither threads nor
//! an event loop.
//!
//! It runs the curve from its own sensors; the end of the plugin's socket releases the fan. `backup.rs` watches its
//! progress and the temperature on its own; it can kill a hanging guardian and then releases the fan itself. Both ways
//! need a working kernel and EC bus. Every target and every release goes through the EC's lock and looks at the
//! session's markers ([`Files`]) under it.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::process::{Child, Stdio};

use dk::{Error, Map, Value, json};
use nix::errno::Errno;
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::sys::signal::{SigSet, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use nix::unistd::pipe2;

use super::ec::{Ec, FAULT, Status, fault, outcome_of, pause, platform_check, retry};
use super::hw::{
    Channel, Files, Host, SAMPLE_S, Sensors, Temperatures, check_owners, foreign_writers,
    monotonic, os, own_fan, readable, remember_firmware, sleep, validated_firmware,
};
use super::policy::{
    Curve, CurveControl, HARD_MAX_C, MAX_RPM, encode_target, stop_timed_out, validate_curve,
};
use super::sleep::SleepGuard;
use crate::core::{Clock, Root};
use crate::diag::{Diag, Key};

const SELF_TEST_RPM: i64 = 3000;
const CHANGED: &str =
    "This BIOS/EC version changed how the fan is controlled; Fan Control stays on automatic.";

/// SIGTERM, looked at between transactions: one is never interrupted.
pub struct Term(SignalFd);

impl Term {
    pub fn new() -> Result<Self, Error> {
        let mut mask = SigSet::empty();
        mask.add(Signal::SIGTERM);
        mask.thread_block().map_err(os)?;
        let flags = SfdFlags::SFD_NONBLOCK | SfdFlags::SFD_CLOEXEC;
        Ok(Self(SignalFd::with_flags(&mask, flags).map_err(os)?))
    }

    pub fn check(&self) -> Result<(), Error> {
        match self.0.read_signal() {
            Ok(None) => Ok(()),
            _ => Err(pause("Stopped by SIGTERM; firmware automatic restored.")),
        }
    }
}

fn check_ec_temperature(status: &Status) -> Result<(), Error> {
    // what C307 measures is not proven: it may lag behind or differ, but not be absurd
    match (10..=105).contains(&status.ec_temperature) {
        true => Ok(()),
        false => Err(fault("Invalid EC temperature reading.")),
    }
}

/// Three readings with time in between that say the firmware drives the fan.
fn confirm_automatic(ec: &mut Ec) -> Result<Status, Error> {
    let mut reads = 0;
    loop {
        sleep(0.1);
        let mut status = ec.transaction(Ec::status)?;
        if status.override_ != 0 {
            return Err(fault("Fan override reappeared after withdrawal."));
        }
        reads += 1;
        if reads == 3 {
            status.automatic_reads = Some(reads);
            return Ok(status);
        }
    }
}

/// Give the fan back and prove it. The stop marker and the zero are written under one lock, so nobody sets a target
/// in between or later. The first reason and outcome of a session win; writing them down never holds up a release.
/// `sole_writer`: the caller is the owner, or the owner is proven dead, so even an unwritable marker stops nothing.
pub fn stop_release(
    ec: &mut Ec,
    files: &Files,
    reason: &str,
    outcome: &str,
    sole_writer: bool,
) -> Result<(Status, String), Error> {
    let mut errors: Vec<String> = vec![];
    for _ in 0..8 {
        let released = ec.transaction(|ec| {
            let marked = files.mark("stop");
            if !sole_writer {
                marked?;
            }
            if files.has("armed") {
                ec.release()?;
            } else if ec.override_()? != 0 {
                return Err(fault("Foreign fan override; ownership was never armed."));
            }
            ec.status()?;
            if !files.has("reason.json") {
                let _ = files.write("reason.json", json!({"reason": reason, "outcome": outcome}));
            }
            Ok(())
        });
        // zero selects the firmware's branch in the EC's code; its speed may well equal our last one
        match released.and_then(|()| confirm_automatic(ec)) {
            Ok(status) => {
                let first = files.read("reason.json").unwrap_or_default();
                let first = |key: &str, ours: &str| first[key].as_str().unwrap_or(ours).to_owned();
                let (reason, outcome) = (first("reason", reason), first("outcome", outcome));
                let _ = files.last(
                    json!({"active": false, "automatic": true, "reason": reason, "outcome": outcome,
                        "state": status.to_map(), "session": files.session, "monotonic": monotonic()}),
                );
                files.settle();
                return Ok((status, outcome));
            }
            Err(error) => {
                if !errors.iter().any(|known| known == error.message()) {
                    errors.push(error.message().to_owned());
                }
                sleep(0.1);
            }
        }
    }
    let errors = errors.join("; ");
    Err(fault(format!("EC recovery is pending: {errors}")))
}

/// `fan-guardian <socket>`.
pub fn run(host: &dyn Host, args: &[String]) -> i32 {
    let fd = args.first().and_then(|fd| fd.parse::<RawFd>().ok());
    let Some(Ok(socket)) = fd.map(legion_sys::own_fd) else {
        eprintln!("fan-guardian is started by the plugin only");
        return 2;
    };
    // its own session: whatever ends the plugin's does not end it
    let _ = nix::unistd::setsid();
    let ipc = Channel(socket);
    let diag = Diag::worker(&host.root(), &Clock::real(), "fan");
    diag.note_panics();
    if let Err(error) = serve(host, &diag, &ipc) {
        let outcome = outcome_of(&error);
        diag.event("fan", "worker_start_failed")
            .failure()
            .with(Key::Stage, "bootstrap")
            .with(Key::Outcome, outcome)
            .error(&error)
            .log();
        let _ = ipc.send(
            &json!({"kind": "closed", "active": false, "automatic": false, "error": error.message(),
                "outcome": outcome}),
        );
    }
    0
}

fn serve(host: &dyn Host, diag: &Diag, ipc: &Channel) -> Result<(), Error> {
    let term = Term::new()?;
    let root = host.root();
    let (_, bios) = platform_check(&root)?;
    let owner = own_fan(&root)?;
    // the backup inherits it
    if let Err(error) = std::fs::write(root.path("proc/self/oom_score_adj"), "-900") {
        diag.event("fan", "oom_protection_failed")
            .warning()
            .error(&error.into())
            .log();
    }
    let files = Files::create(&root)?;
    let session = Session {
        state: State {
            session: files.session.clone(),
            ..State::default()
        },
        host,
        root,
        diag,
        ipc,
        term,
        bios,
        files,
        stage: "startup",
        ec: None,
        ec_sample: None,
        sensors: None,
        child: None,
        guard: None,
        _owner: &owner,
    };
    session.run();
    Ok(())
}

/// What the plugin gets to see.
#[derive(Default)]
struct State {
    session: String,
    active: bool,
    automatic: bool,
    error: String,
    target: i64,
    writes: i64,
    samples: i64,
    stop_verified: bool,
    target_changed_at: Option<f64>,
    /// The latest readings and what else is known by now.
    facts: Map<String, Value>,
}

impl State {
    fn know(&mut self, status: &Status) {
        self.facts.extend(status.to_map());
    }

    fn fact(&mut self, key: &str, value: impl Into<Value>) {
        self.facts.insert(key.into(), value.into());
    }

    fn released(&mut self, status: &Status) {
        self.know(status);
        self.active = false;
        self.automatic = true;
        self.target = 0;
        self.stop_verified = false;
    }

    fn to_json(&self) -> Map<String, Value> {
        let mut all = self.facts.clone();
        if let Some(at) = self.target_changed_at {
            all.insert("target_changed_at".into(), at.into());
        }
        for (key, value) in [
            ("session", json!(self.session)),
            ("active", json!(self.active)),
            ("automatic", json!(self.automatic)),
            ("error", json!(self.error)),
            ("target", json!(self.target)),
            ("writes", json!(self.writes)),
            ("samples", json!(self.samples)),
            ("stop_verified", json!(self.stop_verified)),
        ] {
            all.insert(key.into(), value);
        }
        all
    }

    fn packet(&self, kind: &str) -> Value {
        let mut packet = self.to_json();
        packet.insert("kind".into(), kind.into());
        Value::Object(packet)
    }

    /// What the override has to read while this state is right.
    fn expected(&self) -> Result<i64, Error> {
        match self.active {
            true => encode_target(self.target),
            false => Ok(0),
        }
    }
}

struct Session<'a> {
    host: &'a dyn Host,
    root: Root,
    diag: &'a Diag,
    ipc: &'a Channel,
    term: Term,
    bios: String,
    files: Files,
    stage: &'static str,
    /// `None`: nothing was written and nothing may be, also no release.
    ec: Option<Ec>,
    ec_sample: Option<Status>,
    sensors: Option<Sensors>,
    child: Option<Child>,
    guard: Option<Box<dyn SleepGuard>>,
    state: State,
    /// The lock of the fan's owner.
    _owner: &'a File,
}

fn opened(ec: &mut Option<Ec>) -> Result<&mut Ec, Error> {
    ec.as_mut().ok_or_else(|| fault("The EC is not open."))
}

/// A reading of the EC, kept for the record of a fault.
fn read_status(ec: &mut Ec, sample: &mut Option<Status>) -> Result<Status, Error> {
    *sample = None;
    let status = ec.status()?;
    *sample = Some(status.clone());
    Ok(status)
}

/// The backup set full speed: take it over before the old target is compared.
fn adopt_hard_max(
    ec: &mut Ec,
    files: &Files,
    state: &mut State,
    control: &mut CurveControl,
    now: f64,
) -> Result<bool, Error> {
    if !files.has("hard-max") {
        return Ok(false);
    }
    if files.owned_target()? != MAX_RPM || ec.override_()? != MAX_RPM {
        return Err(fault("Independent hard maximum readback changed."));
    }
    state.target = MAX_RPM;
    state.target_changed_at = Some(now);
    control.force_max(now, HARD_MAX_C);
    files.unmark("hard-max")?;
    Ok(true)
}

/// Only one of the two clocks goes on while the console sleeps: an error when they moved apart.
pub(super) fn check_awake(before: &mut Option<f64>) -> Result<(), Error> {
    use nix::time::{ClockId, clock_gettime};
    let boot = clock_gettime(ClockId::CLOCK_BOOTTIME).map_err(os)?;
    let gap = std::time::Duration::from(boot).as_secs_f64() - monotonic();
    if before.is_some_and(|before| (gap - before).abs() > 0.75) {
        let text = "Suspend/resume detected; firmware automatic restored.";
        return Err(pause(text));
    }
    *before = Some(gap);
    Ok(())
}

impl Session<'_> {
    fn run(mut self) {
        let (mut reason, mut outcome) = ("Controller disconnected".to_owned(), "pause");
        if let Err(error) = self.start().and_then(|()| self.control()) {
            (reason, outcome) = (error.message().to_owned(), outcome_of(&error));
            self.state.error.clone_from(&reason);
        }
        self.finish(&reason, outcome);
    }

    fn start(&mut self) -> Result<(), Error> {
        check_owners(&self.root)?;
        self.ec = Some(Ec::new(self.host.ports()?, self.diag, None));
        let known = validated_firmware(&self.root);
        let ec = opened(&mut self.ec)?;
        // only reads come before the first write
        let mut initial = ec.transaction(Ec::plausible)?;
        self.ec_sample = Some(initial.clone());
        let pair = (self.bios.clone(), initial.ec_version.clone());
        let found = initial.override_;
        if !known.contains(&pair) {
            // an unproven interface gets no write, not even a release, until it looks sane
            let sane = check_ec_temperature(&initial).and_then(|()| {
                // what a self-test that was killed left
                match [0, SELF_TEST_RPM, MAX_RPM].contains(&found) {
                    true => Ok(()),
                    false => Err(fault(
                        "Unknown fan override on this BIOS/EC version; Fan Control was not started.",
                    )),
                }
            });
            if sane.is_err() {
                self.ec = None;
                return sane;
            }
        }
        if found != 0 {
            // With the owner's lock held and nobody else on the ports, a killed session or tool left it. Armed first:
            // when this release fails half-way, the one at the end of the session has to finish it.
            self.files.mark("armed")?;
            ec.transaction(Ec::release)?;
            self.diag
                .event("fan", "stale_override_released")
                .warning()
                .with(Key::WorkerId, &*self.files.session)
                .with(Key::Count, found)
                .log();
            initial = confirm_automatic(ec)?;
            self.ec_sample = Some(initial.clone());
            self.files.unmark("armed")?;
        }
        self.files.settle();
        // only now: a sensor that cannot be read must not keep the fan at what a killed session left
        self.sensors.insert(Sensors::open(&self.root)?).read()?;
        check_ec_temperature(&initial)?;
        self.files.pulse(false, 0)?;
        self.start_backup()?;
        if !known.contains(&pair) {
            self.stage = "self_test";
            initial = self.self_test()?;
            self.ec_sample = Some(initial.clone());
            remember_firmware(&self.root, self.diag, &pair);
            self.diag
                .event("fan", "firmware_validated")
                .with(Key::WorkerId, &*self.files.session)
                .with(Key::Version, format!("{}/{}", pair.0, pair.1))
                .log();
        }
        self.state.know(&initial);
        self.state.automatic = true;
        self.state.fact("guardian_pid", std::process::id());
        let backup = self.child.as_ref().map(Child::id);
        self.state.fact("backup_pid", backup);
        self.ipc.send(&self.state.packet("ready"))?;
        self.diag
            .event("fan", "worker_ready")
            .with(Key::Source, "owner")
            .with(Key::WorkerId, &*self.files.session)
            .log();
        Ok(())
    }

    /// Start the backup and wait until it has looked at everything itself.
    fn start_backup(&mut self) -> Result<(), Error> {
        let selectors = opened(&mut self.ec)?.baseline;
        let selectors = selectors.ok_or_else(|| fault("The EC was not read."))?;
        let (ready, its_end) = pipe2(OFlag::O_CLOEXEC).map_err(os)?;
        let me = legion_sys::pidfd_open(std::process::id())?;
        // This process has no other thread and starts nothing else, so nobody else inherits these. The owner's lock
        // stays taken until the backup has ended too.
        let mut args = vec![];
        for fd in [self._owner.as_fd(), its_end.as_fd(), me.as_fd()] {
            fcntl(fd, FcntlArg::F_SETFD(FdFlag::empty())).map_err(os)?;
            args.push(fd.as_raw_fd().to_string());
        }
        args.push(self.files.session.clone());
        args.extend(selectors.0.map(|selector| selector.to_string()));
        let mut command = self.host.program("fan-backup", &args);
        command.stdin(Stdio::null()).stdout(Stdio::null());
        self.child = Some(command.stderr(Stdio::null()).spawn()?);
        drop((its_end, me));
        let guard = self.host.sleep().map_err(|error| match error.is_os() {
            true => retry(error.message()),
            false => error,
        });
        self.guard = Some(guard?);
        let mut byte = [0];
        if readable(ready.as_fd(), 1.0)? {
            nix::unistd::read(&ready, &mut byte).map_err(os)?;
        }
        match byte == *b"1" {
            true => Ok(()),
            false => Err(retry("Independent backup watchdog did not become ready.")),
        }
    }

    fn check_sleep(&mut self) -> Result<(), Error> {
        match &mut self.guard {
            Some(guard) => guard.check(),
            None => Err(fault("Fan sleep protection is not open.")),
        }
    }

    fn read_sensors(&mut self) -> Result<Temperatures, Error> {
        match &mut self.sensors {
            Some(sensors) => sensors.read(),
            None => Err(fault("The sensors are not open.")),
        }
    }

    /// The first session on a new (BIOS, EC) pair, with the backup and the inhibitor already there: a raised target has
    /// to read back exactly and the fan has to follow it, then a release has to read as the firmware's own control. It
    /// never makes the fan slower than the firmware has it.
    fn self_test(&mut self) -> Result<Status, Error> {
        self.self_test_steps().map_err(|error| {
            // when the backup acted, its own reason is the cause
            let acted = self.files.has("stop") || self.files.has("hard-max");
            if acted || error.name() != FAULT {
                return error;
            }
            self.diag
                .event("fan", "self_test_failed")
                .warning()
                .with(Key::WorkerId, &*self.files.session)
                .error(&error)
                .log();
            fault(CHANGED)
        })
    }

    fn self_test_steps(&mut self) -> Result<Status, Error> {
        let files = &self.files;
        let target = opened(&mut self.ec)?.transaction(|ec| {
            let target = match ec.status()?.rpm < SELF_TEST_RPM - 800 {
                true => SELF_TEST_RPM,
                false => MAX_RPM,
            };
            files.mark("armed")?;
            ec.set_target(target, &|| files.has("stop"))?;
            files.write("owned-target.json", json!({ "rpm": target }))?;
            Ok(target)
        })?;
        let near = |value: i64| (value - target).abs() as f64 <= 0.15 * target as f64;
        let deadline = monotonic() + self.host.times().self_test;
        let mut followed = 0;
        while followed < 2 {
            if monotonic() > deadline {
                return Err(fault("Fan tach did not follow the self-test target."));
            }
            // nothing is sent before we are ready: this is the end of the plugin
            if self.ipc.readable(0.25)? {
                return Err(pause("Fan check cancelled; firmware automatic restored."));
            }
            self.term.check()?;
            self.check_sleep()?;
            self.files.pulse(true, target)?;
            let sample = opened(&mut self.ec)?.transaction(Ec::status)?;
            if sample.override_ != target {
                return Err(fault("Fan override changed during the self-test."));
            }
            followed = match near(sample.rpm) && near(sample.effective) {
                true => followed + 1,
                false => 0,
            };
        }
        let files = &self.files;
        let ec = opened(&mut self.ec)?;
        ec.transaction(|ec| {
            ec.release()?;
            files.unmark("armed")
        })?;
        confirm_automatic(ec)
    }

    /// Until the plugin goes away or something is wrong.
    fn control(&mut self) -> Result<(), Error> {
        let mut awake = None;
        check_awake(&mut awake)?;
        let mut running: Option<(Curve, CurveControl)> = None;
        let mut revision = -1;
        let (mut next_sample, mut next_ec) = (monotonic(), monotonic());
        let (mut last_report, mut last_file, mut last_pulse) = (0.0, 0.0, 0.0);
        loop {
            let now = monotonic();
            self.stage = "sleep";
            self.term.check()?;
            check_awake(&mut awake)?;
            self.check_sleep()?;
            if self.files.has("stop") {
                return Err(fault("Independent watchdog withdrew the lease."));
            }
            if let Some(child) = &mut self.child
                && child.try_wait()?.is_some()
            {
                self.child = None;
                return Err(retry("Independent backup watchdog died."));
            }
            if self
                .ipc
                .readable((next_sample - now).clamp(0.0, SAMPLE_S))?
            {
                self.stage = "ipc";
                let Some(raw) = self.ipc.receive()? else {
                    return Ok(());
                };
                let command: Value = serde_json::from_slice(&raw)
                    .map_err(|e| Error::new(dk::INVALID, e.to_string()))?;
                if command["op"] != "configure" {
                    return Err(fault("Unknown fan command."));
                }
                self.stage = "configuration";
                let sequence = command["revision"].as_i64().filter(|s| *s > revision);
                let (Some(sequence), Some(enabled)) = (sequence, command["enabled"].as_bool())
                else {
                    return Err(fault("Stale/invalid fan configuration."));
                };
                let curve = validate_curve(&command["curve"])?;
                match enabled {
                    true => self.activate(curve, &mut running)?,
                    false => {
                        self.deactivate()?;
                        running = None;
                    }
                }
                revision = sequence;
                self.state.fact("revision", revision);
                (next_sample, next_ec) = (monotonic(), monotonic());
                self.ipc.send(&self.state.packet("configured"))?;
            }
            let now = monotonic();
            if now < next_sample {
                continue;
            }
            self.stage = "sensor";
            let temperatures = self.read_sensors()?;
            let target = match &mut running {
                Some((curve, control)) => control.step(curve, temperatures.highest(), now),
                None => 0,
            };
            if now >= next_ec || target != self.state.target {
                self.stage = "ec_readback";
                self.follow(running.as_mut().map(|(_, control)| control), target, now)?;
                next_ec = now + 0.5;
            }
            self.state.fact("temperatures", temperatures.to_json());
            self.state.samples += 1;
            next_sample = now + if self.state.active { SAMPLE_S } else { 1.0 };
            // three signs of life for each time the backup waits for one
            if now - last_pulse >= 1.0 {
                self.files.pulse(self.state.active, self.state.target)?;
                last_pulse = now;
            }
            if now - last_file >= 2.0 {
                self.receipt("", now)?;
                last_file = now;
            }
            if now - last_report >= 0.5 {
                match self.ipc.send(&self.state.packet("telemetry")) {
                    Ok(()) => last_report = now,
                    // a plugin that does not read never holds up the fan
                    Err(error) if error.errno() == Some(Errno::EAGAIN as i32) => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }

    fn receipt(&self, reason: &str, now: f64) -> Result<(), Error> {
        self.files.last(
            json!({"active": self.state.active, "automatic": self.state.automatic, "reason": reason,
                "state": self.state.to_json(), "session": self.files.session, "monotonic": now}),
        )
    }

    /// Turn the curve on, or change it.
    fn activate(
        &mut self,
        curve: Curve,
        running: &mut Option<(Curve, CurveControl)>,
    ) -> Result<(), Error> {
        let temperatures = self.read_sensors()?;
        let highest = temperatures.highest();
        let (current, control) = running.get_or_insert_with(|| {
            let control = CurveControl::new(monotonic(), highest, &curve);
            (curve, control)
        });
        if *current != curve {
            control.retarget(highest, monotonic());
        }
        let (files, state, sample) = (&self.files, &mut self.state, &mut self.ec_sample);
        let activated = opened(&mut self.ec)?.transaction(|ec| {
            adopt_hard_max(ec, files, state, control, monotonic())?;
            if highest >= HARD_MAX_C {
                control.step(&curve, highest, monotonic());
            }
            if ec.override_()? != state.expected()? {
                return Err(fault("Fan ownership changed before activation."));
            }
            files.mark("armed")?;
            if ec.override_()? != encode_target(control.target)? {
                ec.set_target(control.target, &|| files.has("stop"))?;
                state.writes += 1;
            }
            let activated = read_status(ec, sample)?;
            files.write("owned-target.json", json!({ "rpm": control.target }))?;
            Ok(activated)
        })?;
        *current = curve;
        // only a new target starts the check of a stop again: repeated saves must not put it off
        if !state.active || control.target != state.target {
            state.target_changed_at = Some(monotonic());
        }
        state.know(&activated);
        state.active = true;
        state.automatic = false;
        state.target = control.target;
        state.stop_verified = control.target == 0 && activated.rpm == 0 && activated.effective == 0;
        state.fact("temperatures", temperatures.to_json());
        state.fact("sampled_at", monotonic());
        Ok(())
    }

    /// Back to the firmware; the session stays.
    fn deactivate(&mut self) -> Result<(), Error> {
        let files = &self.files;
        let ec = opened(&mut self.ec)?;
        ec.transaction(|ec| {
            ec.release()?;
            files.unmark("armed")?;
            files.unmark("hard-max")
        })?;
        self.state.released(&confirm_automatic(ec)?);
        self.receipt("Custom disabled", monotonic())
    }

    /// Compare the EC with what it was told, then tell it the new target.
    fn follow(
        &mut self,
        mut control: Option<&mut CurveControl>,
        mut target: i64,
        now: f64,
    ) -> Result<(), Error> {
        let times = self.host.times();
        let (files, state, sample) = (&self.files, &mut self.state, &mut self.ec_sample);
        let (root, diag, stage) = (&self.root, self.diag, &mut self.stage);
        opened(&mut self.ec)?.transaction(|ec| {
            if let Some(control) = control.as_deref_mut()
                && adopt_hard_max(ec, files, state, control, now)?
            {
                target = MAX_RPM;
            }
            let mut current = read_status(ec, sample)?;
            check_ec_temperature(&current)?;
            let expected = state.expected()?;
            if current.override_ != expected {
                current = confirm_change(ec, sample, current.override_, expected, root, diag)?;
            }
            if target != state.target {
                ec.set_target(target, &|| files.has("stop"))?;
                state.target = target;
                state.writes += 1;
                state.target_changed_at = Some(now);
                current = read_status(ec, sample)?;
            }
            let (rpm, effective) = (current.rpm, current.effective);
            if let Some(control) = &control {
                if control.is_stalled(rpm, now, times.tach_grace) {
                    *stage = "tach";
                    return Err(fault("Fan did not reach a stable running speed."));
                }
                let since = now - state.target_changed_at.unwrap_or(now);
                if target == 0 && stop_timed_out(rpm, effective, since, times.stop_settle) {
                    let text = "Fan stop did not reach zero; firmware automatic restored.";
                    return Err(fault(text));
                }
                files.write("owned-target.json", json!({ "rpm": target }))?;
            }
            state.stop_verified = state.active && target == 0 && rpm == 0 && effective == 0;
            state.know(&current);
            state.fact("sampled_at", now);
            Ok(())
        })
    }

    /// Whatever happened: release, write down why, let the backup end, tell the plugin.
    fn finish(mut self, reason: &str, outcome: &str) {
        let mut outcome = outcome.to_owned();
        let opened = self.ec.is_some();
        if let Some(ec) = &mut self.ec {
            match stop_release(ec, &self.files, reason, &outcome, true) {
                Ok((status, first)) => {
                    self.state.released(&status);
                    outcome = first;
                }
                Err(error) => {
                    self.state.error = error.message().to_owned();
                    self.state.active = false;
                    self.state.automatic = false;
                    outcome = "fault".into();
                }
            }
        }
        self.state.fact("outcome", &*outcome);
        if outcome != "pause" {
            let why = match self.state.error.as_str() {
                "" => reason,
                error => error,
            };
            let mut sample = self
                .ec_sample
                .as_ref()
                .map(Status::to_map)
                .unwrap_or_default();
            if let Some(sensors) = &self.sensors {
                sample.extend(sensors.last.clone());
            }
            self.files.record_fault(why, self.stage, &outcome, sample);
        }
        // it sees the stop within half a second; while it lives, the fan is not free for the next session
        let deadline = monotonic() + 2.0;
        while let Some(child) = &mut self.child
            && monotonic() < deadline
        {
            match child.try_wait() {
                Ok(None) => sleep(0.05),
                _ => self.child = None,
            }
        }
        let _ = self.ipc.send(&self.state.packet("closed"));
        let event = self.diag.event("fan", "worker_closed");
        let event = match outcome.as_str() {
            "pause" => event,
            _ => event.warning(),
        };
        event
            .with(Key::Source, "owner")
            .with(Key::Stage, self.stage)
            .with(Key::WorkerId, &*self.files.session)
            .with(Key::Outcome, &*outcome)
            .with(Key::Reason, reason)
            .with(Key::Restored, self.state.automatic)
            .with(Key::Pending, !self.state.automatic)
            .log();
        // the console may go to sleep only now
        self.guard = None;
        if self.child.is_none() && (self.state.automatic || !opened) {
            self.files.remove();
        }
    }
}

/// Read a changed override once more, writing nothing: one disturbed read of a port is no change of owner. Zero twice:
/// the firmware took the fan back by itself, which is safe, so another session may try. Any other value: a foreign
/// writer.
pub(super) fn confirm_change(
    ec: &mut Ec,
    sample: &mut Option<Status>,
    first: i64,
    expected: i64,
    root: &Root,
    diag: &Diag,
) -> Result<Status, Error> {
    sleep(0.05);
    let current = read_status(ec, sample)?;
    let (now, mode) = (current.override_, current.power_mode);
    // part of the reason, which last-fault.json and the log carry past a reboot
    let detail = format!("(read {first} then {now}, expected {expected}, power mode {mode})");
    if first == 0 && now == 0 {
        return Err(retry(format!("Firmware took the fan back {detail}.")));
    }
    if now != expected {
        return Err(fault(format!(
            "Fan override changed outside its owner {detail}.{}",
            foreign_writers(root)
        )));
    }
    diag.event("fan", "override_misread")
        .warning()
        .with(Key::Reason, detail)
        .log();
    check_ec_temperature(&current)?;
    Ok(current)
}
