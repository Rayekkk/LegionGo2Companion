// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What the firmware page reads and runs: the pads, the console's power, fwupd, the network. Tests replace [`Hw`].

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use dk::net::{Cancel, NetError, Response};
use dk::process::Output;
use dk::{Error, Value};

use super::image::{Each, Part, refuse, version_number};
use crate::core::device::updater_busy;
use crate::core::root::read_text;
use crate::core::{Device, Env, Root};

/// fwupd's programs.
pub const FWUPDTOOL: &str = "/usr/bin/fwupdtool";
const FWUPDMGR: &str = "/usr/bin/fwupdmgr";
/// Where fwupd's container and log are while it runs: below root's own `/run`, where no one else can put a file or a
/// link, and gone after a restart.
const FOLDER: &str = "run/legiongo2companion-firmware";

/// The refusal on any other machine.
pub const OTHER_MODEL: &str =
    "Controller updates are available only on the Legion Go 2 (83N0 / 83N1).";

/// A future of the event loop.
pub type Local<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// One HTTPS request.
pub struct Get<'a> {
    pub url: &'a str,
    /// The only host it may go to; a redirect is an error.
    pub host: &'a str,
    pub limit: usize,
    /// For all of it.
    pub deadline: Duration,
    pub cancel: &'a Cancel,
}

/// A running fwupdtool. Dropping it leaves the program alone.
pub trait Tool {
    /// Its exit code, once it ended.
    fn ended(&mut self) -> Option<i32>;
    /// Ask it to stop (SIGTERM).
    fn terminate(&mut self);
    /// Stop it (SIGKILL).
    fn kill(&mut self);
}

/// What tests replace.
pub trait Hw: Send + Sync {
    /// Any answer of the server.
    fn get<'a>(&'a self, get: &'a Get<'a>) -> Local<'a, Result<Response, NetError>>;
    /// Run a program to its end.
    fn run<'a>(&'a self, argv: &'a [&'a str], limit: Duration) -> Local<'a, Result<Output, Error>>;
    /// Start a program that goes on when the plugin ends, with its output in `log`.
    fn start(&self, argv: &[&str], log: &Path) -> Result<Box<dyn Tool>, Error>;
    /// The versions the controllers report (blocking).
    fn versions(&self, root: &Root) -> Result<Each<String>, Error>;
    /// Both pads' batteries and connections from a fresh report (blocking).
    fn pads(&self, env: &Env) -> Value;
    /// Whether another updater may be writing the controllers (blocking).
    fn busy(&self, root: &Root) -> bool;
}

/// The console.
pub struct RealHw;

impl Hw for RealHw {
    fn get<'a>(&'a self, get: &'a Get<'a>) -> Local<'a, Result<Response, NetError>> {
        Box::pin(async move {
            let hosts = [get.host];
            let options = dk::net::Options {
                redirects: dk::net::Redirects::Never,
                headers: vec![("User-Agent".into(), "LegionGo2Companion".into())],
                deadline: get.deadline,
                cancel: Some(get.cancel.clone()),
                limit: get.limit,
                ..dk::net::Options::hosts(&hosts)
            };
            dk::net::request("GET", get.url, b"", &options).await
        })
    }

    fn run<'a>(&'a self, argv: &'a [&'a str], limit: Duration) -> Local<'a, Result<Output, Error>> {
        let options = dk::process::Options {
            env: Some(dk::process::system_env(&[])),
            ..Default::default()
        };
        Box::pin(dk::process::run(argv, limit, options))
    }

    fn start(&self, argv: &[&str], log: &Path) -> Result<Box<dyn Tool>, Error> {
        // not dk::process: that one ends the program together with its caller
        let log = std::fs::File::create(log)?;
        let mut command = std::process::Command::new(argv[0]);
        command
            .args(&argv[1..])
            .env_clear()
            .envs(dk::process::system_env(&[]))
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0); // a signal to the plugin's group is not for it
        Ok(Box::new(Running(command.spawn()?)))
    }

    fn versions(&self, root: &Root) -> Result<Each<String>, Error> {
        installed_versions(root)
    }

    fn pads(&self, env: &Env) -> Value {
        match Device::detect(&env.root).console {
            Some(console) => crate::controller::fresh_batteries(env, console),
            None => Value::Null,
        }
    }

    fn busy(&self, root: &Root) -> bool {
        updater_busy(root)
    }
}

struct Running(std::process::Child);

impl Tool for Running {
    fn ended(&mut self) -> Option<i32> {
        let status = self.0.try_wait().ok()??;
        #[cfg(unix)]
        if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
            return Some(-signal);
        }
        status.code()
    }

    fn terminate(&mut self) {
        #[cfg(unix)]
        {
            use nix::sys::signal::{Signal, kill};
            let _ = kill(
                nix::unistd::Pid::from_raw(self.0.id() as i32),
                Signal::SIGTERM,
            );
        }
        #[cfg(not(unix))]
        self.kill();
    }

    fn kill(&mut self) {
        let _ = self.0.kill();
    }
}

