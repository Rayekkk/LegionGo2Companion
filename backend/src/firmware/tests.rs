// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The whole page over a fake network, fake controllers and a fake fwupdtool ([`World`]), with images signed by a key
//! made for the run. Nothing here reaches a device or the network.

mod random;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use dk::net::Response;
use dk::process::Output;
use graviola::signing::rsa::{KeySize, SigningKey};

use super::hw::{Get, Local};
use super::image::{FIRMWARE_ERROR, Release, crc, descramble, validate};
use super::*;
use crate::core::testing::{Fakes, Scratch, env, run, vectors};

const OLD: [&str; 3] = ["260310A", "260310A", "260422A"];
const NEW: [&str; 3] = ["260401A", "260402A", "260501A"];
const FEED: [&str; 3] = ["v26.04.01.01", "v26.04.02.01", "v26.05.01.01"];
const IDS: [&str; 3] = [
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "cccccccccccccccccccccccccccccccccccccccc",
];
const RETRY_TEXT: &str =
    "Check again to retry. If a controller does not respond, restart the console.";

fn signing_key() -> &'static SigningKey {
    static KEY: OnceLock<SigningKey> = OnceLock::new();
    KEY.get_or_init(|| SigningKey::generate(KeySize::Rsa3072).unwrap())
}

/// A body (no signature) with a valid directory; `change` spoils it before it is scrambled.
fn body(part: Part, fill: u8, change: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut plain = vec![0u8; 192];
    plain.extend([fill; 64]);
    plain.extend([fill ^ 0x55; 32]);
    let names = [
        "app_area_head",
        "app.bin",
        "cfg_tool.bin",
        "VM",
        "PRCT",
        "BTIF",
    ];
    for (at, name) in names.iter().enumerate() {
        let (address, size) = match at {
            1 => (192u32, 64u32),
            2 => (256, 32),
            _ => (0, 0),
        };
        let payload = &plain[address as usize..][..size as usize];
        let payload = crc(payload).to_le_bytes();
        let entry = &mut plain[at * 32..][..32];
        entry[2..4].copy_from_slice(&payload);
        entry[4..8].copy_from_slice(&address.to_le_bytes());
        entry[8..12].copy_from_slice(&size.to_le_bytes());
        entry[16..32].fill(0xff);
        entry[16..][..name.len()].copy_from_slice(name.as_bytes());
        entry[16 + name.len()] = 0;
    }
    seal(&mut plain);
    change(&mut plain);
    plain.extend([0; 4]);
    let mut out = descramble(&plain); // scrambling is the same step
    let footer = out.len() - 4;
    out[footer..].copy_from_slice(match part {
        Part::Left => &[5, 7, 0, 0],
        Part::Right => &[6, 8, 0, 0],
        Part::Receiver => &[1, 2, 0, 0],
    });
    out
}

/// The directory's own checksums.
fn seal(plain: &mut [u8]) {
    for entry in plain[..192].chunks_mut(32) {
        let sum = crc(&entry[2..]).to_le_bytes();
        entry[..2].copy_from_slice(&sum);
    }
}

fn signed(mut body: Vec<u8>) -> Vec<u8> {
    let mut signature = [0; 384];
    let signature = signing_key().sign_pss_sha256(&mut signature, &body);
    body.extend(signature.unwrap());
    body
}

/// A valid image of the left pad with this many bytes.
fn signed_of(size: usize) -> Vec<u8> {
    let file = signed(body(Part::Left, 1, |plain| plain.resize(size - 388, 0)));
    assert_eq!(file.len(), size);
    file
}

/// Each part's release [`NEW`], signed.
fn files() -> &'static Each<Vec<u8>> {
    static FILES: OnceLock<Each<Vec<u8>>> = OnceLock::new();
    FILES.get_or_init(|| Part::ALL.map(|part| signed(body(part, part as u8 + 1, |_| {}))))
}

/// The run's key, and [`files`] as the known releases.
fn trust() -> Trust {
    static RELEASES: OnceLock<Each<Release>> = OnceLock::new();
    let releases = RELEASES.get_or_init(|| {
        Part::ALL.map(|part| Release {
            version: NEW[part as usize],
            sha256: dk::fs::sha256(&files()[part as usize]).leak(),
        })
    });
    let mut key = [0; 600];
    let key = signing_key().public_key().to_spki_der(&mut key).unwrap();
    Trust {
        key: key.to_vec(),
        key_sha256: dk::fs::sha256(key),
        releases: *releases,
    }
}

fn image(part: Part) -> Image {
    let file = files()[part as usize].clone();
    validate(&trust(), part, NEW[part as usize], file).unwrap()
}

fn strings(versions: [&str; 3]) -> Each<String> {
    versions.map(str::to_owned)
}

/// What the next fwupdtool does.
#[derive(Clone, Copy, PartialEq)]
enum Write {
    /// Writes a word each poll, so many polls, then the controller has the new firmware.
    Works(u32),
    /// The same, but the controller stays as it was.
    NoEffect,
    /// Not at the first look: a test that looks at a running write must not find it already over.
    Exits(i32),
    /// Says nothing more; ends by SIGTERM...
    Silent,
    /// ...or only by SIGKILL.
    Stubborn,
    /// Never ends and never stops talking.
    Endless,
    /// A bug in Companion while it writes: the program goes on and is found as another updater.
    Panics,
}

struct World {
    installed: Each<String>,
    /// Instead of `installed`, one for each read.
    reads: VecDeque<Result<Each<String>, Error>>,
    pads: Value,
    busy: bool,
    /// "base", a part's id or a part's id + ".bin" -> instead of the usual answer.
    web: HashMap<String, VecDeque<Result<Response, NetError>>>,
    asked: Vec<String>,
    /// Instead of the controllers as fwupd lists them.
    listing: Option<(i32, Value)>,
    writes: VecDeque<Write>,
    /// The arguments of each fwupdtool, and the signals it got.
    ran: Vec<String>,
    /// What fwupdtool found in the file it was given.
    given: Vec<u8>,
}

#[derive(Clone)]
struct FakeHw(Arc<Mutex<World>>);

impl FakeHw {
    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn ok(body: impl Into<Vec<u8>>) -> Result<Response, NetError> {
    http(200, body)
}

fn http(status: u16, body: impl Into<Vec<u8>>) -> Result<Response, NetError> {
    Ok(Response {
        status,
        headers: vec![],
        body: body.into(),
    })
}

fn broken(message: &str) -> Result<Response, NetError> {
    Err(NetError {
        kind: "NetError",
        message: message.into(),
        status: None,
        tls: message.contains("certificate"),
    })
}

fn bootstrap() -> Value {
    json!({"code": 200, "data": {
        "gameDomain": "https://gms.service.lenovo.com/game",
        "areaCode": "PL",
        "extend": {"MachineAdaption": [
            {"MachineName": "Legion Go 8ASP2", "MachineType": "Legion Go 2"},
            {"MachineName": "Legion Go 8AHP2", "MachineType": "Legion Go 2"},
        ]},
    }})
}

fn offer(part: Part, version: &str) -> Value {
    let (terminal, package) = match part {
        Part::Left => (62, "com.lenovo.legionspace.lhandle.sanyi"),
        Part::Right => (63, "com.lenovo.legionspace.rhandle.sanyi"),
        Part::Receiver => (58, "com.lenovo.legionspace.rx"),
    };
    let id = part.id();
    json!({"code": 200, "data": [{
        "terminalId": terminal,
        "packageEname": package,
        "updateType": 2,
        "versionCode": version,
        "versionName": "any label",
        "packageUrl": format!("https://s3.service.lenovo.com/legion/cms/package/{id}.bin"),
    }]})
}

impl Hw for FakeHw {
    fn get<'a>(&'a self, get: &'a Get<'a>) -> Local<'a, Result<Response, NetError>> {
        let url = get.url;
        assert!(url.starts_with(&format!("https://{}/", get.host)), "{url}");
        let part = |text: &str| Part::ALL.into_iter().find(|p| text.contains(p.id()));
        let (key, usual) = if url.contains("getBaseUrls") {
            ("base".to_owned(), bootstrap().to_string().into_bytes())
        } else if let Some(query) = url.split("queryPackageInfo?").nth(1) {
            let package = [("lhandle", 0), ("rhandle", 1), (".rx&", 2)];
            let at = package.iter().find(|p| query.contains(p.0)).unwrap().1;
            let part = Part::ALL[at];
            let answer = offer(part, FEED[at]).to_string();
            (part.id().to_owned(), answer.into_bytes())
        } else {
            let part = part(url).unwrap();
            (format!("{}.bin", part.id()), files()[part as usize].clone())
        };
        let mut world = self.world();
        world.asked.push(url.to_owned());
        let script = world.web.get_mut(&key).and_then(VecDeque::pop_front);
        let answer = script.unwrap_or_else(|| ok(usual));
        let (cancelled, limit) = (get.cancel.clone(), get.limit);
        Box::pin(async move {
            if answer.as_ref().is_ok_and(|a| a.body.len() > limit) {
                return Err(NetError {
                    kind: "TooLarge",
                    message: "larger than expected".into(),
                    status: None,
                    tls: false,
                });
            }
            if let Err(error) = &answer
                && error.message == "hangs"
            {
                while !cancelled.is_cancelled() {
                    tokio::time::sleep(POLL).await;
                }
                return broken("cancelled");
            }
            answer
        })
    }

    fn run<'a>(&'a self, argv: &'a [&'a str], limit: Duration) -> Local<'a, Result<Output, Error>> {
        assert_eq!(argv, ["/usr/bin/fwupdmgr", "get-devices", "--json"]);
        assert_eq!(limit.as_secs(), 60);
        let world = self.world();
        let usual = || (0, listing(&world.installed));
        let (returncode, answer) = world.listing.clone().unwrap_or_else(usual);
        let output = Output {
            returncode,
            stdout: answer.to_string().into_bytes(),
            stderr: vec![],
        };
        Box::pin(async move { Ok(output) })
    }

    fn start(&self, argv: &[&str], log: &Path) -> Result<Box<dyn Tool>, Error> {
        let mut world = self.world();
        assert_eq!(argv[..2], ["/usr/bin/fwupdtool", "install-blob"]);
        assert_eq!(argv[4..], ["--no-reboot-check", "--verbose"]);
        world.given = std::fs::read(argv[2]).unwrap();
        let at = IDS.iter().position(|id| *id == argv[3]).unwrap();
        world.ran.push(Part::ALL[at].id().to_owned());
        std::fs::write(log, "start\n").unwrap();
        let write = world.writes.pop_front().unwrap_or(Write::Works(3));
        Ok(Box::new(FakeTool {
            hw: self.clone(),
            log: log.to_owned(),
            write,
            at,
            polls: 0,
            killed: None,
        }))
    }

    fn versions(&self, _root: &Root) -> Result<Each<String>, Error> {
        let mut world = self.world();
        let read = world.reads.pop_front();
        read.unwrap_or_else(|| Ok(world.installed.clone()))
    }

    fn pads(&self, _env: &Env) -> Value {
        self.world().pads.clone()
    }

    fn busy(&self, _root: &Root) -> bool {
        self.world().busy
    }
}

