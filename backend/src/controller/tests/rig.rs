// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! A console whose InputPlumber and pads are modelled: what they hold, and how they fail. Over a folder of sysfs files
//! the real checks and the real file access run too.

use super::*;

pub const NODE: &str = "hidraw://hidraw0";
/// InputPlumber's only controller.
const COMPOSITE: &str = "/org/shadowblip/InputPlumber/CompositeDevice0";
pub const OTHER_IMU: &str = "iio://iio:device0";
pub const USB: &str = "/sys/devices/pci0000:00/0000:00:08.1/usb3/3-1/3-1:1.2";
pub const FOREIGN: &str = "Gamepad:Button:South";

#[derive(Clone, Debug, PartialEq)]
pub struct Pad {
    pub bypass: bool,
    pub sleep: u8,
    /// Does not answer: the driver reports success for what was written, and reads are of no use.
    pub asleep: bool,
    /// Answers, but every write is lost.
    pub deaf: bool,
    /// Replies to earlier commands, handed out first.
    pub stale: VecDeque<String>,
}

/// What lasts when the plugin dies.
#[derive(Clone, Debug, PartialEq)]
pub struct Hardware {
    pub filters: BTreeMap<String, Vec<String>>,
    pub pads: [Pad; 2],
    pub dpi: String,
}

pub struct State {
    pub hw: Hardware,
    pub physical: Option<HidRecord>,
    pub virtual_pad: Option<HidRecord>,
    /// Another motion sensor InputPlumber reads.
    pub other_imu: bool,
    /// What InputPlumber cannot give of our motion sensor.
    pub lacks: Option<&'static str>,
    /// InputPlumber does not answer.
    pub down: bool,
    /// It answers, and does not do what it is told.
    pub stubborn: bool,
    /// It does it, and the answer is lost.
    pub mute: bool,
    /// It puts this in place of what it is told.
    pub instead: Option<Vec<String>>,
    pub owner: String,
    pub pid: u32,
    /// "left=true", "filters=5"... as they were written.
    pub writes: Vec<String>,
    /// When the pads were asked for a value.
    pub reads: Vec<tokio::time::Instant>,
    /// The settings file and the hardware before and after every write.
    pub moments: Vec<(String, Hardware)>,
    pub settings: PathBuf,
    pub battery: u8,
    pub packets: VecDeque<Result<Vec<u8>, Error>>,
    /// What a test of this node reads, in place of `packets`.
    pub streams: BTreeMap<String, Box<dyn PacketReader>>,
    /// The node that cannot be opened for a test.
    pub shut: Option<&'static str>,
    /// Where the mode switch stands; `None`: the driver has no attributes of the mouse mode.
    pub switch: Option<&'static str>,
    /// The driver reports a timeout for every write, whether the pad took it or not.
    pub late: bool,
    /// Every new mouse sensitivity is lost.
    pub dpi_deaf: bool,
    /// Whether the files of the scratch folder are the pads.
    pub files: bool,
}

impl State {
    fn moment(&mut self) {
        let saved = std::fs::read_to_string(&self.settings).unwrap_or_default();
        self.moments.push((saved, self.hw.clone()));
    }

    /// What the driver says to a write.
    fn answer(&self, value: &str) -> Result<(), Error> {
        let written = match self.late {
            true => Err(std::io::ErrorKind::TimedOut.into()),
            false => Ok(value.len()),
        };
        taken(written, value.len())
    }

    pub fn ours(&self) -> &[String] {
        &self.hw.filters[NODE]
    }

    pub fn bypass(&self) -> [bool; 2] {
        [self.hw.pads[0].bypass, self.hw.pads[1].bypass]
    }
}

pub struct FakeHw(pub Arc<Mutex<State>>);

impl FakeHw {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn side_of(name: &str) -> (usize, &str) {
    let (side, rest) = name.split_once("_handle/").expect(name);
    (SIDES.iter().position(|s| *s == side).unwrap(), rest)
}

struct FakeReader(Arc<Mutex<State>>);

impl PacketReader for FakeReader {
    fn read_packet(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, Error> {
        match self.0.lock().unwrap().packets.pop_front() {
            Some(packet) => packet.map(Some),
            None => {
                std::thread::yield_now();
                Ok(None)
            }
        }
    }
}

impl ControllerHw for FakeHw {
    fn hid_inventory(
        &self,
        root: &Root,
        console: Console,
    ) -> (Option<HidRecord>, Option<HidRecord>) {
        let s = self.lock();
        match s.files {
            true => RealHw.hid_inventory(root, console),
            false => (s.physical.clone(), s.virtual_pad.clone()),
        }
    }

