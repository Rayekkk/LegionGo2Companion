// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Mapping of the Desktop and Page buttons through InputPlumber.

mod profile;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use dk::rpc::{fail, ok};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::core::clock::ResumeWatch;
use crate::core::device::{Console, Device};
use crate::core::store::Store;
use crate::core::work::{Monitor, Op};
use crate::core::{Env, Fut, Module};
use crate::diag::{Key, shown};
use crate::inputplumber::{self, INTERFACE, ProcessWatch, SERVICE};
use profile::{
    PROFILE_NAME, RemapState, actions_json, build_profile, button_source, expected_mapping,
    is_valid_action, join_profile, mapping_blocks, mapping_matches, owned_actions,
    previous_actions, profile_matches, profile_name, remap_err, replace_name, restore_confirmed,
    source_button, source_for_block, valid_profile,
};

const INPUTPLUMBER: &str = "/usr/bin/inputplumber";
const SYSTEMCTL: &str = "/usr/bin/systemctl";
const VERSION_CACHE_TTL: Duration = Duration::from_secs(300);
const VERSION_RETRY: Duration = Duration::from_secs(10);
const EXPECTED_NAME: &str = "Lenovo Legion Go 2";
const REQUIRED_CAPABILITIES: [&str; 2] = ["Gamepad:Button:Keyboard", "Gamepad:Button:QuickAccess2"];
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const RESUME_CHECK: Duration = Duration::from_secs(5);
const SETTLE_WINDOW: Duration = Duration::from_secs(30);
const BUSCTL_DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const BUSCTL_LOAD_TIMEOUT: Duration = Duration::from_secs(8);

const ABSENT_PATTERNS: [&str; 5] = [
    "not activatable",
    "not provided by any .service files",
    "Unknown object",
    "Failed to connect to bus",
    "not managing a compatible Go 2 controller",
];

fn is_absent(msg: &str) -> bool {
    ABSENT_PATTERNS.iter().any(|p| msg.contains(p))
}