/// This Legion Go 2's name in Lenovo's service, or `None` on any other machine: the model gate.
pub fn model(root: &Root) -> Option<&'static str> {
    let device = Device::detect(root);
    match device.model.as_str() {
        _ if !device.firmware => None,
        "83N0" => Some("Legion Go 8ASP2"),
        "83N1" => Some("Legion Go 8AHP2"),
        _ => None,
    }
}

/// The folders in `folder`.
fn entries(folder: PathBuf) -> impl Iterator<Item = PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries.map(|entry| entry.path())
}

/// The versions hid-lenovo-go reports. Each read is a question to the controllers, and after 50 ms without an answer
/// the driver gives an older one: two equal reads are needed.
pub fn installed_versions(root: &Root) -> Result<Each<String>, Error> {
    if model(root).is_none() {
        return Err(refuse(OTHER_MODEL));
    }
    let is = |path: PathBuf, value: &str| read_text(&path, 64).is_ok_and(|text| text == value);
    let receivers: Vec<PathBuf> = entries(root.path("sys/bus/usb/devices"))
        .filter(|p| is(p.join("idVendor"), "17ef") && is(p.join("idProduct"), "61eb"))
        .collect();
    let named = |p: &Path| {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        name.starts_with("0003:17EF:61EB.")
    };
    let nodes: Vec<PathBuf> = entries(root.path("sys/bus/hid/devices"))
        .filter(|p| named(p) && p.join("firmware_version").is_file())
        .collect();
    let ([receiver], [node]) = (&receivers[..], &nodes[..]) else {
        return Err(refuse("The supported controllers are not connected."));
    };
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    let driver = real(&node.join("driver"));
    let driven = driver.is_some_and(|d| d.file_name().is_some_and(|n| n == "hid-lenovo-go"));
    let below = real(node)
        .zip(real(receiver))
        .is_some_and(|(node, receiver)| node.starts_with(receiver));
    if !driven || !below {
        return Err(refuse(
            "The controllers are not managed by the hid-lenovo-go driver.",
        ));
    }
    let first = read_versions(node)?;
    match read_versions(node)? == first {
        true => Ok(first),
        false => Err(refuse(
            "Controller versions changed while reading. Check again.",
        )),
    }
}

fn read_versions(node: &Path) -> Result<Each<String>, Error> {
    let mut versions = Each::default();
    for part in Part::ALL {
        let folder = match part {
            Part::Left => node.join("left_handle"),
            Part::Right => node.join("right_handle"),
            Part::Receiver => node.to_owned(),
        };
        let text = |name: &str| read_text(&folder.join(name), 64).unwrap_or_default();
        if text("hardware_generation") != "2" {
            return Err(refuse("This controller generation is not supported."));
        }
        let version = text("firmware_version").to_ascii_uppercase();
        version_number(&version)?;
        versions[part as usize] = version;
    }
    Ok(versions)
}

/// Refused unless a charger is connected or the console's battery has 30 %.
pub fn console_power(root: &Root) -> Result<(), Error> {
    let folder = root.path("sys/class/power_supply");
    let supplies: Vec<PathBuf> = std::fs::read_dir(folder)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<_, _>>()?;
    if supplies.len() > 32 {
        return Err(refuse("Power supply inventory exceeds its bound."));
    }
    let (mut charger, mut batteries) = (false, vec![]);
    for supply in supplies {
        let text = |name: &str| read_text(&supply.join(name), 64);
        let kind = text("type")?;
        let scope = match supply.join("scope").exists() {
            true => Some(text("scope")?),
            false => None,
        };
        if scope.as_deref() == Some("Device") {
            continue; // a controller's
        }
        let mains = ["Mains", "USB", "USB_C", "USB_PD"].contains(&kind.as_str());
        if mains && supply.join("online").exists() {
            charger |= text("online")? == "1";
        }
        let name = supply.file_name().unwrap_or_default().to_string_lossy();
        // the Legion Go 2's BAT0 has no scope
        let bat = name
            .strip_prefix("BAT")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if kind == "Battery" && (scope.as_deref() == Some("System") || (scope.is_none() && bat)) {
            let level = text("capacity")?.parse::<i64>();
            batteries.push(level.map_err(|e| Error::new("ValueError", e.to_string()))?);
        }
    }
    if batteries.len() > 1 {
        return Err(refuse("Console battery could not be identified."));
    }
    match charger || batteries.iter().any(|level| (30..=100).contains(level)) {
        true => Ok(()),
        false => Err(refuse(
            "Connect power or charge the console to at least 30%.",
        )),
    }
}

