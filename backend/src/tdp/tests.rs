// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The module over a console made of files: [`Machine`] only answers writes and RyzenAdj the way the firmware does.

mod cpu;
mod helper;
mod keeping;
mod profiles;
#[cfg(target_os = "linux")]
mod program;
mod random;

use std::fs::File;
use std::future::Future;
use std::io::{self, Seek, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dk::Error;
use dk::net::Cancel;
use serde_json::{Value, json};

use super::Tdp;
use super::hw::RaplTracker;
use super::io::{Io, Ran, RealIo};
use super::presets::{
    HARD_MIN_MW, Mw, WmiCaps, canonical_epp_syntax, clamp_triplet, limits_match_target,
    parse_ryzenadj_output, presets_json, presets_table, saved_triplet,
};
use crate::core::clock::Clock;
use crate::core::device::{Console, Device};
use crate::core::testing::{Scratch, env, op, run};
use crate::core::work::{Kind, Op, Stop};
use crate::core::{Env, Module, Name};

const WMI: &str = "sys/class/firmware-attributes/lenovo-wmi-other-0/attributes";
const PROFILE: &str = "sys/class/platform-profile/platform-profile-0";
const POLICY: &str = "sys/devices/system/cpu/cpufreq/policy";
const PPT: [&str; 3] = ["ppt_pl1_spl", "ppt_pl2_sppt", "ppt_pl3_fppt"];
/// The content of the tests' helper; its checksum is the pin.
const HELPER: &[u8] = b"ryzenadj of the tests";

/// What a download does.
enum Archive {
    Offline,
    Bytes(Vec<u8>),
    /// Goes on until it is cancelled.
    Endless,
}

type Hook = Box<dyn FnMut(&str) + Send>;

struct Behaviour {
    /// Every hardware write and RyzenAdj command, in order.
    log: Vec<String>,
    /// Writes that begin like these fail, for one of them only once.
    refused: Vec<&'static str>,
    refused_once: Option<&'static str>,
    /// Writes that begin like these change nothing.
    ignored: Vec<&'static str>,
    /// Reads of paths with these fail with this error number.
    unreadable: Vec<(&'static str, i32)>,
    /// After so many failed reads they work again.
    heals: Option<usize>,
    /// From a write that begins like the first on, reads of the second fail too.
    breaks: Vec<(&'static str, &'static str, i32)>,
    /// The limits hold only after a change to "custom".
    needs_profile_change: bool,
    fresh: bool,
    on_write: Option<Hook>,
    on_read: Option<Hook>,
    online_reads: usize,
    /// What RyzenAdj set, and when.
    smu: Option<(Duration, [f64; 3])>,
    wmi_written: Duration,
    /// How RyzenAdj ends a write, and what `--info` says instead of the truth; -1 is a timeout.
    smu_code: i32,
    info: Option<(i32, &'static str)>,
    /// RyzenAdj cannot even be started.
    unstartable: bool,
    /// RyzenAdj hangs after it set the limits, and this stop comes meanwhile.
    hangs: Option<Stop>,
    /// The hanging runs: the time each was given, and whether it was ended before that.
    hung: Vec<(Duration, bool)>,
    /// Its next run takes a moment, in which this stop comes; ended before, it sets only the first limit.
    slow: Option<Stop>,
    infos: usize,
    /// When each run of RyzenAdj began, `--info` too.
    ran_at: Vec<Duration>,
    archive: Archive,
    downloads: usize,
}

/// The console behind the files.
struct Machine {
    root: PathBuf,
    clock: Clock,
    state: Mutex<Behaviour>,
}

impl Machine {
    fn put(&self, path: &str, value: &str) {
        let path = self.root.join(path);
        if path.exists() {
            std::fs::write(path, value).unwrap();
        }
    }

    fn get(&self, path: &str) -> String {
        let text = std::fs::read_to_string(self.root.join(path)).unwrap_or_default();
        text.trim().to_owned()
    }

    fn attributes(&self) -> [f64; 3] {
        PPT.map(|name| {
            let text = self.get(&format!("{WMI}/{name}/current_value"));
            text.parse().unwrap_or(0.0)
        })
    }

    /// The limits the processor has: RyzenAdj's, unless the firmware put its own there half a second after a write to
    /// its attributes or a change of its mode.
    fn smu(&self) -> [f64; 3] {
        let state = self.state.lock().unwrap();
        match state.smu {
            Some((at, limits)) if at >= state.wmi_written + Duration::from_millis(500) => limits,
            _ => self.attributes(),
        }
    }
}

impl Io for Machine {
    fn read_text(&self, path: &Path) -> io::Result<String> {
        let text = path.to_string_lossy().replace('\\', "/");
        let mut state = self.state.lock().unwrap();
        let broken = state
            .unreadable
            .iter()
            .find(|(part, _)| text.contains(part));
        if let Some(errno) = broken.map(|(_, errno)| *errno)
            && state.heals != Some(0)
        {
            state.heals = state.heals.map(|left| left - 1);
            return Err(io::Error::from_raw_os_error(errno));
        }
        state.online_reads += usize::from(text.ends_with("online"));
        if let Some(hook) = &mut state.on_read {
            hook(&text);
        }
        RealIo.read_text(path)
    }

    fn write_text(&self, path: &Path, value: &str) -> io::Result<()> {
        let text = path.to_string_lossy().replace('\\', "/");
        let mut parts = text.rsplit('/');
        let (leaf, folder) = (parts.next().unwrap(), parts.next().unwrap());
        let number = folder.trim_start_matches("policy");
        let name = match leaf {
            "current_value" => format!("{folder}={value}"),
            "energy_performance_preference" => format!("epp{number}={value}"),
            "boost" => format!("boost{number}={value}"),
            _ => format!("{leaf}={value}"),
        };
        let mut state = self.state.lock().unwrap();
        state.log.push(name.clone());
        let breaks = state.breaks.clone().into_iter();
        let breaks = breaks.filter(|(write, ..)| name.starts_with(write));
        state
            .unreadable
            .extend(breaks.map(|(_, path, errno)| (path, errno)));
        if let Some(hook) = &mut state.on_write {
            hook(&name);
        }
        let hit = |list: &[&str]| list.iter().any(|part| name.starts_with(part));
        let once = state.refused_once.filter(|part| name.starts_with(part));
        if once.is_some() {
            state.refused_once = None;
        }
        if once.is_some() || hit(&state.refused) {
            // amd-pstate refuses an EPP with EBUSY while its governor is "performance"
            let errno = if name.starts_with("epp") { 16 } else { 5 };
            return Err(io::Error::from_raw_os_error(errno));
        }
        if hit(&state.ignored) {
            return Ok(());
        }
        match leaf {
            "profile" => {
                state.fresh = value == "custom";
                state.wmi_written = self.clock.now();
                if state.fresh {
                    for name in PPT {
                        self.put(&format!("{WMI}/{name}/current_value"), "9"); // entering it resets them
                    }
                }
                for policy in 0..2 {
                    let epp = format!("{POLICY}{policy}/energy_performance_preference");
                    self.put(&epp, "balance_performance"); // a mode brings its own
                }
            }
            "current_value" => {
                if state.needs_profile_change && !state.fresh {
                    return Ok(());
                }
                state.fresh &= folder != PPT[2];
                state.wmi_written = self.clock.now();
            }
            _ => {}
        }
        std::fs::write(path, value)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn ryzenadj(
        &self,
        _binary: &Path,
        args: &[&str],
        limit: Duration,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Ran, Error> {
        let ran = |code: i32, stdout: String| {
            let stderr = if code == -1 { "timeout" } else { "" }.to_owned();
            Ok(Ran {
                code,
                stdout,
                stderr,
            })
        };
        if self.state.lock().unwrap().unstartable {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
        }
        self.state.lock().unwrap().ran_at.push(self.clock.now());
        let set = |count: usize| {
            let watts = |arg: &&str| arg.split('=').nth(1)?.parse::<f64>().ok();
            let mut limits = self.smu();
            for (limit, arg) in limits.iter_mut().zip(args).take(count) {
                *limit = watts(arg).map_or(*limit, |milliwatts| milliwatts / 1e3);
            }
            self.state.lock().unwrap().smu = Some((self.clock.now(), limits));
        };
        let (hangs, slow) = {
            let mut state = self.state.lock().unwrap();
            (state.hangs.clone(), state.slow.take())
        };
        if let Some(stop) = hangs.as_ref().or(slow.as_ref()) {
            let began = std::time::Instant::now();
            stop.request();
            let log = format!("ryzenadj {}", args.join(" "));
            self.state.lock().unwrap().log.push(log);
            set(if hangs.is_some() { 3 } else { 1 });
            loop {
                // first, like the real one: what has finished is not ended
                if hangs.is_none() && began.elapsed() > Duration::from_millis(100) {
                    set(3);
                    return ran(0, String::new());
                }
                if began.elapsed() >= limit || stopped() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let early = began.elapsed() < limit;
            self.state.lock().unwrap().hung.push((limit, early));
            return ran(-1, String::new());
        }
        if args == ["--info"] {
            let info = {
                let mut state = self.state.lock().unwrap();
                state.infos += 1;
                state.info
            };
            if let Some((code, text)) = info {
                return ran(code, text.into());
            }
            let [spl, sppt, fppt] = self.smu();
            let text = format!(
                "CPU Family: Strix\n| STAPM LIMIT | {spl} |\n| PPT LIMIT FAST | {fppt} |\n| PPT LIMIT SLOW | {sppt} |\n"
            );
            return ran(0, text);
        }
        let mut state = self.state.lock().unwrap();
        state.log.push(format!("ryzenadj {}", args.join(" ")));
        if state.smu_code == 0 && args.len() == 3 {
            let watts = |arg: &str| arg.split('=').nth(1).unwrap().parse::<f64>().unwrap() / 1e3;
            let limits = [args[0], args[1], args[2]].map(watts);
            state.smu = Some((self.clock.now(), limits));
        }
        ran(state.smu_code, String::new())
    }

    fn archive<'a>(
        &'a self,
        folder: &'a Path,
        cancel: Cancel,
    ) -> Pin<Box<dyn Future<Output = Result<File, Error>> + 'a>> {
        let mut state = self.state.lock().unwrap();
        state.downloads += 1;
        let bytes = match &state.archive {
            Archive::Offline => Err(Error::new(
                dk::net::NET_ERROR,
                "The server could not be reached.",
            )),
            Archive::Bytes(bytes) => Ok(Some(bytes.clone())),
            Archive::Endless => Ok(None),
        };
        Box::pin(async move {
            let Some(bytes) = bytes? else {
                while !cancel.is_cancelled() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                return Err(Error::new(dk::net::NET_ERROR, "cancelled"));
            };
            // outside the helper's folder, which has to stay empty after a failure
            let path = folder.with_extension("archive");
            let mut file = File::options()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(path)?;
            file.write_all(&bytes)?;
            file.rewind()?;
            Ok(file)
        })
    }
}

/// A gzipped tar: a folder, a file that is not wanted, then this one.
fn archive_of(name: &str, content: &[u8]) -> Archive {
    let mut tar = vec![];
    let entries = [
        ("pkg/", b'5', &b""[..]),
        ("pkg/README", b'0', &[b'x'; 700]),
        (name, b'0', content),
    ];
    for (name, kind, content) in entries {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[124..135].copy_from_slice(format!("{:011o}", content.len()).as_bytes());
        header[156] = kind;
        tar.extend(header);
        tar.extend(content);
        tar.resize(tar.len().next_multiple_of(512), 0);
    }
    tar.extend([0; 1024]);
    let mut gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    Archive::Bytes(gz.finish().unwrap())
}

/// A console with the module on it.
struct Bench {
    root: Scratch,
    env: Env,
    machine: Arc<Machine>,
    tdp: Tdp,
    op: Op,
    sent: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Bench {
    /// A Legion by its machine type, on the charger, in its Balanced mode, with only TDP turned on.
    fn new(model: &str) -> Self {
        let root = Scratch::go2();
        root.write("sys/class/dmi/id/product_name", model);
        root.write("proc/sys/kernel/random/boot_id", "boot-1");
        let choices = "low-power balanced performance custom";
        root.write(&format!("{PROFILE}/choices"), choices);
        root.write(&format!("{PROFILE}/profile"), "balanced");
        for name in PPT {
            root.write(&format!("{WMI}/{name}/current_value"), "20");
        }
        root.write("sys/class/power_supply/ACAD/type", "Mains");
        root.write("sys/class/power_supply/ACAD/online", "1");
        for policy in 0..2 {
            let write = |leaf: &str, value| root.write(&format!("{POLICY}{policy}/{leaf}"), value);
            write("energy_performance_preference", "balance_performance");
            write(
                "energy_performance_available_preferences",
                "default performance balance_performance balance_power power custom",
            );
            write("boost", "1");
        }
        std::fs::create_dir_all(root.0.join("var/lib")).unwrap();
        let bench = Self::over(root);
        bench.ceilings(match model {
            "83E1" => [30, 32, 41],
            "83N6" | "83L3" => [40, 43, 53],
            _ => [35, 37, 45],
        });
        bench.saved_as(json!({"settings": {"enabled": true}, "baseline": {"pending": true}}))
    }

    /// With nothing saved, as after an installation.
    fn fresh(self) -> Self {
        std::fs::remove_file(self.root.0.join("settings/tdp_settings.json")).unwrap();
        self
    }

    /// The plugin started anew over the files of an earlier run.
    fn over(root: Scratch) -> Self {
        let mut env = env(&root);
        let sent: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let events = sent.clone();
        env.emit = Arc::new(move |event, payload| {
            events.lock().unwrap().push((event.to_owned(), payload))
        });
        let machine = Arc::new(Machine {
            root: root.0.clone(),
            clock: env.clock.clone(),
            state: Mutex::new(Behaviour {
                log: vec![],
                refused: vec![],
                refused_once: None,
                ignored: vec![],
                unreadable: vec![],
                heals: None,
                breaks: vec![],
                needs_profile_change: false,
                fresh: false,
                on_write: None,
                on_read: None,
                online_reads: 0,
                smu: None,
                wmi_written: Duration::ZERO,
                smu_code: 0,
                info: None,
                unstartable: false,
                hangs: None,
                hung: vec![],
                slow: None,
                infos: 0,
                ran_at: vec![],
                archive: Archive::Offline,
                downloads: 0,
            }),
        });
        let tdp = Tdp::with(&env, machine.clone(), &dk::fs::sha256(HELPER));
        let (op, _) = op(&env, Name::Tdp, Kind::Work);
        Self {
            root,
            machine,
            tdp,
            op,
            sent,
            env,
        }
    }

    fn range(&self, min: [i64; 3], max: [i64; 3]) {
        for (n, name) in PPT.iter().enumerate() {
            let write = |leaf, watts: i64| {
                self.root
                    .write(&format!("{WMI}/{name}/{leaf}"), &watts.to_string());
            };
            write("min_value", min[n]);
            write("max_value", max[n]);
        }
    }

    fn ceilings(&self, max: [i64; 3]) {
        self.range([5; 3], max);
    }

    /// With this settings file before the start.
    fn saved_as(self, values: Value) -> Self {
        let text = values.to_string();
        self.root.write("settings/tdp_settings.json", &text);
        self
    }

    /// With RyzenAdj of an earlier start.
    fn with_helper(self) -> Self {
        let folder = self.helper_folder();
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("ryzenadj"), HELPER).unwrap();
        #[cfg(unix)]
        for (path, mode) in [(folder.join("ryzenadj"), 0o755), (folder, 0o700)] {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
        }
        self
    }

    fn helper_folder(&self) -> PathBuf {
        self.root.0.join("var/lib/legiongo2companion-tdp")
    }

    /// What the helper's folder holds.
    fn helper_files(&self) -> Vec<String> {
        let entries = std::fs::read_dir(self.helper_folder())
            .into_iter()
            .flatten();
        let name = |entry: std::fs::DirEntry| entry.file_name().to_string_lossy().into_owned();
        entries.map(|entry| name(entry.unwrap())).collect()
    }

    /// With Extras unlocked and these global limits, RyzenAdj there.
    fn with_extras(self, watts: [i64; 3]) -> Self {
        let mut saved = values(watts, "custom");
        saved["extras_unlocked"] = json!(true);
        self.with_helper().saved_as(json!({"settings": saved}))
    }

    async fn applies(&self) {
        let device = Device::detect(&self.env.root);
        self.tdp.applicable(&self.env, &device).await.unwrap();
    }

    async fn started(self) -> Self {
        self.applies().await;
        self.start().0.await.unwrap();
        self
    }

    /// A start, and the signal that stops it.
    fn start(&self) -> (crate::core::Fut<'_, ()>, Stop) {
        let (op, stop) = op(&self.env, Name::Tdp, Kind::Start);
        (self.tdp.start(op), stop)
    }

    async fn unload(&self) {
        self.tdp.unload(self.op.clone()).await.unwrap();
    }

    async fn uninstall(&self) -> Result<(), Error> {
        let (op, _) = op(&self.env, Name::Tdp, Kind::Cleanup);
        self.tdp.uninstall(op).await
    }

    fn state(&self) -> MutexGuard<'_, Behaviour> {
        self.machine.state.lock().unwrap()
    }

    /// The hardware writes since the last call.
    fn wrote(&self) -> Vec<String> {
        std::mem::take(&mut self.state().log)
    }

    async fn answer(&self, rpc: &'static str, args: Value) -> Result<Value, Error> {
        let args = args.as_array().unwrap().clone();
        self.tdp.call(self.op.clone(), rpc, args).await
    }

    /// The state of an accepted call.
    async fn call(&self, rpc: &'static str, args: Value) -> Value {
        let answer = self.answer(rpc, args).await.unwrap();
        assert_eq!(answer["ok"], json!(true), "{rpc}: {answer}");
        answer["state"].clone()
    }

    /// The text of a refused one.
    async fn refusal(&self, rpc: &'static str, args: Value) -> String {
        match self.answer(rpc, args).await {
            Ok(answer) => {
                assert_eq!(answer["ok"], json!(false), "{rpc}: {answer}");
                answer["error"].as_str().unwrap().to_owned()
            }
            Err(error) => {
                assert!(error.is_refusal(), "{error:?}");
                error.message().to_owned()
            }
        }
    }

    /// Set the limits of a game ("": Global) in watts.
    async fn set(&self, app: &str, watts: [i64; 3], preset: &str) -> Value {
        self.call("apply_tdp", limits(app, watts, preset)).await
    }

    /// What the loop does every five seconds.
    async fn pass(&self) {
        self.tdp.passes.run(&self.op).await;
    }

    /// The same after this many seconds.
    async fn pass_after(&self, seconds: u64) {
        self.env.clock.advance(Duration::from_secs(seconds));
        self.pass().await;
    }

    fn charger(&self, on: bool) {
        let value = if on { "1" } else { "0" };
        self.root.write("sys/class/power_supply/ACAD/online", value);
    }

    /// Steam runs this game, "" for none.
    fn play(&self, app: &str) {
        let _ = std::fs::remove_dir_all(self.root.0.join("proc/77"));
        if !app.is_empty() {
            let line = format!("reaper\0SteamLaunch\0AppId={app}\0");
            self.root.write("proc/77/cmdline", &line);
        }
    }

    /// Nothing can be saved any more, or again: a folder is in the file's place.
    fn disk_full(&self, full: bool) {
        let file = self.root.0.join("settings/tdp_settings.json");
        let away = self.root.0.join("away");
        if full {
            std::fs::rename(&file, away).unwrap();
            std::fs::create_dir(file).unwrap();
        } else {
            std::fs::remove_dir(&file).unwrap();
            std::fs::rename(away, file).unwrap();
        }
    }

    fn firmware(&self) -> [i64; 3] {
        self.machine.attributes().map(|watts| watts as i64)
    }

    fn mode(&self) -> String {
        self.machine.get(&format!("{PROFILE}/profile"))
    }

    /// CPU Boost and EPP of the second policy, the one written last.
    fn cpu(&self) -> (String, String) {
        let read = |leaf| self.machine.get(&format!("{POLICY}1/{leaf}"));
        (read("boost"), read("energy_performance_preference"))
    }

    fn file(&self) -> Value {
        serde_json::from_str(&self.root.read("settings/tdp_settings.json")).unwrap()
    }

    fn event(&self, name: &str) -> Value {
        let found = self.env.diag.find(name);
        found.unwrap_or_else(|| panic!("no {name}"))
    }

    fn events(&self, name: &str) -> Vec<Value> {
        let records = self.env.diag.records().into_iter();
        records.filter(|record| record["event"] == name).collect()
    }

    fn sent(&self, event: &str) -> Vec<Value> {
        let sent = self.sent.lock().unwrap();
        let found = sent.iter().filter(|(name, _)| name == event);
        found.map(|(_, payload)| payload.clone()).collect()
    }
}

/// The arguments of apply_tdp as rpcs.rs completes them.
fn limits(app: &str, [spl, sppt, fppt]: [i64; 3], preset: &str) -> Value {
    let [spl, sppt, fppt] = [spl, sppt, fppt].map(|watts| watts * 1000);
    json!([spl, sppt, fppt, app, preset, null, false])
}

/// Saved limits.
fn values([spl, sppt, fppt]: [i64; 3], preset: &str) -> Value {
    let [spl, sppt, fppt] = [spl, sppt, fppt].map(|watts| watts * 1000);
    let key =
        json!({"spl": spl, "sppt": sppt, "fppt": fppt, "active_preset": preset, "preset": preset});
    key
}

// ---- limits through the firmware ----

#[test]
fn limits_are_latched_by_a_change_of_mode_through_the_lowest_one() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        let ppt = |[spl, sppt, fppt]: [i64; 3]| {
            [
                format!("ppt_pl1_spl={spl}"),
                format!("ppt_pl2_sppt={sppt}"),
                format!("ppt_pl3_fppt={fppt}"),
            ]
        };
        let wrote = bench.wrote();
        assert_eq!(wrote[..2], ["profile=low-power", "profile=custom"]);
        assert_eq!(wrote[2..], ppt([16, 25, 30]));
        let context = &bench.event("limits_applied")["context"];
        assert_eq!(context["reason"], "startup", "{context}");
        assert_eq!(
            (&context["spl"], &context["sppt"], &context["fppt"]),
            (&json!(16), &json!(25), &json!(30))
        );
        let records = bench.env.diag.records();
        let told = records.iter().find(|record| record["level"] != "info");
        assert_eq!(told, None, "a good start warns of nothing");

        // in "custom" already: no dip through another mode while a write holds
        bench.set("", [20, 32, 35], "performance").await;
        assert_eq!(bench.wrote(), ppt([20, 32, 35]));

        bench.state().needs_profile_change = true;
        bench.set("", [8, 15, 20], "silent").await;
        assert_eq!(bench.firmware(), [8, 15, 20]);
        assert_eq!(bench.wrote()[3..5], ["profile=low-power", "profile=custom"]);

        // a kernel with other names: the first that is not ours
        bench
            .root
            .write(&format!("{PROFILE}/choices"), "quiet loud custom");
        bench.set("", [20, 32, 35], "performance").await;
        assert_eq!(bench.wrote()[3], "profile=quiet");
        assert_eq!(bench.firmware(), [20, 32, 35]);
    });
}