struct FakeTool {
    hw: FakeHw,
    log: PathBuf,
    write: Write,
    at: usize,
    polls: u32,
    killed: Option<i32>,
}

impl Tool for FakeTool {
    fn ended(&mut self) -> Option<i32> {
        if self.killed.is_some() {
            return self.killed;
        }
        self.polls += 1;
        let talks = matches!(self.write, Write::Works(_) | Write::Endless);
        if talks {
            std::fs::write(&self.log, "x".repeat(self.polls as usize)).unwrap();
        }
        match self.write {
            Write::Works(polls) if self.polls > polls => {
                self.hw.world().installed[self.at] = NEW[self.at].to_owned();
                Some(0)
            }
            Write::NoEffect => Some(0),
            Write::Exits(code) if self.polls > 1 => {
                std::fs::write(&self.log, format!("{}failed", "x".repeat(600))).unwrap();
                Some(code)
            }
            Write::Panics => {
                self.hw.world().busy = true;
                panic!("a bug")
            }
            _ => None,
        }
    }

    fn terminate(&mut self) {
        self.hw.world().ran.push("SIGTERM".into());
        if self.write != Write::Stubborn {
            self.killed = Some(-15);
        }
    }

    fn kill(&mut self) {
        self.hw.world().ran.push("SIGKILL".into());
        self.killed = Some(-9);
    }
}

/// `fwupdmgr get-devices --json`.
fn listing(versions: &Each<String>) -> Value {
    let rows = [
        (2, r"HIDRAW\VEN_17EF&DEV_61EB"),
        (0, r"HIDRAW\VEN_17EF&DEV_61EB&CHILD_LEFT"),
        (1, r"HIDRAW\VEN_17EF&DEV_61EB&CHILD_RIGHT"),
    ];
    let rows = rows.map(|(at, instance)| {
        json!({
            "DeviceId": IDS[at],
            "InstanceIds": [instance],
            "Plugin": "legion_hid",
            "Flags": ["internal", "updatable"],
            "Version": versions[at].to_lowercase(),
        })
    });
    json!({"Devices": rows})
}

fn pads(left: Value, right: Value, left_is: &str, right_is: &str) -> Value {
    json!({"left": left, "right": right, "connection_left": left_is, "connection_right": right_is})
}

/// The started plugin on a Legion Go 2 with a charged battery and both pads attached, all three with old firmware.
struct Page {
    fakes: Fakes,
    hw: FakeHw,
}

impl Page {
    fn closed() -> Self {
        let fakes = Fakes::new();
        fakes.root.write("usr/bin/fwupdtool", "");
        fakes.root.write("run/any", "");
        let hw = FakeHw(Arc::new(Mutex::new(World {
            installed: strings(OLD),
            reads: VecDeque::new(),
            pads: pads(json!(100), json!(100), "attached", "attached"),
            busy: false,
            web: HashMap::new(),
            asked: vec![],
            listing: None,
            writes: VecDeque::new(),
            ran: vec![],
            given: vec![],
        })));
        *fakes.core.firmware.hw.borrow_mut() = Arc::new(hw.clone());
        *fakes.core.firmware.trust.borrow_mut() = trust();
        let page = Self { fakes, hw };
        page.battery(80);
        page
    }

    async fn new() -> Self {
        let page = Self::closed();
        page.fakes.core.start().await;
        page
    }

    fn battery(&self, level: i64) {
        let root = &self.fakes.root;
        root.write("sys/class/power_supply/BAT0/type", "Battery\n");
        root.write(
            "sys/class/power_supply/BAT0/capacity",
            &format!("{level}\n"),
        );
    }

    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.hw.world()
    }

    /// Instead of the usual answer.
    fn answers(&self, key: &str, answers: impl IntoIterator<Item = Result<Response, NetError>>) {
        let answers = answers.into_iter().collect();
        self.world().web.insert(key.to_owned(), answers);
    }

    fn firmware(&self) -> &Firmware {
        &self.fakes.core.firmware
    }

    fn status(&self) -> Value {
        self.firmware().status()
    }

    async fn call(&self, rpc: &'static str) -> Result<Value, String> {
        let token = self.status()["token"].clone();
        let args = match rpc {
            "firmware_install" => vec![token],
            _ => vec![],
        };
        self.fakes.call(rpc, args).await
    }

    async fn ended(&self) -> Value {
        let step = self.firmware().step.borrow().clone();
        step.unwrap().wait().await;
        self.status()
    }

    /// Call it and wait for the step's end.
    async fn step(&self, rpc: &'static str) -> Value {
        self.call(rpc).await.unwrap();
        self.ended().await
    }

    async fn downloaded() -> Self {
        let page = Self::new().await;
        assert_eq!(page.step("firmware_check").await["phase"], "available");
        let status = page.step("firmware_download").await;
        assert_eq!(status["phase"], "downloaded", "{status}");
        page
    }

    fn ran(&self) -> String {
        self.world().ran.join(" ")
    }

    fn event(&self, name: &str) -> Value {
        self.fakes.core.env.diag.find(name).unwrap_or_default()
    }

    fn folder(&self) -> PathBuf {
        self.fakes.root.0.join("run/legiongo2companion-firmware")
    }

    /// The controllers are open, and nothing is left on the disk.
    fn is_clean(&self) {
        assert!(!self.fakes.core.env.shared.paused());
        assert!(!self.folder().exists());
    }
}

fn each(status: &Value, key: &str) -> Vec<Value> {
    let components = status["components"].as_array().unwrap();
    components.iter().map(|c| c[key].clone()).collect()
}

mod images {
    use super::*;

    fn refused(part: Part, version: &str, bytes: Vec<u8>) -> String {
        let error = validate(&trust(), part, version, bytes).err().unwrap();
        assert_eq!(error.name(), FIRMWARE_ERROR);
        error.message().to_owned()
    }

