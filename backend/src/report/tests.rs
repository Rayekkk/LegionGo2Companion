// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod random;

use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use dk::{Error, Value, json};

use super::collect::{self, Context, Facts, SECTIONS, Tools, scrub};
use super::logs::{LogSnapshot, normalize_event, read_events};
use super::program::Finished;
use super::{Once, Report, ec};
use crate::core::testing::{Fakes, Scratch, env, run, vectors};
use crate::core::{Env, Name, Stop};

const USER: &str = "rayuser";
/// What the fake console holds that must never be in a report.
const SECRETS: [&str; 13] = [
    "SERIAL123SECRET",
    "4C4C4544-0000-1111-2222-UUIDSECRET00",
    "BATSERIAL77",
    "USBSERIAL55",
    "ASSETTAG99",
    "aa:bb:cc:dd:ee:ff",
    "12:34:56:78:9A:BC",
    "MyHomeNet",
    USER,
    "PANELSN1",
    "FWSERIAL3",
    "SECRETNAME",
    "BATTSECRET42",
];

/// busctl, iw and pacman answer by their arguments; anything else fails like a missing service.
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, String, Duration)>>,
    reads: Mutex<Vec<(u64, usize)>>,
    late: bool,
    ryzenadj: Option<&'static str>,
    ryzenadj_busy: bool,
    /// Runs when a program does.
    hook: Option<Box<dyn Fn() + Send + Sync>>,
}

impl Tools for Fake {
    fn run(&self, argv: &[&str], lang: &str, limit: Duration) -> Result<Finished, Error> {
        let args = argv.join(" ");
        let call = (args.clone(), lang.to_owned(), limit);
        self.calls.lock().unwrap().push(call);
        if let Some(hook) = &self.hook {
            hook();
        }
        let device = json!({
            "Name": {"type": "s", "data": "Legion Go 2 Controller"},
            "Plugin": {"type": "s", "data": "legion_hid"},
            "Version": {"type": "s", "data": "0x0000041a"},
            "Flags": {"type": "t", "data": 18},
            "Serial": {"type": "s", "data": "FWSERIAL3"},
            "Guid": {"type": "as", "data": ["1234-guid", "5678-guid"]},
            "InstanceIds": {"type": "as", "data": ["USB\\VID_17EF&PID_61EB&SN_FWSERIAL3"]},
        });
        let other = json!({"Name": {"data": "NVMe"}, "Plugin": {"data": "nvme"}});
        let composite = "/org/shadowblip/InputPlumber/CompositeDevice0";
        let out = match args.as_str() {
            _ if self.late => None,
            a if a.ends_with("ryzenadj --info") => self.ryzenadj.map(str::to_owned),
            a if a.contains("InputManager Version") => {
                Some(json!({"type": "s", "data": "0.78.0"}).to_string())
            }
            a if a.contains("DaemonVersion") => Some(json!({"data": "2.0.18"}).to_string()),
            a if a.contains("GetDevices") => Some(json!({"data": [[device, other]]}).to_string()),
            a if a.contains(" tree ") => Some(format!("/org\n{composite}\n{composite}/x\n")),
            a if a.contains("TargetDevices") => {
                let paths = ["mouse0", "gamepad0"].map(|name| format!("/target/{name}"));
                Some(json!({"data": paths}).to_string())
            }
            a if a.contains("/target/mouse0") => Some(json!({"data": "mouse"}).to_string()),
            a if a.contains("/target/gamepad0") => Some(json!({"data": "ds5-edge"}).to_string()),
            a if a.contains(composite) => Some(json!({"data": "Legion Go 2"}).to_string()),
            "/usr/bin/iw phy" => Some(
                "Wiphy phy0\n\tPermanent MAC: 12:34:56:78:9A:BC\n\tSSID: MyHomeNet\n\
                 \t\t\t* 5955.0 MHz [1] (no band yet)\n\tBand 1:\n\t\tFrequencies:\n\
                 \t\t\t* 2412.0 MHz [1] (20.0 dBm)\n\t\t\t* 2484.0 MHz [14] (disabled)\n\
                 \tBand 2:\n\t\t\t* 5180.0 MHz [36] (23.0 dBm)\n\
                 \tBand 4:\n\t\t\t* 5955.0 MHz [1] (disabled)\n"
                    .into(),
            ),
            _ => None,
        };
        Ok(Finished {
            code: (!self.late).then_some(i32::from(out.is_none())),
            stdout: out.unwrap_or_default().into(),
            late: self.late,
            ..Finished::default()
        })
    }
    fn ryzenadj_verified(&self) -> bool {
        self.ryzenadj.is_some()
    }
    fn ryzenadj_lock(&self) -> Option<MutexGuard<'static, ()>> {
        let own: &'static Mutex<()> = Box::leak(Box::default());
        (!self.ryzenadj_busy).then(|| own.lock().unwrap())
    }
    fn memory(&self, _dev_mem: &Path, base: u64, length: usize) -> Result<Vec<u8>, Error> {
        self.reads.lock().unwrap().push((base, length));
        let mut memory: Vec<u8> = (0..length).map(|i| (i * 7 + 1) as u8).collect();
        if length >= 0x84 {
            memory[0x20..0x2C].copy_from_slice(b"BATTSECRET42");
            memory[0x82..0x84].copy_from_slice(b"\xAB\xCD");
        }
        Ok(memory)
    }
}

fn facts() -> Facts {
    let module = |ready: bool, error: String| json!({"applicable": true, "enabled": true, "ready": ready, "error": error});
    Facts {
        version: "3.0.0".into(),
        device: json!({"console": "go2", "model": "83N0", "firmware": true, "power_led": true,
            "controller_driver": true}),
        modules: json!({
            "fan": module(false, format!("Settings in /home/{USER}/.config could not\nbe read")),
            "wifi": module(false, "nmcli could not activate MyHomeNet".into()),
            "tdp": module(true, String::new()),
        }),
        restarts: Some(1),
        caps: Ok(json!({"tdp_available": true, "wmi": false, "min": 5, "max": {"spl": 35}})),
        fan: Ok(
            json!({"supported": true, "beta": false, "error": "", "settings": {"enabled": false},
            "telemetry": {"kind": "telemetry", "ec_version": "1.16", "rpm": 3100, "override": 0, "x": 1}}),
        ),
        user: USER.into(),
        decky_home: None,
    }
}

/// A Go 1: no fan module, so its EC memory is read.
fn go1() -> Facts {
    Facts {
        device: json!({"console": "go1", "model": "83E1"}),
        fan: Ok(json!({"supported": false, "beta": false})),
        ..facts()
    }
}

fn context(root: &Scratch, facts: Facts, tools: &Arc<Fake>) -> Context {
    Context {
        root: root.root(),
        shared: Arc::default(),
        log_dir: root.root().path(crate::diag::LOG_DIR),
        facts,
        deadline: Instant::now() + Duration::from_secs(60),
        stop: Stop::default(),
        tools: tools.clone(),
        dsdt: OnceLock::new(),
    }
}

fn report(root: &Scratch, facts: Facts) -> String {
    collect::collect(&context(root, facts, &Arc::default()))
}

fn bytes(hex: &Value) -> Vec<u8> {
    let hex = hex.as_str().unwrap();
    let byte = |i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap();
    (0..hex.len()).step_by(2).map(byte).collect()
}

fn write_bytes(root: &Scratch, path: &str, data: &[u8]) {
    root.write(path, "");
    std::fs::write(root.0.join(path), data).unwrap();
}

/// The DSDT of the first EC vector: an ERAM window at 0xFE0B0300 with a battery serial and an SMBus buffer.
fn dsdt() -> Vec<u8> {
    bytes(&vectors("report_ec")[0]["dsdt"])
}

/// A log folder only its owner can read, as the reader demands.
fn write_log(root: &Scratch, name: &str, text: &str) {
    let path = format!("{}/{name}", crate::diag::LOG_DIR);
    root.write(&path, text);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &str, mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(root.0.join(path), mode).unwrap()
        };
        mode(crate::diag::LOG_DIR, 0o700);
        mode(&path, 0o600);
    }
}

fn event(ago: i64, level: &str, component: &str, event: &str) -> Value {
    let time = crate::diag::stamp(dk::time::now_secs() - ago, 0);
    json!({"time": time, "level": level, "component": component, "event": event})
}

