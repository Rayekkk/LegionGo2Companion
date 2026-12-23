// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Power limits, CPU Boost and EPP, global and per game: the module's life, its loops and its calls.

mod control;
mod cpu;
mod edits;
mod hw;
mod io;
mod limits;
mod presets;
pub(crate) mod ryzenadj;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use dk::Error;
use dk::net::Cancel;
use dk::rpc::{fail, ok};
use serde_json::{Value, json};

use crate::core::active_app::{app_id, app_id_or_none};
use crate::core::device::{Console, Device};
use crate::core::work::{Monitor, Op, STOPPED};
use crate::core::{Env, Fut, Module};
use crate::diag::{Key, shown};
use control::{AC_ROUNDS, Control, FIRMWARE_SETTLE};
use edits::{CpuScope, NewLimits};
use io::{Io, RealIo};
use limits::{FIELD_CPU_BOOST, FIELD_EPP, flag};
use presets::{EXTRAS_UNAVAILABLE, UNSUPPORTED_MODEL, extras_supported, safe_label};
use ryzenadj::{BINARY_SHA256, CANCELLED};

const ENFORCE_EVERY: Duration = Duration::from_secs(5);
const INFO_EVERY: Duration = Duration::from_secs(2);

/// What ends a RyzenAdj download.
#[derive(Clone, Default)]
struct Cancels {
    /// The module stops.
    unload: Cancel,
    /// Extras were turned off: ends the download of a start, which serves nothing else.
    start: Cancel,
}

/// What the passes share with the calls that run one.
#[derive(Clone)]
struct Passes {
    control: Control,
    /// The rounds after a charger change; new ones end the ones before.
    rounds: Rc<RefCell<Option<Monitor>>>,
}

impl Passes {
    /// One pass, its news to the panel and the rounds it asks for.
    async fn run(&self, op: &Op) {
        let control = self.control.clone();
        match op.blocking(move |op| control.pass(op)).await {
            Ok(passed) => {
                if let Some(round) = passed.rounds {
                    let control = self.control.clone();
                    let rounds = op.monitor(move |op| after_charger(op, control, round));
                    *self.rounds.borrow_mut() = Some(rounds);
                }
                if let Some(ac) = passed.ac {
                    (op.env.emit)("power_source", json!({"ac": ac}));
                }
                op.transition("enforcement_loop", "running")
                    .with(Key::Outcome, "cycle_complete")
                    .baseline()
                    .log();
            }
            Err(error) if error.name() == STOPPED => {}
            Err(error) => op
                .transition("enforcement_loop", "unavailable")
                .warning()
                .error(&error)
                .with(Key::Outcome, "unavailable")
                .log(),
        }
    }
}

async fn enforce_loop(op: Op, passes: Passes) -> Result<(), Error> {
    loop {
        op.sleep(ENFORCE_EVERY).await?;
        passes.run(&op).await;
    }
}

async fn after_charger(op: Op, control: Control, round: u64) -> Result<(), Error> {
    for wait in AC_ROUNDS {
        op.sleep(wait).await?;
        let control = control.clone();
        match op.blocking(move |op| control.round(op, round)).await {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) if error.name() == STOPPED => return Err(error),
            Err(error) => {
                op.event("ac_settle_failed")
                    .warning()
                    .error(&error)
                    .repeat()
                    .log();
                break;
            }
        }
    }
    Ok(())
}

/// Live values while the panel is open.
async fn info_loop(op: Op, control: Control) -> Result<(), Error> {
    loop {
        op.sleep(INFO_EVERY).await?;
        if !control.inner().panel_open(op.env.clock.now()) {
            continue;
        }
        let control = control.clone();
        match op.blocking(move |op| control.refresh_info(op)).await {
            Ok(values) => {
                (op.env.emit)("tdp_info", json!({"values": values}));
                op.transition("info_stream", "available")
                    .with(Key::Outcome, "published")
                    .baseline()
                    .log();
            }
            Err(error) if error.name() == STOPPED => return Err(error),
            Err(error) => op
                .transition("info_stream", "unavailable")
                .warning()
                .error(&error)
                .with(Key::Outcome, "unavailable")
                .log(),
        }
    }
}