fn is_device_path(line: &str) -> bool {
    line.strip_prefix("/org/shadowblip/InputPlumber/CompositeDevice")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

trait RemapHw: Send + Sync {
    fn busctl_text(&self, args: &[&str], timeout: Duration) -> Result<String, Error>;
    fn busctl_json(&self, args: &[&str]) -> Result<Value, Error>;
    fn inputplumber_version(&self) -> String;
    fn system_stopping(&self) -> bool;
}

struct RealHw;

impl RemapHw for RealHw {
    fn busctl_text(&self, args: &[&str], timeout: Duration) -> Result<String, Error> {
        inputplumber::run_busctl(args, timeout)
    }

    fn busctl_json(&self, args: &[&str]) -> Result<Value, Error> {
        inputplumber::json_value(args)
    }

    fn inputplumber_version(&self) -> String {
        match inputplumber::run_cmd(INPUTPLUMBER, &["--version"], Duration::from_secs(3)) {
            Ok(out) if out.code == 0 => out.stdout.trim().to_owned(),
            _ => String::new(),
        }
    }

    fn system_stopping(&self) -> bool {
        match inputplumber::run_cmd(SYSTEMCTL, &["is-system-running"], Duration::from_secs(2)) {
            Ok(out) => out.stdout.trim() == "stopping",
            Err(_) => false,
        }
    }
}

struct Inner {
    store: Option<Store>,
    is_go2: bool,
    device_path: String,
    last_error: String,
    service_watch: ProcessWatch,
    version_cache: Option<(String, Instant)>,
}

impl Inner {
    fn new() -> Self {
        Self {
            store: None,
            is_go2: false,
            device_path: String::new(),
            last_error: String::new(),
            service_watch: ProcessWatch::default(),
            version_cache: None,
        }
    }
}

#[derive(Clone)]
struct Worker {
    inner: Arc<Mutex<Inner>>,
    op_lock: Arc<Mutex<()>>,
    hw: Arc<dyn RemapHw>,
}

impl Worker {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open_store(&self, env: &Env) -> Result<Store, Error> {
        let mut g = self.lock();
        let reopen = g.store.as_ref().is_none_or(|s| s.lost().is_some());
        if reopen {
            g.store = Some(Store::open(&env.diag, &env.settings, "remap_settings"));
        }
        let store = g.store.as_ref().unwrap().clone();
        if let Some(err) = store.lost() {
            return Err(remap_err(format!(
                "Saved button ownership could not be recovered. {err}"
            )));
        }
        Ok(store)
    }

    fn load_state(&self, env: &Env) -> Result<RemapState, Error> {
        let store = self.open_store(env)?;
        let raw = store
            .get("state")?
            .unwrap_or_else(|| RemapState::default().to_json());
        RemapState::sanitize(&raw)
    }

    fn save_state(&self, env: &Env, state: &RemapState) -> Result<(), Error> {
        let sanitized = RemapState::sanitize(&state.to_json())?;
        let store = self.open_store(env)?;
        store.set("state", sanitized.to_json())?;
        store.commit()?;
        Ok(())
    }

    fn get_property(&self, path: &str, name: &str) -> Result<Value, Error> {
        self.hw
            .busctl_json(&["get-property", SERVICE, path, INTERFACE, name])
    }

    fn compatible_name(&self, path: &str) -> Result<Option<String>, Error> {
        let name = self.get_property(path, "Name")?;
        if name.as_str() != Some(EXPECTED_NAME) {
            return Ok(None);
        }
        let caps = self.get_property(path, "Capabilities")?;
        let Some(arr) = caps.as_array() else {
            return Ok(None);
        };
        let has_all = REQUIRED_CAPABILITIES
            .iter()
            .all(|req| arr.iter().any(|v| v.as_str() == Some(*req)));
        if has_all {
            Ok(Some(EXPECTED_NAME.to_owned()))
        } else {
            Ok(None)
        }
    }

    fn find_device(&self) -> Result<(String, String), Error> {
        if !self.lock().is_go2 {
            return Err(remap_err(
                "Button remapping is limited to the Lenovo Legion Go 2.",
            ));
        }

        let cached = self.lock().device_path.clone();
        let mut failure: Option<Error> = None;
        let mut stalled = String::new();

        if !cached.is_empty() {
            match self.compatible_name(&cached) {
                Ok(Some(name)) => return Ok((cached, name)),
                Ok(None) => {}
                Err(exc) => {
                    if !is_absent(&shown(&exc)) {
                        failure = Some(exc);
                        stalled = cached;
                    }
                }
            }
            self.lock().device_path.clear();
        }

        let tree = self.hw.busctl_text(
            &["tree", SERVICE, "--list", "--no-pager"],
            BUSCTL_DEFAULT_TIMEOUT,
        )?;
        let mut candidates: Vec<String> = tree
            .lines()
            .map(str::trim)
            .filter(|l| is_device_path(l))
            .map(str::to_owned)
            .collect();
        candidates.sort();
        candidates.dedup();

        for path in candidates {
            if path == stalled {
                continue;
            }
            match self.compatible_name(&path) {
                Ok(Some(name)) => {
                    self.lock().device_path = path.clone();
                    return Ok((path, name));
                }
                Ok(None) => {}
                Err(exc) => {
                    if !is_absent(&shown(&exc)) {
                        failure = Some(exc);
                    }
                }
            }
        }
        Err(failure.unwrap_or_else(|| {
            remap_err("InputPlumber is not managing a compatible Go 2 controller.")
        }))
    }

    fn device_reachable(&self) -> bool {
        match self.find_device() {
            Ok(_) => true,
            Err(exc) => !is_absent(&shown(&exc)),
        }
    }

    fn get_profile(&self, path: &str) -> Result<String, Error> {
        let value = self
            .hw
            .busctl_json(&["call", SERVICE, path, INTERFACE, "GetProfileYaml"])?;
        let Some(arr) = value.as_array() else {
            return Err(remap_err(
                "The active InputPlumber profile is invalid or unsupported.",
            ));
        };
        if arr.len() != 1 {
            return Err(remap_err(
                "The active InputPlumber profile is invalid or unsupported.",
            ));
        }
        let Some(yaml) = arr[0].as_str() else {
            return Err(remap_err(
                "The active InputPlumber profile is invalid or unsupported.",
            ));
        };
        if !valid_profile(yaml) {
            return Err(remap_err(
                "The active InputPlumber profile is invalid or unsupported.",
            ));
        }
        Ok(yaml.to_owned())
    }

    fn load_profile(&self, path: &str, profile: &str) -> Result<String, Error> {
        if !valid_profile(profile) {
            return Err(remap_err(
                "Refusing to load an invalid InputPlumber profile.",
            ));
        }
        self.hw.busctl_text(
            &[
                "call",
                SERVICE,
                path,
                INTERFACE,
                "LoadProfileFromYaml",
                "s",
                profile,
            ],
            BUSCTL_LOAD_TIMEOUT,
        )?;
        self.get_profile(path)
    }

    fn cached_version(&self) -> String {
        let now = Instant::now();
        if let Some((val, until)) = &self.lock().version_cache
            && now < *until
        {
            return val.clone();
        }
        let value = self.hw.inputplumber_version();
        let ttl = if value.is_empty() {
            VERSION_RETRY
        } else {
            VERSION_CACHE_TTL
        };
        self.lock().version_cache = Some((value.clone(), now + ttl));
        value
    }

    fn capture_service(&self, env: &Env) {
        let hw = self.hw.clone();
        let watch = self.lock().service_watch.clone();
        watch.capture(&env.root, |args| hw.busctl_json(args), None);
    }

    fn apply_state(
        &self,
        env: &Env,
        state: &RemapState,
        adopt_external: bool,
    ) -> Result<(RemapState, String), Error> {
        let (path, _) = self.find_device()?;
        let current = self.get_profile(&path)?;
        let mut working = state.clone();
        if adopt_external && profile_name(&current) != PROFILE_NAME {
            working.baseline_profile = Some(current.clone());
            self.save_state(env, &working)?;
        }
        if !working
            .baseline_profile
            .as_deref()
            .is_some_and(valid_profile)
        {
            return Err(remap_err(
                "The original InputPlumber profile is unavailable.",
            ));
        }
        if profile_matches(&current, &working) {
            if working.previous_actions.is_some() {
                working.previous_actions = None;
                self.save_state(env, &working)?;
            }
            return Ok((working, current));
        }
        let desired = build_profile(&current, &working)?;
        let applied = self.load_profile(&path, &desired)?;
        if !profile_matches(&applied, &working) {
            return Err(remap_err(
                "InputPlumber did not confirm both requested mappings.",
            ));
        }
        if working.previous_actions.is_some() {
            working.previous_actions = None;
            self.save_state(env, &working)?;
        }
        Ok((working, applied))
    }

    fn restore_if_owned_locked(&self, state: &RemapState) -> Result<bool, Error> {
        let Some(baseline) = state.baseline_profile.as_deref() else {
            return Ok(false);
        };
        if !valid_profile(baseline) {
            return Ok(false);
        }
        let (path, _) = self.find_device()?;
        let current = self.get_profile(&path)?;
        if profile_name(&current) != PROFILE_NAME {
            return Ok(false);
        }
        let (header, blocks) = mapping_blocks(&current)?;
        let (base_header, base_blocks) = mapping_blocks(baseline)?;
        let mut originals: HashMap<&'static str, String> = HashMap::new();
        for block in base_blocks {
            if let Some(source) = source_for_block(&block) {
                originals.insert(source, block);
            }
        }
        let mut output = Vec::new();
        for block in blocks {
            let source = source_for_block(&block);
            let button = source.and_then(source_button);
            let mut owned = false;
            if let Some(btn) = button {
                for action in owned_actions(state, btn) {
                    let exp = expected_mapping(state, btn, Some(&action))?;
                    if mapping_matches(Some(block.as_str()), exp.as_deref()) {
                        owned = true;
                        break;
                    }
                }
            }
            if owned {
                if let Some(src) = source
                    && let Some(orig) = originals.get(src)
                {
                    output.push(orig.clone());
                }
            } else {
                output.push(block);
            }
        }
        let header = replace_name(&header, &base_header)?;
        let desired = join_profile(header, &output)?;
        if desired == current {
            return Ok(false);
        }
        let restored = self.load_profile(&path, &desired)?;
        if !restore_confirmed(&restored, &desired) {
            return Err(remap_err(
                "InputPlumber did not restore the original profile.",
            ));
        }
        Ok(true)
    }

    fn restore_current_if_owned(&self, env: &Env) -> Result<bool, Error> {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let state = self.load_state(env)?;
        self.restore_if_owned_locked(&state)
    }

    fn restore_at_unload(&self, env: &Env) -> Result<bool, Error> {
        match self.restore_current_if_owned(env) {
            Ok(_) => Ok(true),
            Err(exc) => {
                if self.hw.system_stopping() {
                    Ok(false)
                } else {
                    Err(exc)
                }
            }
        }
    }

    fn status(&self, env: &Env) -> Result<Value, Error> {
        let state = self.load_state(env)?;
        let last_error = self.lock().last_error.clone();
        let mut out = Map::new();
        out.insert("supported".into(), json!(false));
        out.insert("enabled".into(), json!(state.enabled));
        out.insert("active".into(), json!(false));
        out.insert("drift".into(), json!(false));
        out.insert("desktop_action".into(), json!(state.desktop_action));
        out.insert("page_action".into(), json!(state.page_action));
        out.insert("actions".into(), actions_json());
        out.insert("inputplumber_version".into(), json!(""));
        out.insert("profile_name".into(), json!(""));
        out.insert("reason".into(), json!(""));
        out.insert("error".into(), json!(last_error));

        out.insert("inputplumber_version".into(), json!(self.cached_version()));
        match self
            .find_device()
            .and_then(|(path, _)| self.get_profile(&path))
        {
            Ok(current) => {
                out.insert("supported".into(), json!(true));
                out.insert("profile_name".into(), json!(profile_name(&current)));
                if !state.enabled {
                    out.insert(
                        "reason".into(),
                        json!("Enable remapping to choose new actions for both buttons."),
                    );
                } else if profile_matches(&current, &state) {
                    out.insert("active".into(), json!(true));
                    out.insert("reason".into(), json!("Both button mappings are active."));
                } else {
                    out.insert("drift".into(), json!(true));
                    out.insert(
                        "reason".into(),
                        json!("InputPlumber changed profile; Companion will restore the mappings."),
                    );
                }
            }
            Err(exc) => {
                out.insert("reason".into(), json!(shown(&exc)));
            }
        }
        Ok(Value::Object(out))
    }

    fn mutate(&self, env: &Env, changes: &[(String, Value)]) -> Result<Value, Error> {
        {
            let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            let before = self.load_state(env)?;
            let mut desired = before.clone();
            for (key, value) in changes {
                match (key.as_str(), value) {
                    ("desktop_action", Value::String(s)) if is_valid_action(s) => {
                        desired.desktop_action = s.clone();
                    }
                    ("page_action", Value::String(s)) if is_valid_action(s) => {
                        desired.page_action = s.clone();
                    }
                    ("enabled", Value::Bool(b)) => {
                        desired.enabled = *b;
                    }
                    _ => return Err(Error::refusal("invalid remapper setting")),
                }
            }

            if desired.enabled {
                let (path, _) = self.find_device()?;
                let current = self.get_profile(&path)?;
                if !before.enabled || profile_name(&current) != PROFILE_NAME {
                    desired.baseline_profile = Some(current.clone());
                }
                desired.previous_actions = Some(previous_actions(&current, &before)?);
                self.save_state(env, &desired)?;
                match self.apply_state(env, &desired, false) {
                    Ok(_) => {
                        self.capture_service(env);
                        self.lock().last_error.clear();
                    }
                    Err(exc) => {
                        self.lock().last_error = shown(&exc);
                        return Err(exc);
                    }
                }
            } else {
                let res: Result<(), Error> = (|| {
                    if before.enabled
                        && let Err(exc) = self.restore_if_owned_locked(&before)
                        && self.device_reachable()
                    {
                        return Err(exc);
                    }
                    desired.baseline_profile = None;
                    desired.previous_actions = None;
                    self.save_state(env, &desired)?;
                    self.lock().service_watch.clear();
                    self.lock().last_error.clear();
                    Ok(())
                })();
                if let Err(exc) = res {
                    self.lock().last_error = shown(&exc);
                    return Err(exc);
                }
            }
        }
        self.status(env)
    }

    fn repair(&self, env: &Env) -> bool {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let state = match self.load_state(env) {
            Ok(s) => s,
            Err(exc) => {
                self.lock().last_error = shown(&exc);
                env.diag
                    .transition("remap", "managed_profile", "deferred")
                    .warning()
                    .error(&exc)
                    .with(Key::Outcome, "deferred")
                    .with(Key::Retryable, true)
                    .log();
                return false;
            }
        };
        if !state.enabled {
            self.lock().service_watch.clear();
            env.diag
                .transition("remap", "managed_profile", "unmanaged")
                .with(Key::Outcome, "unmanaged")
                .log();
            return true;
        }
        match self.apply_state(env, &state, true) {
            Ok(_) => {
                self.capture_service(env);
                self.lock().last_error.clear();
                env.diag
                    .transition("remap", "managed_profile", "confirmed")
                    .with(Key::Outcome, "confirmed")
                    .log();
                true
            }
            Err(exc) => {
                self.lock().last_error = shown(&exc);
                env.diag
                    .transition("remap", "managed_profile", "deferred")
                    .warning()
                    .error(&exc)
                    .with(Key::Outcome, "deferred")
                    .with(Key::Retryable, true)
                    .log();
                false
            }
        }
    }
}

async fn watch(
    op: Op,
    worker: Worker,
    wake: Arc<Notify>,
    woke_flag: Arc<AtomicBool>,
) -> Result<(), Error> {
    let mut resume = ResumeWatch::new(&op.env.clock);
    let mut last_check = Instant::now();
    let mut settle_until = last_check + SETTLE_WINDOW;
    let mut retry_at: Option<Instant> = None;
    let mut retry_delay = RESUME_CHECK;

    loop {
        let woken = tokio::select! {
            sleep = op.sleep(RESUME_CHECK) => {
                sleep?;
                false
            }
            _ = wake.notified() => {
                op.check()?;
                true
            }
        };
        if op.env.shared.paused() {
            continue;
        }
        let now = Instant::now();
        let resumed = resume.resumed();
        let controller_event = woken || woke_flag.swap(false, Ordering::SeqCst);
        if resumed || controller_event {
            settle_until = now + SETTLE_WINDOW;
            retry_at = None;
            retry_delay = RESUME_CHECK;
            if resumed {
                op.env.diag.event("remap", "resume_detected").log();
            }
        }
        if worker.lock().service_watch.consume_exit(&op.env.root) {
            retry_at = Some(now);
            retry_delay = RESUME_CHECK;
        }
        let due = match retry_at {
            Some(at) => now >= at,
            None => {
                controller_event
                    || now < settle_until
                    || now.saturating_duration_since(last_check) >= CHECK_INTERVAL
            }
        };
        if due {
            let w = worker.clone();
            let repaired = op
                .blocking(move |op| Ok(w.repair(&op.env)))
                .await
                .unwrap_or(false);
            last_check = Instant::now();
            if !repaired {
                retry_at = Some(last_check + retry_delay);
                retry_delay = (retry_delay * 2).min(CHECK_INTERVAL);
            } else {
                retry_at = None;
                retry_delay = RESUME_CHECK;
            }
        }
    }
}

/// Button remapping module for the Legion Go 2.
pub struct Remap {
    inner: Arc<Mutex<Inner>>,
    op_lock: Arc<Mutex<()>>,
    hw: Arc<dyn RemapHw>,
    monitor: RefCell<Option<Monitor>>,
    wake: Arc<Notify>,
    woke_flag: Arc<AtomicBool>,
}

impl Remap {
    /// Create the module.
    pub fn new(_env: &Env) -> Self {
        Self::with_hw(Arc::new(RealHw))
    }

    fn with_hw(hw: Arc<dyn RemapHw>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new())),
            op_lock: Arc::new(Mutex::new(())),
            hw,
            monitor: RefCell::new(None),
            wake: Arc::new(Notify::new()),
            woke_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn worker(&self) -> Worker {
        Worker {
            inner: self.inner.clone(),
            op_lock: self.op_lock.clone(),
            hw: self.hw.clone(),
        }
    }

    async fn mutate_reply(&self, op: &Op, changes: Vec<(String, Value)>) -> Result<Value, Error> {
        let w = self.worker();
        let res = op.blocking(move |op| w.mutate(&op.env, &changes)).await;
        match res {
            Ok(status) => Ok(ok(Some(status))),
            Err(exc) => {
                op.env
                    .diag
                    .event("remap", "change_failed")
                    .warning()
                    .error(&exc)
                    .log();
                let msg = shown(&exc);
                let w = self.worker();
                let state = op.blocking(move |op| w.status(&op.env)).await.ok();
                Ok(fail(msg, state))
            }
        }
    }
}