    #[test]
    fn the_same_answers_as_before() {
        let all = &vectors("firmware_pure")[0];
        let lenovo = Trust::lenovo();
        for (part, known) in Part::ALL.iter().zip(all["releases"].as_array().unwrap()) {
            let release = lenovo.releases[*part as usize];
            let here = json!([part.id(), part.label(), release.version, release.sha256]);
            let known = known.as_array().unwrap();
            assert_eq!(here, json!([known[0], known[1], known[2], known[4]]));
        }
        assert_eq!(lenovo.key_sha256, all["key_sha256"]);
        for case in all["versions"].as_array().unwrap() {
            let version = version_number(case["in"].as_str().unwrap());
            let version = version.map_err(|e| e.message().to_owned());
            match version {
                Ok(number) => assert_eq!(json!(number), case["out"]),
                Err(text) => assert_eq!(json!(text), case["error"]),
            }
        }
        for case in all["raw_versions"].as_array().unwrap() {
            let version = feed::raw_version(&case["in"]).ok();
            assert_eq!(json!(version), case["out"], "{case}");
        }
        for case in all["urls"].as_array().unwrap() {
            let valid = feed::valid_image_url(case["in"].as_str().unwrap());
            assert_eq!(json!(valid), case["out"], "{case}");
        }
        let plain: Vec<u8> = (0..=255).cycle().take(100).collect();
        let hex: String = descramble(&plain)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(json!(hex), all["descrambled"]);
        assert_eq!(json!(crc(&plain)), all["crc"]);
    }

    #[test]
    fn only_digits_and_a_last_hex_digit_are_a_version() {
        let unconfirmed = "The installed controller version is not confirmed.";
        let impossible = "The controller version contains an invalid date.";
        for (version, text) in [
            ("2603A0A", unconfirmed),
            ("26 310A", unconfirmed),
            ("260310G", unconfirmed),
            ("261310A", impossible),
        ] {
            let error = version_number(version).unwrap_err();
            assert_eq!(error.message(), text, "{version}");
        }
    }

    #[test]
    fn only_unchanged_images_signed_by_the_key_are_accepted() {
        let left = files()[0].clone();
        validate(&trust(), Part::Left, NEW[0], left.clone()).unwrap();
        let mut open = trust();
        let check = |trust: &Trust, bytes: Vec<u8>| {
            let result = validate(trust, Part::Left, NEW[0], bytes);
            result.err().map(|e| e.message().to_owned())
        };
        assert_eq!(check(&open, left.clone()), None);
        let invalid = Some("The Lenovo firmware signature is not valid.".to_owned());
        let body = left.len() - 384;
        for at in [0, 200, body - 5, body, left.len() - 1] {
            let mut changed = left.clone();
            changed[at] ^= 1;
            assert_eq!(check(&open, changed), invalid, "byte {at}");
        }
        let mut pkcs1 = left[..body].to_vec();
        let mut signature = [0; 384];
        let signature = signing_key().sign_pkcs1_sha256(&mut signature, &pkcs1);
        pkcs1.extend(signature.unwrap());
        assert_eq!(check(&open, pkcs1), invalid, "another padding");
        // Lenovo's real key loads here and refuses the run's
        let lenovo = Trust::lenovo();
        assert_eq!(check(&lenovo, left.clone()), invalid);
        let text = Some("The trusted firmware key is invalid.".to_owned());
        open.key[300] ^= 1;
        assert_eq!(check(&open, left.clone()), text);
        open.key = vec![0; 422];
        open.key_sha256 = dk::fs::sha256(&open.key);
        assert_eq!(check(&open, left), text);
    }

    #[test]
    fn size_component_and_label_are_checked_before_the_signature() {
        let left = files()[0].clone();
        let size = "Firmware size is invalid or changed after validation.";
        assert_eq!(refused(Part::Left, NEW[0], vec![]), size);
        let open = trust();
        let check = |part, version, bytes: Vec<u8>| {
            let error = validate(&open, part, version, bytes).err().unwrap();
            error.message().to_owned()
        };
        assert_eq!(check(Part::Left, NEW[0], vec![0; 579]), size);
        assert_eq!(check(Part::Left, NEW[0], vec![0; 1024 * 1024 + 1]), size);
        let other = signed(body(Part::Right, 77, |_| {}));
        assert_eq!(
            check(Part::Left, NEW[0], other),
            "Firmware belongs to a different component."
        );
        let mislabelled = check(Part::Left, "260601A", left);
        assert!(mislabelled.starts_with("Lenovo's catalog gives a known controller image"));
    }

    #[test]
    fn an_image_may_be_one_mebibyte_and_is_known_by_its_digest() {
        let file = signed_of(1024 * 1024);
        let image = validate(&trust(), Part::Left, NEW[0], file.clone()).unwrap();
        assert_eq!(image.sha256(), dk::fs::sha256(&file));
    }

    #[test]
    fn a_newer_signed_release_needs_no_plugin_update() {
        let file = signed(body(Part::Left, 99, |_| {}));
        assert!(validate(&trust(), Part::Left, "260601A", file).is_ok());
    }

    #[test]
    fn the_directory_and_both_payloads_have_to_hold() {
        let check = |change: &dyn Fn(&mut Vec<u8>)| {
            let body = body(Part::Left, 1, |plain| change(plain));
            let result = image::check_structure(&body);
            result.err().map(|e| e.message().to_owned())
        };
        let sealed = |at: usize, value: u32| {
            check(&|plain| {
                plain[at..at + 4].copy_from_slice(&value.to_le_bytes());
                seal(plain);
            })
        };
        assert_eq!(check(&|_| {}), None);
        let unended = check(&|plain| {
            for entry in plain[..192].chunks_mut(32) {
                let end = entry[16..].iter().position(|b| *b == 0).unwrap();
                entry[16 + end] = 0xff;
            }
            seal(plain);
        });
        assert_eq!(unended, None, "a name may end with its padding");
        assert_eq!(
            check(&|plain| plain[20] ^= 1).unwrap(),
            "Firmware directory checksum failed."
        );
        let layout = check(&|plain| {
            plain[32 + 16] = b'x';
            seal(plain);
        });
        assert_eq!(layout.unwrap(), "Unsupported firmware directory layout.");
        let bounds = Some("Firmware payload bounds failed.".to_owned());
        assert_eq!(sealed(32 + 8, 0), bounds, "empty");
        assert_eq!(sealed(32 + 4, 100), bounds, "inside the directory");
        assert_eq!(sealed(64 + 4, 200), bounds, "over the one before it");
        assert_eq!(sealed(64 + 8, 33), bounds, "into the footer");
        assert_eq!(sealed(64 + 8, 0x1_0020), bounds, "all four bytes count");
        assert_eq!(sealed(64 + 8, u32::MAX), bounds);
        assert_eq!(
            check(&|plain| plain[200] ^= 1).unwrap(),
            "Firmware payload checksum failed."
        );
    }

    #[test]
    fn the_container_is_what_fwupds_legion_hid_plugin_reads() {
        let data = image::container(&Part::ALL.map(image)).unwrap();
        let word = |at: usize| u32::from_le_bytes(data[at * 4..][..4].try_into().unwrap());
        let [left, right, receiver] = files();
        let sizes = [receiver.len(), left.len(), right.len()].map(|n| n as u32);
        let header = [0, 1, 2, 3, 4, 5].map(word);
        assert_eq!(
            header,
            [
                sizes[0], 0x0260501A, sizes[1], 0x0260401A, sizes[2], 0x0260402A
            ]
        );
        assert_eq!(data[24..], [&receiver[..], left, right].concat());
        let wrong = [
            image(Part::Right),
            image(Part::Right),
            image(Part::Receiver),
        ];
        assert!(image::container(&wrong).is_err());
    }
}

mod catalog {
    use super::*;

    #[test]
    fn an_offer_needs_the_components_identity_version_and_host() {
        let good = offer(Part::Left, "v26.03.10.01");
        let found = feed::candidate(&good, Part::Left).unwrap().unwrap();
        assert_eq!(found.version, "260310A");
        let changes = [
            ("terminalId", json!(true)),
            ("terminalId", json!(63)),
            ("terminalId", json!(62.0)),
            ("packageEname", json!("other")),
            ("updateType", json!(true)),
            ("updateType", json!(1)),
            ("versionCode", json!("invalid")),
            ("packageUrl", json!("https://evil.example/legion/x.bin")),
            ("packageUrl", json!(null)),
        ];
        for (key, value) in changes {
            let mut body = good.clone();
            body["data"][0][key] = value.clone();
            let found = feed::candidate(&body, Part::Left);
            assert!(found.is_err(), "{key} {value}");
        }
        let twice = json!([good["data"][0], good["data"][0]]);
        for body in [
            json!([]),
            json!({"code": true, "data": null}),
            json!({"code": 200, "data": []}),
            json!({"code": 200, "data": twice}),
            json!({"code": 201, "data": []}),
            json!({"code": 201, "data": good["data"]}),
        ] {
            assert!(feed::candidate(&body, Part::Left).is_err(), "{body}");
        }
        let none = json!({"code": 201, "data": null});
        assert_eq!(feed::candidate(&none, Part::Left).unwrap(), None);
    }

