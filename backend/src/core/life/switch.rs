// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Starting modules, bringing back what they did, and turning them on and off.
//!
//! The choice is saved before the hardware changes: a switch cut short is finished at the next start (`pending` gives
//! the hardware back and never starts the module; `resume` is brought back after the start).

use std::rc::Rc;
use std::time::Duration;

use dk::{Error, Value, json};
use tokio::time::Instant;

use super::{Choice, Core, Health, Held, START_LIMIT};
use crate::core::work::{Kind, PAUSED, STOPPED, Stop, spawn};
use crate::core::{Name, refusal_code};
use crate::diag::{Key, shown};

/// Refusals made before anything changed: the answer tells the user why, and it is safe to try again.
pub(super) const REFUSALS: [&str; 8] = [
    "unsupported_backend",
    "unsupported_device",
    "preflight_failed",
    "no_wifi",
    "backend_inactive",
    "iwd_inactive",
    "preference_disabled",
    "managed_profile_not_active",
];
/// After an update the band policy waits for Wi-Fi to connect again: about two minutes, then the next start tries.
const BAND_RETRY: Duration = Duration::from_secs(20);
const BAND_ATTEMPTS: u32 = 6;
/// How often a start that waits for a clean conflict scan looks again.
const GUARD_POLL: Duration = Duration::from_secs(1);

/// Work ended by a stop or a pause: nothing failed, and what is saved says how to go on.
fn interrupted(error: &Error) -> bool {
    [STOPPED, PAUSED].contains(&error.name())
}

impl Core {
    /// Start these modules, the enabled ones that apply and do not run yet, and let what is left from before go on
    /// beside the calls. While the conflict scan fails nothing starts; after a conflict or a stop nothing ever does.
    pub(super) async fn start_modules(self: &Rc<Self>, names: &[Name]) {
        let _one = self.pass.lock().await;
        while self.started.get() && self.shut() {
            if self.wait_or_close(GUARD_POLL).await {
                return;
            }
        }
        if !self.started.get() {
            return;
        }
        for &name in names {
            let slot = self.slot(name);
            if slot.choice().pending && slot.applies() && !self.paused(name) {
                let me = self.clone();
                spawn(&self.env.diag, async move {
                    let _held = me.hold(&[name]).await;
                    if me.slot(name).choice().pending && !me.closing.requested() {
                        me.withdraw(name, "module_recovery_failed").await;
                        me.publish();
                    }
                });
            }
        }
        for &name in names {
            let slot = self.slot(name);
            if self.closing.requested() || !self.started.get() {
                return;
            }
            // the user may be turning it on right now, or have done so while this waited
            let runs = slot.starting.get() || slot.begun.get() && slot.ready();
            if !slot.enabled() || !slot.applies() || self.paused(name) || runs {
                continue;
            }
            if let Some((Ok(()), held)) = self.start_in_turn(name, None).await
                && slot.choice() != Choice::on()
            {
                slot.starting.set(true);
                let me = self.clone();
                spawn(&self.env.diag, async move {
                    let _held = held;
                    let _ = me.bring_back(name).await; // noted in the module's status
                    me.publish();
                });
            }
        }
    }

    pub(super) fn paused(&self, name: Name) -> bool {
        name.is_controller() && self.env.shared.paused()
    }

    /// The modules' queues: waits for what runs in them.
    pub(super) async fn hold(&self, names: &[Name]) -> Held {
        let mut held = vec![];
        for name in names {
            held.push(self.slot(*name).queue.clone().lock_owned().await);
        }
        held
    }

    /// Start a module when no other is starting. `None`: it takes longer than [`START_LIMIT`] (it goes on, and ends
    /// in [`Core::finish_late`]) or the plugin stops.
    async fn start_in_turn(
        self: &Rc<Self>,
        name: Name,
        held: Option<Held>,
    ) -> Option<(Result<(), Error>, Held)> {
        self.slot(name).starting.set(true);
        // the queue first, as a switch does: in the other order each waits for what the other has
        let held = match held {
            None => tokio::time::timeout(START_LIMIT, self.hold(&[name])).await,
            Some(held) => Ok(held),
        };
        let _turn = self.turn.lock().await;
        if self.closing.requested() {
            return None;
        }
        let began = Instant::now();
        let me = self.clone();
        let mut start = tokio::task::spawn_local(async move {
            let held = match held {
                Ok(held) => held,
                Err(_) => me.hold(&[name]).await,
            };
            let result = me.start_one(name).await;
            (result, held)
        });
        let done = tokio::select! {
            done = &mut start => Some(done),
            _ = self.closing.wait() => return None,
            _ = tokio::time::sleep(START_LIMIT) => None,
        };
        if let Some(done) = done {
            self.slot(name).starting.set(false);
            return Some(done.unwrap_or_else(|_| (Err(self.crashed(name)), vec![])));
        }
        self.env
            .diag
            .event(name.as_str(), "module_start_slow")
            .warning()
            .with(Key::Seconds, seconds(began))
            .log();
        let me = self.clone();
        spawn(&self.env.diag, async move {
            let (_, held) = start
                .await
                .unwrap_or_else(|_| (Err(me.crashed(name)), vec![]));
            me.finish_late(name, began).await;
            drop(held);
        });
        None
    }

