// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! A console's Wi-Fi: NetworkManager, iwd or wpa_supplicant, systemd's timers and the access points around, moved by
//! the test's clock. The programs answer as the real ones do; files are real ones in the test's folder.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dk::{Error, Map, Value, json};

use super::super::hw::{CmdResult, Memory, Net, Runner};
use super::super::parse::{
    BAND_POLICY_JOURNAL_FILE, IWD_MAIN_CONF, WIFI_GUARD_FILE, iwd_rank_snapshot_from_str,
};
use super::super::{Wifi, guard};
use crate::core::clock::Clock;
use crate::core::device::Console;
use crate::core::root::Root;
use crate::core::store::load_object;
use crate::core::testing::{Scratch, env, op};
use crate::core::work::{Kind, Op, Stop};
use crate::core::{Env, Name};

pub const HOME: &str = "11111111-1111-1111-1111-111111111111";
pub const OTHER: &str = "22222222-2222-2222-2222-222222222222";
pub const LOW: &str = "aa:bb:cc:00:00:02";
pub const FIVE: &str = "aa:bb:cc:00:00:05";
pub const SIX: &str = "aa:bb:cc:00:00:06";

pub struct Profile {
    pub uuid: String,
    /// As nmcli writes it.
    pub ssid: String,
    pub name: String,
    pub security: &'static str,
    pub autoconnect: bool,
    pub hidden: bool,
    pub band: String,
    pub bssid: String,
    /// NetworkManager refuses every `con up` of it on iwd, as with an SAE profile on a WPA2/WPA3 network.
    pub refused_by_nm: bool,
}

impl Profile {
    pub fn new(uuid: &str, name: &str) -> Self {
        Self {
            uuid: uuid.into(),
            ssid: name.into(),
            name: name.into(),
            security: "wpa-psk",
            autoconnect: true,
            hidden: false,
            band: String::new(),
            bssid: String::new(),
            refused_by_nm: false,
        }
    }
}

/// Which scans find an access point.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Seen {
    /// Also iwd's quick one at connecting.
    Always,
    /// Any scan of all channels.
    Broad,
    /// Only one of a few channels.
    Channels,
    /// Only one of its channel alone.
    Alone,
    Never,
}

#[derive(Clone)]
pub struct Ap {
    pub bssid: &'static str,
    pub name: String,
    pub frequency: u32,
    pub signal: i32,
    pub seen: Seen,
}

/// Something that happens to the console.
pub type Act = Box<dyn FnOnce(&mut World) + Send>;