/// Every step needs both pads attached: the receiver is another USB device while one is detached.
pub fn pads_attached(levels: &Value) -> Result<(), Error> {
    let attached = |side: &str| levels[format!("connection_{side}")] == "attached";
    match attached("left") && attached("right") {
        true => Ok(()),
        false => Err(refuse(
            "Attach both controllers to check or install firmware updates.",
        )),
    }
}

/// fwupd writes a pad over the receiver: one that is detached or low could drop out in the middle. `written`: an earlier
/// component of this install has its new firmware already.
pub fn pad_power(levels: &Value, parts: &[Part], written: bool) -> Result<(), Error> {
    let after = match written {
        true => "Components already updated keep their new firmware; check again to finish.",
        false => "Nothing was installed.",
    };
    pads_attached(levels).map_err(|e| refuse(format!("{} {after}", e.message())))?;
    for part in parts.iter().filter(|p| **p != Part::Receiver) {
        if levels[part.id()].as_i64().is_none_or(|level| level < 30) {
            return Err(refuse(format!(
                "{}: attach it to the console and charge it to at least 30%. {after}",
                part.label()
            )));
        }
    }
    Ok(())
}

/// A controller as fwupd knows it.
pub struct Listed {
    /// fwupd's device id.
    pub id: String,
    /// The version it read.
    pub version: String,
}

/// The controllers in the answer of `fwupdmgr get-devices --json`: each exactly once, of the legion-hid plugin and
/// updatable.
pub fn listed(answer: &[u8]) -> Result<Each<Listed>, Error> {
    let answer: Value = serde_json::from_slice(answer).unwrap_or_default();
    let devices = answer.get("Devices").and_then(Value::as_array);
    let devices = devices.ok_or_else(|| refuse("fwupd did not list the controllers."))?;
    let find = |part: Part| {
        let instance = match part {
            Part::Left => r"HIDRAW\VEN_17EF&DEV_61EB&CHILD_LEFT",
            Part::Right => r"HIDRAW\VEN_17EF&DEV_61EB&CHILD_RIGHT",
            Part::Receiver => r"HIDRAW\VEN_17EF&DEV_61EB",
        };
        let has = |device: &Value, list: &str, entry: &str| {
            let list = device.get(list).and_then(Value::as_array);
            list.is_some_and(|list| list.iter().any(|e| e == entry))
        };
        let mut found = devices
            .iter()
            .filter(|d| d["Plugin"] == "legion_hid" && has(d, "InstanceIds", instance));
        let device = found.next().filter(|d| has(d, "Flags", "updatable"))?;
        let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        let id = device["DeviceId"].as_str();
        let id = id.filter(|id| id.len() == 40 && id.bytes().all(hex))?;
        let version = device["Version"].as_str()?.to_uppercase();
        found.next().is_none().then(|| Listed {
            id: id.to_owned(),
            version,
        })
    };
    let [left, right, receiver] = Part::ALL.map(find);
    match (left, right, receiver) {
        (Some(left), Some(right), Some(receiver)) => Ok([left, right, receiver]),
        _ => Err(refuse("fwupd does not list the controllers as updatable.")),
    }
}

/// Ask the fwupd service for them; it only reads.
pub async fn fwupd_devices(hw: &dyn Hw) -> Result<Each<Listed>, Error> {
    let argv = [FWUPDMGR, "get-devices", "--json"];
    match hw.run(&argv, Duration::from_secs(60)).await {
        Ok(output) if output.returncode == 0 => listed(&output.stdout),
        _ => Err(refuse("fwupd did not list the controllers.")),
    }
}

/// The private folder of one install: fwupd's container and log.
pub struct Folder {
    pub container: PathBuf,
    pub log: PathBuf,
}

impl Folder {
    /// A new one (blocking) with the container in it. What an interrupted run left there goes away first.
    pub fn create(root: &Root, container: &[u8]) -> Result<Self, Error> {
        use std::io::Write;
        Self::remove(root)?;
        let folder = root.path(FOLDER);
        #[cfg(unix)]
        nix::unistd::mkdir(&folder, nix::sys::stat::Mode::S_IRWXU).map_err(std::io::Error::from)?;
        #[cfg(not(unix))]
        std::fs::create_dir(&folder)?;
        let path = folder.join("legion-go2-controllers.bin");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&path)?.write_all(container)?;
        Ok(Self {
            container: path,
            log: folder.join("fwupdtool.log"),
        })
    }

    /// Remove it (blocking); a link in its place is removed, not followed.
    pub fn remove(root: &Root) -> Result<(), Error> {
        let folder = root.path(FOLDER);
        match std::fs::symlink_metadata(&folder) {
            Ok(info) if info.is_dir() => Ok(std::fs::remove_dir_all(&folder)?),
            Ok(_) => Ok(std::fs::remove_file(&folder)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}
