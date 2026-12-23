// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Controller firmware: Lenovo's releases, checked, and written by fwupd's legion-hid plugin.
//!
//! The user takes three steps: check, download, install (docs/CONTROLLER_FIRMWARE.md). One runs at a time, beside the
//! call that began it, and both frontends watch it through the status. Nothing is saved, so a failed step never locks
//! the next try.
//!
//! - The images stay in memory, bound by a token to the check that chose them and to what the user confirmed. The file
//!   fwupd reads is written from them into a private folder ([`hw::Folder`]) and compared again before each write.
//! - A running write is never interrupted; only a silent one is stopped (nothing in its log for [`STALL`]). fwupdtool
//!   is a program of its own with its output in a file: when the plugin ends or is killed it goes on, systemd leaves it
//!   alone too (`KillMode=process`), and the next start keeps the controllers closed until it has ended. No further
//!   component is begun once the plugin stops.
//! - The controller modules are paused ([`Core::maintenance`]) from before the write until it has ended, however it
//!   ended.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use dk::net::{Cancel, NetError};
use dk::{Error, Value, json};
use tokio::time::Instant;

use crate::core::{Core, Env, Maintenance, Root, Stop, not_implemented};
use crate::diag::{Event, Key};

mod feed;
mod hw;
mod image;

use feed::Offer;
use hw::{Folder, Hw, RealHw, Tool};
use image::{Each, Image, Part, Trust, refuse, version_number};

/// `false` is the kill switch: checks and downloads go on, installing is refused with this reason.
const INSTALL_ENABLED: bool = true;
const INSTALL_DISABLED: &str = "Installation is turned off in this build. Use Legion Space on Windows to update the \
                                controllers.";
/// A check older than this has to be repeated.
const CHECK_MAX_AGE: Duration = Duration::from_secs(15 * 60);
const OUTDATED: &str = "The update check is out of date. Check for updates again.";
/// A write takes 37-70 s and fwupd allows 300 s: it is stopped only after this long without a word in its log...
const STALL: Duration = Duration::from_secs(600);
/// ...or when it took this long in all.
const LONGEST: Duration = Duration::from_secs(1800);
const POLL: Duration = Duration::from_millis(500);
/// After SIGTERM, before SIGKILL.
const TERMINATE: Duration = Duration::from_secs(10);
/// How often the versions are read again after a write; fwupd's plugin waits as long.
const VERIFY_ATTEMPTS: usize = 10;
const VERIFY_DELAY: Duration = Duration::from_secs(2);
/// How long a stop waits for a check or a download to end.
const CLOSE: Duration = Duration::from_secs(55);

const RETRY: &str = "Check again to retry. If a controller does not respond, restart the console.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Downloaded,
    Installing,
    Verifying,
    Installed,
    Failed,
}

impl Phase {
    fn id(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Checking => "checking",
            Phase::UpToDate => "up_to_date",
            Phase::Available => "available",
            Phase::Downloading => "downloading",
            Phase::Downloaded => "downloaded",
            Phase::Installing => "installing",
            Phase::Verifying => "verifying",
            Phase::Installed => "installed",
            Phase::Failed => "failed",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Phase::Idle => "Check Lenovo for controller firmware updates.",
            Phase::Checking => "Reading controller versions and checking Lenovo.",
            Phase::UpToDate => "Your controllers have the latest Lenovo firmware.",
            Phase::Available => {
                "A newer controller firmware is available. Download it to verify the files."
            }
            Phase::Downloading => "Downloading and verifying the Lenovo firmware.",
            Phase::Downloaded => "The firmware is downloaded and verified.",
            Phase::Installing => {
                "Installing. Keep AC power connected and do not detach the controllers."
            }
            Phase::Verifying => "Waiting for the controller to report the new version.",
            Phase::Installed => "The controller update was installed and verified.",
            Phase::Failed => "The last firmware step did not complete. Check again.",
        }
    }

    fn busy(self) -> bool {
        matches!(self, Phase::Checking | Phase::Downloading) || self.writing()
    }

    fn writing(self) -> bool {
        matches!(self, Phase::Installing | Phase::Verifying)
    }
}