    #[test]
    fn the_service_is_used_only_while_it_is_the_reviewed_one() {
        let model = "Legion Go 8ASP2";
        assert_eq!(feed::region(&bootstrap(), model).unwrap(), "PL");
        assert!(feed::region(&bootstrap(), "Legion Go 8APU1").is_err());
        for (key, value) in [
            ("gameDomain", json!("http://127.0.0.1")),
            ("areaCode", json!("../")),
            ("extend", json!({})),
        ] {
            let mut body = bootstrap();
            body["data"][key] = value;
            assert!(feed::region(&body, model).is_err(), "{key}");
        }
        let error = json!({"code": 500, "data": bootstrap()["data"]});
        assert!(feed::region(&error, model).is_err());
    }

    #[test]
    fn each_go_2_asks_for_its_own_firmware_and_tells_nothing_else() {
        run(async {
            for (product, name) in [("83N0", "Legion+Go+8ASP2"), ("83N1", "Legion+Go+8AHP2")] {
                let page = Page::closed();
                let root = &page.fakes.root;
                root.write("sys/class/dmi/id/product_name", product);
                let version = name.replace('+', " ");
                root.write("sys/class/dmi/id/product_version", &version);
                page.fakes.core.start().await;
                assert_eq!(page.step("firmware_check").await["phase"], "available");
                let asked = page.world().asked.clone();
                assert_eq!(asked.len(), 4);
                for url in &asked[1..] {
                    let query = format!("?modelName={name}&sn=&countryCode=PL&packageCode=");
                    assert!(url.contains(&query), "{url}");
                    assert!(url.ends_with("&packageVer=v00.00.00.00"), "{url}");
                }
            }
        });
    }

    #[test]
    fn server_errors_and_timeouts_are_tried_again() {
        run(async {
            let page = Page::new().await;
            page.answers("base", [http(500, "")]);
            page.answers("right", [broken("the server took too long")]);
            page.answers(
                "receiver",
                [broken("the connection dropped before the end")],
            );
            let began = Instant::now();
            assert_eq!(page.step("firmware_check").await["phase"], "available");
            assert_eq!(page.world().asked.len(), 7);
            assert!(began.elapsed() < Duration::from_secs(3));
        });
    }

    #[test]
    fn a_service_that_stays_down_ends_the_check_in_its_time() {
        run(async {
            let page = Page::new().await;
            page.answers("base", (0..1000).map(|_| http(503, "")));
            let began = Instant::now();
            let status = page.step("firmware_check").await;
            let text = "Lenovo's service has a problem (HTTP 503). Try again later.";
            assert_eq!(status["error"], text);
            let took = began.elapsed().as_secs();
            assert!((80..=85).contains(&took), "{took}");
        });
    }

