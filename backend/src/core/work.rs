// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What every piece of a module's work carries ([`Op`]): the stop signal, the controllers' pause, the two hardware
//! locks and the count of running threads.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use dk::Error;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::device::updater_busy;
use super::{Env, Name};
use crate::diag::{Diag, Event, PANIC};

/// The class of work a stop ended early; it is no failure.
pub const STOPPED: &str = "StartStopped";
/// The class of a call refused during controller maintenance.
pub const PAUSED: &str = "ControllerPaused";
/// The text for it.
pub const PAUSED_TEXT: &str = "Controller operations are paused for firmware maintenance.";
/// Before work with the controllers, how old the last look for a firmware updater may be.
const UPDATER_LOOK: Duration = Duration::from_secs(2);
/// The longest wait for a hardware lock: far beyond the few seconds one slow firmware call takes.
pub(crate) const LOCK_LIMIT: Duration = Duration::from_secs(30);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A signal given once: the plugin stops, or a module's work has to end.
#[derive(Clone, Default)]
pub struct Stop(Arc<StopState>);

#[derive(Default)]
struct StopState {
    on: Mutex<bool>,
    changed: Condvar,
    notify: Notify,
}

impl Stop {
    /// Give it.
    pub fn request(&self) {
        *lock(&self.0.on) = true;
        self.0.changed.notify_all();
        self.0.notify.notify_waiters();
    }

    /// Whether it was given.
    pub fn requested(&self) -> bool {
        *lock(&self.0.on)
    }

    /// Until it is given.
    pub async fn wait(&self) {
        loop {
            let mut notified = std::pin::pin!(self.0.notify.notified());
            notified.as_mut().enable();
            if self.requested() {
                return;
            }
            notified.await;
        }
    }

    /// In a thread: sleep this long, or until it is given (then `true`).
    pub fn sleep(&self, time: Duration) -> bool {
        let wait = self
            .0
            .changed
            .wait_timeout_while(lock(&self.0.on), time, |on| !*on);
        *wait.unwrap_or_else(|e| e.into_inner()).0
    }
}

/// A lock for threads whose wait ends.
#[derive(Default)]
struct Gate {
    busy: Mutex<bool>,
    freed: Condvar,
}

/// A hardware lock held; dropping it frees it.
#[must_use]
pub struct Held<'a>(&'a Gate);

impl Gate {
    fn enter(&self, limit: Duration) -> Result<Held<'_>, Error> {
        let (mut busy, _) = self
            .freed
            .wait_timeout_while(lock(&self.busy), limit, |busy| *busy)
            .unwrap_or_else(|e| e.into_inner());
        if *busy {
            return Err(Error::new(
                "HardwareBusy",
                "The hardware did not answer in time. Try again.",
            )
            .into_refusal());
        }
        *busy = true;
        Ok(Held(self))
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        *lock(&self.0.busy) = false;
        self.0.freed.notify_one();
    }
}

/// How many threads work for a module.
#[derive(Default)]
struct Running {
    count: AtomicUsize,
    ended: Notify,
}

/// What all modules share; part of [`Env`].
#[derive(Default)]
pub struct Shared {
    firmware: Gate,
    controller: Gate,
    paused: AtomicBool,
    /// The pause is only for an updater of someone else that turned up while the plugin ran.
    yielded: AtomicBool,
    /// Grows with each pause: work that began before one cannot go on after it.
    generation: AtomicU64,
    /// When a firmware updater was last looked for.
    looked: Mutex<Option<Duration>>,
    /// One was found and the controllers were paused for it.
    updater: Notify,
    running: [Running; Name::ALL.len()],
}

