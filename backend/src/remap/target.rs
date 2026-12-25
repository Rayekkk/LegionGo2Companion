// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The kind of virtual pad InputPlumber gives Steam and the games.
//!
//! - Steam Deck is the system's own: with it chosen and nothing of ours left, InputPlumber is not even asked.
//! - Another kind is on trial for [`TRIAL`] first and saved only when the user keeps it.
//! - SteamOS puts Steam Deck back on every new device (after a sleep, a detached pad, the FPS switch), so the choice is
//!   set again then, also while an updater of someone else runs. Only Steam Deck and what we set are replaced, never a
//!   kind another program chose.
//! - InputPlumber answers before it changes anything: only the kind read back counts.
//! - A kind that failed is not set in the place of Steam Deck again before the next choice, wake or controller event;
//!   after a pad died, not before the next choice or wake. The way back is tried until it works.

use std::time::Duration;

use dk::Error;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::profile::remap_err;
use super::{BUSCTL_DEFAULT_TIMEOUT, Worker, saved_extras, watch};
use crate::core::Env;
use crate::core::work::{Monitor, Op};
use crate::diag::{Key, shown};
use crate::inputplumber::{self, INTERFACE, Pad, SERVICE};

pub(super) const DECK: &str = "deck-uhid";

/// InputPlumber's id, the label, and whether it is offered.
pub(super) const KINDS: [(&str, &str, bool); 3] = [
    (DECK, "Steam Deck", true),
    ("ds5-edge", "DualSense Edge", true),
    ("xbox-elite", "Xbox Elite", true),
];

/// The keys in `extras`: the user's choice, absent for Steam Deck, and the kind we set, until it is given back.
const CHOICE: &str = "controller";
const APPLIED: &str = "target_applied";

const TRIAL: Duration = Duration::from_secs(15);
const CONFIRM: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(50);
/// A pad that is just being replaced can look dead between two questions.
const REPLACED: Duration = Duration::from_millis(200);

const DEAD: &str = "The virtual controller stopped working. Companion is restoring it.";

/// Whether the user may choose it.
pub(super) fn offered(id: &str) -> bool {
    KINDS
        .iter()
        .any(|(kind, _, offered)| *kind == id && *offered)
}

fn known(id: &str) -> Option<&'static str> {
    KINDS.iter().map(|kind| kind.0).find(|kind| *kind == id)
}

/// A kind that is used until the user keeps it or the time is over.
#[derive(Clone, Copy)]
pub(super) struct Trial {
    kind: &'static str,
    until: Instant,
}

struct Saved {
    want: &'static str,
    applied: Option<&'static str>,
}