/// Another driver may offer a platform profile too, one that cannot be tuned.
#[test]
fn only_the_platform_profile_that_offers_custom_is_written() {
    run(async {
        let bench = Bench::new("83N0");
        let ours = PROFILE.replace("profile-0", "profile-1");
        let folder = |path: &str| bench.root.0.join(path);
        std::fs::rename(folder(PROFILE), folder(&ours)).unwrap();
        bench.root.write(
            &format!("{PROFILE}/choices"),
            "low-power balanced performance",
        );
        bench.root.write(&format!("{PROFILE}/profile"), "balanced");
        let bench = bench.started().await;
        assert_eq!(bench.machine.get(&format!("{ours}/profile")), "custom");
        assert_eq!(bench.mode(), "balanced");
        assert_eq!(bench.firmware(), [16, 25, 30]);
    });
}

/// "Restored" is told only of what was: see the next tests for a change that had been written.
#[test]
fn a_change_that_failed_before_any_write_gives_only_the_reason() {
    run(async {
        let profiles = json!({"7": values([8, 15, 20], "silent")});
        let bench = Bench::new("83N0").saved_as(json!({"game_profiles": profiles}));
        let bench = bench.started().await;
        bench.disk_full(true);
        bench.wrote();
        // the game does not run, so nothing is applied
        let args = json!(["7", false]);
        let text = bench.refusal("set_game_profile_active", args).await;
        bench.disk_full(false);
        assert_eq!(bench.wrote(), [""; 0]);
        let why = "TDP operation failed: tdp_settings.json is not a regular file";
        assert_eq!(text, why);
    });
    run(async {
        let bench = Bench::new("83N0").with_helper();
        std::fs::remove_dir_all(bench.root.0.join("sys/class/firmware-attributes")).unwrap();
        let bench = bench.started().await;
        for file in bench.helper_files() {
            std::fs::remove_file(bench.helper_folder().join(file)).unwrap();
        }
        bench.wrote();
        let args = limits("", [20, 32, 35], "performance");
        let text = bench.refusal("apply_tdp", args).await;
        assert_eq!(text, "verified ryzenadj is unavailable");
        assert_eq!(bench.wrote(), [""; 0]);
    });
    // a CPU setting that is in place already is not written either
    run(async {
        let mut saved = values([16, 25, 30], "balanced");
        saved["epp"] = json!("power");
        let saved = json!({"settings": saved, "inactive_game_profiles": {"7": saved}});
        let bench = Bench::new("83N0").saved_as(saved);
        std::fs::remove_dir_all(bench.root.0.join("sys/class/firmware-attributes")).unwrap();
        let bench = bench.started().await;
        bench.play("7");
        bench.pass_after(5).await;
        assert_eq!(bench.cpu().1, "power");
        bench.disk_full(true);
        bench.wrote();
        let args = json!(["7", true]);
        let text = bench.refusal("set_game_profile_active", args).await;
        bench.disk_full(false);
        let why = "TDP operation failed: tdp_settings.json is not a regular file";
        assert_eq!((text.as_str(), bench.wrote().len()), (why, 0));
    });
    run(async {
        let mut saved = values([35, 50, 50], "custom");
        saved["extras_unlocked"] = json!(true);
        saved["epp"] = json!("power");
        let bench = Bench::new("83N0").with_helper();
        let bench = bench.saved_as(json!({"settings": saved})).started().await;
        for file in bench.helper_files() {
            std::fs::remove_file(bench.helper_folder().join(file)).unwrap();
        }
        bench.wrote();
        let args = limits("", [35, 49, 50], "custom");
        let text = bench.refusal("apply_tdp", args).await;
        let why = "verified ryzenadj is unavailable";
        assert_eq!((text.as_str(), bench.wrote().len()), (why, 0));
    });
    // a program that could not be started set nothing
    run(async {
        let bench = Bench::new("83N0").with_extras([35, 50, 50]).started().await;
        bench.wrote();
        bench.state().unstartable = true;
        let args = limits("", [35, 49, 50], "custom");
        let text = bench.refusal("apply_tdp", args).await;
        assert_eq!(bench.wrote(), [""; 0]);
        assert!(!text.contains(';'), "{text}");
        bench.state().unstartable = false;
        bench.unload().await;
    });
}