impl Module for Remap {
    fn applicable<'a>(&'a self, _env: &'a Env, device: &'a Device) -> Fut<'a, bool> {
        let go2 = device.console == Some(Console::Go2);
        self.worker().lock().is_go2 = go2;
        Box::pin(async move { Ok(go2) })
    }

    fn start(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        let wake = self.wake.clone();
        let woke_flag = self.woke_flag.clone();
        Box::pin(async move {
            worker.lock().service_watch.clear();
            let w = worker.clone();
            let _ = op.blocking(move |op| Ok(w.repair(&op.env))).await;
            if self.monitor.borrow().is_none() {
                let handle = op.monitor(move |op| watch(op, worker, wake, woke_flag));
                *self.monitor.borrow_mut() = Some(handle);
            }
            Ok(())
        })
    }

    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        Box::pin(async move {
            match rpc {
                "remap_get_status" => {
                    let w = self.worker();
                    op.blocking(move |op| w.status(&op.env)).await
                }
                "remap_set_enabled" => {
                    let enabled = args.into_iter().next().unwrap_or(Value::Null);
                    self.mutate_reply(&op, vec![("enabled".into(), enabled)])
                        .await
                }
                "remap_set_action" => {
                    let mut it = args.into_iter();
                    let button = it.next().and_then(|v| v.as_str().map(str::to_owned));
                    let action = it.next().and_then(|v| v.as_str().map(str::to_owned));
                    let (Some(btn), Some(act)) = (button, action) else {
                        let w = self.worker();
                        let state = op.blocking(move |op| w.status(&op.env)).await.ok();
                        return Ok(fail("Unsupported button or action.", state));
                    };
                    if button_source(&btn).is_none() || !is_valid_action(&act) {
                        let w = self.worker();
                        let state = op.blocking(move |op| w.status(&op.env)).await.ok();
                        return Ok(fail("Unsupported button or action.", state));
                    }
                    self.mutate_reply(&op, vec![(format!("{btn}_action"), Value::String(act))])
                        .await
                }
                "remap_restore_defaults" => {
                    self.mutate_reply(
                        &op,
                        vec![
                            ("desktop_action".into(), Value::String("default".into())),
                            ("page_action".into(), Value::String("default".into())),
                        ],
                    )
                    .await
                }
                _ => Err(Error::refusal(format!("Unknown remap call: {rpc}"))),
            }
        })
    }

    fn unload(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let monitor = self.monitor.borrow_mut().take();
            if let Some(m) = monitor {
                m.stop().await;
            }
            let w = worker.clone();
            let res = op.blocking(move |op| w.restore_at_unload(&op.env)).await;
            worker.lock().service_watch.clear();
            match res {
                Ok(true) => Ok(()),
                Ok(false) => {
                    op.env
                        .diag
                        .event("remap", "restore")
                        .with(Key::Outcome, "deferred")
                        .with(Key::Reason, "system_stopping")
                        .with(Key::Stage, "unload")
                        .with(Key::Pending, true)
                        .log();
                    Ok(())
                }
                Err(exc) => {
                    op.env
                        .diag
                        .event("remap", "restore_failed")
                        .warning()
                        .error(&exc)
                        .with(Key::Stage, "unload")
                        .with(Key::Pending, true)
                        .with(Key::Restored, false)
                        .log();
                    Ok(())
                }
            }
        })
    }

    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        let worker = self.worker();
        Box::pin(async move {
            let monitor = self.monitor.borrow_mut().take();
            if let Some(m) = monitor {
                m.stop().await;
            }
            let w = worker.clone();
            let res = op
                .blocking(move |op| w.restore_current_if_owned(&op.env))
                .await;
            worker.lock().service_watch.clear();
            if let Err(exc) = res {
                op.env
                    .diag
                    .event("remap", "restore_failed")
                    .warning()
                    .error(&exc)
                    .with(Key::Stage, "uninstall")
                    .with(Key::Pending, true)
                    .with(Key::Restored, false)
                    .log();
                return Err(exc);
            }
            Ok(())
        })
    }

    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async move {
            let reply = self
                .mutate_reply(&op, vec![("enabled".into(), Value::Bool(false))])
                .await?;
            crate::core::require_ok(&reply)
        })
    }

    fn resume(&self, op: Op) -> Fut<'_, Map<String, Value>> {
        let worker = self.worker();
        Box::pin(async move {
            let state = op.blocking(move |op| worker.load_state(&op.env)).await?;
            let mut out = Map::new();
            out.insert("enabled".into(), Value::Bool(state.enabled));
            Ok(out)
        })
    }

    fn restore(&self, op: Op, resume: Map<String, Value>) -> Fut<'_, ()> {
        Box::pin(async move {
            if resume.get("enabled") == Some(&Value::Bool(true)) {
                let reply = self
                    .mutate_reply(&op, vec![("enabled".into(), Value::Bool(true))])
                    .await?;
                crate::core::require_ok(&reply)?;
            }
            Ok(())
        })
    }

    fn controller_event(&self) {
        self.woke_flag.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    fn resumed(&self) {
        self.woke_flag.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }
}