impl Shared {
    /// The firmware lock for one read outside a module's operation (the device report, choosing the modules); refused
    /// after `limit`.
    pub fn firmware(&self, limit: Duration) -> Result<Held<'_>, Error> {
        self.firmware.enter(limit)
    }

    /// Whether the controllers are in maintenance (fwupd may be writing them).
    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Close the controller modules' admission; `false`: it is closed already.
    pub fn pause(&self) -> bool {
        let first = !self.paused.swap(true, Ordering::SeqCst);
        if first {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        first
    }

    /// Whether the plugin itself may be writing the controllers' firmware: also when an updater ran at the start, as one
    /// of ours outlives the plugin.
    pub fn installing(&self) -> bool {
        self.paused() && !self.yielded.load(Ordering::SeqCst)
    }

    /// Open it again.
    pub fn resume(&self) {
        self.yielded.store(false, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
    }

    /// Pause the controllers when an updater of someone else (Steam, Discover, fwupdmgr) runs: it may be writing them.
    fn give_way(&self, env: &Env) {
        let now = env.clock.now();
        let before = lock(&self.looked).replace(now);
        if before.is_some_and(|at| now.saturating_sub(at) < UPDATER_LOOK) {
            *lock(&self.looked) = before;
        } else if updater_busy(&env.root) && self.pause() {
            self.yielded.store(true, Ordering::SeqCst);
            self.updater.notify_one();
        }
    }

    /// Until [`Op::controller`] paused the controllers for an updater.
    pub(super) async fn gave_way(&self) {
        self.updater.notified().await;
    }

    /// Until no thread works for the module.
    pub async fn drain(&self, module: Name) {
        let running = &self.running[module as usize];
        loop {
            let mut ended = std::pin::pin!(running.ended.notified());
            ended.as_mut().enable();
            if running.count.load(Ordering::SeqCst) == 0 {
                return;
            }
            ended.await;
        }
    }
}

/// One thread counted in [`Shared::running`] until it ends, also when nobody waits for it any more.
struct Counted(Arc<Shared>, Name);

impl Counted {
    fn new(shared: &Arc<Shared>, module: Name) -> Self {
        let running = &shared.running[module as usize];
        running.count.fetch_add(1, Ordering::SeqCst);
        Self(shared.clone(), module)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        let running = &self.0.running[self.1 as usize];
        running.count.fetch_sub(1, Ordering::SeqCst);
        running.ended.notify_waiters();
    }
}

/// Why a piece of work runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The module's start: after a stop it makes no further firmware call.
    Start,
    /// A call, a restored choice or a monitor: a stop ends it at its next [`Op::check`].
    Work,
    /// Giving the hardware back: a stop does not end it.
    Cleanup,
}

/// One piece of a module's work: pass it (or a clone) to everything that touches the hardware.
#[derive(Clone)]
pub struct Op {
    /// The module it works for.
    pub module: Name,
    /// Paths, clock, settings folder.
    pub env: Env,
    /// The log, with the RPC this belongs to.
    pub diag: Diag,
    kind: Kind,
    stop: Stop,
    /// The controllers' generation it began in; `None`: the one at each check (monitors, cleanups).
    generation: Option<u64>,
}

impl Op {
    pub(super) fn new(env: &Env, module: Name, kind: Kind, stop: &Stop) -> Self {
        let generation = match module.is_controller() && kind == Kind::Work {
            true => Some(env.shared.generation.load(Ordering::SeqCst)),
            false => None,
        };
        Self {
            module,
            env: env.clone(),
            diag: env.diag.clone(),
            kind,
            stop: stop.clone(),
            generation,
        }
    }

    pub(super) fn with_diag(self, diag: Diag) -> Self {
        Self { diag, ..self }
    }

    /// `Err` when this work may not go on: a stop came (not for a cleanup), or the controllers are in maintenance or
    /// were since it began. Call it between the steps of anything long.
    pub fn check(&self) -> Result<(), Error> {
        if self.stopped() {
            return Err(stopped());
        }
        self.unpaused()
    }

    /// Whether a stop ends this work.
    pub fn stopped(&self) -> bool {
        self.kind != Kind::Cleanup && self.stop.requested()
    }

    /// Whether a stop came, also for a cleanup: what is left has to fit into the 5 s Decky gives it.
    pub fn stopping(&self) -> bool {
        self.stop.requested()
    }

    /// For rolling back a half-finished hardware change: a stop does not refuse the restoration.
    pub fn rollback(&self) -> Self {
        Self {
            kind: Kind::Cleanup,
            ..self.clone()
        }
    }

    fn unpaused(&self) -> Result<(), Error> {
        let shared = &self.env.shared;
        let old = |began| began != shared.generation.load(Ordering::SeqCst);
        match self.module.is_controller() && (shared.paused() || self.generation.is_some_and(old)) {
            true => Err(paused()),
            false => Ok(()),
        }
    }