/// Where nothing sets limits, a change is undone when its CPU settings are back.
#[test]
fn a_failed_change_of_cpu_settings_alone_is_undone_without_limits() {
    for enabled in [true, false] {
        run(async {
            let mut settings = values([16, 25, 30], "balanced");
            settings["enabled"] = json!(enabled);
            settings["epp"] = json!("balance_power");
            let mut profile = values([8, 15, 20], "silent");
            profile["epp"] = json!("power");
            // off, TDP control does not use it either
            let list = match enabled {
                true => "inactive_game_profiles",
                false => "game_profiles",
            };
            let saved = json!({"settings": settings, list: {"7": profile}});
            let bench = Bench::new("83N0").saved_as(saved);
            for class in ["firmware-attributes", "platform-profile"] {
                std::fs::remove_dir_all(bench.root.0.join("sys/class").join(class)).unwrap();
            }
            let bench = bench.started().await;
            bench.play("7");
            bench.pass_after(5).await;
            let before = bench.cpu();
            bench.wrote();
            bench.disk_full(true);
            let text = match enabled {
                true => {
                    let args = json!(["7", true]);
                    bench.refusal("set_game_profile_active", args).await
                }
                // TDP control cannot be turned on here either
                false => bench.refusal("set_plugin_enabled", json!([true])).await,
            };
            bench.disk_full(false);
            assert!(!bench.wrote().is_empty(), "{enabled}: {text}");
            assert!(
                text.ends_with("; previous target restored"),
                "{enabled}: {text}"
            );
            assert_eq!(bench.cpu(), before);
            bench.unload().await;
        });
    }
}