fn console() -> Scratch {
    let root = Scratch::new();
    for tool in ["busctl", "iw", "pacman"] {
        root.write(&format!("usr/bin/{tool}"), "");
    }
    for (name, value) in [
        ("sys_vendor", "LENOVO"),
        ("product_name", "83N0"),
        ("product_version", "Legion Go 8ASP2"),
        ("bios_version", "RRCN16WW"),
        ("ec_firmware_release", "1.16"),
        ("product_serial", "SERIAL123SECRET"),
        ("board_serial", "SERIAL123SECRET"),
        ("product_uuid", "4C4C4544-0000-1111-2222-UUIDSECRET00"),
        ("chassis_asset_tag", "ASSETTAG99"),
    ] {
        root.write(&format!("sys/class/dmi/id/{name}"), &format!("{value}\n"));
    }
    let release = format!(
        "NAME=\"SteamOS\"\nVERSION_ID=3.8.28\nBUILD_ID=20261001.1\nHOME_URL=\"https://example.invalid/{USER}\"\n"
    );
    root.write("etc/os-release", &release);
    root.write("proc/sys/kernel/osrelease", "6.11.11-valve\n");
    root.write(
        "proc/cpuinfo",
        "processor\t: 0\nmodel name\t: AMD Ryzen Z2 Extreme\n",
    );
    root.write("proc/modules", "lenovo_wmi_other 102400 0 - Live 0x0\n");
    root.write("proc/ioports", "0000-0cf7 : PCI Bus 0000:00\n");
    let firmware = "sys/class/firmware-attributes";
    let limit = format!("{firmware}/lenovo-wmi-other-0/attributes/ppt_pl1_spl");
    for (name, value) in [
        ("type", "integer"),
        ("current_value", "20"),
        ("min_value", "5"),
        ("max_value", "35"),
    ] {
        root.write(&format!("{limit}/{name}"), &format!("{value}\n"));
    }
    root.write(
        &format!("{firmware}/lenovo-wmi-other-0/attributes/AssetTag/current_value"),
        "ASSETTAG99\n",
    );
    root.write(
        &format!("{firmware}/thinklmi/attributes/BootOrder/current_value"),
        "usb\n",
    );
    root.write("sys/firmware/acpi/platform_profile", "balanced\n");
    root.write(
        "sys/firmware/acpi/platform_profile_choices",
        "low-power balanced custom\n",
    );
    for (path, value) in [
        ("BAT0/type", "Battery"),
        ("BAT0/capacity", "80"),
        ("BAT0/status", "Charging"),
        ("BAT0/model_name", "L24D4PG3"),
        ("BAT0/serial_number", "BATSERIAL77"),
        ("BAT0/charge_types", "[Standard] Long_Life"),
        ("ACAD/type", "Mains"),
        ("ACAD/online", "1"),
        ("hid-USBSERIAL55-battery/type", "Battery"),
        ("hid-USBSERIAL55-battery/scope", "Device"),
        ("hid-USBSERIAL55-battery/capacity", "60"),
    ] {
        root.write(&format!("sys/class/power_supply/{path}"), value);
    }
    for (path, value) in [
        ("hwmon7/name", "hid_USBSERIAL55_battery\n"),
        ("hwmon5/name", "lenovo_wmi_other\n"),
        ("hwmon5/fan1_input", "3100\n"),
        ("hwmon5/pwm1_enable", "2\n"),
        ("hwmon6/name", "mt7925_phy0\n"),
    ] {
        root.write(&format!("sys/class/hwmon/{path}"), value);
    }
    for (name, value) in [
        ("idVendor", "17ef"),
        ("idProduct", "61eb"),
        ("product", "Legion Controller"),
        ("bcdDevice", "0101"),
        ("serial", "USBSERIAL55"),
    ] {
        root.write(
            &format!("sys/bus/usb/devices/1-3/{name}"),
            &format!("{value}\n"),
        );
    }
    let edid = bytes(&vectors("report_edid")[0]["edid"]);
    write_bytes(&root, "sys/class/drm/card1-eDP-1/edid", &edid);
    root.write(
        "usr/share/gamescope/scripts/00-gamescope/displays/lenovo.legiongo2.oled.lua",
        "",
    );
    write_bytes(&root, "sys/firmware/acpi/tables/DSDT", &dsdt());
    #[cfg(unix)] // these kernel names cannot exist on Windows
    {
        let hid = "sys/bus/hid/devices/0003:17EF:61EB.0001";
        root.write(
            &format!("{hid}/uevent"),
            "HID_ID=0003:000017EF:000061EB\nHID_NAME=Lenovo Legion Go 2\nHID_UNIQ=aa:bb:cc:dd:ee:ff\n",
        );
        root.write(
            "sys/bus/hid/devices/0003:046D:C52B.0009/uevent",
            "HID_NAME=Foreign Mouse SECRETNAME\n",
        );
        root.write(&format!("{hid}/left_handle/firmware_version"), "0x41a\n");
        root.write(&format!("{hid}/os_mode"), "windows\n");
        root.write("sys/bus/hid/drivers/hid-lenovo-go/x", "");
        let driver = root.0.join("sys/bus/hid/drivers/hid-lenovo-go");
        std::os::unix::fs::symlink(driver, root.0.join(hid).join("driver")).unwrap();
        for (path, value) in [
            ("class/leds/go:rgb:joystick_rings/mode_index", "dynamic\n"),
            ("class/leds/go:rgb:joystick_rings/mode", "custom\n"),
            ("bus/iio/devices/iio:device0/name", "bmi260\n"),
            ("bus/pci/devices/0000:01:00.0/class", "0x028000\n"),
            ("bus/pci/devices/0000:01:00.0/vendor", "0x14c3\n"),
            ("bus/pci/devices/0000:01:00.0/device", "0x0616\n"),
        ] {
            root.write(&format!("sys/{path}"), value);
        }
    }
    root
}

#[test]
fn the_finished_report_has_every_section_and_nothing_private() {
    let root = console();
    let mut private = event(60, "warning", "fan", "control_fault");
    private["context"] = json!({"reason": format!("/home/{USER} MyHomeNet")});
    write_log(&root, "events.jsonl", &format!("{private}\n"));
    for facts in [facts(), go1()] {
        let text = report(&root, facts);
        for secret in SECRETS {
            let found = text.to_lowercase().contains(&secret.to_lowercase());
            assert!(!found, "{secret} in {text}");
        }
        let titles: Vec<&str> = text.lines().filter(|l| l.starts_with("== ")).collect();
        let expected = SECTIONS.iter().chain([&collect::DSDT]);
        let expected: Vec<String> = expected
            .map(|(title, _)| format!("== {title} =="))
            .collect();
        assert_eq!(titles, expected);
    }
    let text = report(&root, facts());
    for expected in [
        "Legion Go Companion device report\nCompanion version: 3.0.0\nCreated: 20",
        collect::PRIVACY_NOTE,
        "product_name: 83N0\nproduct_family: unavailable: not present\n",
        "bios_version: RRCN16WW",
        "ec_firmware_release: 1.16",
        "NAME: SteamOS\nVERSION_ID: 3.8.28\nBUILD_ID: 20261001.1\nVARIANT_ID: not set\nkernel: 6.11.11-valve\n",
        "InputPlumber: 0.78.0\nfwupd: 2.0.18\nCPU: AMD Ryzen Z2 Extreme\n",
        "legion_device: console=go2 model=83N0 firmware=True power_led=True controller_driver=True\n",
        "module fan: applicable=True enabled=True ready=False error=Settings in /home/<user>/.config could not be read\n",
        "module wifi: applicable=True enabled=True ready=False error=(text left out: it can name a network)\n",
        "module tdp: applicable=True enabled=True ready=True\n",
        "InputPlumber restarts for a lost controller (this Companion start): 1\n",
        "TDP: tdp_available=True wmi=False extras=None min=5 std=None max={'spl': 35}\n",
        "Fan: supported=True beta=False control_on=False\nFan self-tested BIOS/EC pairs: RRCN16WW/1.16\n",
        "lenovo-wmi-other-0/ppt_pl1_spl: type=integer; current_value=20; min_value=5; max_value=35\n",
        "platform_profile: balanced\nplatform_profile_choices: low-power balanced custom\n",
        "ACAD: type=Mains online=1\nBAT0: type=Battery charge_types=[Standard] Long_Life capacity=80 \
         status=Charging model_name=L24D4PG3\nperipheral2 type=Battery\n",
        "== RyzenAdj limits ==\nnot installed or not verified",
        "USB 17ef:61eb product=Legion Controller bcdDevice=0101 drivers=none\n",
        "InputPlumber CompositeDevice0: Legion Go 2\n\
         InputPlumber CompositeDevice0 targets: ds5-edge, mouse\n",
        "hwmon5 name=lenovo_wmi_other files=fan1_input,pwm1_enable fan1_input=3100\nhwmon6 name=mt7925_phy0\n\
         hwmon7 name=<removed>\n",
        "conflicting fan drivers: none\nEC ports 0x4E-0x4F claimed by: none\n/dev/port open by: none\n",
        "skipped: the Fan module is on, so the report reads no EC memory beside it\n\
         Fan Control's last EC readings: ec_version=1.16 rpm=3100 override=0\n",
        "card1-eDP-1: manufacturer=LEN product=0x8A3B name=LGO2 OLED\n\
         gamescope display scripts: lenovo.legiongo2.oled.lua\n",
        "Wi-Fi bands: 2.4 GHz, 5 GHz\n", // no channel lists: they name the country
        "Legion Go 2 Controller: plugin=legion_hid version=0x0000041a bootloader=None flags=0x12 \
         guids=1234-guid,5678-guid\n",
        "== Decky plugins ==\nunavailable: Decky's folder is unknown\n",
        "fan.control_fault warning: 1\n",
    ] {
        assert!(text.contains(expected), "{expected} not in {text}");
    }
    for absent in ["NVMe", "2484", "BootOrder"] {
        assert!(!text.contains(absent), "{absent}");
    }
    if cfg!(unix) {
        for expected in [
            "HID 0003:17EF:61EB.0001 name=Lenovo Legion Go 2 driver=hid-lenovo-go\n  left_handle/: firmware_version\n  os_mode\n",
            "LED go:rgb:joystick_rings\n  mode_index: dynamic\nIIO iio:device0: bmi260\n",
            "PCI 0000:01:00.0 14c3:0616 driver=none\n",
        ] {
            assert!(text.contains(expected), "{expected} not in {text}");
        }
        // reading a value of hid-lenovo-go sends a request to the controller: names only
        assert!(!text.contains("0x41a") && !text.contains("windows"));
        assert!(!text.contains("  uevent\n"), "the driver's own files only");
    }
}