/// Only Steam Deck and what we set are replaced.
fn next_target(pad: &Pad, want: &'static str, applied: Option<&str>) -> Option<&'static str> {
    let Pad::Kind(now) = pad else { return None };
    (now != want && (now == DECK || Some(now.as_str()) == applied)).then_some(want)
}

impl Worker {
    fn saved_target(&self, env: &Env) -> Result<Saved, Error> {
        let extras = self.open_store(env)?.get("extras")?.unwrap_or_default();
        let kind = |key: &str| {
            let kind = extras[key].as_str().and_then(known);
            kind.filter(|kind| *kind != DECK)
        };
        let choice = kind(CHOICE).filter(|kind| (self.offered)(kind));
        Ok(Saved {
            want: choice.unwrap_or(DECK),
            applied: kind(APPLIED),
        })
    }

    fn save_target(&self, env: &Env, key: &str, kind: Option<&str>) -> Result<(), Error> {
        let store = self.open_store(env)?;
        let mut extras = saved_extras(&store)?;
        let before = match kind {
            Some(kind) => extras.insert(key.to_owned(), json!(kind)),
            None => extras.remove(key),
        };
        if before == kind.map(|kind| json!(kind)) {
            return Ok(());
        }
        store.set("extras", extras)?;
        store.commit()
    }

    fn pad(&self, device: &str) -> Result<Pad, Error> {
        let get = |path: &str, interface: &str, name: &str| {
            self.hw
                .busctl_json(&["get-property", SERVICE, path, interface, name])
        };
        inputplumber::read_pad(get, device)
    }

    fn settled_pad(&self, env: &Env, device: &str) -> Result<Pad, Error> {
        match self.pad(device)? {
            Pad::Dead => {
                env.clock.wait(REPLACED);
                self.pad(device)
            }
            pad => Ok(pad),
        }
    }

    fn send_target(&self, env: &Env, device: &str, kind: &str) -> Result<(), Error> {
        inputplumber::remove_stale_rules(&env.root, &env.diag, || self.hw.reload_udev());
        // the keyboard and the mouse stay the same devices, so a held key is still released
        let args = [
            "call",
            SERVICE,
            device,
            INTERFACE,
            "SetTargetDevices",
            "as",
            "3",
            kind,
            "keyboard",
            "mouse",
        ];
        self.hw.busctl_text(&args, BUSCTL_DEFAULT_TIMEOUT).map(drop)
    }

    /// Which kind is ours: the noted one, or the one before it when that is still there after a change without an answer.
    fn ours(
        &self,
        env: &Env,
        pad: &Pad,
        noted: Option<&'static str>,
    ) -> Result<Option<&'static str>, Error> {
        let before = self.lock().unsure.take().filter(|kind| pad.is(kind));
        if before.is_some() {
            self.save_target(env, APPLIED, before)?;
        }
        Ok(before.or(noted))
    }

    /// Set the kind and see it there. `before` is the one of ours until now.
    fn set_target(
        &self,
        env: &Env,
        device: &str,
        kind: &'static str,
        before: Option<&'static str>,
    ) -> Result<(), Error> {
        if kind != DECK {
            self.save_target(env, APPLIED, Some(kind))?;
        }
        let sent = self.send_target(env, device, kind);
        let until = env.clock.now() + CONFIRM;
        let pad = loop {
            let pad = self.pad(device);
            if pad.as_ref().is_ok_and(|pad| pad.is(kind)) || env.clock.now() >= until {
                break pad;
            }
            env.clock.wait(POLL);
        };
        let event = env.diag.event("controller", "controller_type");
        let error = match pad {
            Ok(pad) if pad.is(kind) => {
                event
                    .with(Key::Mode, kind)
                    .with(Key::Outcome, "confirmed")
                    .log();
                return match kind {
                    DECK => self.save_target(env, APPLIED, None),
                    _ => Ok(()),
                };
            }
            Ok(Pad::Dead) => remap_err(DEAD),
            Ok(pad) => {
                if pad == Pad::None && kind != DECK {
                    // the last try to leave a pad; what is told is the failure before it
                    let _ = self.send_target(env, device, DECK);
                } else if before.is_some_and(|before| pad.is(before)) {
                    self.save_target(env, APPLIED, before)?;
                }
                let text = "InputPlumber did not change the controller type. Try again.";
                sent.err().unwrap_or_else(|| remap_err(text))
            }
            Err(error) => {
                self.lock().unsure = before;
                sent.err().unwrap_or(error)
            }
        };
        event
            .warning()
            .error(&error)
            .with(Key::Mode, kind)
            .with(Key::Outcome, "not_confirmed")
            .log();
        Err(error)
    }

    /// Hold the choice, or the kind on trial. An error is tried again.
    pub(super) fn keep_target(&self, env: &Env) -> Result<(), Error> {
        let trial = {
            let mut inner = self.lock();
            let now = Instant::now();
            inner.trial = inner.trial.filter(|trial| now < trial.until);
            inner.trial.map(|trial| trial.kind)
        };
        let saved = self.saved_target(env)?;
        if trial.is_none() && saved.want == DECK && saved.applied.is_none() {
            self.lock().target_error.clear();
            return Ok(());
        }
        let (device, _) = self.find_device()?;
        let pad = self.settled_pad(env, &device)?;
        let applied = self.ours(env, &pad, saved.applied)?;
        let trial = trial.filter(|kind| pad.is(kind));
        let mut inner = self.lock();
        if trial.is_none() {
            inner.trial = None; // it ran on a device that is gone
        }
        if pad == Pad::Dead {
            // the restart that brings a pad back must not lead straight to the one that died
            inner.died = true;
            return Err(remap_err(DEAD));
        }
        let refused = inner.refused || inner.died;
        drop(inner);
        let want = trial.unwrap_or(saved.want);
        match next_target(&pad, want, applied) {
            None => {
                if want == DECK && pad != Pad::None {
                    self.save_target(env, APPLIED, None)?; // ours was replaced already
                }
                if pad.is(want) {
                    self.lock().target_error.clear();
                }
                Ok(())
            }
            Some(_) if refused && pad.is(DECK) => Ok(()),
            Some(kind) => {
                let set = self.set_target(env, &device, kind, applied);
                let mut inner = self.lock();
                match &set {
                    Ok(()) => inner.target_error.clear(),
                    Err(_) => inner.refused = true,
                }
                set
            }
        }
    }

    /// From now on no kind is held, and Steam Deck is back when the one we set is still there. The choice stays saved.
    pub(super) fn restore_target(&self, env: &Env) -> Result<(), Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut inner = self.lock();
            inner.trial = None;
            inner.pad = false;
        }
        let Some(applied) = self.saved_target(env)?.applied else {
            return Ok(());
        };
        let (device, _) = self.find_device()?;
        let pad = self.settled_pad(env, &device)?;
        let applied = self.ours(env, &pad, Some(applied))?;
        match applied.is_some_and(|applied| pad.is(applied)) {
            true => self.set_target(env, &device, DECK, None),
            false => Ok(()),
        }
    }

    /// For a module that is turned off: without a device there is nothing to give back.
    pub(super) fn withdraw_target(&self, env: &Env) -> Result<(), Error> {
        self.restore_target(env).or_else(|error| {
            let there = self.device_reachable();
            if there { Err(error) } else { Ok(()) }
        })
    }

    /// Steam Deck and the saved kind apply at once; any other one is on trial.
    pub(super) fn choose_target(&self, op: &Op, id: &str) -> Result<(), Error> {
        let kind = known(id).filter(|kind| *kind == DECK || (self.offered)(kind));
        let kind = kind.ok_or_else(|| Error::refusal("Unsupported controller type."))?;
        let env = &op.env;
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let saved = self.saved_target(env)?;
        if kind == DECK || kind == saved.want {
            self.forget_target();
            self.save_target(env, CHOICE, Some(kind).filter(|kind| *kind != DECK))?;
            self.keep_target(env)
        } else {
            self.try_target(op, kind, saved.applied)
        }
    }

    fn try_target(
        &self,
        op: &Op,
        kind: &'static str,
        applied: Option<&'static str>,
    ) -> Result<(), Error> {
        let fps = self.hw.fps_mode(op);
        op.check()?; // a pause makes that reading fail
        if fps {
            return Err(Error::refusal(
                "Turn off the FPS switch on the right controller first.",
            ));
        }
        let (device, _) = self.find_device()?;
        let pad = self.settled_pad(&op.env, &device)?;
        let applied = self.ours(&op.env, &pad, applied)?;
        match &pad {
            Pad::None => {
                return Err(Error::refusal(
                    "The controller is not ready. Try again in a moment.",
                ));
            }
            Pad::Dead => return Err(remap_err(DEAD)),
            Pad::Kind(now) if now == DECK || Some(now.as_str()) == applied => {}
            Pad::Kind(_) => {
                return Err(Error::refusal(
                    "Another program chose the controller type. Put the console to sleep and wake it, then try again.",
                ));
            }
        }
        self.forget_target();
        self.set_target(&op.env, &device, kind, applied)?;
        let until = Instant::now() + TRIAL;
        self.lock().trial = Some(Trial { kind, until });
        Ok(())
    }

    /// The user keeps the kind on trial.
    pub(super) fn confirm_target(&self, env: &Env) -> Result<(), Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let trial = self.lock().trial;
        let trial = trial.filter(|trial| Instant::now() < trial.until);
        let kept = match trial {
            Some(trial) => {
                let (device, _) = self.find_device()?;
                self.settled_pad(env, &device)?
                    .is(trial.kind)
                    .then_some(trial.kind)
            }
            None => None,
        };
        let Some(kind) = kept else {
            self.lock().trial = None;
            return Err(Error::refusal(
                "The previous controller type is back. Choose again to change it.",
            ));
        };
        self.save_target(env, CHOICE, Some(kind))?;
        self.lock().trial = None;
        Ok(())
    }

    /// A new choice or a wake: no trial goes on, and what failed or died is tried again.
    pub(super) fn forget_target(&self) {
        self.lock().died = false;
        self.forget_failure();
    }

    /// The same for a controller event, but InputPlumber's restart causes one too: a pad that died stays away.
    pub(super) fn forget_failure(&self) {
        let mut inner = self.lock();
        inner.trial = None;
        inner.refused = false;
        inner.target_error.clear();
    }

    pub(super) fn trial_left(&self) -> Option<Duration> {
        let trial = self.lock().trial;
        trial.map(|trial| trial.until.saturating_duration_since(Instant::now()))
    }

    /// The pad is read only when it may be another than Steam Deck.
    fn target_status(&self, env: &Env) -> Value {
        let (trial, mut error) = {
            let inner = self.lock();
            (inner.trial, inner.target_error.clone())
        };
        let trial = trial.filter(|trial| Instant::now() < trial.until);
        let chosen = self.saved_target(env).map_or_else(
            |failure| {
                error = shown(&failure);
                DECK
            },
            |saved| saved.want,
        );
        let device = match trial.is_some() || chosen != DECK {
            true => self.find_device().ok(),
            false => None,
        };
        let active = match device.map(|(device, _)| self.pad(&device)) {
            Some(Ok(Pad::Kind(kind))) => Some(kind),
            _ => None,
        };
        let options = KINDS.iter().filter(|kind| (self.offered)(kind.0));
        let options: Vec<Value> = options
            .map(|(id, label, _)| json!({"id": id, "label": label}))
            .collect();
        let trial = trial.map(|trial| {
            let left = trial.until.saturating_duration_since(Instant::now());
            json!({"id": trial.kind, "seconds_left": left.as_millis().div_ceil(1000) as u64})
        });
        json!({
            "options": options,
            "chosen": chosen,
            "active": active,
            "trial": trial,
            "error": error,
        })
    }

    /// [`Worker::keep_target`] for the watch: false when it is to be tried again.
    pub(super) fn repair_target(&self, env: &Env) -> bool {
        let kept = self.keep_target(env);
        let event = |state| {
            env.diag
                .transition("controller", "controller_type_kept", state)
        };
        match &kept {
            Ok(()) => event("ok").baseline().log(),
            Err(error) => {
                self.lock().target_error = shown(error);
                event("deferred").warning().error(error).log();
            }
        }
        kept.is_ok()
    }
}