/// Follow the charger's events, so that its state is read once and not in every pass: each read runs a firmware method.
#[cfg(target_os = "linux")]
fn watch_charger(op: &Op, control: &Control) -> Option<Monitor> {
    use crate::core::uevent::{Uevent, Uevents};
    if op.env.root.path("") != std::path::Path::new("/") {
        return None; // a test's tree has no events
    }
    let events = match Uevents::open() {
        Ok(events) => events,
        Err(error) => {
            op.event("power_watch_unavailable")
                .warning()
                .error(&error.into())
                .log();
            return None;
        }
    };
    control.inner().watch_ac(true);
    let control = control.clone();
    Some(op.monitor(move |op| async move {
        loop {
            match events.next().await {
                Ok(event) if event.subsystem() == "power_supply" || event == Uevent::lost() => {
                    control.inner().forget_ac();
                }
                Ok(_) => {}
                Err(_) => {
                    control.inner().forget_ac();
                    op.sleep(Duration::from_secs(1)).await?;
                }
            }
        }
    }))
}

#[cfg(not(target_os = "linux"))]
fn watch_charger(_op: &Op, _control: &Control) -> Option<Monitor> {
    None
}

/// Have the verified RyzenAdj ready, downloaded if it must be.
async fn ensure_helper(op: &Op, control: &Control, cancel: &Cancel) -> Result<(), Error> {
    let stopped = || Error::other(CANCELLED);
    if cancel.is_cancelled() {
        return Err(stopped());
    }
    let work = control.clone();
    let verified = op.blocking(move |_| {
        let verified = work.helper.verified();
        if !verified {
            work.helper.prepare()?;
        }
        Ok(verified)
    });
    if !verified.await? {
        let archive = control
            .io
            .archive(control.helper.folder(), cancel.clone())
            .await
            .map_err(|error| match cancel.is_cancelled() {
                true => stopped(),
                false => Error::refusal(format!("RyzenAdj download failed: {}", shown(&error))),
            })?;
        let (work, cancel) = (control.clone(), cancel.clone());
        op.blocking(move |op| work.helper.install(op, archive, &cancel))
            .await?;
    }
    let (work, cancel) = (control.clone(), cancel.clone());
    op.blocking(move |op| {
        work.check_helper(op)?;
        work.use_helper(&cancel)
    })
    .await
}

/// What Extras needs: on the user's switch or Retry, and once at a start that finds Extras on and the helper gone.
async fn retry_extras(op: &Op, control: &Control, cancel: &Cancel, unload: &Cancel) -> Value {
    let limits = control.shown();
    if limits.console.is_none() {
        return fail(UNSUPPORTED_MODEL, None);
    }
    if !extras_supported(limits.console) {
        return fail(EXTRAS_UNAVAILABLE, None);
    }
    let work = control.clone();
    if limits.helper && op.blocking(move |_| Ok(work.helper.verified())).await == Ok(true) {
        return ok(None); // of the retry this one waited for
    }
    match ensure_helper(op, control, cancel).await {
        Ok(()) => {
            op.transition("helper_ready", "verified")
                .with(Key::Outcome, "verified")
                .log();
            ok(None)
        }
        Err(error) => {
            if cancel.is_cancelled() {
                let unloads = unload.is_cancelled();
                op.event("helper_job")
                    .with(Key::Outcome, "cancelled")
                    .with(
                        Key::Reason,
                        if unloads {
                            "module_shutdown"
                        } else {
                            "extras_off"
                        },
                    )
                    .log();
            } else {
                helper_failed(op, control, &error);
            }
            fail(shown(&error), None)
        }
    }
}

fn helper_failed(op: &Op, control: &Control, error: &Error) {
    control.inner().helper_error = shown(error);
    op.transition("helper_ready", "deferred")
        .warning()
        .error(error)
        .with(Key::Outcome, "deferred")
        .with(Key::Retryable, true)
        .log();
}

/// TDP, CPU Boost, EPP and the games' power profiles.
pub struct Tdp {
    passes: Passes,
    monitors: RefCell<Vec<Monitor>>,
    cancels: RefCell<Cancels>,
    /// Extras switches and retries run in the order of the taps, so that the last one counts.
    extras: Rc<tokio::sync::Mutex<()>>,
}

impl Tdp {
    /// The module on the console itself.
    pub fn new(env: &Env) -> Self {
        Self::with(env, Arc::new(RealIo), BINARY_SHA256)
    }