    /// The lock around one WMI or EC call: the Legion's AML aborts methods that run at once ("cannot release Mutex
    /// \[ECMT\]"). Innermost, in a thread ([`Op::blocking`]): never take another lock or wait for anything while it is
    /// held. A start that was stopped gets no further call: with the EC busy each can take seconds of the 5 s Decky
    /// gives a stop.
    pub fn firmware(&self) -> Result<Held<'_>, Error> {
        let held = self.env.shared.firmware(LOCK_LIMIT)?;
        match self.kind == Kind::Start && self.stop.requested() {
            true => Err(stopped()),
            false => Ok(held),
        }
    }

    /// The lock around one exchange with the controllers (an attribute's reads, write and confirmation): the MCU
    /// answers one command at a time, and neither driver matches a reply to its request. Innermost but for
    /// [`Op::firmware`], in a thread. Refused during maintenance, which begins here when a firmware updater turns up.
    pub fn controller(&self) -> Result<Held<'_>, Error> {
        let held = self.env.shared.controller.enter(LOCK_LIMIT)?;
        self.unpaused()?;
        self.env.shared.give_way(&self.env);
        self.unpaused()?;
        Ok(held)
    }

    /// Run blocking work in a thread. It ends on its own also when the caller goes away, and the module is not
    /// unloaded before it has.
    pub async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Op) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.unpaused()?;
        self.run(work).await
    }

    /// [`Op::blocking`] for work that changes nothing but InputPlumber's virtual devices: only the plugin's own firmware
    /// install stops it. SteamOS sets those devices itself while its updater runs, and nothing of it reaches the
    /// controllers; [`Op::controller`] stays refused.
    pub async fn blocking_virtual<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Op) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        if self.env.shared.installing() {
            return Err(paused());
        }
        self.run(work).await
    }

    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Op) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let op = self.clone();
        let counted = Counted::new(&self.env.shared, self.module);
        dk::blocking(move || {
            let _counted = counted;
            let result = work(&op);
            if let Err(error) = &result
                && ![STOPPED, PAUSED].contains(&error.name())
            {
                op.event("worker_failed")
                    .warning()
                    .error(error)
                    .repeat()
                    .log();
            }
            result
        })
        .await
        .map_err(worded)
    }

    /// In a thread: wait between two steps; `Err` as soon as a stop ends this work.
    pub fn pause(&self, time: Duration) -> Result<(), Error> {
        match self.kind == Kind::Cleanup || self.env.clock.is_fake() {
            true => self.env.clock.wait(time),
            false => drop(self.stop.sleep(time)),
        }
        self.check()
    }

    /// The same in async code.
    pub async fn sleep(&self, time: Duration) -> Result<(), Error> {
        let sleep = tokio::time::sleep(time);
        match self.kind {
            Kind::Cleanup => sleep.await,
            _ => {
                tokio::select! { _ = sleep => {}, _ = self.stop.wait() => {} }
            }
        }
        self.check()
    }

    /// Wait in a monitor loop without failing on controller maintenance pause; only a stop ends it.
    pub async fn wait_stop(&self, time: Duration) -> Result<(), Error> {
        let sleep = tokio::time::sleep(time);
        match self.kind {
            Kind::Cleanup => sleep.await,
            _ => {
                tokio::select! { _ = sleep => {}, _ = self.stop.wait() => {} }
            }
        }
        if self.stopped() {
            return Err(stopped());
        }
        Ok(())
    }

    /// A task that lives beside the calls (a drift check, a device watch). Keep the handle: [`Monitor::stop`] in
    /// `unload` ends it at its next await, and dropping it does too.
    pub fn monitor<F: Future<Output = Result<(), Error>> + 'static>(
        &self,
        task: impl FnOnce(Op) -> F,
    ) -> Monitor {
        let op = Self {
            kind: Kind::Work,
            generation: None,
            diag: self.env.diag.clone(),
            ..self.clone()
        };
        let future = task(op.clone());
        let task = tokio::task::spawn_local(async move {
            if let Err(error) = future.await
                && error.name() != STOPPED
            {
                op.event("monitor_failed").failure().error(&error).log();
            }
        });
        Monitor(task)
    }

    /// An event of this module.
    pub fn event(&self, action: &str) -> Event {
        self.diag.event(self.module.as_str(), action)
    }

    /// A polled state of this module.
    pub fn transition(&self, action: &str, state: &str) -> Event {
        self.diag.transition(self.module.as_str(), action, state)
    }
}

fn paused() -> Error {
    Error::new(PAUSED, PAUSED_TEXT).into_refusal()
}

pub(super) fn stopped() -> Error {
    Error::new(STOPPED, "Companion is stopping.").into_refusal()
}