/// The kind of virtual pad as the Controller module holds it, with Button mapping on or off. The two may run at the same
/// time: `op_lock` keeps their work apart, and only one watch is at work.
#[derive(Clone)]
pub struct PadType(pub(super) Worker);

impl PadType {
    /// Hold the choice from now on; without the console for it there is nothing to watch.
    pub async fn start(&self, op: &Op) -> Option<Monitor> {
        if !self.0.lock().is_go2 {
            return None;
        }
        self.0.forget_target();
        self.0.lock().pad = true;
        let w = self.0.clone();
        let hold = move |op: &Op| {
            let _guard = w.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            Ok(w.repair_target(&op.env))
        };
        let _ = op.blocking(hold).await; // a stop, or a pause that came in between: its end checks again
        let w = self.0.clone();
        Some(op.monitor(move |op| watch(op, w, true)))
    }

    /// `null` on a console without a choice.
    pub fn status(&self, env: &Env) -> Value {
        let there = self.0.lock().is_go2;
        if there {
            self.0.target_status(env)
        } else {
            Value::Null
        }
    }

    /// Steam Deck and the saved kind apply at once; any other one is on trial.
    pub async fn choose(&self, op: &Op, kind: Value) -> Result<(), Error> {
        let w = self.0.clone();
        let choose = move |op: &Op| w.choose_target(op, kind.as_str().unwrap_or_default());
        self.changed(op.blocking(choose).await)
    }

    /// Keep the kind on trial.
    pub async fn keep(&self, op: &Op) -> Result<(), Error> {
        let w = self.0.clone();
        self.changed(op.blocking(move |op| w.confirm_target(&op.env)).await)
    }

    /// The watch learns of the trial, or brings the saved kind back after a failure.
    fn changed(&self, result: Result<(), Error>) -> Result<(), Error> {
        self.look();
        result
    }

    /// Steam Deck again at a stop.
    pub async fn unload(&self, op: &Op) {
        let restore = Worker::restore_target;
        self.0.restore_at_unload(op, "controller", restore).await;
    }

    /// Steam Deck again for a module that is turned off.
    pub fn withdraw(&self, env: &Env) -> Result<(), Error> {
        self.0.withdraw_target(env)
    }

    /// The virtual pad may be another one now.
    pub fn look(&self) {
        self.0.wake.notify.notify_one();
        self.0.pad_wake.notify.notify_one();
    }

    /// After a wake, a controller event or the end of a maintenance.
    pub fn fresh(&self) {
        self.0.pad_wake.fresh();
    }
}