#[test]
fn a_refused_change_is_told_and_the_limits_before_come_back() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench
            .call("set_epp", json!(["power", "", false, null, false]))
            .await;
        bench.state().ignored = vec!["ppt_pl2_sppt=32"];
        let performance = limits("", [20, 32, 35], "performance");
        assert_eq!(
            bench.refusal("apply_tdp", performance.clone()).await,
            "ppt_pl2_sppt=9 want 32; previous target restored"
        );
        assert_eq!(bench.firmware(), [16, 25, 30]);
        assert_eq!(bench.cpu().1, "power", "what the change of mode reset");
        assert_eq!(bench.file()["settings"]["active_spl"], 16_000);
        assert_eq!(bench.file()["settings"]["spl"], 16_000);

        bench.state().needs_profile_change = true;
        bench.state().refused = vec!["profile=custom"];
        assert_eq!(
            bench.refusal("apply_tdp", performance).await,
            "cannot select custom profile; hardware rollback failed; check limits"
        );
    });
}

/// Every change of the user that writes limits puts them back when the firmware refuses them, and when the disk is full.
#[test]
fn every_change_is_undone_after_a_refusal_and_after_a_failed_save() {
    let custom = values([17, 24, 40], "custom");
    let balanced = values([16, 25, 30], "balanced");
    let mut off = balanced.clone();
    off["enabled"] = json!(false);
    let mut extras = values([17, 40, 50], "custom");
    extras["extras_unlocked"] = json!(true);
    let none = json!({});
    let silent = json!({"7": values([8, 15, 20], "silent")});
    let performance = [20, 32, 35];
    let ac = json!(["7", 20_000, 32_000, 35_000, true, "", false]);
    for (rpc, args, game, settings, profiles) in [
        ("set_plugin_enabled", json!([true]), "", &off, &none),
        ("set_plugin_enabled", json!([false]), "", &balanced, &none),
        (
            "set_advanced_tdp_control",
            json!([false]),
            "",
            &custom,
            &none,
        ),
        (
            "set_separate_battery_presets",
            json!([true]),
            "",
            &balanced,
            &none,
        ),
        ("set_extras_unlocked", json!([false]), "", &extras, &none),
        (
            "apply_tdp",
            limits("", performance, ""),
            "",
            &balanced,
            &none,
        ),
        (
            "apply_tdp",
            limits("7", performance, ""),
            "7",
            &balanced,
            &none,
        ),
        ("set_game_ac_profile", ac, "7", &balanced, &none),
        ("delete_game_profile", json!(["7"]), "7", &balanced, &silent),
        (
            "set_game_profile_active",
            json!(["7", false]),
            "7",
            &balanced,
            &silent,
        ),
    ] {
        for disk in [false, true] {
            run(async {
                let what = format!("{rpc} {args} disk={disk}");
                let baseline = json!({
                    "platform_profile": "balanced",
                    "cpu_boost_enabled": true,
                    "epp": "balance_performance",
                });
                let bench = Bench::new("83N0").with_helper().saved_as(json!({
                    "settings": settings,
                    "game_profiles": profiles,
                    "baseline": baseline,
                }));
                bench.charger(rpc != "set_separate_battery_presets");
                bench.play(game);
                let bench = bench.started().await;
                let before = || (bench.mode(), bench.machine.smu(), bench.cpu());
                let (now, file) = (before(), bench.file());
                bench.wrote();
                if rpc == "set_extras_unlocked" {
                    bench.ceilings([30, 32, 41]); // else the firmware has the lowered limits already
                }
                // the first change of the mode fails: in place nothing holds
                bench.state().needs_profile_change = true;
                if disk {
                    bench.disk_full(true);
                } else {
                    bench.state().refused_once = Some(match &args[0] {
                        Value::Bool(false) if rpc == "set_plugin_enabled" => "profile=balanced",
                        _ => "profile=custom",
                    });
                }
                let text = bench.refusal(rpc, args.clone()).await;
                let wrote = bench.wrote();
                if disk {
                    bench.disk_full(false);
                }
                let told = text.ends_with("; previous target restored");
                assert!(told, "{what}: {text} {wrote:?}");
                assert_eq!(before().0, now.0, "{what}: {wrote:?}");
                if now.0 == "custom" {
                    assert_eq!(before().1, now.1, "{what}: {wrote:?}");
                }
                assert_eq!(before().2, now.2, "{what}");
                assert_eq!(bench.file(), file, "{what}");
            });
        }
    }
}