#[test]
fn programs_get_fixed_arguments_a_time_limit_and_start_no_service() {
    let root = console();
    let tools = Arc::new(Fake::default());
    collect::collect(&context(&root, facts(), &tools));
    let calls = tools.calls.lock().unwrap();
    assert_eq!(calls.len(), 9);
    for (args, lang, limit) in &*calls {
        assert!(*limit <= collect::COMMAND_LIMIT && lang == "C.UTF-8");
        let bus = args.starts_with("/usr/bin/busctl --system --auto-start=no ");
        assert!(bus || args == "/usr/bin/iw phy", "{args}"); // the running InputPlumber answered: no pacman
    }
}

#[test]
fn an_unknown_console_gets_every_section_and_no_ec_read() {
    let root = Scratch::new();
    root.write("sys/class/dmi/id/product_name", "83Z9\n");
    let tools = Arc::new(Fake::default());
    let text = collect::collect(&context(
        &root,
        Facts {
            device: json!({"console": null, "model": null}),
            modules: json!({"tdp": {"applicable": false, "enabled": true, "ready": true}}),
            restarts: None,
            caps: Err("the module does not apply to this console".into()),
            fan: Err("the module is off".into()),
            ..facts()
        },
        &tools,
    ));
    for expected in [
        "product_name: 83Z9",
        "legion_device: console=None model=None",
        "module tdp: applicable=False enabled=True ready=True",
        "(this Companion start): not watched on this console",
        "TDP: unavailable: the module does not apply to this console",
        "Fan: unavailable: the module is off",
        "InputPlumber: unavailable: pacman is not installed",
        "fwupd: unavailable: busctl is not installed (fwupd may not be running)",
        "EC memory (read-only) ==\nskipped: not a Legion Go console",
        "not filtered) ==\nunavailable: not present",
    ] {
        assert!(text.contains(expected), "{expected} not in {text}");
    }
    assert!(tools.reads.lock().unwrap().is_empty());
}

#[test]
fn slow_programs_and_the_time_limit_leave_the_rest() {
    let root = console();
    let late = Arc::new(Fake {
        late: true,
        ..Fake::default()
    });
    let text = collect::collect(&context(&root, facts(), &late));
    for expected in [
        "InputPlumber: unavailable: timed out",
        "fwupd devices ==\nunavailable: timed out",
        "capacity=80",
        "card1-eDP-1: manufacturer=LEN",
    ] {
        assert!(text.contains(expected), "{expected}");
    }
    let tools = Arc::new(Fake::default());
    let mut over = context(&root, facts(), &tools);
    over.deadline = Instant::now();
    let text = collect::collect(&over);
    let all = SECTIONS.len() + 1;
    let limit = "unavailable: report time limit reached";
    assert_eq!(text.matches(limit).count(), all);
    let stopping = context(&root, facts(), &tools);
    stopping.stop.request();
    let text = collect::collect(&stopping);
    let stopped = "unavailable: Companion is stopping";
    assert_eq!(text.matches(stopped).count(), all);
    assert!(tools.calls.lock().unwrap().is_empty());
    // a stop while it is collected ends it too
    let stop = Stop::default();
    let given = stop.clone();
    let tools = Arc::new(Fake {
        hook: Some(Box::new(move || given.request())),
        ..Fake::default()
    });
    let mut context = context(&root, facts(), &tools);
    context.stop = stop;
    assert_eq!(collect::collect(&context).matches(stopped).count(), all - 1);
    assert_eq!(tools.calls.lock().unwrap().len(), 1);
}

#[test]
fn values_that_run_a_firmware_method_wait_for_the_firmware_lock() {
    let root = console();
    let mut context = context(&root, facts(), &Arc::default());
    let shared = context.shared.clone();
    let read = |context: &Context| {
        let power = collect::power(context).unwrap().join("\n");
        power + "\n" + &collect::fan_sensors(context).unwrap().join("\n")
    };
    let held = shared.firmware(Duration::ZERO).unwrap();
    context.deadline = Instant::now();
    let text = read(&context);
    let busy = "unavailable: The hardware did not answer in time. Try again.";
    for field in ["online", "capacity", "charge_types", "fan1_input"] {
        assert!(text.contains(&format!("{field}={busy}")), "{field}: {text}");
    }
    assert!(text.contains("type=Battery") && text.contains("name=lenovo_wmi_other"));
    let attributes = SECTIONS[3].1(&context).unwrap().join("\n");
    assert!(attributes.contains(&format!("platform_profile: {busy}")));
    drop(held);
    context.deadline = Instant::now() + Duration::from_secs(60);
    assert!(!read(&context).contains("unavailable"));
    let attributes = SECTIONS[3].1(&context).unwrap().join("\n");
    assert!(attributes.contains("current_value=20") && !attributes.contains("unavailable"));
    assert!(shared.firmware(Duration::ZERO).is_ok()); // each read gave it back
}

#[test]
fn ryzenadj_runs_only_verified_with_tdp_on_and_never_holds_it_up() {
    const OUTPUT: &str = "CPU Family: Strix Point\nSMU BIOS Interface Version: 24\n\
        |        Name         |   Value   |     Parameter      |\n\
        | STAPM LIMIT         |    25.000 | stapm-limit        |\n\
        | STAPM VALUE         |     5.432 |                    |\n\
        | PPT LIMIT FAST      |    35.000 | fast-limit         |\n\
        | THM LIMIT CORE      |   100.000 | tctl-temp          |\n";
    let root = Scratch::new();
    let fake = |busy| {
        Arc::new(Fake {
            ryzenadj: Some(OUTPUT),
            ryzenadj_busy: busy,
            ..Fake::default()
        })
    };
    let tools = fake(false);
    let lines = collect::ryzenadj(&context(&root, facts(), &tools)).unwrap();
    let rows = [
        "CPU Family: Strix Point",
        "STAPM LIMIT: 25.000",
        "PPT LIMIT FAST: 35.000",
        "THM LIMIT CORE: 100.000",
    ];
    assert_eq!(lines, rows);
    let calls = std::mem::take(&mut *tools.calls.lock().unwrap());
    assert!(calls[0].0.ends_with("/ryzenadj --info") && calls[0].1 == "C");
    assert!(calls.len() == 1 && calls[0].2 <= collect::RYZENADJ_LIMIT);
    for (enabled, ready) in [(false, true), (true, false)] {
        let mut off = facts();
        off.modules["tdp"] = json!({"applicable": true, "enabled": enabled, "ready": ready});
        let lines = collect::ryzenadj(&context(&root, off, &tools)).unwrap();
        assert_eq!(lines, ["skipped: TDP control is off"]);
    }
    let stopping = context(&root, facts(), &tools);
    stopping.stop.request();
    assert!(collect::ryzenadj(&stopping).is_err());
    assert!(tools.calls.lock().unwrap().is_empty());
    let busy = fake(true);
    let refused = collect::ryzenadj(&context(&root, facts(), &busy)).unwrap_err();
    assert!(refused.message() == "busy" && busy.calls.lock().unwrap().is_empty());
}