/// What a check found.
#[derive(Clone)]
struct Check {
    id: String,
    /// On the hardware clock.
    at: Duration,
    /// For the user.
    checked_at: String,
    installed: Each<String>,
    offers: Each<Offer>,
    newer: Each<bool>,
}

impl Check {
    fn outdated(&self, core: &Core) -> bool {
        core.env.clock.now().saturating_sub(self.at) > CHECK_MAX_AGE
    }
}

struct State {
    phase: Phase,
    /// The one being written.
    part: Option<Part>,
    error: String,
    check: Option<Check>,
    /// All three, for `check`.
    images: Option<Rc<Each<Image>>>,
    token: String,
}

impl State {
    /// Nothing checked, nothing downloaded.
    fn forget(&mut self) {
        (self.check, self.images, self.token) = (None, None, String::new());
    }

    fn enter(&mut self, phase: Phase, part: Option<Part>) {
        (self.phase, self.part, self.error) = (phase, part, String::new());
    }

    fn fail(&mut self, text: &str) {
        self.forget();
        self.enter(Phase::Failed, None);
        self.error = text.to_owned();
    }
}

/// The firmware page's state.
pub struct Firmware {
    state: RefCell<State>,
    /// One call that changes it at a time; the status never waits.
    calls: tokio::sync::Mutex<()>,
    /// Closes the page and ends its requests.
    closed: Cancel,
    /// The running step's end.
    step: RefCell<Option<Stop>>,
    hw: RefCell<Arc<dyn Hw>>,
    trust: RefCell<Trust>,
    install_enabled: Cell<bool>,
}

impl Firmware {
    /// Nothing is read before the first call.
    pub fn new(_env: &Env) -> Self {
        Self {
            state: RefCell::new(State {
                phase: Phase::Idle,
                part: None,
                error: String::new(),
                check: None,
                images: None,
                token: String::new(),
            }),
            calls: tokio::sync::Mutex::default(),
            closed: Cancel::new(),
            step: RefCell::default(),
            hw: RefCell::new(Arc::new(RealHw)),
            trust: RefCell::new(Trust::lenovo()),
            install_enabled: Cell::new(INSTALL_ENABLED),
        }
    }

    /// `firmware_get_status`, `firmware_check`, `firmware_download` and `firmware_install(token)`. They run beside each
    /// other and beside the modules; an install first takes [`Core::maintenance`]. The status is also asked while the
    /// plugin is closed or still starts, and opens no controller.
    pub async fn call(
        &self,
        core: &Rc<Core>,
        rpc: &'static str,
        args: Vec<Value>,
    ) -> Result<Value, Error> {
        if rpc == "firmware_get_status" {
            self.expire(core);
            return Ok(self.status());
        }
        let _one = self.calls.lock().await;
        match rpc {
            "firmware_check" => self.check(core).await,
            "firmware_download" => self.download(core).await,
            "firmware_install" => {
                let token = args.first().and_then(Value::as_str).unwrap_or_default();
                self.install(core, token).await
            }
            _ => Err(not_implemented(rpc)),
        }
    }

    /// The plugin stops (or is closed by a conflict): cancel downloads. A running write is not interrupted.
    pub async fn close(&self) {
        self.closed.cancel();
        if self.state.borrow().phase.writing() {
            return;
        }
        let step = self.step.borrow().clone();
        if let Some(step) = step {
            let _ = tokio::time::timeout(CLOSE, step.wait()).await;
        }
        let mut state = self.state.borrow_mut();
        (state.images, state.token) = (None, String::new());
    }