#[test]
fn temporary_firmware_ceiling_never_mutates_saved_limits_on_go_s() {
    run(async {
        let bench = Bench::new("83L3").started().await;
        bench.set("", [30, 35, 40], "performance").await;
        bench.ceilings([20, 25, 30]);
        bench.call("get_caps", json!([])).await;
        // another change reads and saves the settings while the ceiling is low
        bench.call("set_advanced_tdp_control", json!([false])).await;
        let saved = bench.file()["settings"].clone();
        for (key, mw) in [("spl", 30_000), ("sppt", 35_000), ("fppt", 40_000)] {
            assert_eq!(saved[key], mw);
        }
        // what is applied stays inside it
        bench.call("reapply", json!([])).await;
        assert_eq!(bench.firmware(), [20, 25, 30]);
        bench.ceilings([40, 43, 53]);
        bench.call("reapply", json!([])).await;
        assert_eq!(bench.firmware(), [30, 35, 40]);
    });
}

#[test]
fn a_go_s_keeps_53_w_and_never_runs_ryzenadj() {
    run(async {
        let bench = Bench::new("83N6").with_helper().started().await;
        bench.set("", [40, 43, 53], "max").await;
        assert_eq!(bench.firmware(), [40, 43, 53]);
        bench.unload().await;
        let Bench { root, .. } = bench;
        root.write(&format!("{WMI}/{}/current_value", PPT[2]), "30");
        let bench = Bench::over(root).started().await;
        assert_eq!(bench.firmware(), [40, 43, 53], "after a restart");
        let state = bench.call("get_settings", json!([])).await;
        assert_eq!(state["fppt"], 53_000);
        let running = json!({"spl": 40, "sppt": 43, "fppt": 53, "preset": "max", "battery": false, "game": false,
            "held": true});
        assert_eq!(state["running"], running);
        assert_eq!(
            bench.refusal("set_extras_unlocked", json!([true])).await,
            "Allow up to 50 W is not available on this console."
        );
        let caps = bench.call("get_caps", json!([])).await;
        assert_eq!(caps["max"], json!({"spl": 40, "sppt": 43, "fppt": 53}));
        assert_eq!(caps["helper_retry_available"], false);
        // the single dial of Custom reaches the model's own boosts
        bench.call("set_advanced_tdp_control", json!([false])).await;
        bench.set("", [40, 40, 40], "custom").await;
        assert_eq!(bench.firmware(), [40, 43, 53]);
        assert!(!bench.wrote().iter().any(|w| w.starts_with("ryzenadj")));
    });
}