/// A RyzenAdj that ends like this.
struct Ends(Option<i32>, &'static str, &'static str);

impl Tools for Ends {
    fn run(&self, _argv: &[&str], _lang: &str, _limit: Duration) -> Result<Finished, Error> {
        Ok(Finished {
            code: self.0,
            stdout: self.1.into(),
            stderr: self.2.into(),
            ..Finished::default()
        })
    }
    fn ryzenadj_verified(&self) -> bool {
        true
    }
    fn ryzenadj_lock(&self) -> Option<MutexGuard<'static, ()>> {
        Fake::default().ryzenadj_lock()
    }
}

#[test]
fn a_failed_ryzenadj_gives_its_reason_or_the_limits_it_printed() {
    let root = Scratch::new();
    let read = |tool: Ends| {
        let mut context = context(&root, facts(), &Arc::default());
        context.tools = Arc::new(tool);
        collect::ryzenadj(&context)
    };
    const OUTPUT: &str = "CPU Family: Strix Point\n| STAPM LIMIT | 25.000 | stapm-limit |\n";
    let lines = read(Ends(Some(1), OUTPUT, "a warning")).unwrap();
    assert_eq!(lines, ["CPU Family: Strix Point", "STAPM LIMIT: 25.000"]);
    for (tool, text) in [
        (Ends(Some(1), "", " no access\n"), "no access"),
        (Ends(Some(3), "", ""), "ryzenadj exited with 3"),
        (Ends(None, "", ""), "ryzenadj exited with -1"),
    ] {
        assert_eq!(read(tool).unwrap_err().message(), text);
    }
}

#[test]
fn empty_values_and_errors_without_a_text_are_named() {
    let root = console();
    root.write("sys/class/power_supply/BAT0/status", "\n");
    let power = collect::power(&context(&root, facts(), &Arc::default())).unwrap();
    assert!(power.join("\n").contains(" status=(empty) "), "{power:?}");
    for (error, reason) in [
        (Error::new("Busy", ""), "Busy"),
        (Error::new("Busy", "Busy"), "Busy"),
        (Error::new("Busy", "odd"), "Busy: odd"),
        (Error::other("odd"), "odd"),
        (Error::os(Some(110), "/sys/x"), "timed out"),
        (Error::os(Some(2), "/sys/x"), "not present"),
    ] {
        assert_eq!(collect::reason(&error), reason);
    }
}

#[test]
fn a_failed_program_is_told_from_a_slow_one() {
    let root = console();
    let mut context = context(&root, facts(), &Arc::default());
    context.tools = Arc::new(Ends(Some(3), "", ""));
    let (_, devices) = SECTIONS
        .iter()
        .find(|(name, _)| *name == "fwupd devices")
        .unwrap();
    let refused = devices(&context).unwrap_err();
    assert_eq!(refused.message(), "busctl exited with 3");
}

#[test]
fn only_a_peripherals_battery_loses_its_name() {
    let root = Scratch::new();
    for (path, value) in [
        ("BAT1/type", "Battery"),
        ("BAT1/scope", "Device"),
        ("dock/type", "USB"),
        ("SECRET/type", "Battery"),
        ("SECRET/scope", "Device"),
    ] {
        root.write(&format!("sys/class/power_supply/{path}"), value);
    }
    let power = collect::power(&context(&root, facts(), &Arc::default())).unwrap();
    for line in ["BAT1: type=Battery", "dock: type=USB"] {
        assert!(power.contains(&line.to_owned()), "{power:?}");
    }
    assert!(!power.concat().contains("SECRET"), "{power:?}");
}

#[test]
fn what_fan_controls_self_test_passed_on_is_listed() {
    let root = console();
    let saved = r#"{"validated": [["RRCN99WW", "1.20"]]}"#;
    root.write("var/lib/legiongo2companion-fan/fan_firmware.json", saved);
    let text = report(&root, facts());
    let list = "Fan self-tested BIOS/EC pairs: RRCN16WW/1.16, RRCN99WW/1.20\n";
    assert!(text.contains(list), "{text}");
}

/// The lines of a section.
fn section(root: &Scratch, title: &str) -> String {
    let (_, lines) = SECTIONS.iter().find(|(name, _)| *name == title).unwrap();
    let context = context(root, facts(), &Arc::default());
    lines(&context).unwrap().join("\n")
}

#[test]
fn only_the_built_in_panel_is_reported() {
    let root = Scratch::new();
    let edid = bytes(&vectors("report_edid")[0]["edid"]);
    write_bytes(&root, "sys/class/drm/card1-HDMI-A-1/edid", &edid);
    root.write("sys/class/drm/card1-eDP-2/status", "disconnected\n");
    let text = section(&root, "Display");
    assert!(text.starts_with("eDP EDID: none\n"), "{text}");
}

#[test]
fn a_hid_device_with_another_kind_of_name_is_left_out() {
    let root = Scratch::new();
    root.write("sys/bus/hid/devices/odd/uevent", "HID_NAME=Odd\n");
    let text = section(&root, "Controllers and input");
    assert!(!text.contains("odd") && !text.contains("Odd"), "{text}");
}