    fn status(&self) -> Value {
        let state = self.state.borrow();
        let message = match (state.error.as_str(), state.part) {
            ("", Some(part)) => format!("{}: {}", part.label(), state.phase.message()),
            ("", None) => state.phase.message().to_owned(),
            (error, _) => error.to_owned(),
        };
        let check = state.check.as_ref();
        let components = Part::ALL.map(|part| {
            let at = part as usize;
            let newer = check.is_some_and(|c| c.newer[at]);
            json!({
                "id": part.id(),
                "label": part.label(),
                "installed": check.map_or("", |c| c.installed[at].as_str()),
                "available": check.map_or("", |c| c.offers[at].version.as_str()),
                "newer": newer,
                "downloaded": newer && state.images.is_some(),
            })
        });
        let enabled = self.install_enabled.get();
        json!({
            "phase": state.phase.id(),
            "message": message,
            "error": state.error,
            "component": state.part.map_or("", Part::id),
            "install_enabled": enabled,
            "install_reason": if enabled { "" } else { INSTALL_DISABLED },
            "checked_at": check.map_or("", |c| c.checked_at.as_str()),
            "token": state.token,
            "components": components,
        })
    }

    /// A check that is too old for the next step is shown as none, so that no button offers what would be refused.
    fn expire(&self, core: &Core) {
        let mut state = self.state.borrow_mut();
        let waits = matches!(state.phase, Phase::Available | Phase::Downloaded);
        if waits && state.check.as_ref().is_some_and(|c| c.outdated(core)) {
            state.forget();
            state.enter(Phase::Idle, None);
            state.error = OUTDATED.into();
        }
    }

    fn busy(&self) -> bool {
        self.state.borrow().phase.busy()
    }

    fn hw(&self) -> Arc<dyn Hw> {
        self.hw.borrow().clone()
    }

    async fn pads(&self, core: &Core) -> Result<Value, Error> {
        let (hw, env) = (self.hw(), core.env.clone());
        dk::blocking(move || Ok(hw.pads(&env))).await
    }

    async fn versions(&self, core: &Core) -> Result<Each<String>, Error> {
        self.read(core, |hw, root| hw.versions(root)).await
    }

    async fn no_other_updater(&self, core: &Core) -> Result<(), Error> {
        match self.read(core, |hw, root| Ok(hw.busy(root))).await? {
            true => Err(refuse(
                "Another firmware update is running. Try again when it finishes.",
            )),
            false => Ok(()),
        }
    }