    fn busctl_text(&self, args: &[&str], _timeout: Duration) -> Result<String, Error> {
        let mut s = self.lock();
        if s.down {
            return Err(ctl_err("The name is not activatable"));
        }
        if args[0] == "tree" {
            return Ok(format!("/\n  {COMPOSITE}\n"));
        }
        assert_eq!(args[2], COMPOSITE);
        assert_eq!(
            (args[0], args[4], args[5]),
            ("set-property", "FilteredEvents", "a{sas}")
        );
        let mut rest = args[7..].iter();
        let mut filters = BTreeMap::new();
        while let Some(source) = rest.next() {
            let count: usize = rest.next().unwrap().parse().unwrap();
            let values = rest.by_ref().take(count).map(|v| (*v).to_owned());
            filters.insert((*source).to_owned(), values.collect());
        }
        assert_eq!(filters.len().to_string(), args[6]);
        let ours: &Vec<String> = &filters[NODE];
        let line = format!("filters={}", ours.len());
        s.writes.push(line);
        s.moment();
        if !s.stubborn {
            s.hw.filters = filters;
        }
        if let Some(instead) = s.instead.clone() {
            s.hw.filters.insert(NODE.into(), instead);
        }
        s.moment();
        match s.mute {
            true => Err(ctl_err("Connection timed out")),
            false => Ok(String::new()),
        }
    }

    fn busctl_json(&self, args: &[&str]) -> Result<Value, Error> {
        let s = self.lock();
        if s.down {
            return Err(ctl_err("The name is not activatable"));
        }
        if ["FilteredEvents", "GetAll"].contains(&args[4]) && args[2] != COMPOSITE {
            return Err(ctl_err("No such interface"));
        }
        Ok(match args[4] {
            "FilteredEvents" => json!(s.hw.filters),
            "GetAll" => {
                let keys = IMU_KEYS.into_iter().filter(|key| s.lacks != Some(*key));
                let mut filterable = json!({ NODE: keys.collect::<Vec<_>>() });
                if s.other_imu {
                    filterable[OTHER_IMU] = json!(["Gyroscope:Center"]);
                }
                json!([{
                    "Name": {"data": "Lenovo Legion Go 2"},
                    "FilterableEvents": {"data": filterable},
                    "FilteredEvents": {"data": s.hw.filters},
                }])
            }
            "GetNameOwner" => json!([s.owner]),
            "GetConnectionUnixProcessID" => json!([s.pid]),
            _ => panic!("{args:?}"),
        })
    }

    fn imu_device(&self, root: &Root, console: Console) -> Result<PathBuf, Error> {
        let s = self.lock();
        match (s.files, &s.physical) {
            (true, _) => RealHw.imu_device(root, console),
            (_, Some(record)) => Ok(record.sysfs.clone().into()),
            _ => Err(imu_err(
                "A compatible Legion Go controller IMU was not found.",
            )),
        }
    }

    fn read_attr(&self, device: &Path, name: &str) -> Result<String, Error> {
        let mut s = self.lock();
        let files = s.files;
        match name {
            _ if files && !name.contains('/') => return RealHw.read_attr(device, name),
            "fps_mode_dpi" => return Ok(s.hw.dpi.clone()),
            "fps_switch_status" => return Ok(s.switch.unwrap().into()),
            _ => {}
        }
        let (n, rest) = side_of(name);
        if rest == "imu_bypass_enabled_index" {
            return match files {
                true => RealHw.read_attr(device, name),
                false => Ok("true false".into()),
            };
        }
        s.reads.push(tokio::time::Instant::now());
        let pad = &mut s.hw.pads[n];
        if let Some(stale) = pad.stale.pop_front() {
            return Ok(stale);
        }
        match (pad.asleep, rest) {
            (true, "auto_sleep_time") => Ok("0".into()),
            (true, _) => Ok("unknown".into()),
            _ if files => RealHw.read_attr(device, name),
            (_, "auto_sleep_time") => Ok(pad.sleep.to_string()),
            _ => Ok(pad.bypass.to_string()),
        }
    }

    fn write_attr(&self, device: &Path, name: &str, value: &str) -> Result<(), Error> {
        let mut s = self.lock();
        let wanted = value.strip_suffix('\n').unwrap();
        if name == "fps_mode_dpi" {
            s.writes.push(format!("dpi={wanted}"));
            if s.files {
                return RealHw.write_attr(device, name, value);
            }
            if !s.dpi_deaf {
                s.hw.dpi = wanted.into();
            }
            return s.answer(value);
        }
        let (n, rest) = side_of(name);
        s.writes.push(match rest {
            "auto_sleep_time" => format!("{} sleep={wanted}", SIDES[n]),
            _ => format!("{}={wanted}", SIDES[n]),
        });
        s.moment();
        if !s.hw.pads[n].asleep && !s.hw.pads[n].deaf {
            match rest {
                "auto_sleep_time" => s.hw.pads[n].sleep = wanted.parse().unwrap(),
                "imu_bypass_enabled" => s.hw.pads[n].bypass = wanted.parse().unwrap(),
                _ => panic!("{name}"),
            }
            if s.files {
                RealHw.write_attr(device, name, value)?;
            }
        }
        s.moment();
        s.answer(value)
    }

    fn attr_writable(&self, device: &Path, name: &str) -> Result<bool, Error> {
        let s = self.lock();
        match s.files {
            true => RealHw.attr_writable(device, name),
            false if name.starts_with("fps_") && s.switch.is_none() => {
                Err(imu_err("No such file or directory"))
            }
            false => Ok(name != "fps_switch_status"),
        }
    }