    /// A start that panicked: not ready, with a text.
    fn crashed(&self, name: Name) -> Error {
        let error = Error::new("PanicException", "The module stopped unexpectedly.");
        self.note_failed_start(name, &error);
        error
    }

    fn note_failed_start(&self, name: Name, error: &Error) {
        self.env
            .diag
            .event(name.as_str(), "module_start_failed")
            .failure()
            .error(error)
            .log();
        *self.slot(name).health.borrow_mut() = Health {
            ready: false,
            error: shown(error),
        };
    }

    async fn start_one(&self, name: Name) -> Result<(), Error> {
        let slot = self.slot(name);
        if !slot.enabled() {
            return Ok(()); // turned off while this waited for its turn: `bring_back` ends it
        }
        if slot.running.get() {
            return Ok(()); // started by a switch or a pass while this waited for the queue
        }
        let stop = Stop::default();
        if self.closing.requested() {
            stop.request();
        }
        *slot.stop.borrow_mut() = stop;
        let failed_before = slot.begun.replace(true) && !slot.ready();
        *slot.health.borrow_mut() = Health {
            ready: false,
            error: String::new(),
        };
        let result = async {
            if failed_before {
                // the failed start may have left monitors: they end before new ones begin
                self.stop_module(name).await?;
            }
            slot.module.start(self.op(name, Kind::Start)).await
        }
        .await;
        match result {
            Ok(()) => {
                slot.health.borrow_mut().ready = true;
                slot.running.set(true);
                Ok(())
            }
            Err(error) if error.name() == STOPPED => {
                // no failure: whoever stopped it unloads it
                self.env
                    .diag
                    .event(name.as_str(), "module_start_stopped")
                    .log();
                Err(error)
            }
            Err(error) => {
                self.note_failed_start(name, &error);
                if let Err(cleanup) = self.stop_module(name).await {
                    let text = format!(" Cleanup failed: {}", shown(&cleanup));
                    slot.health.borrow_mut().error += &text;
                }
                Err(error)
            }
        }
    }

    async fn finish_late(self: &Rc<Self>, name: Name, began: Instant) {
        let slot = self.slot(name);
        if slot.ready() {
            self.env
                .diag
                .event(name.as_str(), "module_started_late")
                .with(Key::Seconds, seconds(began))
                .log();
        }
        if !self.closing.requested() && self.started.get() {
            if slot.choice().pending {
                self.withdraw(name, "module_recovery_failed").await; // turned off while it started
            } else if slot.ready() && slot.choice() != Choice::on() {
                let _ = self.bring_back(name).await; // noted in the module's status
            }
        }
        slot.starting.set(false);
        self.publish();
    }

    /// Bring back what the user had before the module was turned off or the plugin updated, and save that it is done.
    /// The module's queue is held.
    async fn bring_back(self: &Rc<Self>, name: Name) -> Result<(), Error> {
        let slot = self.slot(name);
        let choice = slot.choice();
        let mut result = Ok(());
        if slot.enabled() && !choice.resume.is_empty() {
            slot.starting.set(true);
            let op = self.op(name, Kind::Work);
            result = slot.module.restore(op, choice.resume.clone()).await;
        }
        if result.is_ok() && slot.enabled() {
            result = self.choose(name, Choice::on()).await;
        }
        if slot.choice().pending {
            // turned off meanwhile, also while that was saved
            self.withdraw(name, "module_recovery_failed").await;
            slot.starting.set(false);
            return Ok(());
        }
        slot.starting.set(false);
        match &result {
            Err(error) if !interrupted(error) && (choice.update || name == Name::Wifi) => {
                // The module goes on without its choice, which waits; only what changed nothing is tried again. Without
                // the module, a band policy that does not apply here could not even be turned off.
                self.postpone_band(&choice, error);
                result = Ok(());
            }
            Err(error) if !interrupted(error) => self.give_up(name, &choice, error).await,
            _ => {} // brought back, or kept for the next start
        }
        result
    }