    async fn read<T: Send + 'static>(
        &self,
        core: &Core,
        read: impl FnOnce(&dyn Hw, &Root) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let (hw, root) = (self.hw(), core.env.root.clone());
        dk::blocking(move || read(&*hw, &root)).await
    }

    /// The check a step goes on from. One that is too old leads back to where both frontends offer a new one.
    fn fresh_check(&self, core: &Core, phase: Phase) -> Result<Check, Error> {
        let mut state = self.state.borrow_mut();
        let Some(check) = state.check.clone().filter(|_| state.phase == phase) else {
            return Err(refuse(
                "This step is not available now. Check for updates again.",
            ));
        };
        if check.outdated(core) {
            state.fail(OUTDATED);
            return Err(refuse(OUTDATED));
        }
        Ok(check)
    }

    async fn check(&self, core: &Rc<Core>) -> Result<Value, Error> {
        if self.busy() {
            return Ok(self.status()); // both frontends watch the step that runs
        }
        hw::pads_attached(&self.pads(core).await?)?;
        self.begin(core, Phase::Checking, find_updates(core.clone()), None)?;
        event(core, "check_started").log();
        Ok(self.status())
    }

    async fn download(&self, core: &Rc<Core>) -> Result<Value, Error> {
        if self.busy() {
            return Ok(self.status());
        }
        let check = self.fresh_check(core, Phase::Available)?;
        hw::pads_attached(&self.pads(core).await?)?;
        let work = fetch_images(core.clone(), check);
        self.begin(core, Phase::Downloading, work, None)?;
        Ok(self.status())
    }

    async fn install(&self, core: &Rc<Core>, token: &str) -> Result<Value, Error> {
        self.admit(core, token).await?; // refused before the modules are paused, and the download is kept
        let paused = core.maintenance().await?;
        let (check, images) = self.admit(core, token).await?; // it may have waited for them
        let work = write_all(core.clone(), check, images);
        self.begin(core, Phase::Installing, work, Some(paused))?;
        Ok(self.status())
    }

    async fn admit(&self, core: &Core, token: &str) -> Result<(Check, Rc<Each<Image>>), Error> {
        if !self.install_enabled.get() {
            return Err(refuse(INSTALL_DISABLED));
        }
        if self.busy() {
            return Err(refuse("A firmware step is already running."));
        }
        let check = self.fresh_check(core, Phase::Downloaded)?;
        let images = {
            let state = self.state.borrow();
            let confirmed = !token.is_empty() && token == state.token;
            state.images.clone().filter(|_| confirmed)
        };
        let images = images.ok_or_else(|| {
            refuse("The confirmed update no longer matches the download. Check for updates again.")
        })?;
        let power = self.read(core, |_, root| hw::console_power(root)).await;
        power.map_err(|error| match error.name() {
            image::FIRMWARE_ERROR => error,
            _ => refuse("Console power could not be read. Nothing was installed."),
        })?;
        let newer = Part::ALL.into_iter().filter(|p| check.newer[*p as usize]);
        let newer: Vec<Part> = newer.collect();
        hw::pad_power(&self.pads(core).await?, &newer, false)?;
        Ok((check, images))
    }

    /// Run a step beside the calls. `paused` ends with it.
    fn begin(
        &self,
        core: &Rc<Core>,
        phase: Phase,
        work: impl Future<Output = Result<(), Error>> + 'static,
        paused: Option<Maintenance>,
    ) -> Result<(), Error> {
        if self.closed.is_cancelled() {
            return Err(refuse("The controller updater is closed."));
        }
        let mut state = self.state.borrow_mut();
        if phase == Phase::Checking {
            state.forget();
        }
        state.enter(phase, None);
        let ended = Stop::default();
        *self.step.borrow_mut() = Some(ended.clone());
        let core = core.clone();
        tokio::task::spawn_local(async move {
            let me = &core.firmware;
            let result = tokio::task::spawn_local(work).await;
            if paused.is_some() {
                // after a panic fwupdtool may still be writing; otherwise it has ended
                while result.is_err() && me.no_other_updater(&core).await.is_err() {
                    tokio::time::sleep(VERIFY_DELAY).await;
                }
                let _ = me.read(&core, |_, root| Folder::remove(root)).await;
            }
            if let Err(error) = result.unwrap_or_else(|_| Err(dk::panicked())) {
                me.failed(&core, phase, &error);
            }
            drop(paused);
            ended.request();
        });
        Ok(())
    }

    fn finished(&self, phase: Phase, check: Check, images: Option<Each<Image>>, token: String) {
        let mut state = self.state.borrow_mut();
        (state.check, state.images, state.token) = (Some(check), images.map(Rc::new), token);
        if self.closed.is_cancelled() {
            // a closed page still tells how it went, but offers no install
            (state.images, state.token) = (None, String::new());
        }
        state.enter(phase, None);
    }

    fn failed(&self, core: &Core, phase: Phase, error: &Error) {
        let stage = match phase {
            Phase::Checking => "check",
            Phase::Downloading => "download",
            _ => "install",
        };
        event(core, "step_failed")
            .warning()
            .with(Key::Stage, stage)
            .error(error)
            .log();
        let ours = [image::FIRMWARE_ERROR, feed::CATALOG_ERROR].contains(&error.name());
        self.state.borrow_mut().fail(match ours {
            true => error.message(),
            false => "The firmware step did not complete. Check again.",
        });
    }
}

fn event(core: &Core, action: &str) -> Event {
    core.env.diag.event("firmware", action)
}

/// Why a request failed, also what the user's text leaves out.
fn request_failed(core: &Core, action: &str, stage: &str, error: &NetError) -> Event {
    event(core, action)
        .warning()
        .with(Key::Stage, stage)
        .with(Key::Code, error.status.map(u32::from))
        .with(Key::Reason, error.message.as_str())
}

/// `2026-12-17T10:11:12.123456+00:00`.
fn now_utc() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.unwrap_or_default();
    let seconds = dk::time::iso(now.as_secs() as i64);
    let seconds = seconds.trim_end_matches('Z');
    format!("{seconds}.{:06}+00:00", now.subsec_micros())
}