#[test]
fn set_advanced_tdp_control_off_immediately_syncs_custom_limits() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        bench.set("", [18, 25, 30], "custom").await;
        bench.call("set_advanced_tdp_control", json!([false])).await;
        assert_eq!(bench.firmware(), [18, 28, 33]);
        assert_eq!(bench.file()["settings"]["sppt"], 25_000, "the choice stays");
        bench.call("set_advanced_tdp_control", json!([true])).await;
        assert_eq!(bench.firmware(), [18, 25, 30]);
        // a preset has boosts of its own: nothing to write
        bench.set("", [16, 25, 30], "balanced").await;
        bench.wrote();
        bench.call("set_advanced_tdp_control", json!([false])).await;
        assert_eq!(bench.wrote(), [""; 0]);
        // a slider alone keeps the preset's name, but its values are no preset's
        bench.set("", [18; 3], "").await;
        assert_eq!(bench.file()["settings"]["active_preset"], "balanced");
        assert_eq!(bench.firmware(), [18, 28, 33]);
        // the dial: 10 and 15 W above it, inside the firmware's range
        for (dial, want) in [(5, [5, 15, 20]), (27, [27, 37, 42]), (35, [35, 37, 45])] {
            bench.set("", [dial; 3], "custom").await;
            assert_eq!(bench.firmware(), want);
        }
        // Balanced's SPL with other boosts is Custom too
        bench.set("", [16; 3], "custom").await;
        assert_eq!(bench.firmware(), [16, 26, 31]);
        // so are Balanced's own values when Custom was picked
        bench.set("", [16, 25, 30], "custom").await;
        assert_eq!(bench.firmware(), [16, 26, 31]);
        let answer = bench.answer("set_advanced_tdp_control", json!([true]));
        assert_eq!(answer.await.unwrap(), json!({"ok": true}));
        bench.set("", [16, 25, 30], "custom").await;
        assert_eq!(bench.firmware(), [16, 25, 30]);
        let state = bench.call("get_settings", json!([])).await;
        assert_eq!(state["running"]["preset"], "custom");
        let text = bench.refusal("set_advanced_tdp_control", json!([1])).await;
        assert_eq!(text, "enabled must be a boolean");
    });
}