/// A running [`Op::monitor`].
pub struct Monitor(JoinHandle<()>);

impl Monitor {
    /// Whether it has ended by itself.
    pub fn ended(&self) -> bool {
        self.0.is_finished()
    }

    /// End it and wait until it has (a thread it waited for ends on its own).
    pub async fn stop(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The value two reads in a row agree on, or `None` after four (in a thread). Every read of a hid-lenovo-go attribute
/// is a command to the pad, and the driver can hand back the reply to the one before: a single read can be stale.
pub fn settled_read<T: PartialEq>(
    op: &Op,
    mut read: impl FnMut() -> Result<T, Error>,
) -> Result<Option<T>, Error> {
    const GAP: Duration = Duration::from_millis(150);
    let mut last = read()?;
    for _ in 0..3 {
        op.env.clock.wait(GAP);
        let value = read()?;
        if value == last {
            return Ok(Some(value));
        }
        last = value;
    }
    Ok(None)
}

/// [`settled_read`], where a failed read only counts as one that agrees with no other: the pads now and then
/// leave a single read unanswered, mostly the first after a write.
pub fn settled_read_past_errors<T: PartialEq>(
    op: &Op,
    read: impl Fn() -> Result<T, Error>,
) -> Result<Option<T>, Error> {
    let failed = RefCell::new(None);
    let count = Cell::new(0);
    let value = settled_read(op, || {
        Ok(read().map_err(|error| {
            failed.replace(Some(error));
            count.set(count.get() + 1);
            count.get()
        }))
    })?;
    match (value, failed.take()) {
        (Some(Ok(value)), _) => Ok(Some(value)),
        (_, Some(error)) => Err(error),
        _ => Ok(None),
    }
}

/// A panic is an error like any other, with a text for the user; the log has its place.
pub(super) fn worded(error: Error) -> Error {
    match error == dk::panicked() {
        true => Error::new(PANIC, "The module stopped unexpectedly."),
        false => error,
    }
}

/// A task of the core that nobody waits for; a panic in it is logged.
pub(super) fn spawn(diag: &Diag, task: impl Future<Output = ()> + 'static) {
    let diag = diag.clone();
    let watched = tokio::task::spawn_local(task);
    tokio::task::spawn_local(async move {
        if watched.await.is_err() {
            diag.event("runtime", "background_task_failed")
                .failure()
                .error(&dk::panicked())
                .repeat()
                .log();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testing::{Scratch, env, op, run};

    #[test]
    fn hardware_calls_never_overlap_and_a_failed_one_frees_the_lock() {
        let env = env(&Scratch::new());
        let inside = Arc::new(AtomicUsize::new(0));
        let threads = [Name::Tdp, Name::Battery, Name::Fan].map(|module| {
            let (op, inside) = (op(&env, module, Kind::Work).0, inside.clone());
            std::thread::spawn(move || {
                for _ in 0..50 {
                    let _held = op.firmware().unwrap();
                    assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                    std::thread::yield_now();
                    inside.fetch_sub(1, Ordering::SeqCst);
                }
            })
        });
        for thread in threads {
            thread.join().unwrap();
        }
        let gate = Gate::default();
        let held = gate.enter(Duration::ZERO).unwrap();
        let busy = gate.enter(Duration::from_millis(5)).err().unwrap();
        assert!(busy.is_refusal() && busy.name() == "HardwareBusy");
        drop(held);
        assert!(gate.enter(Duration::ZERO).is_ok());
    }

    #[test]
    fn a_stop_ends_work_but_no_cleanup_and_a_stopped_start_gets_no_hardware() {
        let env = env(&Scratch::new());
        for (kind, goes_on, firmware) in [
            (Kind::Start, false, false),
            (Kind::Work, false, true),
            (Kind::Cleanup, true, true),
        ] {
            let (op, stop) = op(&env, Name::Tdp, kind);
            assert!(op.check().is_ok() && op.firmware().is_ok());
            stop.request();
            assert_eq!(op.check().is_ok(), goes_on, "{kind:?}");
            assert_eq!(op.pause(Duration::ZERO).is_ok(), goes_on, "{kind:?}");
            assert_eq!(op.firmware().is_ok(), firmware, "{kind:?}");
        }
    }

    #[test]
    fn a_stopped_monitor_has_ended_and_waits_end_with_the_stop() {
        struct Ends(Arc<AtomicUsize>);
        impl Drop for Ends {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        run(async {
            let env = env(&Scratch::new());
            let (work, stop) = op(&env, Name::Tdp, Kind::Work);
            let ended = Arc::new(AtomicUsize::new(0));
            let ends = Ends(ended.clone());
            let monitor = work.monitor(|op| async move {
                let _ends = ends;
                op.sleep(Duration::from_secs(3600)).await
            });
            tokio::task::yield_now().await;
            assert_eq!(ended.load(Ordering::SeqCst), 0);
            monitor.stop().await;
            assert_eq!(ended.load(Ordering::SeqCst), 1);

            let slept = std::time::Instant::now();
            assert!(!stop.sleep(Duration::from_millis(20)));
            assert!(slept.elapsed() >= Duration::from_millis(20));
            stop.request();
            assert!(stop.sleep(Duration::from_secs(60)));
            let began = tokio::time::Instant::now();
            let minute = Duration::from_secs(60);
            assert!(work.sleep(minute).await.is_err());
            assert_eq!(began.elapsed(), Duration::ZERO);
            // what gives the hardware back keeps its pauses
            let (cleanup, stop) = op(&env, Name::Tdp, Kind::Cleanup);
            stop.request();
            cleanup.sleep(minute).await.unwrap();
            assert!(began.elapsed() >= minute);
            cleanup.wait_stop(minute).await.unwrap();
            assert!(began.elapsed() >= 2 * minute);
        });
    }

    #[test]
    fn maintenance_closes_the_controllers_only() {
        let env = env(&Scratch::new());
        let (old, _) = op(&env, Name::Rgb, Kind::Work);
        let (cleanup, _) = op(&env, Name::Rgb, Kind::Cleanup);
        let (fan, _) = op(&env, Name::Fan, Kind::Work);
        assert!(env.shared.pause() && !env.shared.pause());
        for op in [&old, &cleanup] {
            assert_eq!(op.check().unwrap_err().name(), PAUSED);
            assert!(op.controller().is_err());
        }
        assert!(fan.check().is_ok());
        env.shared.resume();
        assert!(old.check().is_err() && cleanup.check().is_ok());
        assert!(op(&env, Name::Rgb, Kind::Work).0.check().is_ok());
    }

    #[test]
    fn a_thread_is_waited_for_also_when_its_caller_left() {
        run(async {
            let env = env(&Scratch::new());
            let (op, _) = op(&env, Name::Rgb, Kind::Work);
            let ended = Arc::new(AtomicBool::new(false));
            let done = ended.clone();
            let mut work = Box::pin(op.blocking(move |_| {
                std::thread::sleep(Duration::from_millis(50));
                done.store(true, Ordering::SeqCst);
                Err::<(), _>(Error::new("ModeConflict", "Two modes."))
            }));
            tokio::select! { biased; _ = &mut work => panic!(), _ = std::future::ready(()) => {} }
            drop(work);
            env.shared.drain(Name::Rgb).await;
            assert!(ended.load(Ordering::SeqCst));
            env.shared.drain(Name::Fan).await;
        });
    }

    #[test]
    fn a_monitor_ends_when_it_is_stopped_or_fails_with_an_event() {
        run(async {
            let env = env(&Scratch::new());
            let (op, stop) = op(&env, Name::Fan, Kind::Work);
            let ticks = std::rc::Rc::new(std::cell::Cell::new(0));
            let seen = ticks.clone();
            let monitor = op.monitor(|op| async move {
                loop {
                    op.sleep(Duration::from_secs(1)).await?;
                    seen.set(seen.get() + 1);
                }
            });
            tokio::time::sleep(Duration::from_millis(2500)).await;
            assert!(!monitor.ended());
            monitor.stop().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(ticks.get(), 2);
            let failing = op.monitor(|_| async { Err(Error::new("ModeConflict", "Two modes.")) });
            let stopped = op.monitor(|op| async move { op.sleep(Duration::from_secs(60)).await });
            stop.request();
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(failing.ended() && stopped.ended());
            assert_eq!(env.diag.records().len(), 1);
            let failed = env.diag.find("monitor_failed").unwrap();
            assert_eq!(failed["error"]["type"], "ModeConflict");
        });
    }

    #[test]
    fn a_stop_cuts_the_pause_of_work_but_not_of_a_cleanup() {
        let mut env = env(&Scratch::new());
        env.clock = crate::core::Clock::real();
        let pause = |kind, time| {
            let (op, stop) = op(&env, Name::Tdp, kind);
            stop.request();
            let began = std::time::Instant::now();
            let goes_on = op.pause(time).is_ok();
            (goes_on, began.elapsed())
        };
        let short = Duration::from_millis(20);
        let (goes_on, took) = pause(Kind::Cleanup, short);
        assert!(goes_on && took >= short);
        let long = Duration::from_secs(60);
        let (goes_on, took) = pause(Kind::Work, long);
        assert!(!goes_on && took < long);
    }

    /// Its op is not the one that began it: it lives through maintenance, and only its next check ends it.
    #[test]
    fn a_monitor_outlives_what_began_it() {
        run(async {
            let env = env(&Scratch::new());
            let begin = |kind| {
                let (began, stop) = op(&env, Name::Rgb, kind);
                let own = std::rc::Rc::new(RefCell::new(None));
                let seen = own.clone();
                drop(began.monitor(|op| {
                    seen.replace(Some(op));
                    async { Ok(()) }
                }));
                (own.take().unwrap(), stop)
            };
            let (in_call, _stop) = begin(Kind::Work);
            let (in_start, stop) = begin(Kind::Start);
            env.shared.pause();
            assert!(in_call.check().is_err());
            env.shared.resume();
            assert!(in_call.check().is_ok() && in_start.check().is_ok());
            stop.request();
            assert!(in_start.check().is_err());
            assert!(in_start.firmware().is_ok(), "to end what it began");
        });
    }

    #[test]
    fn a_monitor_ends_with_its_handle_and_logs_for_itself() {
        run(async {
            let env = env(&Scratch::new());
            let (work, _) = op(&env, Name::Fan, Kind::Work);
            let call = work.with_diag(env.diag.operation("decky", "fan_set_enabled"));
            call.event("asked").log();
            let monitor = call.monitor(|op| async move {
                loop {
                    op.event("tick").log();
                    op.sleep(Duration::from_secs(1)).await?;
                }
            });
            tokio::time::sleep(Duration::from_millis(1500)).await;
            drop(monitor);
            tokio::time::sleep(Duration::from_secs(5)).await;
            let records = env.diag.records();
            assert_eq!(records.len(), 3, "{records:?}");
            assert!(records[0]["operation_id"].is_string());
            // it outlives the call it began in
            assert!(records[1].get("operation_id").is_none());
        });
    }

    #[test]
    fn an_updater_is_looked_for_every_two_seconds_of_work() {
        let root = Scratch::new();
        let env = env(&root);
        let (op, _) = op(&env, Name::Rgb, Kind::Work);
        assert!(op.controller().is_ok());
        root.write("proc/77/comm", "fwupdtool\n");
        for _ in 0..3 {
            // the looks left out do not put off the next one
            env.clock.advance(Duration::from_millis(600));
            assert!(op.controller().is_ok());
        }
        env.clock.advance(Duration::from_millis(200));
        assert_eq!(op.controller().err().unwrap().name(), PAUSED);
    }

    #[test]
    fn a_value_counts_when_two_reads_in_a_row_agree() {
        let env = env(&Scratch::new());
        let (op, _) = op(&env, Name::Rgb, Kind::Work);
        for (reads, expected) in [
            (vec![1, 1], Some(1)),
            (vec![1, 2, 2], Some(2)),
            (vec![1, 2, 1, 1], Some(1)),
            (vec![1, 2, 3, 4], None),
        ] {
            let mut left = reads.into_iter();
            let value = settled_read(&op, || Ok(left.next().unwrap())).unwrap();
            assert_eq!(value, expected);
        }
    }

    #[test]
    fn failed_reads_agree_with_no_other() {
        let env = env(&Scratch::new());
        let (op, _) = op(&env, Name::Rgb, Kind::Work);
        for (reads, expected) in [
            ([None, None, Some(1), Some(1)], Some(1)),
            ([Some(1), None, Some(1), Some(1)], Some(1)),
            ([None, None, None, None], None),
        ] {
            let count = Cell::new(0);
            let read = || {
                let read = reads[count.replace(count.get() + 1)];
                read.ok_or_else(|| Error::os(Some(110), "timed out"))
            };
            let value = settled_read_past_errors(&op, read);
            assert_eq!(value.ok().flatten(), expected, "{reads:?}");
        }
    }
}