    fn with(env: &Env, io: Arc<dyn Io>, helper_sha256: &str) -> Self {
        Self {
            passes: Passes {
                control: Control::new(env, io, helper_sha256),
                rounds: Rc::default(),
            },
            monitors: RefCell::default(),
            cancels: RefCell::default(),
            extras: Rc::default(),
        }
    }

    fn control(&self) -> Control {
        self.passes.control.clone()
    }

    async fn set_extras(&self, op: &Op, on: bool) -> Result<Value, Error> {
        if !on {
            self.cancels.borrow().start.cancel();
        }
        let _order = self.extras.lock().await;
        let control = self.control();
        let limits = control.shown();
        if on && !extras_supported(limits.console) {
            return Ok(fail(EXTRAS_UNAVAILABLE, None));
        }
        let Cancels { unload, .. } = self.cancels.borrow().clone();
        if on && !limits.helper {
            let helper = retry_extras(op, &control, &unload, &unload).await;
            if helper["ok"] != json!(true) {
                let why = helper["error"].as_str().unwrap_or_default();
                let text = format!("Extras needs the verified RyzenAdj helper: {why}");
                return Ok(fail(text, None));
            }
        }
        op.blocking(move |op| {
            // it runs beside the module's other calls, so a stop may have given the hardware back meanwhile
            match unload.is_cancelled() {
                true => Ok(fail("not ready", None)),
                false => control.set_extras(op, on),
            }
        })
        .await
    }

    /// Everything before the loops, in a thread.
    fn prepare(op: &Op, control: &Control) -> Result<(), Error> {
        control.seed(op)?;
        let limits = control.live(op)?;
        // a helper of an earlier start; none is downloaded here
        if extras_supported(limits.console) && control.helper.verified() {
            match control.check_helper(op) {
                Ok(()) => control.inner().limits.helper = true,
                Err(error) if error.name() == STOPPED => return Err(error),
                Err(error) => helper_failed(op, control, &error),
            }
        }
        control.begin(op)
    }
}

/// A call's whole numbers; anything else is refused.
fn whole<const N: usize>(args: &[Value]) -> Option<[i64; N]> {
    let numbers: Option<Vec<i64>> = args.iter().take(N).map(Value::as_i64).collect();
    numbers?.try_into().ok()
}

/// An optional app: `None` is one that is not valid.
fn optional_app(value: Option<&Value>) -> Option<Option<String>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(value) => app_id_or_none(value).map(Some),
    }
}

/// `(app_id, ac_profile[, expected_app_id, stored])`
fn cpu_scope(args: &[Value]) -> CpuScope {
    let app = args.first().and_then(app_id_or_none);
    let ac_profile = args.get(1).and_then(Value::as_bool);
    let expected = optional_app(args.get(2));
    let stored = args.get(3).map_or(Some(false), Value::as_bool);
    let valid = app.is_some() && ac_profile.is_some() && expected.is_some() && stored.is_some();
    let scope = CpuScope {
        app: app.unwrap_or_default(),
        ac_profile: ac_profile.unwrap_or_default(),
        expected: expected.flatten(),
        stored: stored.unwrap_or_default(),
        valid,
    };
    CpuScope {
        valid: valid && !(scope.app.is_empty() && (scope.ac_profile || scope.stored)),
        ..scope
    }
}

/// `(spl, sppt, fppt[, app_id, preset_name, expected_app_id, stored])`
fn new_limits(args: &[Value]) -> Option<NewLimits> {
    let [spl, sppt, fppt] = whole(args)?;
    let new = NewLimits {
        target: (spl, sppt, fppt),
        app: app_id_or_none(args.get(3)?)?,
        preset: safe_label(args.get(4)),
        expected: optional_app(args.get(5))?,
        stored: args.get(6)?.as_bool()?,
    };
    (!new.stored || !new.app.is_empty()).then_some(new)
}

/// `(app_id, spl, sppt, fppt, ac_separate[, preset_name, stored])`
fn new_ac_profile(args: &[Value]) -> Option<(NewLimits, bool)> {
    let [spl, sppt, fppt] = whole(args.get(1..)?)?;
    let new = NewLimits {
        target: (spl, sppt, fppt),
        app: app_id(args.first()?)?,
        preset: safe_label(args.get(5)),
        expected: None,
        stored: args.get(6)?.as_bool()?,
    };
    Some((new, args.get(4)?.as_bool()?))
}