#[test]
fn the_panel_shows_each_console_its_own_range() {
    run(async {
        let bench = Bench::new("83N0").started().await;
        let caps = bench.call("get_caps", json!([])).await;
        let presets = json!({
            "silent": {"spl": 8, "sppt": 15, "fppt": 20},
            "balanced": {"spl": 16, "sppt": 25, "fppt": 30},
            "performance": {"spl": 20, "sppt": 32, "fppt": 35},
            "max": {"spl": 35, "sppt": 37, "fppt": 45},
        });
        // as text: the order is the buttons'
        assert_eq!(caps["presets"].to_string(), presets.to_string());
        assert_eq!(caps["std"], caps["max"]);
        assert_eq!(caps["helper_retry_available"], true);
        assert_eq!(caps["tdp_available"], true);
        // the firmware's own floor counts
        bench.range([7, 12, 8], [35, 37, 45]);
        bench.set("", [5; 3], "custom").await;
        assert_eq!(bench.firmware(), [7, 12, 12]);
        bench.range([5, 6, 20], [35, 37, 45]);
        bench.set("", [5; 3], "custom").await;
        assert_eq!(bench.firmware(), [5, 6, 20]);
        // the number of a sysfs instance is not fixed
        let attributes = bench.root.0.join("sys/class/firmware-attributes");
        let instance = |n| attributes.join(format!("lenovo-wmi-other-{n}"));
        std::fs::rename(instance(0), instance(3)).unwrap();
        let caps = bench.call("get_caps", json!([])).await;
        assert_eq!((&caps["wmi"], &caps["min"]), (&json!(true), &json!(5)));
    });
    // a ceiling no handheld has is not believed
    for (min, max, sane) in [
        (5, 100, true),
        (5, 5, true),
        (30, 30, true),
        (0, 30, true),
        (5, 101, false),
        (0, 4, false),
        (31, 30, false),
    ] {
        run(async {
            let bench = Bench::new("83N0");
            bench.range([min; 3], [max; 3]);
            bench.applies().await;
            let caps = bench.call("get_caps", json!([])).await;
            assert_eq!(caps["wmi"], sane, "{min}-{max}");
            if !sane {
                assert_eq!(caps["std"], json!({"spl": 35, "sppt": 37, "fppt": 45}));
            }
        });
    }
}

#[test]
fn a_machine_outside_the_family_is_never_written() {
    run(async {
        let bench = Bench::new("83Q2");
        for name in ["product_version", "product_family"] {
            let path = format!("sys/class/dmi/id/{name}");
            bench.root.write(&path, "Legion 5 15");
        }
        let bench = bench.started().await;
        let text = "TDP control is available only on Lenovo Legion Go consoles.";
        let ready = bench.call("is_ready", json!([])).await;
        assert_eq!(ready, json!({"ready": false, "error": text}));
        bench.event("unsupported_model");
        let caps = bench.call("get_caps", json!([])).await;
        assert_eq!(caps["tdp_error"], text);
        let performance = limits("", [20, 32, 35], "");
        assert_eq!(bench.refusal("apply_tdp", performance).await, "not ready");
        assert_eq!(bench.refusal("retry_extras", json!([])).await, text);
        let off = json!([false, "", false, null, false]);
        assert_eq!(bench.refusal("set_cpu_boost", off).await, text);
        bench.call("set_plugin_enabled", json!([false])).await;
        bench.uninstall().await.unwrap();
        assert_eq!(bench.wrote(), [""; 0]);
    });
}

#[test]
fn without_firmware_limits_only_a_go_2_has_another_way() {
    let without = |model| {
        let bench = Bench::new(model);
        std::fs::remove_dir_all(bench.root.0.join("sys/class/firmware-attributes")).unwrap();
        bench
    };
    let go1 = "This console's firmware does not expose TDP controls.";
    let go2 = "Firmware TDP controls are unavailable and verified RyzenAdj is unavailable";
    for (model, text, retry) in [("83E1", go1, false), ("83N0", go2, true)] {
        run(async {
            let bench = without(model).started().await;
            let caps = bench.call("get_caps", json!([])).await;
            assert_eq!(caps["tdp_error"], text);
            assert_eq!(caps["helper_retry_available"], retry);
            assert_eq!(bench.call("is_ready", json!([])).await["ready"], true);
            bench.event("startup_limits_unconfirmed");
        });
    }
    // Extras of a Go 1 only go beyond its firmware, never in its place
    run(async {
        let bench = without("83E1").with_helper().started().await;
        let performance = limits("", [20, 32, 35], "");
        let text = bench.refusal("apply_tdp", performance).await;
        assert!(text.starts_with(go1), "{text}");
        assert_eq!(bench.wrote(), [""; 0]);
    });
    run(async {
        let bench = without("83N0").with_helper().started().await;
        let mw = "--stapm-limit=16000 --slow-limit=25000 --fast-limit=30000";
        assert_eq!(bench.wrote(), [format!("ryzenadj {mw}")]);
    });
}

/// Without a way to set limits none were set, so nothing keeps the module from being turned off.
#[test]
fn a_go_2_whose_limits_were_never_set_gives_back_the_rest() {
    for helper in ["never fetched", "gone", "unknown"] {
        run(async {
            let mut settings = values([16, 25, 30], "balanced");
            settings["epp"] = json!("power");
            let bench = Bench::new("83N0").saved_as(json!({"settings": settings}));
            for class in ["firmware-attributes", "platform-profile"] {
                std::fs::remove_dir_all(bench.root.0.join("sys/class").join(class)).unwrap();
            }
            let folder = bench.helper_folder();
            match helper {
                "gone" => std::fs::create_dir(&folder).unwrap(), // it was there and may have set some
                #[cfg(unix)]
                "unknown" => std::os::unix::fs::symlink(&folder, &folder).unwrap(),
                #[cfg(not(unix))]
                "unknown" => return,
                _ => {}
            }
            let bench = bench.started().await;
            assert_eq!(bench.cpu().1, "power");
            let back = bench.uninstall().await;
            assert_eq!(
                back.is_ok(),
                helper == "never fetched",
                "{helper}: {back:?}"
            );
            assert_eq!(bench.cpu().1, "balance_performance", "{helper}");
        });
    }
}