    /// 2.5.0 said "The Lenovo firmware check did not complete." to all of these, and the log had no reason.
    #[test]
    fn each_failure_has_its_own_text_and_its_reason_in_the_log() {
        let companion = "check for a Companion update";
        let offline = "Lenovo could not be reached. Check the internet connection";
        let cases = [
            (broken("[Errno -3] name resolution"), offline),
            (broken("invalid certificate"), "date and time"),
            (http(404, ""), "(HTTP 404)"),
            (http(404, ""), companion),
            (
                broken("the server redirected the request"),
                "Lenovo redirected the",
            ),
            (ok("not json"), companion),
            (ok(r#"{"code":200,"code":201}"#), companion),
            (ok(r#"{"code":NaN}"#), companion),
            (ok("{}"), companion),
        ];
        run(async {
            for (answer, text) in cases {
                let page = Page::new().await;
                let reason = match &answer {
                    Err(e) => e.message.clone(),
                    Ok(answer) => format!("HTTP {}", answer.status),
                };
                page.answers("base", [answer]);
                let status = page.step("firmware_check").await;
                assert_eq!(status["phase"], "failed");
                let error = status["error"].as_str().unwrap();
                assert!(error.contains(text), "{error}");
                assert_eq!(page.world().asked.len(), 1, "final: {error}");
                if !reason.contains("200") {
                    let event = page.event("catalog_request_failed");
                    assert_eq!(event["context"]["reason"], reason);
                }
                let failed = page.event("step_failed");
                assert_eq!(failed["context"]["stage"], "check");
            }
        });
    }

    /// feed.rs tells some failures of dk::net only by their words, so the version built with has to say them.
    #[test]
    fn the_words_a_failure_is_told_by_are_those_of_the_library() {
        // cargo names itself to the tests it runs; a test program started by hand cannot ask for the source
        let Some(cargo) = std::env::var_os("CARGO") else {
            return;
        };
        let listed = std::process::Command::new(cargo)
            .args(["metadata", "--format-version=1", "--locked"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap();
        let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
        let mut packages = listed["packages"].as_array().unwrap().iter();
        let library = packages.find(|package| package["name"] == "deckykit");
        let manifest = Path::new(library.unwrap()["manifest_path"].as_str().unwrap());
        let source = std::fs::read_to_string(manifest.with_file_name("src/net.rs")).unwrap();
        for words in [
            "the server redirected the request",
            "the server took too long",
            "the connection dropped before the end",
            "timed out",
            "[Errno {code}]",
            "cancelled",
        ] {
            assert!(source.contains(&format!("\"{words}")), "{words}");
        }
    }

    #[test]
    fn answers_and_images_are_taken_up_to_their_limits() {
        run(async {
            let catalog = |size: usize| {
                let mut answer = bootstrap().to_string().into_bytes();
                answer.resize(size, b' ');
                ok(answer)
            };
            for (size, phase) in [(128 << 10, "available"), ((128 << 10) + 1, "failed")] {
                let page = Page::new().await;
                page.answers("base", [catalog(size)]);
                assert_eq!(page.step("firmware_check").await["phase"], phase, "{size}");
            }
            for (size, phase) in [(1 << 20, "downloaded"), ((1 << 20) + 1, "failed")] {
                let page = Page::new().await;
                page.step("firmware_check").await;
                page.answers("left.bin", [ok(signed_of(size))]);
                let status = page.step("firmware_download").await;
                assert_eq!(status["phase"], phase, "{size}");
            }
        });
    }

    #[test]
    fn a_download_fails_with_its_reason_and_can_begin_again() {
        run(async {
            let encoded = Ok(Response {
                status: 200,
                headers: vec![("content-encoding".into(), "gzip".into())],
                body: files()[1].clone(),
            });
            let mut changed = files()[1].clone();
            changed[250] ^= 1;
            for (answer, text) in [
                (http(404, ""), "(HTTP 404)"),
                (http(302, ""), "(HTTP 302)"),
                (encoded, "invalid firmware file data"),
                (ok("short"), "unexpected firmware size"),
                (ok(vec![0; 579]), "unexpected firmware size"),
                (ok(vec![0; 580]), "belongs to a different component"),
                (ok(changed), "signature is not valid"),
                (broken("could not connect"), "could not be reached"),
            ] {
                let page = Page::new().await;
                page.step("firmware_check").await;
                page.answers("right.bin", [answer]);
                let status = page.step("firmware_download").await;
                assert_eq!(status["phase"], "failed");
                let error = status["error"].as_str().unwrap();
                assert!(error.contains(text), "{error}");
                assert_eq!(page.event("step_failed")["context"]["stage"], "download");
                assert_eq!(status["token"], "");
                assert!(page.firmware().state.borrow().images.is_none());
                assert_eq!(page.step("firmware_check").await["phase"], "available");
                let status = page.step("firmware_download").await;
                assert_eq!(status["phase"], "downloaded");
            }
        });
    }
}

mod console {
    use super::*;

    #[test]
    fn writing_needs_a_charger_or_thirty_percent_of_the_consoles_battery() {
        let power = |supplies: &[(&str, &[(&str, &str)])]| {
            let root = Scratch::new();
            root.write("sys/class/power_supply/.keep/type", "Other");
            for (name, values) in supplies {
                for (key, value) in *values {
                    let path = format!("sys/class/power_supply/{name}/{key}");
                    root.write(&path, &format!("{value}\n"));
                }
            }
            hw::console_power(&root.root()).is_ok()
        };
        type Supply = &'static [(&'static str, &'static str)];
        const LOW: Supply = &[("type", "Battery"), ("capacity", "29")];
        const ENOUGH: Supply = &[("type", "Battery"), ("capacity", "30")];
        const FULL: Supply = &[("type", "Battery"), ("capacity", "100")];
        let system: Supply = &[("type", "Battery"), ("capacity", "80"), ("scope", "System")];
        let pad: Supply = &[("type", "Battery"), ("capacity", "90"), ("scope", "Device")];
        let pad_usb: Supply = &[("type", "USB"), ("online", "1"), ("scope", "Device")];
        assert!(power(&[("BAT0", ENOUGH)]));
        assert!(power(&[("BAT0", FULL)]));
        assert!(power(&[("BAT1", system)]));
        for kind in ["Mains", "USB", "USB_C", "USB_PD"] {
            assert!(power(&[
                ("BAT0", LOW),
                ("x", &[("type", kind), ("online", "1")])
            ]));
            assert!(!power(&[
                ("BAT0", LOW),
                ("x", &[("type", kind), ("online", "0")])
            ]));
        }
        assert!(!power(&[("BAT0", LOW), ("pad", pad)]));
        assert!(!power(&[("BAT0", LOW), ("pad", pad_usb)]));
        assert!(!power(&[("BAT0", FULL), ("BAT1", FULL)]));
        assert!(!power(&[("hidpp_battery", FULL)]));
        assert!(!power(&[("BAT", FULL)]));
        assert!(!power(&[("BATT", FULL)]));
        // something else that is "online", and a charger that does not say
        assert!(!power(&[
            ("BAT0", LOW),
            ("x", &[("type", "Wireless"), ("online", "1")])
        ]));
        assert!(power(&[("BAT0", ENOUGH), ("x", &[("type", "Mains")])]));
        // 32 supplies with `.keep`, then one more
        let others = Vec::from_iter((0..31).map(|n| format!("x{n}")));
        let mut many: Vec<(&str, Supply)> = others
            .iter()
            .map(|name| (&**name, &[("type", "Other")] as Supply))
            .collect();
        many[0] = ("BAT0", ENOUGH);
        assert!(power(&many));
        many.push(("y", &[("type", "Other")]));
        assert!(!power(&many));
        assert!(!power(&[]));
        assert!(!power(&[(
            "BAT0",
            &[("type", "Battery"), ("capacity", "x")]
        )]));
    }

    #[test]
    fn the_pads_have_to_be_attached_and_the_written_one_charged() {
        let both = [Part::Left, Part::Right, Part::Receiver];
        let check = |levels: Value, parts: &[Part], written| {
            let result = hw::pad_power(&levels, parts, written);
            result.err().map(|e| e.message().to_owned())
        };
        let on = |left: Value, right: Value| pads(left, right, "attached", "attached");
        assert_eq!(check(on(json!(30), json!(30)), &both, false), None);
        assert_eq!(check(on(json!(5), json!(30)), &[Part::Right], false), None);
        let low = "Left controller: attach it to the console and charge it to at least 30%. Nothing was installed.";
        for level in [json!(29), json!(null), json!(true), json!(99.5)] {
            assert_eq!(check(on(level, json!(90)), &both, false).unwrap(), low);
        }
        for levels in [
            pads(json!(90), json!(90), "attached", "detached"),
            pads(json!(90), json!(90), "", "attached"),
            Value::Null,
        ] {
            let text = check(levels, &[Part::Receiver], true).unwrap();
            assert_eq!(
                text,
                "Attach both controllers to check or install firmware updates. Components already updated keep their new \
                 firmware; check again to finish."
            );
        }
    }

    #[test]
    fn fwupd_has_to_list_each_controller_once_as_updatable() {
        let good = listing(&strings(OLD));
        let found = hw::listed(good.to_string().as_bytes()).unwrap();
        assert_eq!(found.each_ref().map(|d| d.id.as_str()), IDS);
        assert_eq!(found.each_ref().map(|d| d.version.as_str()), OLD);
        let mut twice = good.clone();
        let row = twice["Devices"][1].clone();
        twice["Devices"].as_array_mut().unwrap().push(row);
        let change = |key: &str, value: Value| {
            let mut answer = good.clone();
            answer["Devices"][0][key] = value;
            answer
        };
        for answer in [
            twice,
            change("Flags", json!(["internal"])),
            change("Plugin", json!("other")),
            change("DeviceId", json!("../x")),
            change("DeviceId", json!("x".repeat(40))),
            change("DeviceId", json!("abc")),
            change("Version", json!(null)),
            json!({"Devices": []}),
            json!({}),
            json!("not a list"),
        ] {
            assert!(hw::listed(answer.to_string().as_bytes()).is_err());
        }
        assert!(hw::listed(b"not json").is_err());
    }

    #[test]
    fn a_list_of_a_failed_fwupdmgr_is_not_taken() {
        run(async {
            let page = Page::closed();
            let good = listing(&strings(OLD));
            for (code, taken) in [(0, true), (1, false)] {
                page.world().listing = Some((code, good.clone()));
                let found = hw::fwupd_devices(&page.hw).await;
                assert_eq!(found.is_ok(), taken, "{code}");
            }
        });
    }

    /// Only the device's own files are looked for: there is none here, and that is an answer.
    #[test]
    fn the_pads_are_asked_on_a_known_console_only() {
        let root = Scratch::go2();
        let levels = RealHw.pads(&env(&root));
        assert!(levels.is_object(), "{levels}");
        assert!(hw::pads_attached(&levels).is_err());
        root.write("sys/class/dmi/id/product_name", "83Z9");
        assert_eq!(RealHw.pads(&env(&root)), Value::Null);
    }

    /// Each of them is refused before anything is connected.
    #[test]
    fn a_request_keeps_its_limits_and_its_cancel() {
        run(async {
            let cancel = Cancel::new();
            cancel.cancel();
            let get = async |limit, seconds| {
                let get = Get {
                    url: "https://127.0.0.1/x.bin",
                    host: "127.0.0.1",
                    limit,
                    deadline: Duration::from_secs(seconds),
                    cancel: &cancel,
                };
                RealHw.get(&get).await.unwrap_err().message
            };
            assert_eq!(get(1, 1).await, "cancelled");
            assert!(get(0, 1).await.starts_with("limit must be"));
            assert!(get(1, 0).await.starts_with("deadline must be"));
        });
    }

    #[test]
    fn another_updater_is_seen_among_the_processes() {
        let root = Scratch::new();
        root.write("proc/12/comm", "bash\n");
        assert!(!RealHw.busy(&root.root()));
        root.write("proc/13/comm", "fwupdmgr\n");
        assert!(RealHw.busy(&root.root()));
    }

    /// A program that ignores SIGTERM is not waited for longer than it may take.
    #[test]
    fn a_tool_that_does_not_end_is_given_up_after_its_time() {
        struct Runs;
        impl Tool for Runs {
            fn ended(&mut self) -> Option<i32> {
                None
            }
            fn terminate(&mut self) {}
            fn kill(&mut self) {}
        }
        run(async {
            // between two looks at it, as on a real clock
            let limit = POLL * 2 + POLL / 2;
            let mut tool = Runs;
            let given_up = ends_within(&mut tool, limit);
            let given_up = tokio::time::timeout(Duration::from_secs(60), given_up).await;
            assert_eq!(given_up, Ok(false));
        });
    }

    #[cfg(unix)]
    mod linux {
        use super::*;
        use std::os::unix::fs::{MetadataExt, symlink};

        /// The sysfs of a docked Legion Go 2; `change` spoils a file, `second` adds another receiver interface.
        fn tree(change: Option<(&str, &str)>, driver: &str, second: bool) -> Scratch {
            let root = Scratch::go2();
            let usb = "sys/devices/pci/usb3/3-1";
            root.write(&format!("{usb}/idVendor"), "17ef\n");
            root.write(&format!("{usb}/idProduct"), "61eb\n");
            for folder in ["usb/devices", "hid/devices", "hid/drivers/hid-multitouch"] {
                std::fs::create_dir_all(root.0.join("sys/bus").join(folder)).unwrap();
            }
            let link = |target: &str, name: &str| {
                symlink(root.0.join(target), root.0.join(name)).unwrap();
            };
            link(usb, "sys/bus/usb/devices/3-1");
            root.write(&format!("sys/bus/hid/drivers/{driver}/bind"), "");
            for (index, owner) in [(1, "hid-multitouch"), (2, driver), (3, driver)] {
                let name = format!("0003:17EF:61EB.000{index}");
                let node = format!("{usb}/3-1:1.{index}/{name}");
                std::fs::create_dir_all(root.0.join(&node)).unwrap();
                link(
                    &format!("sys/bus/hid/drivers/{owner}"),
                    &format!("{node}/driver"),
                );
                link(&node, &format!("sys/bus/hid/devices/{name}"));
                if index == 2 || (index == 3 && second) {
                    for (folder, version) in [
                        (".", "260422a"),
                        ("left_handle", "260310a"),
                        ("right_handle", "260310a"),
                    ] {
                        root.write(&format!("{node}/{folder}/firmware_version"), version);
                        root.write(&format!("{node}/{folder}/hardware_generation"), "2\n");
                    }
                    if let Some((file, text)) = change {
                        root.write(&format!("{node}/{file}"), text);
                    }
                }
            }
            root
        }

        #[test]
        fn the_drivers_versions_are_read_only_from_the_supported_controllers() {
            let read = |root: &Scratch| hw::installed_versions(&root.root());
            let good = tree(None, "hid-lenovo-go", false);
            // Lenovo's other devices, and another maker's with the same number
            for (name, vendor, product) in [("4-1", "17ef", "6047"), ("5-1", "046d", "61eb")] {
                let folder = format!("sys/bus/usb/devices/{name}");
                good.write(&format!("{folder}/idVendor"), vendor);
                good.write(&format!("{folder}/idProduct"), product);
            }
            assert_eq!(read(&good).unwrap(), strings(OLD));
            good.write("sys/class/dmi/id/product_name", "83N1");
            assert!(read(&good).is_err(), "83N1 with the name of 83N0");
            assert!(read(&tree(None, "hid-generic", false)).is_err());
            assert!(read(&tree(None, "hid-lenovo-go", true)).is_err());
            for (file, text) in [
                ("hardware_generation", "1"),
                ("left_handle/hardware_generation", "1"),
                ("right_handle/firmware_version", "0"),
                ("left_handle/firmware_version", "261399a"),
            ] {
                let root = tree(Some((file, text)), "hid-lenovo-go", false);
                assert!(read(&root).is_err(), "{file}");
            }
        }

        #[test]
        fn fwupds_file_is_new_private_and_behind_no_link() {
            let root = Scratch::new();
            root.write("run/any", "");
            root.write("elsewhere/legion-go2-controllers.bin", "mine");
            let place = root.0.join("run/legiongo2companion-firmware");
            symlink(root.0.join("elsewhere"), &place).unwrap();
            let folder = Folder::create(&root.root(), b"new").unwrap();
            assert_eq!(root.read("elsewhere/legion-go2-controllers.bin"), "mine");
            let mode = |path: &Path| std::fs::symlink_metadata(path).unwrap().mode() & 0o177777;
            assert_eq!(mode(&place), 0o040700);
            assert_eq!(mode(&folder.container), 0o100600);
            assert_eq!(std::fs::read(&folder.container).unwrap(), b"new");
            let folder = Folder::create(&root.root(), b"again").unwrap();
            assert_eq!(std::fs::read(&folder.container).unwrap(), b"again");
            Folder::remove(&root.root()).unwrap();
            assert!(!place.exists());
            std::fs::write(&place, "a file").unwrap();
            Folder::create(&root.root(), b"new").unwrap();
            assert_eq!(mode(&place), 0o040700);
        }

        #[test]
        fn a_folder_that_cannot_be_looked_at_is_not_taken_for_removed() {
            let root = Scratch::new();
            Folder::remove(&root.root()).unwrap(); // there is none
            root.write("run", "a file in the place of the folder");
            assert!(Folder::remove(&root.root()).is_err());
        }

        /// A program in the place of fwupdtool: a script given to the shell, because a file just written cannot run while
        /// a child of another test still holds it open.
        fn program(root: &Scratch, script: &str) -> Box<dyn Tool> {
            let log = root.0.join("log");
            RealHw.start(&["/bin/sh", "-c", script], &log).unwrap()
        }

        fn wait(what: impl Fn() -> bool) {
            for _ in 0..500 {
                if what() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("not within 5 s");
        }

        #[test]
        fn a_write_goes_on_when_companion_lets_go_of_it() {
            let root = Scratch::new();
            let go = root.0.join("go");
            let script = format!(
                "echo $$ $(ps -o pgid= -p $$)\nwhile [ ! -e '{0}' ]; do sleep 0.01; done\necho done",
                go.display()
            );
            let tool = program(&root, &script);
            let log = root.0.join("log");
            let said = || std::fs::read_to_string(&log).unwrap();
            wait(|| said().ends_with('\n'));
            drop(tool);
            let first = said();
            let ids: Vec<&str> = first.split_whitespace().collect();
            assert_eq!(
                ids[0], ids[1],
                "a signal to Companion's group is not for it"
            );
            std::fs::write(&go, "").unwrap();
            wait(|| said().contains("done"));
        }

        #[test]
        fn a_tool_reports_how_it_ended() {
            let root = Scratch::new();
            let end = |tool: &mut dyn Tool| {
                for _ in 0..500 {
                    if let Some(code) = tool.ended() {
                        return code;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                panic!("not within 5 s");
            };
            assert_eq!(end(&mut *program(&root, "exit 3")), 3);
            let mut tool = program(&root, "exec sleep 60");
            assert_eq!(tool.ended(), None);
            tool.terminate();
            assert_eq!(end(&mut *tool), -15);
            let mut tool = program(&root, "exec sleep 60");
            tool.kill();
            assert_eq!(end(&mut *tool), -9);
        }
    }
}

mod steps {
    use super::*;

    #[test]
    fn the_status_is_answered_before_and_without_everything() {
        run(async {
            let page = Page::closed();
            let status = page.call("firmware_get_status").await.unwrap();
            let component = |part: Part| {
                json!({"id": part.id(), "label": part.label(), "installed": "", "available": "", "newer": false,
                    "downloaded": false})
            };
            assert_eq!(
                status,
                json!({
                    "phase": "idle",
                    "message": "Check Lenovo for controller firmware updates.",
                    "error": "",
                    "component": "",
                    "install_enabled": true,
                    "install_reason": "",
                    "checked_at": "",
                    "token": "",
                    "components": Part::ALL.map(component),
                })
            );
            assert!(page.world().asked.is_empty());
            page.fakes.core.start().await;
            page.fakes.core.unload().await;
            page.call("firmware_get_status").await.unwrap();
        });
    }

    #[test]
    fn a_check_shows_what_is_newer() {
        run(async {
            let page = Page::new().await;
            page.world().installed[1] = NEW[1].into();
            let status = page.call("firmware_check").await.unwrap();
            assert_eq!(status["phase"], "checking");
            let status = page.ended().await;
            assert_eq!(status["phase"], "available");
            assert_eq!(each(&status, "installed"), [OLD[0], NEW[1], OLD[2]]);
            assert_eq!(each(&status, "available"), NEW);
            assert_eq!(each(&status, "newer"), [true, false, true]);
            assert_eq!(status["token"], "");
            let time = status["checked_at"].as_str().unwrap();
            assert_eq!(time.len(), 32, "{time}");
            assert!(time.ends_with("+00:00"));
            assert_eq!(page.event("check_finished")["context"]["count"], 2);
            page.world().installed = strings(NEW);
            assert_eq!(page.step("firmware_check").await["phase"], "up_to_date");
            page.world().installed[0] = "270101A".into();
            assert_eq!(page.step("firmware_check").await["phase"], "up_to_date");
        });
    }

    #[test]
    fn a_check_needs_three_offers_and_quiet_controllers() {
        run(async {
            let page = Page::new().await;
            page.answers("right", [ok(r#"{"code":201,"data":null}"#)]);
            let error = page.step("firmware_check").await["error"].clone();
            assert!(error.as_str().unwrap().contains("for all controller"));
            page.world().reads = [Ok(strings(OLD)), Ok(strings(NEW))].into();
            let error = page.step("firmware_check").await["error"].clone();
            let text = "Controller versions changed during the check. Check again.";
            assert_eq!(error, text);
            page.world().reads = [Err(Error::os(None, "/sys/secret"))].into();
            let error = page.step("firmware_check").await["error"].clone();
            assert_eq!(error, "The firmware step did not complete. Check again.");
            page.world().asked.clear();
            page.world().busy = true;
            let error = page.step("firmware_check").await["error"].clone();
            let text = "Another firmware update is running. Try again when it finishes.";
            assert_eq!(error, text);
            assert!(page.world().asked.is_empty());
        });
    }

    #[test]
    fn a_check_offers_a_release_newer_than_the_known_ones() {
        run(async {
            let page = Page::new().await;
            page.answers(
                "right",
                [ok(offer(Part::Right, "v26.12.01.01").to_string())],
            );
            assert_eq!(page.step("firmware_check").await["phase"], "available");
        });
    }

    #[test]
    fn check_and_download_need_both_pads() {
        run(async {
            let text = "Attach both controllers to check or install firmware updates.";
            let detached = pads(json!(90), json!(90), "detached", "attached");
            let page = Page::new().await;
            let attached = std::mem::replace(&mut page.world().pads, detached.clone());
            assert_eq!(page.call("firmware_check").await.unwrap_err(), text);
            assert_eq!(page.status()["phase"], "idle");
            page.world().pads = attached;
            page.step("firmware_check").await;
            page.world().pads = detached;
            assert_eq!(page.call("firmware_download").await.unwrap_err(), text);
            assert_eq!(page.status()["phase"], "available");
        });
    }

    #[test]
    fn a_download_needs_a_fresh_check() {
        run(async {
            let page = Page::new().await;
            let text = "This step is not available now. Check for updates again.";
            assert_eq!(page.call("firmware_download").await.unwrap_err(), text);
            page.step("firmware_check").await;
            let status = page.step("firmware_download").await;
            assert_eq!(status["phase"], "downloaded");
            assert_eq!(each(&status, "downloaded"), [true, true, true]);
            assert_eq!(status["token"].as_str().unwrap().len(), 64);
            assert_eq!(page.world().asked.len(), 7);
            assert_eq!(page.call("firmware_download").await.unwrap_err(), text);
            page.step("firmware_check").await;
            assert_eq!(page.status()["token"], "");
            let clock = &page.fakes.core.env.clock;
            clock.advance(Duration::from_secs(901));
            let old = "The update check is out of date. Check for updates again.";
            assert_eq!(page.call("firmware_download").await.unwrap_err(), old);
            assert_eq!(page.status()["phase"], "failed");
            assert_eq!(page.status()["message"], old);
        });
    }

    #[test]
    fn a_check_is_good_for_fifteen_minutes() {
        run(async {
            let page = Page::new().await;
            page.step("firmware_check").await;
            let clock = &page.fakes.core.env.clock;
            clock.advance(Duration::from_secs(900));
            let status = page.step("firmware_download").await;
            assert_eq!(status["phase"], "downloaded", "{status}");
        });
    }

    #[test]
    fn a_step_that_would_be_refused_for_its_age_is_not_offered() {
        run(async {
            let page = Page::downloaded().await;
            let core = &page.fakes.core;
            let ask = async || {
                let status = core.firmware.call(core, "firmware_get_status", vec![]);
                status.await.unwrap()
            };
            core.env.clock.advance(Duration::from_secs(900));
            assert_eq!(ask().await["phase"], "downloaded");
            core.env.clock.advance(Duration::from_secs(1));
            let status = ask().await;
            assert_eq!(status["phase"], "idle");
            assert_eq!(status["token"], "");
            let old = "The update check is out of date. Check for updates again.";
            assert_eq!(status["message"], old);
            assert_eq!(each(&status, "available"), ["", "", ""]);
            page.step("firmware_check").await;
            assert_eq!(ask().await["phase"], "available");
        });
    }

    #[test]
    fn a_download_shows_the_check_it_goes_on_from_and_a_new_check_nothing_old() {
        run(async {
            let page = Page::new().await;
            page.step("firmware_check").await;
            page.answers("left.bin", [broken("hangs")]);
            let status = page.call("firmware_download").await.unwrap();
            assert_eq!(status["phase"], "downloading");
            assert_eq!(each(&status, "installed"), OLD);
            assert_eq!(each(&status, "available"), NEW);

            let page = Page::downloaded().await;
            page.answers("base", [broken("hangs")]);
            let status = page.call("firmware_check").await.unwrap();
            assert_eq!(status["phase"], "checking");
            assert_eq!(each(&status, "available"), ["", "", ""]);
            assert_eq!(status["token"], "");
        });
    }

    #[test]
    fn a_second_call_watches_the_step_that_runs() {
        run(async {
            let page = Page::new().await;
            page.answers("base", [broken("hangs")]);
            let again = async {
                page.call("firmware_check").await.unwrap();
                page.call("firmware_check").await.unwrap()
            };
            assert_eq!(again.await["phase"], "checking");
            assert_eq!(
                page.call("firmware_download").await.unwrap()["phase"],
                "checking"
            );
            let refused = page.call("firmware_install").await.unwrap_err();
            assert_eq!(refused, "A firmware step is already running.");
        });
    }

    #[test]
    fn a_stop_ends_a_download_at_once() {
        run(async {
            let page = Page::new().await;
            page.step("firmware_check").await;
            page.answers("left.bin", [broken("hangs")]);
            page.call("firmware_download").await.unwrap();
            let began = Instant::now();
            page.firmware().close().await;
            assert!(began.elapsed() < Duration::from_secs(2));
            assert_eq!(page.status()["phase"], "failed");
            page.firmware().close().await;
            let refused = page.call("firmware_check").await.unwrap_err();
            assert_eq!(refused, "The controller updater is closed.");
        });
    }
}

mod install {
    use super::*;

    #[test]
    fn every_newer_component_is_written_in_order_and_confirmed() {
        run(async {
            let page = Page::downloaded().await;
            let status = page.call("firmware_install").await.unwrap();
            assert_eq!(status["phase"], "installing");
            assert!(page.fakes.core.env.shared.paused());
            let status = page.ended().await;
            assert_eq!(status["phase"], "installed", "{status}");
            assert_eq!(page.ran(), "left right receiver");
            let container = image::container(&Part::ALL.map(image)).unwrap();
            assert_eq!(page.world().given, container);
            assert_eq!(each(&status, "installed"), NEW);
            assert_eq!(each(&status, "newer"), [false, false, false]);
            assert_eq!(status["token"], "");
            page.is_clean();
            let ended = page.event("fwupd_finished");
            assert_eq!(ended["context"]["returncode"], 0);
            assert_eq!(ended["context"]["scope"], "left");
            assert_eq!(ended["context"]["duration_ms"], 1500.0); // three looks at it
            assert_eq!(page.event("install_started")["context"]["version"], NEW[0]);
            let refused = page.call("firmware_install").await.unwrap_err();
            assert!(refused.starts_with("This step is not available now."));
        });
    }

    #[test]
    fn what_is_not_newer_is_not_written() {
        run(async {
            let page = Page::new().await;
            page.world().installed = strings([NEW[0], OLD[1], NEW[2]]);
            page.world().pads = pads(json!(5), json!(30), "attached", "attached");
            page.step("firmware_check").await;
            page.step("firmware_download").await;
            // the controllers come back slowly after the write
            let now = strings([NEW[0], OLD[1], NEW[2]]);
            let away = || Err(refuse("The supported controllers are not connected."));
            page.world().reads = [Ok(now.clone()), away(), Ok(now), away()].into();
            assert_eq!(page.step("firmware_install").await["phase"], "installed");
            assert_eq!(page.ran(), "right");
        });
    }

    #[test]
    fn only_the_confirmed_download_is_installed() {
        run(async {
            let page = Page::downloaded().await;
            let text =
                "The confirmed update no longer matches the download. Check for updates again.";
            for token in [json!(""), json!("x"), json!(null), json!(1)] {
                let refused = page.fakes.call("firmware_install", vec![token]).await;
                assert_eq!(refused.unwrap_err(), text);
            }
            let old = page.status()["token"].clone();
            page.step("firmware_check").await;
            page.step("firmware_download").await;
            assert_ne!(page.status()["token"], old);
            let refused = page.fakes.call("firmware_install", vec![old]).await;
            assert_eq!(refused.unwrap_err(), text);
            assert_eq!(page.ran(), "");
            assert_eq!(page.status()["phase"], "downloaded");
            page.is_clean();
        });
    }

    #[test]
    fn the_kill_switch_stops_installing_only() {
        run(async {
            let page = Page::downloaded().await;
            page.firmware().install_enabled.set(false);
            let refused = page.call("firmware_install").await.unwrap_err();
            assert_eq!(refused, INSTALL_DISABLED);
            assert_eq!(page.status()["install_reason"], INSTALL_DISABLED);
            assert_eq!(page.status()["install_enabled"], false);
            assert_eq!(page.step("firmware_check").await["phase"], "available");
            assert_eq!(page.ran(), "");
        });
    }

    #[test]
    fn low_power_refuses_before_anything_and_keeps_the_download() {
        run(async {
            let page = Page::downloaded().await;
            page.battery(29);
            let refused = page.call("firmware_install").await.unwrap_err();
            let text = "Connect power or charge the console to at least 30%.";
            assert_eq!(refused, text);
            page.battery(90);
            let low = pads(json!(29), json!(90), "attached", "attached");
            let charged = std::mem::replace(&mut page.world().pads, low);
            let refused = page.call("firmware_install").await.unwrap_err();
            assert!(
                refused.starts_with("Left controller: attach it"),
                "{refused}"
            );
            page.world().pads = charged;
            let supplies = page.fakes.root.0.join("sys/class/power_supply");
            std::fs::remove_file(supplies.join("BAT0/type")).unwrap();
            let refused = page.call("firmware_install").await.unwrap_err();
            let text = "Console power could not be read. Nothing was installed.";
            assert_eq!(refused, text);
            page.is_clean();
            page.battery(90);
            assert_eq!(page.step("firmware_install").await["phase"], "installed");
        });
    }

    /// Everything that is looked at again right before the write.
    #[test]
    fn what_changed_since_the_download_refuses_the_write() {
        type Change = fn(&Page);
        let cases: [(Change, &str); 8] = [
            (
                |page| page.world().busy = true,
                "Another firmware update is running. Try again when it finishes.",
            ),
            (
                |page| page.world().installed[2] = "260101A".into(),
                "Controller versions changed before installation. Check again.",
            ),
            (
                |page| page.world().listing = Some((0, listing(&strings(NEW)))),
                "fwupd and the controller driver report different versions. Check again.",
            ),
            (
                |page| page.world().listing = Some((1, json!({}))),
                "fwupd did not list the controllers.",
            ),
            (
                |page| page.world().listing = Some((0, json!({"Devices": []}))),
                "fwupd does not list the controllers as updatable.",
            ),
            (
                |page| std::fs::remove_file(page.fakes.root.0.join("usr/bin/fwupdtool")).unwrap(),
                "fwupd is not available on this system. Nothing was installed.",
            ),
            (
                |page| {
                    let error = Err(refuse("The supported controllers are not connected."));
                    page.world().reads = [error].into();
                },
                "The supported controllers are not connected.",
            ),
            (
                |page| page.fakes.core.closing().request(),
                "Companion is stopping. Check again to finish the update.",
            ),
        ];
        run(async {
            for (change, text) in cases {
                let page = Page::downloaded().await;
                let token = page.status()["token"].as_str().unwrap().to_owned();
                change(&page);
                let core = &page.fakes.core;
                page.firmware().install(core, &token).await.unwrap();
                let status = page.ended().await;
                assert_eq!(status["phase"], "failed");
                assert_eq!(status["error"], text);
                assert_eq!(page.ran(), "");
                page.is_clean();
            }
        });
    }

    #[test]
    fn a_file_changed_behind_companion_is_not_written() {
        run(async {
            let page = Page::downloaded().await;
            let file = page.folder().join("legion-go2-controllers.bin");
            page.world().writes = [Write::Works(3)].into();
            page.call("firmware_install").await.unwrap();
            while page.ran() != "left" {
                tokio::time::sleep(POLL).await;
            }
            let mut bytes = std::fs::read(&file).unwrap();
            bytes[500] ^= 1;
            std::fs::write(&file, bytes).unwrap();
            let status = page.ended().await;
            assert_eq!(status["error"], "Firmware changed after validation.");
            assert_eq!(page.ran(), "left");
            page.is_clean();
        });
    }

    #[test]
    fn a_pad_taken_off_between_two_writes_says_what_is_done() {
        run(async {
            let page = Page::downloaded().await;
            page.call("firmware_install").await.unwrap();
            while page.ran() != "left" {
                tokio::time::sleep(POLL).await;
            }
            page.world().pads = pads(json!(90), json!(90), "attached", "detached");
            let status = page.ended().await;
            let error = status["error"].as_str().unwrap();
            assert!(error.contains("Components already updated keep"), "{error}");
            assert_eq!(page.ran(), "left");
            page.is_clean();
            page.world().pads = pads(json!(90), json!(90), "attached", "attached");
            page.step("firmware_check").await;
            assert_eq!(each(&page.status(), "newer"), [false, true, true]);
        });
    }

    #[test]
    fn a_failed_write_is_told_logged_and_can_be_repeated() {
        run(async {
            let page = Page::downloaded().await;
            page.world().writes = [Write::Exits(1)].into();
            let status = page.step("firmware_install").await;
            let text = format!("Left controller: fwupd did not complete the update. {RETRY_TEXT}");
            assert_eq!(status["error"], text);
            assert_eq!(page.ran(), "left", "nothing more is written");
            let ended = page.event("fwupd_finished");
            assert_eq!(ended["context"]["returncode"], 1);
            let said = ended.to_string();
            assert!(said.contains(&format!("{}failed", "x".repeat(506))));
            assert!(!said.contains(&"x".repeat(507)));
            page.is_clean();
            page.step("firmware_check").await;
            page.step("firmware_download").await;
            page.world().writes = [Write::NoEffect].into();
            let began = Instant::now();
            let status = page.step("firmware_install").await;
            let text = format!("Left controller did not report the new version. {RETRY_TEXT}");
            assert_eq!(status["error"], text);
            assert_eq!(began.elapsed().as_secs(), 20);
            page.is_clean();
        });
    }

    #[test]
    fn a_write_that_still_talks_is_never_stopped_a_silent_one_is() {
        run(async {
            let write = async |write| {
                let page = Page::downloaded().await;
                page.world().writes = [write].into();
                let began = Instant::now();
                let status = page.step("firmware_install").await;
                let ran = page.ran();
                page.is_clean();
                (status["phase"].clone(), ran, began.elapsed().as_secs())
            };
            // 25 minutes, far beyond the limit for silence
            let (phase, ran, _) = write(Write::Works(3000)).await;
            assert_eq!(
                (phase, &ran[..]),
                (json!("installed"), "left right receiver")
            );
            let (phase, ran, took) = write(Write::Silent).await;
            assert_eq!((phase, &ran[..]), (json!("failed"), "left SIGTERM"));
            assert!((600..605).contains(&took), "{took}");
            let (_, ran, took) = write(Write::Stubborn).await;
            assert_eq!(ran, "left SIGTERM SIGKILL");
            assert!((610..620).contains(&took), "{took}");
            let (_, ran, took) = write(Write::Endless).await;
            assert_eq!(ran, "left SIGTERM");
            assert!((1800..1805).contains(&took), "{took}");
        });
    }

    #[test]
    fn a_stop_does_not_touch_the_running_write_and_begins_no_other() {
        run(async {
            let page = Page::downloaded().await;
            page.world().writes = [Write::Works(100)].into();
            page.call("firmware_install").await.unwrap();
            while page.ran() != "left" {
                tokio::time::sleep(POLL).await;
            }
            let began = Instant::now();
            page.fakes.core.unload().await;
            assert!(began.elapsed() < Duration::from_secs(5), "Decky would kill");
            assert_eq!(page.status()["phase"], "installing");
            assert!(page.fakes.core.env.shared.paused());
            let status = page.ended().await;
            assert_eq!(page.ran(), "left", "no signal, no second write");
            let text = "Companion is stopping. Check again to finish the update.";
            assert_eq!(status["error"], text);
        });
    }

    #[test]
    fn an_install_that_ends_after_the_page_closed_still_reports_it() {
        run(async {
            let page = Page::new().await;
            page.world().installed = strings([OLD[0], NEW[1], NEW[2]]);
            page.step("firmware_check").await;
            page.step("firmware_download").await;
            page.call("firmware_install").await.unwrap();
            page.firmware().close().await;
            let status = page.ended().await;
            assert_eq!(status["phase"], "installed");
            assert_eq!(status["token"], "");
            assert_eq!(each(&status, "installed"), NEW);
        });
    }

    #[test]
    fn a_second_install_is_refused_while_one_runs() {
        run(async {
            let page = Page::downloaded().await;
            let token = page.status()["token"].clone();
            let install = || page.fakes.call("firmware_install", vec![token.clone()]);
            let (first, second) = tokio::join!(install(), install());
            assert_eq!(first.unwrap()["phase"], "installing");
            let text = "A firmware step is already running.";
            assert_eq!(second.unwrap_err(), text);
            assert_eq!(page.ended().await["phase"], "installed");
            assert_eq!(page.ran(), "left right receiver");
        });
    }

    #[test]
    fn the_controller_modules_wait_during_a_write_and_come_back() {
        run(async {
            for (write, phase) in [
                (Write::Works(3), "installed"),
                (Write::Exits(1), "failed"),
                (Write::Panics, "failed"),
            ] {
                let page = Page::downloaded().await;
                page.world().writes = [write].into();
                page.call("firmware_install").await.unwrap();
                let rgb = page.fakes.call("rgb_get_status", vec![]).await;
                let text = "Controller operations are paused for firmware maintenance.";
                assert_eq!(rgb.unwrap_err(), text);
                tokio::time::sleep(Duration::from_secs(5)).await;
                page.world().busy = false;
                assert_eq!(page.ended().await["phase"], phase);
                page.is_clean();
                page.fakes.call("rgb_get_status", vec![]).await.unwrap();
            }
        });
    }

    #[test]
    fn after_a_panic_the_controllers_wait_for_the_fwupdtool_it_left() {
        run(async {
            let page = Page::downloaded().await;
            page.world().writes = [Write::Panics].into();
            page.call("firmware_install").await.unwrap();
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert!(page.fakes.core.env.shared.paused());
            assert!(page.folder().exists(), "it may still read its file");
            page.world().busy = false;
            let status = page.ended().await;
            let text = "The firmware step did not complete. Check again.";
            assert_eq!(status["error"], text);
            page.is_clean();
        });
    }
}