#[cfg(unix)]
#[test]
fn the_systems_programs_and_memory_are_read_for_real() {
    let long = Duration::from_secs(20);
    let script = "echo $LC_ALL; echo no >&2; exit 3";
    let done = collect::System.run(&["/bin/sh", "-c", script], "C", long);
    let done = done.unwrap();
    assert_eq!((done.code, done.flooded), (Some(3), false));
    assert_eq!(
        (&done.stdout[..], &done.stderr[..]),
        (&b"C\n"[..], &b"no\n"[..])
    );
    // a file in the place of /dev/mem
    let root = Scratch::new();
    let memory: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
    write_bytes(&root, "dev/mem", &memory);
    let read = collect::System.memory(&root.0.join("dev/mem"), 4096 + 0x300, 0xFF);
    assert_eq!(read.unwrap(), memory[4096 + 0x300..][..0xFF]);
    if !Path::new("/var/lib/legiongo2companion-tdp").exists() {
        assert!(!collect::System.ryzenadj_verified());
    }
    // another test may hold it for a moment
    let began = Instant::now();
    while collect::System.ryzenadj_lock().is_none() {
        assert!(began.elapsed() < Duration::from_secs(60), "never free");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
#[test]
fn a_journal_full_of_the_longest_records_is_read_whole() {
    let size = 1000 * crate::diag::MAX_RECORD;
    let size = size.to_string();
    let program = ["/usr/bin/env", "head", "-c", &size, "/dev/zero"];
    let (long, most) = (Duration::from_secs(20), super::logs::JOURNAL_BYTES);
    let done = super::program::run(&program, "C", long, most).unwrap();
    assert_eq!((done.code, done.flooded), (Some(0), false));
    // and what it may complain
    let script = "exec head -c 16384 /dev/zero >&2";
    let done = super::program::run(&["/bin/sh", "-c", script], "C", long, most).unwrap();
    assert_eq!((done.stderr.len(), done.flooded), (16384, false));
}

#[test]
fn what_controls_the_fan_is_named() {
    for case in vectors("report_ports") {
        let claims = collect::ec_port_claims(case["ioports"].as_str().unwrap());
        assert_eq!(json!(claims), case["claims"]);
    }
    let root = Scratch::new();
    root.write("proc/modules", "gpd_fan 16384 0 - Live 0x0\nfan 1 0\n");
    root.write("proc/ioports", "004e-004f : legion_ec\n");
    for (pid, name, args, device) in [
        ("140", "LeGo2 Fan Contr", "LeGo2 Fan Control", "/dev/port"),
        (
            "41",
            "backend",
            "bin/backend\0fan-guardian\x007",
            "/dev/port",
        ),
        ("42", "bash", "bash", "/dev/tty"),
    ] {
        root.write(&format!("proc/{pid}/comm"), &format!("{name}\n"));
        root.write(&format!("proc/{pid}/cmdline"), args);
        std::fs::create_dir_all(root.0.join(format!("proc/{pid}/fd"))).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(device, root.0.join(format!("proc/{pid}/fd/3"))).unwrap();
        #[cfg(not(unix))]
        let _ = device;
    }
    let text = report(&root, facts());
    let users = "conflicting fan drivers: gpd_fan\nEC ports 0x4E-0x4F claimed by: legion_ec\n/dev/port open by: ";
    assert!(text.contains(users), "{text}");
    if cfg!(unix) {
        let holders = "backend (pid 41, Companion Fan Control), LeGo2 Fan Contr (pid 140)\n";
        assert!(text.contains(&format!("{users}{holders}")), "{text}");
    }
}

#[test]
fn decky_plugins_are_listed_with_version_and_whether_they_are_off() {
    let root = Scratch::new();
    root.write(
        "dh/settings/loader.json",
        r#"{"disabled_plugins": ["Old Fan"], "user": "rayuser"}"#,
    );
    for (path, json) in [
        ("a/plugin.json", r#"{"name": "LeGo2 Fan Control"}"#),
        ("a/package.json", r#"{"version": "0.260430"}"#),
        ("b/plugin.json", r#"{"name": "Old Fan"}"#),
        ("c/package.json", r#"{"version": "1"}"#),
        ("d/plugin.json", r#"{"name": "Bad\nNameé"}"#),
        ("d/package.json", r#"{"version": 2}"#),
    ] {
        root.write(&format!("dh/plugins/{path}"), json);
    }
    let facts = Facts {
        decky_home: Some(root.0.join("dh")),
        ..facts()
    };
    let text = report(&root, facts);
    let list = "== Decky plugins ==\nLeGo2 Fan Control 0.260430\nOld Fan unknown (disabled)\nBad?Name? 2\n\n";
    assert!(text.contains(list), "{text}");
}

#[test]
fn ec_memory_is_read_only_where_the_dsdt_says_and_private_fields_are_blanked() {
    for case in vectors("report_ec") {
        let data = bytes(&case["dsdt"]);
        let regions = ec::ec_regions(&data);
        assert_eq!(regions.len(), case["regions"].as_array().unwrap().len());
        for (region, expected) in regions.iter().zip(case["regions"].as_array().unwrap()) {
            let (name, base, length) = region;
            assert_eq!(json!(String::from_utf8_lossy(name)), expected["name"]);
            assert_eq!(
                json!([base, length]),
                json!([expected["base"], expected["length"]])
            );
            let read = |_, length| Ok((0..length).map(|i: usize| (i * 7 + 1) as u8).collect());
            let dump = ec::ec_dump(&data, *region, read).unwrap();
            assert_eq!(json!(dump), expected["dump"]);
        }
    }
    let root = Scratch::new();
    let read = |data: &[u8], facts: Facts| {
        write_bytes(&root, "sys/firmware/acpi/tables/DSDT", data);
        let tools = Arc::new(Fake::default());
        let lines = ec::memory(&context(&root, facts, &tools));
        let reads = std::mem::take(&mut *tools.reads.lock().unwrap());
        (lines.map(|lines| lines.join("\n")), reads)
    };
    let (text, reads) = read(&dsdt(), go1());
    let text = text.unwrap();
    assert_eq!(reads, [(0xFE0B_0300, 0xFF)]);
    assert!(text.contains("blanked (--): BTSN SMDA\n  ERAM+00: 01 08 0F 16 1D 24 2B 32"));
    assert!(text.contains(&format!("ERAM+20: {}\n", ["--"; 16].join(" "))));
    assert!(text.contains("ERAM+80: 81 88 -- -- 9D") && !text.contains("AB CD"));
    assert!(text.ends_with("reading them needs EC port transactions."));

    // the same table with the window somewhere else
    let moved = |base: u32| {
        let (mut data, old) = (dsdt(), 0xFE0B_0300u32.to_le_bytes());
        let at = data.windows(4).position(|w| w == old).unwrap();
        data[at..at + 4].copy_from_slice(&base.to_le_bytes());
        data
    };
    let (text, reads) = read(&moved(0x1300), go1());
    let address = "ERAM: skipped: unexpected address 0x1300, outside the EC's MMIO block\n";
    assert!(reads.is_empty() && text.unwrap().starts_with(address));
    let (text, reads) = read(&moved(0xFE0B_0F01), go1()); // up to the end of its page
    assert!(text.is_ok() && reads == [(0xFE0B_0F01, 0xFF)]);
    let (text, reads) = read(&moved(0xFE0B_0F80), go1()); // past the end of its page
    let size = "ERAM: skipped: unexpected size 0xFF\n";
    assert!(reads.is_empty() && text.unwrap().starts_with(size));
    let vector = |i: usize| bytes(&vectors("report_ec")[i]["dsdt"]);
    let (text, reads) = read(&vector(5), go1());
    let size = "ERAM: skipped: unexpected size 0x400\n";
    assert!(reads.is_empty() && text.unwrap().starts_with(size));
    let (text, reads) = read(&vector(3), go1());
    assert!(reads.is_empty() && text.unwrap().contains("declares no EC memory window"));
    let (text, reads) = read(&dsdt()[1..], go1());
    assert!(reads.is_empty() && text.unwrap_err().message() == "not a complete DSDT");
    for (at, byte) in [(0, b'X'), (4, !dsdt()[4])] {
        let mut damaged = dsdt(); // its name or its length
        damaged[at] = byte;
        let (text, reads) = read(&damaged, go1());
        assert!(reads.is_empty() && text.unwrap_err().message() == "not a complete DSDT");
    }
    let (text, reads) = read(&vec![0; (512 << 10) + 5], go1());
    assert!(reads.is_empty() && text.unwrap_err().message() == "larger than 512 KiB");
    let mut largest = vec![0; 512 << 10];
    largest[..4].copy_from_slice(b"DSDT");
    largest[4..8].copy_from_slice(&(512u32 << 10).to_le_bytes());
    let (text, _) = read(&largest, go1());
    assert!(text.unwrap().contains("declares no EC memory window"));
}

#[test]
fn the_report_never_reads_the_ec_beside_the_fan_module() {
    let root = Scratch::new();
    write_bytes(&root, "sys/firmware/acpi/tables/DSDT", &dsdt());
    let module = |applicable: Value, enabled: bool, ready: bool| json!({"applicable": applicable, "enabled": enabled, "ready": ready});
    let on = || Ok(json!({"supported": true, "telemetry": null}));
    let silent = || Err("timed out".to_owned());
    for (fan, module, reads) in [
        (on(), module(json!(true), true, true), false),
        // whatever keeps it from answering: it may still hold the EC
        (silent(), module(json!(true), true, true), false),
        (silent(), module(json!(true), true, false), false),
        (silent(), module(Value::Null, true, true), false),
        (silent(), Value::Null, false),
        (Ok(json!({})), module(json!(true), true, true), false),
        (silent(), module(json!(true), false, true), true),
        (silent(), module(json!(false), true, true), true),
        (
            Ok(json!({"supported": false})),
            module(json!(true), true, true),
            true,
        ),
    ] {
        let tools = Arc::new(Fake::default());
        let mut facts = facts();
        let case = format!("{fan:?} {module}");
        (facts.fan, facts.modules) = (fan, json!({"fan": module}));
        let text = ec::memory(&context(&root, facts, &tools))
            .unwrap()
            .join("\n");
        assert_eq!(!tools.reads.lock().unwrap().is_empty(), reads, "{case}");
        let skipped = "Fan Control's last EC readings: none (no Fan Control session)";
        assert_eq!(text.ends_with(skipped), !reads, "{case}");
    }
}

#[test]
fn the_dsdt_is_appended_whole_and_unfiltered() {
    use std::io::Read;
    let root = Scratch::new();
    let mut table = dsdt();
    // hard to compress, so that the base64 has many lines
    let noise = (0..200u32).flat_map(|i| dk::fs::sha256(&i.to_le_bytes()).into_bytes());
    table.extend(noise);
    let length = table.len() as u32;
    table[4..8].copy_from_slice(&length.to_le_bytes());
    write_bytes(&root, "sys/firmware/acpi/tables/DSDT", &table);
    let block = |text: &str| -> String {
        let after = text.rsplit(ec::DSDT_BEGIN).next().unwrap();
        after.split(ec::DSDT_END).next().unwrap().to_owned()
    };
    let first = block(&report(&root, go1()));
    // a user whose name is in the base64 as a word: the filter would have taken it out
    let user = first
        .split(['+', '/', '\n'])
        .find(|w| w.len() >= 3)
        .unwrap();
    assert_ne!(scrub(&first, user), first);
    let text = report(
        &root,
        Facts {
            user: user.into(),
            ..go1()
        },
    );
    assert!(block(&text) == first && text.ends_with(&format!("{}\n", ec::DSDT_END)));
    let sha = dk::fs::sha256(&table);
    assert!(text.contains(&format!("size: {length} bytes, sha256: {sha}\n")));
    assert!(text.contains("python3 -c \"import sys,base64,zlib;"));
    let lines: Vec<&str> = first.trim().lines().collect();
    assert!(lines.len() > 20 && lines[..lines.len() - 1].iter().all(|l| l.len() == 76));
    let digits = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut bits, mut count, mut packed) = (0u32, 0, vec![]);
    for c in lines.concat().trim_end_matches('=').chars() {
        bits = bits << 6 | digits.find(c).unwrap() as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            packed.push((bits >> count) as u8);
        }
    }
    let mut back = vec![];
    flate2::read::ZlibDecoder::new(&packed[..])
        .read_to_end(&mut back)
        .unwrap();
    assert_eq!(back, table);
}

#[test]
fn the_privacy_filter_and_the_edid_answer_as_in_2_5_0() {
    for case in vectors("report_scrub") {
        let text = |key: &str| case[key].as_str().unwrap();
        assert_eq!(scrub(text("text"), text("user")), text("out"), "{case}");
    }
    for case in vectors("report_edid") {
        let identity = collect::edid_identity(&bytes(&case["edid"])).ok();
        assert_eq!(identity.as_deref(), case["identity"].as_str(), "{case}");
    }
}

#[test]
fn log_records_are_normalised_as_in_2_5_0() {
    for case in vectors("log_events") {
        let event = normalize_event(&case["raw"], case["source"].as_str().unwrap());
        assert_eq!(event.unwrap_or_default(), case["event"], "{}", case["raw"]);
    }
}

#[test]
fn a_place_in_the_code_has_a_line() {
    let mut record = event(60, "error", "tdp", "apply_failed");
    let frame = |line: i64| json!({"file": "tdp.rs", "function": "apply", "line": line});
    record["error"] = json!({"type": "OSError", "frames": [frame(0), frame(1), frame(-1)]});
    let event = normalize_event(&record, "backend").unwrap();
    assert_eq!(event["error"]["frames"], json!([frame(1)]));
}

#[test]
fn only_a_whole_time_with_its_offset_is_a_records_time() {
    let read = |rest: &str| {
        let time = format!("2026-12-15T10:11:12{rest}");
        let record = json!({"time": time, "level": "info", "component": "a", "event": "b"});
        Some(normalize_event(&record, "fan")?["time"].clone())
    };
    let utc = |text: &str| Some(json!(format!("2026-12-15T{text}+00:00")));
    assert_eq!(read("Z"), utc("10:11:12.000"));
    assert_eq!(read(".5+01:30"), utc("08:41:12.500"));
    // 48 characters and no more
    let long = |digits: usize| format!(".{}+00:00", "1".repeat(digits));
    assert_eq!(read(&long(22)), utc("10:11:12.111"));
    for bad in [
        ".Z", ".1234xZ", ",5Z", " Z", "+1:00", "+01:0", "+01:+5", "+01",
    ] {
        assert_eq!(read(bad), None, "{bad}");
    }
    assert_eq!(read(&long(23)), None);
}

fn events(root: &Scratch) -> Result<String, Error> {
    collect::events(&context(root, facts(), &Arc::default())).map(|lines| lines.join("\n"))
}

#[test]
fn the_report_counts_the_last_days_warnings_among_any_number_of_other_events() {
    let root = Scratch::new();
    let mut lines = vec![
        event(90_000, "error", "tdp", "old_failure"),
        event(80_000, "error", "tdp", "apply_failed"),
    ];
    let mut state = event(70_000, "warning", "fan", "ownership");
    state["context"] = json!({"status": "unavailable"});
    lines.extend([state.clone(), state]);
    let mut crash = event(65_000, "error", "runtime", "panicked");
    crash["context"] = json!({"place": "src/fan/guardian.rs:470"});
    lines.push(crash);
    lines.extend((0..1500).map(|_| event(60, "info", "wifi", "scan")));
    let lines: Vec<String> = lines.iter().map(Value::to_string).collect();
    write_log(&root, "events.jsonl", &(lines.join("\n") + "\n"));
    let counts = "fan.ownership unavailable warning: 2\n\
        runtime.panicked src/fan/guardian.rs:470 error: 1\n\
        tdp.apply_failed error: 1";
    assert_eq!(events(&root).unwrap(), counts);
    // a damaged line is no unreadable log
    write_log(&root, "events.jsonl.1", "{bad\n");
    let damaged = "log read warnings: malformed_records";
    assert_eq!(events(&root).unwrap(), format!("{counts}\n{damaged}"));
}

#[test]
fn only_a_log_that_was_read_can_say_that_nothing_went_wrong() {
    let root = Scratch::new();
    let missing = events(&root).unwrap_err();
    assert_eq!(missing.message(), "log could not be read (backend_missing)");
    let info = event(60, "info", "plugin", "started");
    write_log(&root, "events.jsonl", &format!("{info}\n"));
    assert_eq!(events(&root).unwrap(), "no warnings or errors");
    write_log(&root, "events.jsonl.2", &format!("{info}\n").repeat(12_000));
    let cut = "no warnings or errors\nthe oldest part of the log was not read";
    assert_eq!(events(&root).unwrap(), cut);
    let newest = event(60, "warning", "tdp", "apply_slow");
    let long = format!("{info}\n").repeat(12_000) + &format!("{newest}\n");
    write_log(&root, "events.jsonl.2", &long);
    let found = "tdp.apply_slow warning: 1\nthe oldest part of the log was not read";
    assert_eq!(events(&root).unwrap(), found);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let folder = root.0.join(crate::diag::LOG_DIR);
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        let refused = events(&root).unwrap_err();
        assert!(refused.message().ends_with("(backend_unsafe)"));
    }
}

#[test]
fn a_log_file_of_exactly_its_limit_is_read_whole() {
    let root = Scratch::new();
    let first = event(60, "info", "plugin", "started");
    let most = crate::diag::MAX_BYTES as usize;
    let blank = " ".repeat(most - first.to_string().len() - 2);
    write_log(&root, "events.jsonl", &format!("{first}\n{blank}\n"));
    let log = read_events(&root.root().path(crate::diag::LOG_DIR));
    assert_eq!((log.events.len(), log.truncated), (1, false));
    assert!(log.warnings.is_empty());
}

#[test]
fn the_newest_events_are_read_in_order_within_their_limits() {
    let root = Scratch::new();
    let folder = root.root().path(crate::diag::LOG_DIR);
    let line = |i: i64| {
        let mut event = event(5000 - i, "info", "tdp", "tick");
        event["pid"] = json!(i);
        event.to_string() + "\n"
    };
    let lines = |range: std::ops::Range<i64>| range.map(line).collect::<String>();
    write_log(&root, "events.jsonl.2", &lines(0..400));
    write_log(&root, "events.jsonl.1", &lines(400..800));
    write_log(&root, "events.jsonl", &(lines(800..1200) + "{\"time\""));
    let log = read_events(&folder);
    let pids: Vec<i64> = log
        .events
        .iter()
        .map(|e| e["pid"].as_i64().unwrap())
        .collect();
    assert_eq!(pids, Vec::from_iter(200..1200));
    let json = log.to_json();
    assert_eq!(json["available_sources"], json!(["backend"]));
    assert_eq!(json["warnings"], json!(["partial_records"]));
    assert_eq!(json["truncated"], json!(true));
    // at most 400 KiB, also when each event is large
    let long = |i: i64| {
        let mut event = event(5000 - i, "info", "tdp", "tick");
        event["context"] = json!({"reason": "\u{17c}".repeat(200)});
        event["pid"] = json!(i);
        event.to_string() + "\n"
    };
    std::fs::remove_dir_all(&folder).unwrap();
    write_log(
        &root,
        "events.jsonl",
        &(0..800).map(long).collect::<String>(),
    );
    let log = read_events(&folder);
    let size = dk::json::dumps(&log.to_json(), None).len();
    assert!((380 << 10..=400 << 10).contains(&size), "{size}");
    assert_eq!(
        (log.truncated, &log.events.last().unwrap()["pid"]),
        (true, &json!(799))
    );
}

#[cfg(unix)]
#[test]
fn a_log_file_that_could_be_somebody_elses_is_not_read() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = Scratch::new();
    let folder = root.root().path(crate::diag::LOG_DIR);
    let text = format!("{}\n", event(60, "info", "tdp", "tick"));
    let unsafe_file = |why: &str| {
        let log = read_events(&folder);
        assert_eq!(log.events.len(), 1, "{why}"); // the other file's
        assert!(log.warnings.contains("backend_unsafe"), "{why}");
    };
    write_log(&root, "events.jsonl.1", &text);
    write_log(&root, "events.jsonl", &text);
    let file = folder.join("events.jsonl");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    unsafe_file("readable by a group");
    std::fs::remove_file(&file).unwrap();
    root.write("elsewhere", &text);
    let elsewhere = root.0.join("elsewhere");
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&elsewhere, &file).unwrap();
    unsafe_file("a link");
    std::fs::remove_file(&file).unwrap();
    std::fs::hard_link(&elsewhere, &file).unwrap();
    unsafe_file("a second name of a file");
    std::fs::remove_file(&file).unwrap();
    nix::unistd::mkfifo(&file, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
    unsafe_file("a pipe");
    let moved = root.0.join("moved");
    std::fs::rename(&folder, &moved).unwrap();
    symlink(&moved, &folder).unwrap();
    let log = read_events(&folder);
    assert!(log.events.is_empty() && log.warnings.contains("backend_unsafe"));
}

#[test]
fn the_journal_gives_only_roots_records_and_says_what_went_wrong() {
    let entry = |uid: &str, name: &str, message: &str| {
        json!({"_UID": uid, "SYSLOG_IDENTIFIER": name, "MESSAGE": message}).to_string() + "\n"
    };
    let good = event(60, "warning", "fan", "lease_lost").to_string();
    let fan = "legiongo2companion-fan";
    let read = |stdout: String, change: fn(&mut Finished)| {
        let mut log = LogSnapshot::default();
        let mut answer = Finished {
            code: Some(0),
            stdout: stdout.into(),
            ..Finished::default()
        };
        change(&mut answer);
        log.journal(Ok(answer), &|_| true);
        log
    };
    let mut lines = entry("0", fan, &good) + &entry("0", "legiongo2companion-wifi", &good);
    lines += &(entry("1000", fan, &good) + &entry("0", "sshd", &good) + &entry("0", "fan", &good));
    let log = read(lines.clone(), |_| {});
    let sources: Vec<&Value> = log.events.iter().map(|e| &e["source"]).collect();
    assert_eq!(sources, ["fan", "wifi"]);
    assert!(log.warnings.is_empty() && log.sources.len() == 4 && !log.truncated);
    // a record of ours but for its length
    let mut long = event(60, "warning", "fan", "lease_lost");
    long["x"] = json!("y".repeat(5000));
    let long = long.to_string();
    for bad in [
        "no json\n".to_owned(),
        "[]\n".into(),
        entry("0", fan, "text"),
        entry("0", fan, "{}"),
        entry("0", fan, &long),
        entry("0", fan, &"y".repeat(20_000)),
    ] {
        let log = read(bad, |_| {});
        assert!(log.events.is_empty() && log.warnings.contains("malformed_records"));
    }
    for (warning, change, available, truncated) in [
        (
            "journal_partial",
            (|a| a.stderr = b"x".into()) as fn(&mut Finished),
            true,
            false,
        ),
        ("journal_unavailable", |a| a.code = Some(1), false, false),
        (
            "journal_timeout",
            |a| (a.code, a.late) = (None, true),
            false,
            false,
        ),
        (
            "journal_output_limit",
            |a| (a.code, a.flooded) = (None, true),
            false,
            true,
        ),
    ] {
        let log = read(lines.clone(), change);
        // what did arrive is still shown
        assert_eq!(log.events.len(), 2);
        assert_eq!(Vec::from_iter(&log.warnings), [&warning]);
        assert_eq!(
            (!log.sources.is_empty(), log.truncated),
            (available, truncated)
        );
    }
    let mut log = LogSnapshot::default();
    log.journal(Err(Error::os(Some(2), "")), &|_| true);
    assert_eq!(Vec::from_iter(log.warnings), ["journal_unavailable"]);
}

/// A report whose programs are fakes.
fn fake_report(env: &Env, tools: &Arc<Fake>) -> Report {
    Report {
        tools: tools.clone(),
        ..Report::new(env)
    }
}

#[test]
fn calls_at_once_share_one_report_and_the_next_gets_a_new_one() {
    run(async {
        let plugin = Fakes::new();
        let report = fake_report(&plugin.core.env, &Arc::default());
        let (a, b) = tokio::join!(report.save(&plugin.core), report.save(&plugin.core));
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a, b);
        let path = |answer: &Value| {
            assert_eq!(answer["ok"], json!(true));
            let state = answer["state"].as_object().unwrap();
            assert_eq!(Vec::from_iter(state.keys()), ["path"]);
            state["path"].as_str().unwrap().to_owned()
        };
        let next = report.save(&plugin.core).await.unwrap();
        assert_ne!(path(&a), path(&next));
        let text = std::fs::read_to_string(path(&a)).unwrap();
        assert!(text.contains("product_name: 83N0") && !text.contains("deck"));
        let folder = plugin
            .core
            .env
            .account
            .as_ref()
            .unwrap()
            .home
            .join("Desktop");
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 2);
    });
}

#[test]
fn modules_that_run_are_asked_and_one_that_does_not_answer_is_left_out() {
    run(async {
        let plugin = Fakes::new();
        let (tdp, fan) = (plugin.module(Name::Tdp), plugin.module(Name::Fan));
        tdp.on("get_caps", |_, _| async { Ok(json!({"min": 7})) });
        fan.on("fan_get_state", |_, _| std::future::pending());
        plugin.core.start().await;
        plugin.did();
        let report = fake_report(&plugin.core.env, &Arc::default());
        let read = async || {
            let answer = report.save(&plugin.core).await.unwrap();
            std::fs::read_to_string(answer["state"]["path"].as_str().unwrap()).unwrap()
        };
        let text = read().await;
        assert!(text.contains("TDP: tdp_available=None wmi=None extras=None min=7"));
        assert!(text.contains("Fan: unavailable: timed out\n"), "{text}");
        assert!(text.contains("skipped: the Fan module is on"));
        assert_eq!(plugin.did(), ["tdp.get_caps", "fan.fan_get_state"]);
        tdp.on("get_caps", |_, _| async {
            Ok(json!({"ok": false, "error": "The limits are busy.", "state": {}}))
        });
        let text = read().await;
        assert!(
            text.contains("TDP: unavailable: The limits are busy.\n"),
            "{text}"
        );
        plugin.switch("tdp", false).await.unwrap();
        plugin.did();
        let text = read().await;
        assert!(text.contains("TDP: unavailable: the module is off\n"));
        assert!(!plugin.did().contains(&"tdp.get_caps".into()));
        plugin.core.unload().await;
    });
}

#[test]
fn work_is_shared_also_after_the_first_caller_gave_up() {
    run(async {
        let runs = Rc::new(Cell::new(0));
        let shared = Once::<Result<i32, Error>>::default();
        let work = || {
            let runs = runs.clone();
            async move {
                runs.set(runs.get() + 1);
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(runs.get())
            }
        };
        let limit = Duration::from_secs(20);
        assert!(
            tokio::time::timeout(limit, shared.run(work()))
                .await
                .is_err()
        );
        let second = tokio::time::timeout(limit, shared.run(work())).await;
        assert_eq!((second.unwrap().unwrap(), runs.get()), (1, 1));
        assert_eq!(shared.run(work()).await.unwrap(), 2);
        let panics = shared.run(async { panic!("expected in this test") }).await;
        assert!(panics.is_err());
        assert_eq!(shared.run(work()).await.unwrap(), 3); // never stuck
    });
}

#[test]
fn a_report_that_cannot_be_saved_says_so_and_is_logged() {
    run(async {
        let root = Scratch::go2();
        let mut env = env(&root);
        root.write("home/deck/Desktop", "a file where the folder should be");
        let plugin = crate::core::Core::new(env.clone(), vec![]);
        let report = fake_report(&env, &Arc::default());
        let refused = report.save(&plugin).await.unwrap_err();
        let text = "The report could not be saved in the Desktop folder.";
        assert!(refused.is_refusal() && refused.message() == text);
        let log = env.diag.records().to_vec();
        let failed = |record: &&Value| record["event"] == "device_report_failed";
        assert_eq!(log.iter().filter(failed).count(), 1);
        env.account = None;
        let plugin = crate::core::Core::new(env, vec![]);
        let refused = report.save(&plugin).await.unwrap_err();
        assert!(refused.message().starts_with("The console user is unknown"));
    });
}

#[test]
fn no_half_written_report_is_left_and_no_file_is_replaced() {
    let root = Scratch::new();
    let account = env(&root).account.unwrap();
    let folder = account.home.join("Desktop");
    let names = || {
        let files = std::fs::read_dir(&folder).unwrap().flatten();
        let names = files.map(|f| f.file_name().into_string().unwrap());
        names.collect::<HashSet<_>>()
    };
    let full = super::save::place(&account, "r", &|file| {
        std::io::Write::write_all(file, b"half")?;
        Err(std::io::Error::other("disk full"))
    });
    assert!(full.is_err() && names().is_empty());
    let write = |text: &'static str| {
        super::save::place(&account, "r", &move |file: &mut std::fs::File| {
            std::io::Write::write_all(file, text.as_bytes())
        })
    };
    for i in 0..10 {
        assert!(write("new").is_ok(), "{i}");
    }
    assert!(write("new").is_err());
    let expected = (2..=10).map(|i| format!("r-{i}.txt"));
    assert_eq!(names(), expected.chain(["r.txt".into()]).collect());
    let path = super::save::save("text\n", &account).unwrap();
    let name = path.rsplit(['/', '\\']).next().unwrap();
    assert_eq!(
        name.len(),
        "LegionGoCompanion-device-report-20261217-101112.txt".len()
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "text\n");
}

#[cfg(unix)]
#[test]
fn the_reports_file_is_not_left_open_in_programs_started_meanwhile() {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    let root = Scratch::new();
    let account = env(&root).account.unwrap();
    let closes = Cell::new(false);
    super::save::place(&account, "r", &|file| {
        let flags = fcntl(&*file, FcntlArg::F_GETFD)?;
        closes.set(FdFlag::from_bits_retain(flags).contains(FdFlag::FD_CLOEXEC));
        Ok(())
    })
    .unwrap();
    assert!(closes.get());
}

/// The user could put it there: root would wait for a writer for ever.
#[cfg(unix)]
#[test]
fn a_pipe_in_the_place_of_the_desktops_settings_is_not_waited_for() {
    let root = Scratch::new();
    let account = env(&root).account.unwrap();
    root.write("home/deck/.config/any", "");
    let settings = account.home.join(".config/user-dirs.dirs");
    nix::unistd::mkfifo(&settings, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
    let (to, saved) = std::sync::mpsc::channel();
    std::thread::spawn(move || to.send(super::save::save("x", &account)));
    let path = saved
        .recv_timeout(Duration::from_secs(20))
        .expect("it waits");
    assert!(path.unwrap().contains("/home/deck/Desktop/"));
}

#[cfg(unix)]
#[test]
fn the_report_is_the_users_file_in_the_folder_the_desktop_uses() {
    use super::save::save;
    use std::os::unix::fs::{MetadataExt, symlink};
    let root = Scratch::new();
    let account = env(&root).account.unwrap();
    let home = account.home.to_str().unwrap().to_owned();
    let folder = |settings: &str| {
        root.write("home/deck/.config/user-dirs.dirs", settings);
        let path = save("x", &account).unwrap();
        let info = std::fs::metadata(&path).unwrap();
        let owner = (info.uid(), info.gid(), info.mode() & 0o7777);
        assert_eq!(owner, (account.uid, account.gid, 0o644));
        std::fs::remove_file(&path).unwrap();
        let path = path.strip_prefix(&format!("{home}/")).unwrap().to_owned();
        path.rsplit_once('/').unwrap().0.to_owned()
    };
    let key = "XDG_DESKTOP_DIR";
    assert_eq!(folder(""), "Desktop");
    let nested = format!("# x\nXDG_MUSIC_DIR=\"$HOME/M\"\n {key}=\"$HOME/Pulpit/a b\" \n");
    assert_eq!(folder(&nested), "Pulpit/a b");
    let made = std::fs::metadata(format!("{home}/Pulpit")).unwrap();
    assert_eq!((made.uid(), made.mode() & 0o777), (account.uid, 0o700));
    assert_eq!(
        folder(&format!("{key}=\"{home}/Schreibtisch\"\n")),
        "Schreibtisch"
    );
    for bad in [
        "\"/etc\"",
        "\"$HOME/../other\"",
        "\"$HOME\"",
        "\"$HOME/\"",
        "\"$HOME/a//b\"",
        "\"$HOME/a\0b\"",
        "\"$HOME/`id`\"",
        "\"$HOME/$USER\"",
        "\"$HOME/a\\\\b\"",
        "$HOME/x",
    ] {
        assert_eq!(folder(&format!("{key}={bad}\n")), "Desktop", "{bad}");
    }
    let long = |size: usize| format!("{:#<size$}", format!("{key}=\"$HOME/long\"\n"));
    assert_eq!(folder(&long(8192)), "long");
    assert_eq!(folder(&long(8193)), "Desktop");

    // root never follows the user's links
    let outside = root.0.join("outside");
    std::fs::create_dir(&outside).unwrap();
    symlink(&outside, format!("{home}/Link")).unwrap();
    root.write(
        "home/deck/.config/user-dirs.dirs",
        &format!("{key}=\"$HOME/Link\"\n"),
    );
    assert!(save("x", &account).is_err());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    let mut other = account.clone();
    other.uid += 1;
    let refused = save("x", &other).unwrap_err();
    let text = "The home directory does not belong to the console user.";
    assert_eq!(refused.message(), text);
    other.uid = 0;
    assert!(save("x", &other).unwrap_err().is_refusal());
    other = account.clone();
    other.home = format!("{home}/../deck").into();
    assert!(save("x", &other).unwrap_err().is_refusal());
}

#[test]
fn values_are_written_the_way_the_report_always_wrote_them() {
    for (value, text) in [
        (json!(7), "7"),
        (json!(-0.5), "-0.5"),
        (json!(1.0), "1.0"),
        (json!(12.0), "12.0"),
        (json!(1200.0), "1200.0"),
        (json!(12.5), "12.5"),
        (json!(123.45), "123.45"),
        (json!(0.0125), "0.0125"),
        (json!(0.0001), "0.0001"),
        (json!(0.00001), "1e-05"),
        (json!(-1.5e16), "-1.5e+16"),
        (
            json!({"spl": [null, true, 1.5]}),
            "{'spl': [None, True, 1.5]}",
        ),
    ] {
        assert_eq!(collect::shown(&value), text);
    }
}

#[test]
fn an_empty_error_or_status_leaves_no_trace() {
    let root = console();
    let mut facts = facts();
    facts.caps = Ok(json!({"tdp_error": ""}));
    assert!(!report(&root, facts).contains("TDP error"));
    let mut record = event(60, "warning", "fan", "slow");
    record["context"] = json!({"status": ""});
    write_log(&root, "events.jsonl", &format!("{record}\n"));
    assert_eq!(events(&root).unwrap(), "fan.slow warning: 1");
}