#[test]
fn the_consoles_files_are_written_and_read_without_the_space_around() {
    let root = Scratch::new();
    root.write("sys/limit", "20\n");
    let path = root.0.join("sys/limit");
    assert_eq!(RealIo.read_text(&path).unwrap(), "20");
    RealIo.write_text(&path, "35").unwrap();
    assert_eq!(root.read("sys/limit"), "35");
}

// ---- pure ----

/// RyzenAdj's table has limits of other things between the ones that count.
#[test]
fn ryzenadjs_other_limits_are_not_taken_for_the_three() {
    let others = "| THM LIMIT CORE | 100.000 | tctl-temp |
| THM VALUE CORE | 61.000 | |
| TDC LIMIT VDD | 75.000 | vrm-current |
| TDC VALUE VDD | 12.000 | |
| PPT LIMIT APU | 70.000 | apu-slow-limit |
| PPT VALUE APU | 9.000 | |";
    assert!(parse_ryzenadj_output(others).is_empty());
    let slow = "| PPT LIMIT SLOW | 25 |\n| PPT VALUE SLOW | 8 |";
    let last = "| PPT LIMIT | 99 |\n| PPT VALUE | 98 |\n| STAPM LIMIT | 16";
    let found = parse_ryzenadj_output(&[slow, others, last].join("\n"));
    let wanted = json!({"sppt_limit": 25.0, "sppt_value": 8.0, "spl_limit": 16.0});
    assert_eq!(json!(found), wanted);
    // a table with one power limit only
    let found = parse_ryzenadj_output(&[others, last].join("\n"));
    assert_eq!((found["sppt_limit"], found["sppt_value"]), (99.0, 98.0));
}

#[test]
fn odd_saved_values_and_an_unknown_machine_type_read_as_in_2_5_0() {
    let (yes, missing) = (json!(true), (16_000, 25_000, 30_000));
    let read = saved_triplet([Some(&yes), None, None], missing, (7_000, 8_000, 9_000));
    assert_eq!(read, (5_000, 25_000, 30_000), "a true counts as 1");
    for wrong in ["07", "007", "00"] {
        assert_eq!(canonical_epp_syntax(Some(&json!(wrong))), None, "{wrong}");
    }
    let table = presets_table(Some(Console::Go1), None, None, false);
    assert_eq!(table[1], ("balanced", (15_000, 25_000, 30_000)));
    let table = presets_table(Some(Console::GoS), None, None, false);
    assert_eq!(table[2], ("performance", (30_000, 35_000, 40_000)));
}

#[test]
fn stale_rapl_sample_is_dropped_after_long_gap() {
    let mut tracker = RaplTracker::default();
    let at = Duration::from_secs;
    assert_eq!(tracker.sample(10_000_000, None, at(100)), None);
    assert_eq!(tracker.sample(40_000_000, None, at(102)), Some(15.0));
    // the panel was closed for ten minutes
    assert_eq!(tracker.sample(500_000_000, None, at(702)), None);
    assert_eq!(tracker.sample(520_000_000, None, at(704)), Some(10.0));
    // the counter wrapped
    let range = Some(530_000_000);
    assert_eq!(tracker.sample(10_000_000, range, at(706)), Some(10.0));
    assert_eq!(tracker.sample(5_000_000, None, at(708)), None);
    // ten seconds are not too long yet
    assert_eq!(tracker.sample(105_000_000, None, at(718)), Some(10.0));
    // the console slept
    tracker.reset();
    assert_eq!(tracker.sample(125_000_000, None, at(720)), None);
    assert_eq!(tracker.sample(145_000_000, None, at(722)), Some(10.0));
}

#[test]
fn ryzenadj_readings_have_a_wide_band_for_spl_only() {
    let near = |now, source| limits_match_target(now, (35.0, 50.0, 50.0), source);
    assert!(near((30.0, 50.0, 50.0), "ryzenadj"));
    assert!(!near((30.0, 50.0, 50.0), "wmi"));
    assert!(!near((35.0, 45.0, 50.0), "ryzenadj"));
    assert!(!near((35.0, 50.0, 45.0), "ryzenadj"));
}

#[test]
fn pure_helpers_match_2_5_0_vectors() {
    let mw = |value: &Value| -> Mw {
        let get = |n: usize| value[n].as_i64().unwrap();
        (get(0), get(1), get(2))
    };
    let all: Value = serde_json::from_str(include_str!("../testdata/vectors.json")).unwrap();
    let v = &all["tdp_pure"];
    for case in v["clamp"].as_array().unwrap() {
        let args = &case["args"];
        let mins = (HARD_MIN_MW, HARD_MIN_MW, HARD_MIN_MW);
        let got = clamp_triplet(mw(args), mins, mw(&args[3]));
        assert_eq!(got, mw(&case["out"]), "{args}");
    }
    for case in v["presets"].as_array().unwrap() {
        let model = case["model"].as_str().unwrap();
        let console = match model {
            "83E1" => Console::Go1,
            "83N6" | "83L3" => Console::GoS,
            _ => Console::Go2,
        };
        let range = |n: usize| (5, case["max"][n].as_i64().unwrap());
        let caps = WmiCaps {
            spl: range(0),
            sppt: range(1),
            fppt: range(2),
        };
        let battery = case["battery"] == json!(true);
        let table = presets_table(Some(console), Some(model), Some(caps), battery);
        assert_eq!(presets_json(&table), case["out"], "{case}");
    }
    let parsed = parse_ryzenadj_output(v["ryzenadj_text"].as_str().unwrap());
    assert_eq!(json!(parsed), v["ryzenadj"]);
    for case in v["epp"].as_array().unwrap() {
        let got = canonical_epp_syntax(Some(&case["raw"]));
        assert_eq!(got.as_deref(), case["out"].as_str(), "{}", case["raw"]);
    }
    let bad = "| STAPM LIMIT | nan | stapm-limit |\n| PPT LIMIT FAST | inf | fast-limit |\n";
    assert!(parse_ryzenadj_output(bad).is_empty());
}