    fn sample_battery(
        &self,
        _root: &Root,
        _console: Console,
        _physical: &HidRecord,
        _timeout: Duration,
    ) -> Result<Option<Value>, Error> {
        let level = self.lock().battery;
        Ok(Some(json!({
            "battery_left": level, "battery_right": level,
            "connection_left": "attached", "connection_right": "detached",
        })))
    }

    fn open_stream(
        &self,
        _root: &Root,
        _console: Console,
        record: &HidRecord,
    ) -> Result<Box<dyn PacketReader>, Error> {
        if self.lock().shut == Some(record.path.as_str()) {
            return Err(ctl_err("Permission denied"));
        }
        let stream = self.lock().streams.remove(&record.path);
        Ok(stream.unwrap_or_else(|| Box::new(FakeReader(self.0.clone()))))
    }
}

pub struct Rig {
    pub scratch: Scratch,
    pub env: Env,
    pub state: Arc<Mutex<State>>,
    pub module: Rc<Controller>,
}

impl Rig {
    /// Not started: nothing is saved, and the pads are as they come.
    pub fn new() -> Self {
        let pads = [(); 2].map(|()| Pad {
            bypass: false,
            sleep: 10,
            asleep: false,
            deaf: false,
            stale: VecDeque::new(),
        });
        let filters = BTreeMap::from([(NODE.into(), vec![FOREIGN.into()])]);
        Self::over(
            Scratch::go2(),
            Hardware {
                filters,
                pads,
                dpi: "800".into(),
            },
        )
    }

    /// The plugin's next life: the same files and hardware, nothing remembered.
    pub fn over(scratch: Scratch, hw: Hardware) -> Self {
        let env = env(&scratch);
        let state = Arc::new(Mutex::new(State {
            hw,
            physical: Some(HidRecord {
                path: "/dev/hidraw0".into(),
                sysfs: format!("{USB}/0003:17EF:61EB.0005"),
                pid: "61eb".into(),
                driver: "hid-lenovo-go".into(),
                devnum: "240:0".into(),
                identity: USB.into(),
            }),
            virtual_pad: None,
            other_imu: false,
            lacks: None,
            down: false,
            stubborn: false,
            mute: false,
            instead: None,
            owner: ":1.42".into(),
            pid: 0,
            writes: vec![],
            reads: vec![],
            moments: vec![],
            settings: env.settings.join("controller_settings.json"),
            battery: 85,
            packets: VecDeque::new(),
            streams: BTreeMap::new(),
            shut: None,
            switch: Some("gamepad"),
            late: false,
            dpi_deaf: false,
            files: false,
        }));
        let module = Rc::new(Controller::with_hw(Arc::new(FakeHw(state.clone()))));
        module.worker().lock().console = Some(Console::Go2);
        Self {
            scratch,
            env,
            state,
            module,
        }
    }

    /// The process dies and starts again.
    pub async fn restart(self) -> Self {
        let hw = self.hw();
        let next = Self::over(self.scratch, hw);
        next.start().await;
        next
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn hw(&self) -> Hardware {
        self.state().hw.clone()
    }

    pub fn op(&self) -> Op {
        op(&self.env, Name::Controller, Kind::Work).0
    }

    pub async fn start(&self) {
        self.module.start(self.op()).await.unwrap();
    }

    pub async fn unload(&self) {
        let (op, _) = op(&self.env, Name::Controller, Kind::Cleanup);
        self.module.unload(op).await.unwrap();
    }

    pub async fn withdraw(&self) -> Result<(), Error> {
        let (op, _) = op(&self.env, Name::Controller, Kind::Cleanup);
        self.module.withdraw(op).await
    }

    pub async fn call(&self, rpc: &'static str, args: Vec<Value>) -> Result<Value, String> {
        let answer = self.module.call(self.op(), rpc, args).await;
        answer.map_err(|error| error.message().to_owned())
    }

    pub async fn choose(&self, source: &str) -> Result<Value, String> {
        self.call("controller_set_gyro_source", vec![json!(source)])
            .await
    }

    /// The status as after a fresh look.
    pub async fn status(&self) -> Value {
        self.module.worker().lock().status_cache = None;
        self.call("controller_get_status", vec![]).await.unwrap()
    }

    /// Let this much time pass for the watch.
    pub async fn seconds(&self, seconds: u64) {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        self.env.shared.drain(Name::Controller).await;
        tokio::task::yield_now().await;
    }

    pub fn saved(&self) -> Value {
        let text = self.scratch.read("settings/controller_settings.json");
        serde_json::from_str::<Value>(&text).unwrap()["state"].clone()
    }

    pub fn save(&self, state: &Value) {
        self.scratch.write(
            "settings/controller_settings.json",
            &json!({ "state": state }).to_string(),
        );
    }

    /// What was written since the last call.
    pub fn writes(&self) -> Vec<String> {
        std::mem::take(&mut self.state().writes)
    }
}

/// [`desired_filters`] beside what was there already.
pub fn filtered(source: &str) -> Vec<String> {
    let mut all = desired_filters(source);
    all.push(FOREIGN.into());
    all.sort();
    all
}