/// The step "check".
async fn find_updates(core: Rc<Core>) -> Result<(), Error> {
    let me = &core.firmware;
    me.no_other_updater(&core).await?; // reading the versions asks the controllers it may be writing
    let installed = me.versions(&core).await?;
    let model = me.read(&core, |_, root| Ok(hw::model(root))).await?;
    let model = model.ok_or_else(|| refuse(hw::OTHER_MODEL))?;
    let log =
        |error: &NetError| request_failed(&core, "catalog_request_failed", "catalog", error).log();
    let hw = me.hw();
    let offers = feed::check(&*hw, &me.closed, model, &log).await?;
    if me.versions(&core).await? != installed {
        return Err(refuse(
            "Controller versions changed during the check. Check again.",
        ));
    }
    let [Some(left), Some(right), Some(receiver)] = offers else {
        return Err(refuse(
            "Lenovo did not return firmware for all controller components. Try again later.",
        ));
    };
    let offers = [left, right, receiver];
    let mut newer = [false; 3];
    for at in 0..3 {
        newer[at] = version_number(&offers[at].version)? > version_number(&installed[at])?;
    }
    let count = newer.iter().filter(|n| **n).count();
    let check = Check {
        id: dk::fs::token(16),
        at: core.env.clock.now(),
        checked_at: now_utc(),
        installed,
        offers,
        newer,
    };
    let phase = match count {
        0 => Phase::UpToDate,
        _ => Phase::Available,
    };
    me.finished(phase, check, None, String::new());
    event(&core, "check_finished").with(Key::Count, count).log();
    Ok(())
}

/// The step "download".
async fn fetch_images(core: Rc<Core>, check: Check) -> Result<(), Error> {
    let me = &core.firmware;
    let (hw, trust) = (me.hw(), me.trust.borrow().clone());
    let mut images = vec![];
    // fwupd's container needs all three images, also for one device
    for part in Part::ALL {
        let offer = &check.offers[part as usize];
        let log = |error: &NetError| {
            request_failed(&core, "download_request_failed", "download", error)
                .with(Key::Scope, part.id())
                .log()
        };
        let data = feed::download(&*hw, &me.closed, offer, &log).await?;
        let (trust, version) = (trust.clone(), offer.version.clone());
        let image = move || image::validate(&trust, part, &version, data);
        images.push(dk::blocking(image).await?);
    }
    let Ok(images) = <Each<Image>>::try_from(images) else {
        unreachable!("one for each part");
    };
    let digests = images.each_ref().map(|i| json!([i.version(), i.sha256()]));
    let confirmed = json!([check.id, check.newer, check.installed, digests]);
    let token = dk::fs::sha256(confirmed.to_string().as_bytes());
    me.finished(Phase::Downloaded, check, Some(images), token);
    event(&core, "download_finished").with(Key::Count, 3).log();
    Ok(())
}