pub struct World {
    root: Root,
    clock: Clock,
    pub backend: &'static str,
    pub iwd_running: bool,
    pub nm_version: &'static str,
    pub driver: &'static str,
    pub profiles: Vec<Profile>,
    pub aps: Vec<Ap>,
    /// The profile in use, its access point and the number of its activation.
    pub link: Option<(String, Ap, u32)>,
    activations: u32,
    card_back: Duration,
    /// How long the card is gone after an iwd restart, and when iwd then connects by itself (never: `None`).
    pub vanishes: Duration,
    pub autoconnects: Option<Duration>,
    joins_at: Option<Duration>,
    /// The 2.4 GHz modifier iwd runs with: the file is read only at its start.
    pub running_modifier: String,
    iwd_scanned: bool,
    /// How many more times iwd says that it is scanning.
    pub scanning: usize,
    /// How long an activation takes.
    pub joining: Duration,
    /// Commands with this text fail, with this reason.
    pub fails: Vec<(&'static str, &'static str)>,
    /// Commands with this text work and print this.
    pub says: Vec<(&'static str, String)>,
    /// Done once, right before the first command with this text.
    pub before: Vec<(&'static str, Act)>,
    pub log: Vec<(Duration, String)>,
    /// What systemd will run, and when.
    pub timers: Vec<(String, Duration, Vec<String>)>,
}

fn done(stdout: impl Into<String>) -> CmdResult {
    CmdResult {
        success: true,
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

impl World {
    fn profile(&mut self, uuid: &str) -> Option<&mut Profile> {
        self.profiles.iter_mut().find(|p| p.uuid == uuid)
    }

    pub fn home(&mut self) -> &mut Profile {
        self.profile(HOME).unwrap()
    }

    pub fn ap(&mut self, bssid: &str) -> &mut Ap {
        self.aps.iter_mut().find(|ap| ap.bssid == bssid).unwrap()
    }

    /// Connect a profile to an access point, as a user or the system would.
    pub fn connect(&mut self, uuid: &str, bssid: &str) {
        self.activations += 1;
        let ap = self.ap(bssid).clone();
        self.link = Some((uuid.into(), ap, self.activations));
        self.joins_at = None;
    }

    /// The card goes to another access point within the same activation.
    pub fn roam(&mut self, bssid: &str) {
        let ap = self.ap(bssid).clone();
        self.link.as_mut().unwrap().1 = ap;
    }

    pub fn on(&self) -> Option<(&str, u32)> {
        let (uuid, ap, _) = self.link.as_ref()?;
        Some((uuid, ap.frequency))
    }

    /// The access point this profile would get now.
    fn choice(&self, uuid: &str) -> Option<Ap> {
        let profile = self.profiles.iter().find(|p| p.uuid == uuid)?;
        let iwd = self.backend == "iwd";
        let rank = |ap: &Ap| match (ap.frequency, iwd) {
            (0..4900, true) if !self.running_modifier.is_empty() => -1000,
            (0..4900, _) => ap.signal,
            _ => ap.signal + 5,
        };
        let usable = |ap: &&Ap| {
            let seen = match iwd && !self.iwd_scanned {
                true => ap.seen == Seen::Always,
                false => ap.seen <= Seen::Broad,
            };
            let low = ap.frequency < 4900;
            ap.name == profile.name
                && (seen || profile.bssid == ap.bssid || profile.band == "6GHz")
                && ap.seen != Seen::Never
                && (iwd || profile.bssid.is_empty() || profile.bssid == ap.bssid)
                && (iwd || profile.band != "6GHz" || ap.frequency >= 5925)
                && !(iwd && low && self.running_modifier == "0.0")
        };
        self.aps
            .iter()
            .filter(usable)
            .max_by_key(|ap| rank(ap))
            .cloned()
    }

    fn join(&mut self, uuid: &str, limit: Duration) -> CmdResult {
        let Some(ap) = self.choice(uuid).filter(|_| self.joining < limit) else {
            self.clock.advance(limit);
            self.link = None;
            return CmdResult::fail("Error: Timeout expired");
        };
        self.clock.advance(self.joining);
        self.connect(uuid, ap.bssid);
        done("")
    }

    /// What happened by itself until now.
    fn catch_up(&mut self) {
        if self.joins_at.is_some_and(|at| self.clock.now() >= at) && self.iwd_running {
            self.joins_at = None;
            let wanted = self.profiles.iter().find(|p| p.autoconnect);
            let wanted = wanted.map(|p| p.uuid.clone());
            if let Some(uuid) = wanted
                && let Some(ap) = self.choice(&uuid)
            {
                self.connect(&uuid, ap.bssid);
            }
        }
    }

    fn file_modifier(&self) -> String {
        let text = std::fs::read_to_string(self.root.path(IWD_MAIN_CONF)).unwrap_or_default();
        iwd_rank_snapshot_from_str(&text, true, false).modifier_value
    }

    fn card(&self) -> bool {
        self.clock.now() >= self.card_back
    }

    /// A new start of iwd: the connection and the card go, and the file is read.
    pub fn restart_iwd(&mut self) {
        let now = self.clock.now();
        self.running_modifier = self.file_modifier();
        self.link = None;
        self.iwd_scanned = false;
        self.card_back = now + self.vanishes;
        self.joins_at = self.autoconnects.map(|after| now + after);
    }

    fn systemctl(&mut self, args: &[&str]) -> CmdResult {
        match args {
            ["is-active", name] => {
                let runs = match *name {
                    "iwd" => self.backend == "iwd" && self.iwd_running,
                    name => name == self.backend,
                };
                match runs {
                    true => done("active"),
                    false => CmdResult::fail("inactive"),
                }
            }
            ["try-restart", "iwd"] => {
                self.restart_iwd();
                done("")
            }
            ["stop", unit] => {
                self.timers
                    .retain(|(name, ..)| format!("{name}.timer") != *unit);
                done("")
            }
            ["reset-failed", _] => done(""),
            _ => panic!("systemctl {args:?}"),
        }
    }

    /// systemd starts only what is there: the guard's copy has to be this program.
    fn systemd_run(&mut self, args: &[&str]) -> CmdResult {
        let at = args.iter().position(|arg| !arg.starts_with("--")).unwrap();
        let (options, program) = args.split_at(at);
        let copy = std::fs::read(self.root.path(WIFI_GUARD_FILE)).unwrap_or_default();
        assert_eq!(
            program[..3],
            ["/usr/bin/env", WIFI_GUARD_FILE, "wifi-guard"]
        );
        assert_eq!(copy, PROGRAM, "the guard's copy");
        let option = |name: &str| options.iter().find_map(|o| o.strip_prefix(name));
        if options.contains(&"--wait") {
            assert_eq!(program[3..], ["--probe"]);
            return done("");
        }
        assert!(options.contains(&"--timer-property=AccuracySec=1s"));
        let seconds = option("--on-active=").unwrap().strip_suffix('s').unwrap();
        let at = self.clock.now() + Duration::from_secs(seconds.parse().unwrap());
        let command = program[3..].iter().map(|arg| (*arg).to_owned()).collect();
        let unit = option("--unit=").unwrap().to_owned();
        self.timers.push((unit, at, command));
        done("")
    }

    fn field(profile: &Profile, field: &str) -> String {
        let yes = |value| if value { "yes" } else { "no" }.to_owned();
        match field {
            "connection.uuid" => profile.uuid.clone(),
            "connection.type" => "802-11-wireless".into(),
            "connection.autoconnect" => yes(profile.autoconnect),
            "802-11-wireless.ssid" => profile.ssid.clone(),
            "802-11-wireless.hidden" => yes(profile.hidden),
            "802-11-wireless-security.key-mgmt" => profile.security.into(),
            "802-11-wireless.band" => profile.band.clone(),
            "802-11-wireless.channel" => "0".into(),
            "802-11-wireless.bssid" => profile.bssid.to_uppercase().replace(':', "\\:"),
            field => panic!("field {field}"),
        }
    }

    fn nmcli(&mut self, args: &[&str], timeout: Duration) -> CmdResult {
        const GONE: &str = "Error: no such connection profile.";
        match args {
            ["--version"] => done(format!("nmcli tool, version {}\n", self.nm_version)),
            ["-t", "-f", "DEVICE,TYPE", "dev", "status"] => done(match self.card() {
                true => "wlan0:wifi\nlo:loopback\n",
                false => "lo:loopback\n",
            }),
            ["-g", fields, "device", "show", "wlan0"] if self.card() => {
                let joining = self.joins_at.is_some_and(|at| at <= self.clock.now());
                let state = match &self.link {
                    Some(_) => "100 (connected)",
                    None if joining => "50 (connecting)",
                    None => "30 (disconnected)",
                };
                let (uuid, path) = match &self.link {
                    Some((uuid, _, number)) => (
                        uuid.clone(),
                        format!("/org/freedesktop/NetworkManager/ActiveConnection/{number}"),
                    ),
                    None => Default::default(),
                };
                let value = |field| match field {
                    "GENERAL.STATE" => state,
                    "GENERAL.CON-UUID" => &uuid,
                    "GENERAL.CON-PATH" => &path,
                    field => panic!("field {field}"),
                };
                done(
                    fields
                        .split(',')
                        .map(value)
                        .fold(String::new(), |all, v| all + v + "\n"),
                )
            }
            ["-g", _, "device", "show", _] => CmdResult::fail("Error: Device 'wlan0' not found."),
            ["-t", "-f", "UUID", "con", "show"] => done(
                self.profiles
                    .iter()
                    .map(|p| p.uuid.clone() + "\n")
                    .collect::<String>(),
            ),
            ["-t", "-f", "UUID,TYPE", "con", "show"] => {
                let wifi = self.profiles.iter();
                let wifi = wifi.map(|p| format!("{}:802-11-wireless\n", p.uuid));
                done(wifi.collect::<String>() + "99999999-1111-1111-1111-111111111111:loopback\n")
            }
            ["-g", fields, "con", "show", "uuid", uuid] => match self.profile(uuid) {
                Some(profile) => {
                    let values = fields.split(',').map(|field| Self::field(profile, field));
                    done(values.fold(String::new(), |all, v| all + &v + "\n"))
                }
                None => CmdResult::fail(GONE),
            },
            ["-t", "-f", fields, "con", "show", uuids @ ..] => {
                let mut all = vec![];
                for pair in uuids.chunks(2) {
                    let Some(profile) = self.profile(pair[1]) else {
                        return CmdResult::fail(GONE);
                    };
                    let lines = fields.split(',');
                    let lines = lines.map(|f| format!("{f}:{}\n", Self::field(profile, f)));
                    all.push(lines.collect::<String>());
                }
                done(all.join("\n"))
            }
            ["con", "mod", "uuid", uuid, key, value] => match self.profile(uuid) {
                Some(profile) => {
                    match *key {
                        "802-11-wireless.band" => profile.band = (*value).into(),
                        "802-11-wireless.bssid" => profile.bssid = (*value).into(),
                        key => panic!("{key}"),
                    }
                    done("")
                }
                None => CmdResult::fail(GONE),
            },
            ["con", "down", "uuid", uuid] => match self.on() {
                Some((now, _)) if now == *uuid => {
                    self.link = None; // and NetworkManager does not connect it again by itself
                    done("")
                }
                _ => CmdResult::fail("Error: not an active connection"),
            },
            ["con", "up", "uuid", uuid, "ifname", "wlan0"] => {
                let iwd = self.backend == "iwd";
                match self.profile(uuid) {
                    None => CmdResult::fail(GONE),
                    Some(profile) if profile.refused_by_nm && iwd => {
                        self.clock.advance(Duration::from_secs(1));
                        CmdResult::fail("Error: Connection activation failed: Unknown error")
                    }
                    Some(_) => self.join(uuid, timeout),
                }
            }
            [
                "-t",
                "--escape",
                "yes",
                "-f",
                "BSSID,SSID,FREQ,SIGNAL",
                "dev",
                "wifi",
                "list",
                ..,
            ] => {
                // NetworkManager on iwd knows only the one in use
                let used = self.link.iter().map(|(_, ap, _)| ap);
                let row = |ap: &Ap| {
                    let bssid = ap.bssid.to_uppercase().replace(':', "\\:");
                    format!("{bssid}:{}:{} MHz:70\n", ap.name, ap.frequency)
                };
                done(used.map(row).collect::<String>())
            }
            _ => panic!("nmcli {args:?}"),
        }
    }

    fn iw(&mut self, args: &[&str]) -> CmdResult {
        // as iw writes a name that is not ASCII
        let name = |ap: &Ap| -> String {
            let byte = |b: u8| match b {
                b' '..=b'~' if b != b'\\' => (b as char).to_string(),
                _ => format!("\\x{b:02x}"),
            };
            ap.name.bytes().map(byte).collect()
        };
        match args {
            ["list"] => done(
                "\t\t* 2412 MHz [1] (20.0 dBm)\n\t\t* 5180.0 MHz [36] (20.0 dBm)\n\
                 \t\t* 5260 MHz [52] (20.0 dBm) (radar detection)\n\t\t* 5280 MHz [56] (radar detection)\n\
                 \t\t* 5320 MHz [64] (disabled)\n\t\t* 5955 MHz [1] (12.0 dBm)\n",
            ),
            ["dev", "wlan0", "link"] => done(match &self.link {
                Some((_, ap, _)) => format!(
                    "Connected to {} (on wlan0)\n\tSSID: {}\n\tfreq: {}.0\n\tsignal: -50 dBm\n",
                    ap.bssid,
                    name(ap),
                    ap.frequency
                ),
                None => "Not connected.\n".into(),
            }),
            ["dev", "wlan0", "info"] => {
                done("\tchannel 36 (5180 MHz), width: 80 MHz, center1: 5210 MHz\n")
            }
            ["dev", "wlan0", "scan", scope @ .., "ssid", _] => {
                self.clock.advance(Duration::from_secs(3));
                let channels: Vec<u32> = scope.iter().skip(1).map(|f| f.parse().unwrap()).collect();
                let found = |ap: &&Ap| match channels.len() {
                    0 => ap.seen <= Seen::Broad,
                    1 => ap.seen < Seen::Never && channels.contains(&ap.frequency),
                    _ => ap.seen <= Seen::Channels && channels.contains(&ap.frequency),
                };
                let found = self.aps.iter().filter(found);
                let found = found.map(|ap| {
                    format!(
                        "BSS {}(on wlan0)\n\tfreq: {}\n\tsignal: {}.00 dBm\n\tSSID: {}\n",
                        ap.bssid,
                        ap.frequency,
                        ap.signal,
                        name(ap)
                    )
                });
                done(found.collect::<String>())
            }
            _ => panic!("iw {args:?}"),
        }
    }

    fn busctl(&mut self, args: &[&str], timeout: Duration) -> CmdResult {
        const STATION: &str = "/net/connman/iwd/0/3";
        if self.backend != "iwd" || !self.iwd_running {
            return CmdResult::fail("Call failed: The name is not activatable");
        }
        let network = |index: usize| format!("{STATION}/{index}_psk");
        match args {
            ["--json=short", "call", .., "GetManagedObjects"] => {
                let data = |value: Value| json!({"type": "v", "data": value});
                let mut objects = Map::new();
                let mut networks = Map::new();
                for (index, profile) in self.profiles.iter().enumerate() {
                    let known = format!("/net/connman/iwd/known_{index}");
                    objects.insert(
                        known.clone(),
                        json!({"net.connman.iwd.KnownNetwork": {"Name": data(json!(profile.name)),
                            "Type": data(json!("psk")), "AutoConnect": data(json!(profile.autoconnect))}}),
                    );
                    networks.insert(
                        network(index),
                        json!({"net.connman.iwd.Network": {"Name": data(json!(profile.name)),
                            "Device": data(json!(STATION)), "KnownNetwork": data(json!(known))}}),
                    );
                }
                if self.card() {
                    let used = self.on().and_then(|(uuid, _)| {
                        let index = self.profiles.iter().position(|p| p.uuid == uuid)?;
                        Some(network(index))
                    });
                    let station = match used {
                        Some(path) => json!({"ConnectedNetwork": data(json!(path))}),
                        None => json!({}),
                    };
                    objects.insert(
                        STATION.into(),
                        json!({"net.connman.iwd.Device": {"Name": data(json!("wlan0"))},
                            "net.connman.iwd.Station": station}),
                    );
                    objects.extend(networks);
                }
                done(json!({"type": "a{oa{sa{sv}}}", "data": [objects]}).to_string())
            }
            [limit, "call", _, path, "net.connman.iwd.Network", "Connect"] => {
                assert!(limit.starts_with("--timeout="));
                let index = (0..self.profiles.len())
                    .find(|i| network(*i) == *path)
                    .unwrap();
                let uuid = self.profiles[index].uuid.clone();
                self.join(&uuid, timeout)
            }
            ["call", _, STATION, _, "Scan"] => {
                self.iwd_scanned = true;
                done("")
            }
            ["get-property", _, STATION, _, "Scanning"] => {
                let on = self.scanning > 0;
                self.iwd_scanned |= on;
                self.scanning = self.scanning.saturating_sub(1);
                done(format!("b {on}\n"))
            }
            _ => panic!("busctl {args:?}"),
        }
    }
}

/// What the program's file holds.
pub const PROGRAM: &[u8] = b"the companion's backend";

#[derive(Clone)]
pub struct Fake(pub Arc<Mutex<World>>);

impl Fake {
    pub fn world(&self) -> MutexGuard<'_, World> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Runner for Fake {
    fn run(&self, cmd: &[&str], timeout: Duration, _cancelled: &dyn Fn() -> bool) -> CmdResult {
        let mut world = self.world();
        let line = cmd.join(" ");
        world.catch_up();
        if let Some(at) = world
            .before
            .iter()
            .position(|(text, _)| line.contains(text))
        {
            let (_, act) = world.before.remove(at);
            act(&mut world);
        }
        let now = world.clock.now();
        world.log.push((now, line.clone()));
        let fails = world.fails.iter().find(|(text, _)| line.contains(text));
        if let Some((_, reason)) = fails {
            return CmdResult::fail(*reason);
        }
        let says = world.says.iter().find(|(text, _)| line.contains(text));
        if let Some((_, text)) = says {
            return done(text.as_str());
        }
        let args = &cmd[1..];
        match cmd[0] {
            "/usr/bin/NetworkManager" => done(format!(
                "[main]\nplugins=keyfile\n[device]\nwifi.backend={}\n",
                world.backend
            )),
            "/usr/bin/systemctl" => world.systemctl(args),
            "/usr/bin/systemd-run" => world.systemd_run(args),
            "/usr/bin/nmcli" => world.nmcli(args, timeout),
            "/usr/bin/iw" => world.iw(args),
            "/usr/bin/busctl" => world.busctl(args, timeout),
            "/usr/lib/iwd/iwd" => done("3.9\n"),
            program => panic!("{program}"),
        }
    }

    fn driver(&self, _root: &Root, _iface: &str) -> String {
        self.world().driver.into()
    }

    fn program(&self) -> Result<Vec<u8>, Error> {
        Ok(PROGRAM.to_vec())
    }
}

/// A Legion Go 2 connected to "Home", which has 2.4 GHz, 5 GHz and 6 GHz.
pub struct Rig {
    pub scratch: Scratch,
    pub env: Env,
    pub fake: Fake,
    pub op: Op,
    pub stop: Stop,
    pub memory: Arc<Mutex<Memory>>,
}

impl Rig {
    pub fn new(backend: &'static str) -> Self {
        let scratch = Scratch::go2();
        for (path, text) in [
            ("sys/class/net/wlan0/ifindex", "3\n"),
            ("sys/class/net/wlan0/operstate", "up\n"),
            ("proc/sys/kernel/random/boot_id", "this-boot\n"),
            ("usr/bin/systemd-run", ""),
        ] {
            scratch.write(path, text);
        }
        let env = env(&scratch);
        let ap = |bssid, frequency, signal| Ap {
            bssid,
            name: "Home".into(),
            frequency,
            signal,
            seen: Seen::Always,
        };
        let mut office = ap("aa:bb:cc:00:00:99", 2437, -60);
        office.name = "Office".into();
        let mut world = World {
            root: env.root.clone(),
            clock: env.clock.clone(),
            backend,
            iwd_running: true,
            nm_version: "1.58.0",
            driver: "mt7921e",
            profiles: vec![Profile::new(HOME, "Home")],
            aps: vec![
                ap(LOW, 2412, -40),
                ap(FIVE, 5180, -50),
                ap(SIX, 5955, -60),
                office,
            ],
            link: None,
            activations: 0,
            card_back: Duration::ZERO,
            vanishes: Duration::from_secs(2),
            autoconnects: Some(Duration::from_secs(4)),
            joins_at: None,
            running_modifier: String::new(),
            iwd_scanned: false,
            scanning: 0,
            joining: Duration::from_secs(2),
            fails: vec![],
            says: vec![],
            before: vec![],
            log: vec![],
            timers: vec![],
        };
        world.connect(HOME, LOW);
        let memory = Memory {
            console: Some(Console::Go2),
            ..Memory::default()
        };
        let (op, stop) = op(&env, Name::Wifi, Kind::Work);
        let rig = Self {
            scratch,
            env,
            fake: Fake(Arc::new(Mutex::new(world))),
            op,
            stop,
            memory: Arc::new(Mutex::new(memory)),
        };
        rig.net().save_device().unwrap();
        rig
    }

    pub fn iwd() -> Self {
        Self::new("iwd")
    }

    pub fn wpa() -> Self {
        Self::new("wpa_supplicant")
    }

    pub fn world(&self) -> MutexGuard<'_, World> {
        self.fake.world()
    }

    pub fn net(&self) -> Net {
        let runner: Arc<dyn Runner> = Arc::new(self.fake.clone());
        Net::of(&self.op, &self.memory, &runner)
    }

    /// The module as the plugin has it, started by the caller.
    pub fn module(&self) -> Wifi {
        let module = Wifi::with_runner(Arc::new(self.fake.clone()));
        module.memory.lock().unwrap().console = Some(Console::Go2);
        module
    }

    pub fn set(&self, policy: &str) -> Value {
        let answer = self.net().set_band_policy(&json!(policy), &json!(false));
        answer.unwrap()
    }

    /// Set a policy that has to work, and forget the commands it took.
    pub fn with(self, policy: &str) -> Self {
        let answer = self.set(policy);
        assert_eq!(answer["success"], true, "{answer}");
        self.world().log.clear();
        self
    }

    pub fn high(&self) -> Value {
        self.net().rescan_and_reconnect(&json!("high")).unwrap()
    }

    pub fn policy(&self) -> Value {
        self.net().load_settings().unwrap()["band_policy"].clone()
    }

    pub fn conf(&self) -> Option<String> {
        std::fs::read_to_string(self.env.root.path(IWD_MAIN_CONF)).ok()
    }

    pub fn journal(&self) -> Option<Map<String, Value>> {
        load_object(&self.env.root.path(BAND_POLICY_JOURNAL_FILE)).unwrap()
    }

    pub fn save_journal(&self, journal: Value) {
        let folder = self
            .net()
            .private_folder("/var/lib/legiongo2companion-wifi");
        folder.unwrap();
        self.net()
            .save_journal(journal.as_object().unwrap())
            .unwrap();
    }

    /// How many commands had this text.
    pub fn ran(&self, text: &str) -> usize {
        let world = self.world();
        world
            .log
            .iter()
            .filter(|(_, line)| line.contains(text))
            .count()
    }

    pub fn at(&self, text: &str) -> Vec<Duration> {
        let world = self.world();
        let with = world.log.iter().filter(|(_, line)| line.contains(text));
        with.map(|(at, _)| *at).collect()
    }

    /// Nothing is left of an operation.
    pub fn assert_closed(&self) {
        assert_eq!(self.journal(), None);
        assert_eq!(self.world().timers.len(), 0, "no timer is left");
    }

    /// The plugin is gone; the timer ends and systemd runs what it was given. The guard's exit code.
    pub fn timer(&self) -> i32 {
        let (_, at, args) = self.world().timers.pop().expect("a timer");
        let left = at.saturating_sub(self.env.clock.now());
        self.env.clock.advance(left);
        self.world().catch_up();
        self.guard(&args)
    }

    pub fn guard(&self, args: &[String]) -> i32 {
        let Env {
            root, clock, diag, ..
        } = self.env.clone();
        let net = Net::guard(root, clock, diag, Arc::new(self.fake.clone()));
        guard::run(&net, args)
    }

    /// The process is killed right before the first command with `text` of the next operation.
    pub fn killed_before(&self, text: &'static str, work: impl FnOnce(&Net)) {
        let dies = Box::new(|_: &mut World| std::panic::panic_any("killed"));
        self.world().before.push((text, dies));
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&self.net())));
        assert!(died.is_err(), "{text} was never run");
        self.world().before.clear();
        *self.memory.lock().unwrap_or_else(|e| e.into_inner()) = Memory {
            console: Some(Console::Go2),
            ..Memory::default()
        };
    }

    /// The plugin starts again: what its start does with the network.
    pub fn restarts(&self) -> Result<(), Vec<String>> {
        self.net().recover()
    }
}