    /// The same beside the calls, for a module that runs but whose choices still wait: a pause cut that short.
    pub(super) fn bring_back_later(self: &Rc<Self>, name: Name) {
        let slot = self.slot(name);
        let waits = move |me: &Self| {
            let (slot, choice) = (me.slot(name), me.slot(name).choice());
            slot.enabled() && slot.ready() && !choice.pending && !choice.resume.is_empty()
        };
        if !waits(self) || slot.starting.get() {
            return;
        }
        let me = self.clone();
        spawn(&self.env.diag, async move {
            let _held = me.hold(&[name]).await;
            if waits(&me) && !me.closing.requested() {
                let _ = me.bring_back(name).await; // noted in the module's status
                me.publish();
            }
        });
    }

    /// Turning the module on failed: it is off, and its cleanup has to be confirmed before the next try.
    async fn give_up(&self, name: Name, choice: &Choice, error: &Error) {
        let slot = self.slot(name);
        *slot.choice.borrow_mut() = Some(Choice {
            pending: true,
            resume: choice.resume.clone(),
            error: shown(error),
            ..Choice::default()
        });
        self.save_noted(name).await;
        if slot.ready()
            && let Err(error) = self.stop_module(name).await
        {
            self.env
                .diag
                .event(name.as_str(), "module_recovery_stop_failed")
                .failure()
                .error(&error)
                .log();
        }
    }

    async fn save_noted(&self, name: Name) {
        if let Err(error) = self.save().await {
            self.env
                .diag
                .event(name.as_str(), "module_recovery_persist_failed")
                .failure()
                .error(&error)
                .log();
        }
    }

    fn postpone_band(self: &Rc<Self>, choice: &Choice, error: &Error) {
        if !REFUSALS.contains(&refusal_code(error).unwrap_or_default()) {
            return self.band_event("band_policy_restore_postponed", 1, error);
        }
        self.env
            .diag
            .event("wifi", "band_policy_restore_deferred")
            .warning()
            .error(error)
            .log();
        if !self.retrying_band.replace(true) {
            let (me, choice) = (self.clone(), choice.clone());
            spawn(&self.env.diag, async move {
                me.retry_band(choice).await;
                me.retrying_band.set(false);
            });
        }
    }

    fn band_event(&self, action: &str, attempts: u32, error: &Error) {
        self.env
            .diag
            .event("wifi", action)
            .warning()
            .with(Key::Attempts, attempts)
            .error(error)
            .log();
    }

    /// Until Wi-Fi is back; a switch of the module or a new choice of the user ends it.
    async fn retry_band(self: &Rc<Self>, choice: Choice) {
        let slot = self.slot(Name::Wifi);
        for attempt in 1..=BAND_ATTEMPTS {
            if self.wait_or_close(BAND_RETRY).await {
                return;
            }
            let _held = self.hold(&[Name::Wifi]).await;
            if self.closing.requested() || self.shut() || slot.choice() != choice || !slot.ready() {
                return; // what is still saved waits for the next start
            }
            let op = self.op(Name::Wifi, Kind::Work);
            let mut result = slot.module.restore(op, choice.resume.clone()).await;
            if result.is_ok() {
                result = self.choose(Name::Wifi, Choice::on()).await;
            }
            match result {
                Ok(()) => {
                    return self
                        .env
                        .diag
                        .event("wifi", "band_policy_restored")
                        .with(Key::Attempts, attempt)
                        .log();
                }
                Err(error) if interrupted(&error) => return,
                Err(error) => {
                    let again = REFUSALS.contains(&refusal_code(&error).unwrap_or_default());
                    if !again || attempt == BAND_ATTEMPTS {
                        return self.band_event("band_policy_restore_postponed", attempt, &error);
                    }
                }
            }
        }
    }

    /// End the module's work (its queue is held).
    pub(super) async fn stop_module(&self, name: Name) -> Result<(), Error> {
        self.slot(name).running.set(false);
        let unloaded = self
            .slot(name)
            .module
            .unload(self.op(name, Kind::Cleanup))
            .await;
        self.env.shared.drain(name).await; // threads outlive the task that waited for them
        unloaded?;
        self.env.diag.event(name.as_str(), "module_stopped").log();
        Ok(())
    }

    /// Give a module's hardware back and save that it is off; what fails is noted under `event` and stays pending. The
    /// module's queue is held.
    pub(super) async fn withdraw(&self, name: Name, event: &str) {
        let slot = self.slot(name);
        let resume = slot.choice().resume;
        let result = async {
            self.stop_module(name).await?;
            let done = slot.module.withdraw(self.op(name, Kind::Cleanup)).await;
            self.env.shared.drain(name).await;
            done?;
            let off = Choice {
                resume: resume.clone(),
                ..Choice::default()
            };
            self.choose(name, off).await
        }
        .await;
        if let Err(error) = result {
            self.env
                .diag
                .event(name.as_str(), event)
                .failure()
                .error(&error)
                .log();
            *slot.choice.borrow_mut() = Some(Choice {
                pending: true,
                resume,
                error: shown(&error),
                ..Choice::default()
            });
            self.save_noted(name).await;
        }
    }