/// The step "install": write what is newer, one after another, each confirmed by the version it then reports.
async fn write_all(core: Rc<Core>, mut check: Check, images: Rc<Each<Image>>) -> Result<(), Error> {
    let me = &core.firmware;
    let before = check.installed.clone();
    me.read(&core, |_, root| {
        if !root.path(hw::FWUPDTOOL).is_file() {
            return Err(refuse(
                "fwupd is not available on this system. Nothing was installed.",
            ));
        }
        hw::console_power(root)
    })
    .await?;
    let container: Arc<[u8]> = image::container(&images)?.into();
    let bytes = container.clone();
    let folder = me.read(&core, move |_, root| Folder::create(root, &bytes));
    let folder = Arc::new(folder.await?);
    let newer = check.newer;
    for part in Part::ALL.into_iter().filter(|p| newer[*p as usize]) {
        let (at, label) = (part as usize, part.label());
        let written = check.installed != before;
        hw::pad_power(&me.pads(&core).await?, &[part], written)?;
        if me.versions(&core).await? != check.installed {
            return Err(refuse(
                "Controller versions changed before installation. Check again.",
            ));
        }
        let devices = hw::fwupd_devices(&*me.hw()).await?;
        if !devices.iter().map(|d| &d.version).eq(&check.installed) {
            return Err(refuse(
                "fwupd and the controller driver report different versions. Check again.",
            ));
        }
        let (file, bytes) = (folder.clone(), container.clone());
        let same = move || Ok(std::fs::read(&file.container)? == bytes[..]);
        if !dk::blocking(same).await? {
            return Err(refuse("Firmware changed after validation."));
        }
        me.no_other_updater(&core).await?;
        if core.closing().requested() {
            // nobody would see how it ends
            return Err(refuse(
                "Companion is stopping. Check again to finish the update.",
            ));
        }
        me.state.borrow_mut().enter(Phase::Installing, Some(part));
        let version = images[at].version();
        event(&core, "install_started")
            .with(Key::Scope, part.id())
            .with(Key::Version, version)
            .log();
        let began = Instant::now();
        let code = install_blob(&*me.hw(), &folder, &devices[at].id).await?;
        let file = folder.clone();
        let said = dk::blocking(move || Ok(tail(&std::fs::read(&file.log)?)));
        let said = said.await.unwrap_or_default();
        let tenths = (began.elapsed().as_secs_f64() * 10.0).round();
        let ended = event(&core, "fwupd_finished")
            .with(Key::Scope, part.id())
            .with(Key::Returncode, code)
            .with(Key::DurationMs, tenths * 100.0);
        if code != Some(0) {
            let said = if said.is_empty() { "no output" } else { &said };
            ended.warning().detail(said).log();
            return Err(refuse(format!(
                "{label}: fwupd did not complete the update. {RETRY}"
            )));
        }
        ended.log();
        check.installed[at] = version.to_owned();
        me.state.borrow_mut().enter(Phase::Verifying, Some(part));
        if !verified(me, &core, &check.installed).await {
            return Err(refuse(format!(
                "{label} did not report the new version. {RETRY}"
            )));
        }
    }
    let count = newer.iter().filter(|n| **n).count();
    check.newer = [false; 3];
    me.finished(Phase::Installed, check, None, String::new());
    event(&core, "install_finished")
        .with(Key::Count, count)
        .log();
    Ok(())
}

/// The last 512 characters of fwupdtool's output.
fn tail(log: &[u8]) -> String {
    let text = String::from_utf8_lossy(&log[log.len().saturating_sub(4096)..]);
    let skip = text.chars().count().saturating_sub(512);
    text.chars().skip(skip).collect()
}

/// The controllers restart after a write, so a read may fail for a while.
async fn verified(me: &Firmware, core: &Core, expected: &Each<String>) -> bool {
    for _ in 0..VERIFY_ATTEMPTS {
        tokio::time::sleep(VERIFY_DELAY).await;
        if me.versions(core).await.is_ok_and(|now| now == *expected) {
            return true;
        }
    }
    false
}

/// One write by fwupdtool (as root it stops the fwupd service and works alone): its exit code, or `None` when it had to
/// be stopped, after [`STALL`] without a word or after [`LONGEST`].
async fn install_blob(hw: &dyn Hw, folder: &Folder, device: &str) -> Result<Option<i32>, Error> {
    let container = folder.container.to_string_lossy();
    let argv = [
        hw::FWUPDTOOL,
        "install-blob",
        &container,
        device,
        "--no-reboot-check",
        "--verbose",
    ];
    let mut tool = hw.start(&argv, &folder.log)?;
    let began = Instant::now();
    let (mut size, mut progress) = (0, began);
    while progress.elapsed() <= STALL && began.elapsed() <= LONGEST {
        if let Some(code) = tool.ended() {
            return Ok(Some(code));
        }
        tokio::time::sleep(POLL).await;
        let now = std::fs::metadata(&folder.log).map_or(size, |m| m.len());
        if now != size {
            (size, progress) = (now, Instant::now());
        }
    }
    tool.terminate();
    if !ends_within(&mut *tool, TERMINATE).await {
        tool.kill();
        while !ends_within(&mut *tool, TERMINATE).await {}
    }
    Ok(None)
}

async fn ends_within(tool: &mut dyn Tool, limit: Duration) -> bool {
    let began = Instant::now();
    while tool.ended().is_none() {
        if began.elapsed() > limit {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
    true
}

#[cfg(test)]
mod tests;