impl Module for Tdp {
    fn applicable<'a>(&'a self, _env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        let mut inner = self.passes.control.inner();
        inner.limits.console = device.console;
        inner.limits.model = (!device.model.is_empty()).then(|| device.model.clone());
        drop(inner);
        Box::pin(async move { Ok(device.console.is_some()) })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            *self.cancels.borrow_mut() = Cancels::default();
            let control = self.control();
            // the process before this one, or the module's last stop, may have written the firmware's limits until now
            let settled = op.env.clock.now() + FIRMWARE_SETTLE;
            control.helper.hold_until(settled);
            {
                let mut inner = control.inner();
                inner.ready = false;
                inner.setup_error.clear();
                inner.helper_error.clear();
                inner.limits.helper = false;
            }
            let migrate = control.clone();
            let migrated = op.blocking(move |op| migrate.migrate(&op.env)).await;
            if let Err(error) = migrated {
                if error.name() == STOPPED {
                    return Err(error);
                }
                op.event("migration_failed").failure().error(&error).log();
            }
            if !control.supported() {
                control.inner().setup_error = UNSUPPORTED_MODEL.into();
                op.event("unsupported_model").warning().log();
                return Ok(());
            }
            self.monitors
                .borrow_mut()
                .extend(watch_charger(&op, &control));
            let prepare = control.clone();
            let prepared = op.blocking(move |op| {
                Self::prepare(op, &prepare)?;
                prepare.settings(&op.env)
            });
            let state = match prepared.await {
                Ok(state) => state,
                Err(error) => {
                    if error.name() != STOPPED {
                        control.inner().setup_error = shown(&error);
                        op.event("startup_failed").failure().error(&error).log();
                    }
                    return Err(error);
                }
            };
            control.inner().ready = true;
            let tell = control.clone();
            op.blocking(move |op| {
                tell.tell_preset(&op.env);
                Ok(())
            })
            .await?;
            let passes = self.passes.clone();
            let info = control.clone();
            let mut monitors = self.monitors.borrow_mut();
            monitors.push(op.monitor(move |op| enforce_loop(op, passes)));
            monitors.push(op.monitor(move |op| info_loop(op, info)));
            let (limits, unsupported) = {
                let inner = control.inner();
                (inner.limits.clone(), inner.helper_unsupported)
            };
            if flag(&state, "extras_unlocked")
                && !limits.helper
                && !unsupported
                && extras_supported(limits.console)
                && (limits.caps.is_some() || limits.console == Some(Console::Go2))
            {
                // before 2.3.0 it was in the plugin's folder, which an update deletes
                let Cancels { unload, start } = self.cancels.borrow().clone();
                let order = self.extras.clone();
                monitors.push(op.monitor(move |op| async move {
                    let _order = order.lock().await;
                    retry_extras(&op, &control, &start, &unload).await;
                    Ok(())
                }));
            }
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        let control = self.control();
        Box::pin(async move {
            let on = args.first().and_then(Value::as_bool);
            let no_switch = || Ok(fail("enabled must be a boolean", None));
            match rpc {
                "is_ready" => {
                    let inner = control.inner();
                    let state = json!({"ready": inner.ready, "error": inner.setup_error});
                    Ok(ok(Some(state)))
                }
                "get_settings" => op.blocking(move |op| control.get_settings(op)).await,
                "get_caps" => op.blocking(move |op| control.get_caps(op)).await,
                "get_tdp_info" => Ok(control.get_tdp_info(&op)),
                "get_power_source" => {
                    op.blocking(move |op| Ok(ok(Some(json!({"ac": control.ac_online(op)?})))))
                        .await
                }
                "get_extras_unlocked" => {
                    op.blocking(move |op| {
                        let on = flag(&control.settings(&op.env)?, "extras_unlocked");
                        let offered = extras_supported(control.shown().console);
                        Ok(ok(Some(json!(on && offered))))
                    })
                    .await
                }
                "retry_extras" => {
                    let _order = self.extras.lock().await;
                    let Cancels { unload, .. } = self.cancels.borrow().clone();
                    Ok(retry_extras(&op, &control, &unload, &unload).await)
                }
                "set_extras_unlocked" => match on {
                    Some(on) => self.set_extras(&op, on).await,
                    None => no_switch(),
                },
                "set_advanced_tdp_control" => match on {
                    Some(on) => op.blocking(move |op| control.set_advanced(op, on)).await,
                    None => no_switch(),
                },
                "set_separate_battery_presets" => match on {
                    Some(on) => {
                        op.blocking(move |op| control.set_battery_presets(op, on))
                            .await
                    }
                    None => no_switch(),
                },
                "set_plugin_enabled" => match on {
                    Some(on) => op.blocking(move |op| control.set_enabled(op, on)).await,
                    None => no_switch(),
                },
                "set_panel_active" => {
                    let on = on.ok_or_else(|| Error::refusal("active must be a boolean"))?;
                    control.inner().panel_at = on.then(|| op.env.clock.now());
                    Ok(ok(None))
                }
                "set_active_app" => {
                    let app = args.first().and_then(app_id_or_none);
                    let app = app.ok_or_else(|| Error::refusal("invalid app id"))?;
                    let changed = op.blocking(move |op| {
                        {
                            let mut inner = control.inner();
                            inner.reported_app = app;
                            inner.reported_at = Some(op.env.clock.now());
                            if !inner.ready {
                                return Ok(false);
                            }
                        }
                        Ok(!control.follows(&control.game(&op.env)))
                    });
                    // a game's target is applied with its start, not up to five seconds later
                    if changed.await? {
                        self.passes.run(&op).await;
                    }
                    Ok(ok(None))
                }
                "reapply" => op.blocking(move |op| control.reapply(op)).await,
                "apply_tdp" => {
                    if !control.inner().ready {
                        return Ok(fail("not ready", None));
                    }
                    match new_limits(&args) {
                        Some(new) => op.blocking(move |op| control.apply_tdp(op, new)).await,
                        None => Ok(fail("invalid TDP request", None)),
                    }
                }
                "get_game_profile" => match args.first().and_then(app_id) {
                    Some(app) => {
                        op.blocking(move |op| control.get_game_profile(op, &app))
                            .await
                    }
                    None => Ok(fail("invalid app id", None)),
                },
                "list_game_profiles" => op.blocking(move |op| control.list_game_profiles(op)).await,
                "set_game_ac_profile" => match new_ac_profile(&args) {
                    Some((new, separate)) => {
                        op.blocking(move |op| control.set_ac_profile(op, new, separate))
                            .await
                    }
                    None => Ok(fail("invalid profile request", None)),
                },
                "delete_game_profile" => match args.first().and_then(app_id) {
                    Some(app) => {
                        op.blocking(move |op| control.delete_profile(op, &app))
                            .await
                    }
                    None => Ok(fail("invalid app id", None)),
                },
                "set_game_profile_active" => {
                    let app = args.first().and_then(app_id);
                    let on = args.get(1).and_then(Value::as_bool);
                    match app.zip(on) {
                        Some((app, on)) => {
                            op.blocking(move |op| control.use_profile(op, &app, on))
                                .await
                        }
                        None => Ok(fail("invalid profile request", None)),
                    }
                }
                "get_cpu_power_controls" => {
                    let scope = cpu_scope(&args);
                    op.blocking(move |op| Ok(control.get_cpu(op, &scope))).await
                }
                "set_cpu_boost" | "set_epp" => {
                    let field = match rpc {
                        "set_epp" => FIELD_EPP,
                        _ => FIELD_CPU_BOOST,
                    };
                    let mut args = args.into_iter();
                    let value = args.next().unwrap_or_default();
                    let scope = cpu_scope(args.as_slice());
                    op.blocking(move |op| Ok(control.set_cpu(op, field, &value, &scope)))
                        .await
                }
                _ => Err(Error::refusal(format!("Unknown tdp call: {rpc}"))),
            }
        })
    }

    fn closing(&self) {
        let cancels = self.cancels.borrow();
        cancels.unload.cancel();
        cancels.start.cancel();
    }

    fn unload(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            self.closing();
            let control = self.control();
            control.inner().ready = false;
            control.end_rounds();
            let rounds = self.passes.rounds.take();
            let monitors = self.monitors.take().into_iter().chain(rounds);
            for monitor in monitors {
                monitor.stop().await;
            }
            control.inner().watch_ac(false);
            op.blocking(move |op| {
                let _changes = control.changes(); // after a pass that still runs
                control.tell_preset(&op.env);
                Ok(())
            })
            .await
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            self.unload(op.clone()).await?;
            let control = self.control();
            op.blocking(move |op| control.release(op)).await
        })
    }

    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        self.uninstall(op)
    }
}
