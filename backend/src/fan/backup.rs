// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The process that watches the guardian: it releases the fan when the guardian dies or hangs (by a pidfd, so it never
//! kills another process that got the same pid), and sets full speed at 100 °C when the guardian does not get to it.

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};

use dk::{Error, json};

use super::ec::{Baseline, Ec, TIMED_OUT, fault, outcome_of};
use super::guardian::{Term, stop_release};
use super::hw::{Files, Host, Sensors, monotonic, readable};
use super::policy::{HARD_MAX_C, MAX_RPM, encode_target};
use super::sleep::SleepGuard;
use crate::core::Clock;
use crate::diag::{Diag, Key};

/// Without a pulse for this long the guardian counts as hanging.
const LEASE_S: f64 = 3.0;

/// `fan-backup <lock> <ready> <pidfd> <session> <4 selectors>`, as the guardian starts it.
pub fn run(host: &dyn Host, args: &[String]) -> i32 {
    let fd = |i: usize| -> Option<OwnedFd> { legion_sys::own_fd(args.get(i)?.parse().ok()?).ok() };
    let selectors = || {
        let selectors = args.get(4..)?.iter().map(|arg| arg.parse::<u8>().ok());
        Some(Baseline(
            selectors.collect::<Option<Vec<_>>>()?.try_into().ok()?,
        ))
    };
    let (Some(lock), Some(ready), Some(owner), Some(session), Some(selectors)) =
        (fd(0), fd(1), fd(2), args.get(3), selectors())
    else {
        eprintln!("fan-backup is started by the fan's guardian only");
        return 2;
    };
    let _ = nix::unistd::setsid();
    let root = host.root();
    let mut backup = Backup {
        host,
        diag: Diag::worker(&root, &Clock::real(), "fan"),
        files: Files::of(&root, session),
        ec: None,
        sensors: None,
        guard: None,
        owner,
        stage: "backup_startup",
    };
    backup.diag.note_panics();
    let (reason, outcome) = match backup.watch(selectors, ready.into()) {
        Ok((reason, outcome)) => (reason.to_owned(), outcome),
        Err(error) => (error.message().to_owned(), outcome_of(&error)),
    };
    backup.finish(&reason, outcome);
    // only now the fan is free for another session
    drop(lock);
    0
}

struct Backup<'a> {
    host: &'a dyn Host,
    diag: Diag,
    files: Files,
    ec: Option<Ec>,
    sensors: Option<Sensors>,
    guard: Option<Box<dyn SleepGuard>>,
    /// The pidfd of the guardian.
    owner: OwnedFd,
    stage: &'static str,
}

impl Backup<'_> {
    /// Until the guardian is gone, hangs or stops; why, and how that counts.
    fn watch(
        &mut self,
        selectors: Baseline,
        mut ready: File,
    ) -> Result<(&'static str, &'static str), Error> {
        let term = Term::new()?;
        let ec = Ec::new(self.host.ports()?, &self.diag, Some(selectors));
        let ec = self.ec.insert(ec);
        let sensors = self.sensors.insert(Sensors::open(&self.host.root())?);
        // its own connection and inhibitor: the guardian's end with the guardian
        let guard = self.guard.insert(self.host.sleep()?);
        sensors.read()?;
        if ec.transaction(Ec::status)?.override_ != 0 {
            return Err(fault("Backup readiness requires firmware automatic."));
        }
        ready.write_all(b"1")?;
        drop(ready);
        let mut next_temperature = 0.0;
        loop {
            let now = monotonic();
            term.check()?;
            guard.check()?;
            let pulse = self.files.read("pulse.json")?["monotonic"].as_f64();
            let pulse = pulse.ok_or_else(|| fault("The guardian's pulse is unreadable."))?;
            if now >= next_temperature {
                self.stage = "backup_sensor";
                let temperature = sensors.read()?.highest();
                match independent_hard_max(ec, &self.files, temperature) {
                    // the guardian holds the fan and is alive: look again, the lease still ends a hang
                    Err(error) if error.name() == TIMED_OUT => {}
                    result => result?,
                }
                next_temperature = now + 0.5;
            }
            if self.files.has("stop") {
                return Ok(("Control withdrawn", "pause"));
            }
            if now - pulse >= LEASE_S {
                self.stage = "backup_progress";
                return Ok(("EC owner progress lease expired", "retry"));
            }
            // wakes at once when the guardian dies
            let wait = (pulse + LEASE_S - monotonic()).clamp(0.0, 0.5);
            if readable(self.owner.as_fd(), wait)? {
                self.stage = "backup_owner_exit";
                return Ok(("EC owner died", "retry"));
            }
        }
    }

    fn owner_dead(&self) -> bool {
        readable(self.owner.as_fd(), 0.0) == Ok(true)
    }

    fn kill_owner(&self) {
        // an error: it is gone, which is what the kill was for
        if legion_sys::pidfd_kill(self.owner.as_fd()).is_ok() {
            let _ = readable(self.owner.as_fd(), 0.5);
        }
    }

    fn finish(mut self, reason: &str, outcome: &str) {
        // after the guardian's own release the first cause is already written down
        let failed = outcome != "pause" && !self.files.has("stop");
        if failed {
            let sample = self.sensors.as_ref().map(|s| s.last.clone());
            let sample = sample.unwrap_or_default();
            self.files.record_fault(reason, self.stage, outcome, sample);
        }
        let mut recovered = false;
        if let Some(mut ec) = self.ec.take() {
            // first end the guardian: it may hold the EC in the middle of a transaction
            if failed {
                self.kill_owner();
            }
            let mut release = |backup: &Self| {
                stop_release(&mut ec, &backup.files, reason, outcome, backup.owner_dead())
            };
            let released = release(&self).or_else(|_| {
                self.kill_owner();
                release(&self)
            });
            match released {
                Ok(_) => recovered = true,
                Err(error) => {
                    let _ = self.files.last(
                        json!({"active": false, "automatic": false, "reason": error.message(),
                            "outcome": "fault", "monotonic": monotonic()}),
                    );
                }
            }
        }
        if failed || !recovered {
            let event = self.diag.event("fan", "worker_recovery");
            let event = match recovered {
                true => event.warning(),
                false => event.failure(),
            };
            event
                .with(Key::Stage, self.stage)
                .with(Key::Source, "backup")
                .with(Key::Restored, recovered)
                .with(Key::WorkerId, &*self.files.session)
                .with(Key::Outcome, outcome)
                .with(Key::Reason, reason)
                .log();
        }
        // the console may go to sleep only now
        self.guard = None;
        if recovered && self.owner_dead() {
            self.files.remove();
        }
    }
}

/// Full speed at 100 °C whatever the guardian does. The EC's lock covers the owned target and both writers; the marker
/// lets the guardian take the new target over before it compares its old one. An unknown override is a fault, never
/// overwritten.
pub(super) fn independent_hard_max(
    ec: &mut Ec,
    files: &Files,
    temperature: f64,
) -> Result<(), Error> {
    if temperature < HARD_MAX_C || !files.has("armed") {
        return Ok(());
    }
    ec.transaction(|ec| {
        if files.has("stop") || !files.has("armed") {
            return Ok(());
        }
        if ec.override_()? != encode_target(files.owned_target()?)? {
            let text = "Fan ownership changed before independent hard maximum.";
            return Err(fault(text));
        }
        files.mark("hard-max")?;
        ec.set_target(MAX_RPM, &|| files.has("stop"))?;
        files.write("owned-target.json", json!({ "rpm": MAX_RPM }))
    })
}