    /// `modules_set_enabled`: only this module waits for it, or for a controller module the controllers.
    pub(super) async fn switch(self: &Rc<Self>, args: &[Value]) -> Result<Value, Error> {
        let (Some(name), Some(enabled)) = (
            args.first().and_then(Value::as_str).and_then(Name::parse),
            args.get(1).and_then(Value::as_bool),
        ) else {
            return Err(Error::refusal("Invalid module or enabled value."));
        };
        let slot = self.slot(name);
        if !slot.applies() {
            return Err(Error::refusal(
                "This module does not apply to this console.",
            ));
        }
        if enabled && self.starting(slot) {
            return Err(Error::refusal(
                "This module is still starting. Try again when it has finished.",
            ));
        }
        if !enabled && slot.starting.get() {
            self.turn_off_starting(name).await?;
            self.publish();
            return Ok(self.modules());
        }
        let group = [Name::Controller, Name::Rgb, Name::Vibration];
        let own = [name];
        let group: &[Name] = if name.is_controller() { &group } else { &own };
        let held = self.hold(group).await;
        // it may have waited: what let it in is checked again
        self.admit_open()?;
        if self.paused(name) {
            return Err(Error::new(PAUSED, crate::core::work::PAUSED_TEXT).into_refusal());
        }
        match enabled {
            true => self.turn_on(name, held).await?,
            false => self.turn_off(name, held).await?,
        }
        self.publish();
        Ok(self.modules())
    }

    async fn turn_on(self: &Rc<Self>, name: Name, held: Held) -> Result<(), Error> {
        let slot = self.slot(name);
        let choice = slot.choice();
        if choice.pending {
            return Err(Error::refusal(
                "Retry disabling this module to finish restoration first.",
            ));
        }
        if slot.enabled() && slot.ready() {
            return Ok(());
        }
        let on = Choice {
            resume: choice.resume.clone(),
            ..Choice::on()
        };
        self.choose(name, on.clone()).await?;
        match self.start_in_turn(name, Some(held)).await {
            None => Ok(()), // it goes on alone: the status says "starting"
            Some((Ok(()), _held)) => self.bring_back(name).await,
            Some((Err(error), _held)) => {
                if slot.choice().pending {
                    self.withdraw(name, "module_recovery_failed").await; // turned off meanwhile
                } else if !interrupted(&error) {
                    self.give_up(name, &on, &error).await;
                }
                self.publish();
                Err(error)
            }
        }
    }

    async fn turn_off(&self, name: Name, _held: Held) -> Result<(), Error> {
        let slot = self.slot(name);
        if !slot.enabled() && !slot.choice().pending {
            return Ok(());
        }
        if slot.enabled() {
            self.release_fan(name).await?;
        }
        self.mark_off(name).await?;
        self.withdraw(name, "module_withdraw_failed").await;
        Ok(())
    }

    /// Its hardware work is never cut short: the module is withdrawn when the start ends.
    async fn turn_off_starting(&self, name: Name) -> Result<(), Error> {
        if self.slot(name).enabled() {
            self.release_fan(name).await?;
        }
        self.mark_off(name).await
    }

    /// The fan goes back to the firmware first, also when the choice cannot be saved and beside a start that hangs.
    async fn release_fan(&self, name: Name) -> Result<(), Error> {
        if name != Name::Fan {
            return Ok(());
        }
        let op = self.op(name, Kind::Cleanup);
        let off = vec![json!(false), json!(false)];
        let answer = self
            .slot(name)
            .module
            .call(op, "fan_set_enabled", off)
            .await?;
        match answer.get("ok") == Some(&json!(false)) {
            true => crate::core::require_ok(&answer),
            false => Ok(()),
        }
    }

    /// Save that the module is to be off, with what turning it on again brings back.
    async fn mark_off(&self, name: Name) -> Result<(), Error> {
        let slot = self.slot(name);
        let choice = slot.choice();
        // what is still to be brought back is the user's choice; the live state is only what came before it
        let resume = match choice.pending || choice.update || !choice.resume.is_empty() {
            true => choice.resume,
            false => slot.module.resume(self.op(name, Kind::Cleanup)).await?,
        };
        let off = Choice {
            pending: true,
            resume,
            ..Choice::default()
        };
        self.choose(name, off).await?;
        self.publish();
        Ok(())
    }
}

fn seconds(since: Instant) -> f64 {
    (since.elapsed().as_secs_f64() * 10.0).round() / 10.0
}
