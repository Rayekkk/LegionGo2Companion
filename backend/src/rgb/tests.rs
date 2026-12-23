// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod power;
mod random;
mod rings;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::{Error, Value, json};

use super::aml::{
    POWER_LED_GO1, POWER_LED_GO2, POWER_LED_GOS, power_led_layout, power_led_layout_ok,
};
use super::*;
use crate::core::testing::{Scratch, env, op, run, vectors};
use crate::core::work::Kind;
use crate::core::{Device, Name};

fn make_dsdt(layout: PowerLedLayout) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[0x5B, 0x80]);
    body.extend_from_slice(&layout.region);
    body.push(0x00); // SystemMemory
    body.push(0x0C); // DWordPrefix
    body.extend_from_slice(&(layout.base as u32).to_le_bytes());
    body.push(0x0B); // WordPrefix
    body.extend_from_slice(&0x0100u16.to_le_bytes());

    let skip_bits = layout.offset as usize * 8 + layout.bit as usize;
    let mut field_body = Vec::new();
    field_body.extend_from_slice(&layout.region);
    field_body.push(0x01); // ByteAcc
    field_body.push(0x00); // ReservedField
    if skip_bits < 64 {
        field_body.push(skip_bits as u8);
    } else {
        field_body.push(0x40 | (skip_bits & 0x0F) as u8);
        field_body.push((skip_bits >> 4) as u8);
    }
    field_body.extend_from_slice(&layout.field);
    field_body.push(1); // 1-bit width

    body.extend_from_slice(&[0x5B, 0x81]);
    body.push((field_body.len() + 1) as u8);
    body.extend_from_slice(&field_body);

    let total_len = (36 + body.len()) as u32;
    let mut dsdt = Vec::with_capacity(total_len as usize);
    dsdt.extend_from_slice(b"DSDT");
    dsdt.extend_from_slice(&total_len.to_le_bytes());
    dsdt.extend_from_slice(&[0u8; 28]);
    dsdt.extend_from_slice(&body);
    dsdt
}

struct FakeState {
    writes: Vec<(String, String)>,
    read_only_attrs: HashMap<String, bool>,
    out_of_range_profile: bool,
    stale_reads_left: HashMap<String, (usize, String)>,
    ignore_write_attr: Option<String>,
    /// The error of every read of these.
    read_errors: HashMap<String, i32>,
    /// The error of every write of these, whether the value was taken or not.
    write_errors: HashMap<String, i32>,
    /// The driver takes all but the last byte.
    short_write: bool,
    dsdt: Option<Vec<u8>>,
    dev_mem_ok: bool,
    mmio_bytes: HashMap<u64, u8>,
    fail_power_write: bool,
    power_reads: usize,
    power_write_calls: usize,
    /// The controller is away.
    gone: bool,
    looks: usize,
    /// A bug: the write after this many others panics.
    breaks_after: Option<usize>,
}

/// Whether the write asked for now is the one that meets the bug.
fn breaks(state: &mut FakeState) -> bool {
    let now = state.breaks_after == Some(0);
    state.breaks_after = state.breaks_after.and_then(|left| left.checked_sub(1));
    now
}

impl Default for FakeState {
    fn default() -> Self {
        let mut mmio_bytes = HashMap::new();
        // Bit 6 = 0 => power LED ON, other bits = 0xA5 preserved.
        mmio_bytes.insert(POWER_LED_GO2.address(), 0xA5 & !POWER_LED_GO2.mask());
        Self {
            writes: Vec::new(),
            read_only_attrs: HashMap::new(),
            out_of_range_profile: false,
            stale_reads_left: HashMap::new(),
            ignore_write_attr: None,
            read_errors: HashMap::new(),
            write_errors: HashMap::new(),
            short_write: false,
            dsdt: Some(make_dsdt(POWER_LED_GO2)),
            dev_mem_ok: true,
            mmio_bytes,
            fail_power_write: false,
            power_reads: 0,
            power_write_calls: 0,
            gone: false,
            looks: 0,
            breaks_after: None,
        }
    }
}

struct FakeHw {
    led_dir: PathBuf,
    state: Arc<Mutex<FakeState>>,
}

impl FakeHw {
    fn new(led_dir: PathBuf) -> (Arc<Self>, Arc<Mutex<FakeState>>) {
        let state = Arc::new(Mutex::new(FakeState::default()));
        (
            Arc::new(Self {
                led_dir,
                state: state.clone(),
            }),
            state,
        )
    }
}

impl RgbHw for FakeHw {
    fn resolve_led(&self, _root: &Root, _iface: &RgbInterface) -> Result<PathBuf, String> {
        let mut st = self.state.lock().unwrap();
        st.looks += 1;
        match st.gone {
            true => Err("The joystick rings are not connected.".into()),
            false => Ok(self.led_dir.clone()),
        }
    }

    fn read_attr(&self, path: &Path) -> Result<String, Error> {
        let attr = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        {
            let mut st = self.state.lock().unwrap();
            if st.out_of_range_profile && matches!(attr.as_str(), "profile" | "effect" | "speed") {
                return Err(Error::os(Some(EINVAL), "Invalid argument"));
            }
            if let Some(errno) = st.read_errors.get(&attr) {
                return Err(Error::os(Some(*errno), "Read failed"));
            }
            if let Some((left, stale)) = st.stale_reads_left.get_mut(&attr)
                && *left > 0
            {
                *left -= 1;
                return Ok(stale.clone());
            }
        }
        read_text(path, 512)
    }

    fn write_raw(&self, path: &Path, payload: &[u8]) -> Result<usize, Error> {
        let attr = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        let text = String::from_utf8_lossy(payload).trim().to_owned();
        let (payload, error) = {
            let mut st = self.state.lock().unwrap();
            if breaks(&mut st) {
                drop(st);
                panic!("a bug");
            }
            st.writes.push((attr.clone(), text.clone()));
            let error = st.write_errors.get(&attr).copied();
            let error = error.map(|errno| Error::os(Some(errno), "Write failed"));
            if st.ignore_write_attr.as_deref() == Some(attr.as_str()) {
                return error.map_or(Ok(payload.len()), Err);
            }
            if attr == "profile" && matches!(text.as_str(), "1" | "2" | "3") {
                st.out_of_range_profile = false;
            }
            let taken = payload.len() - usize::from(st.short_write);
            (&payload[..taken], error)
        };
        std::fs::write(path, payload)?;
        error.map_or(Ok(payload.len()), Err)
    }

    fn is_writable(&self, path: &Path) -> bool {
        let attr = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if self.state.lock().unwrap().read_only_attrs.get(attr) == Some(&true) {
            return false;
        }
        true
    }

    fn read_dsdt(&self, _root: &Root) -> Result<Vec<u8>, Error> {
        self.state
            .lock()
            .unwrap()
            .dsdt
            .clone()
            .ok_or_else(|| Error::os(Some(dk::ENOENT), "No such file"))
    }

    fn dev_mem_ready(&self, _root: &Root) -> bool {
        self.state.lock().unwrap().dev_mem_ok
    }

    fn read_power_mmio(&self, _root: &Root, layout: PowerLedLayout) -> Result<u8, Error> {
        let mut st = self.state.lock().unwrap();
        st.power_reads += 1;
        Ok(*st.mmio_bytes.get(&layout.address()).unwrap_or(&0))
    }

    fn write_power_mmio(
        &self,
        _root: &Root,
        layout: PowerLedLayout,
        enabled: bool,
    ) -> Result<bool, Error> {
        let mut st = self.state.lock().unwrap();
        st.power_write_calls += 1;
        if st.fail_power_write {
            return Ok(false);
        }
        let byte = st.mmio_bytes.entry(layout.address()).or_insert(0);
        if enabled {
            *byte &= !layout.mask();
        } else {
            *byte |= layout.mask();
        }
        // after the write: that is what has to be undone
        if breaks(&mut st) {
            drop(st);
            panic!("a bug");
        }
        Ok(true)
    }
}

struct Rig {
    _scratch: Scratch,
    env: Env,
    module: Rgb,
    hw: Arc<Mutex<FakeState>>,
    led_real: PathBuf,
}

impl Rig {
    fn go2() -> Self {
        let scratch = Scratch::go2();
        scratch.write("sys/class/dmi/id/bios_version", "RRCN16WW\n");
        let led_real = setup_led(&scratch);
        let env = env(&scratch);
        let (hw, state) = FakeHw::new(led_real.clone());
        Self {
            _scratch: scratch,
            env,
            module: Rgb::with_hw(hw),
            hw: state,
            led_real,
        }
    }

    fn op(&self, kind: Kind) -> (Op, crate::core::Stop) {
        op(&self.env, Name::Rgb, kind)
    }

    async fn call(&self, rpc: &'static str, args: Vec<Value>) -> Value {
        self.module
            .call(self.op(Kind::Work).0, rpc, args)
            .await
            .unwrap()
    }

    fn attr(&self, name: &str) -> String {
        std::fs::read_to_string(self.led_real.join(name))
            .unwrap()
            .trim()
            .to_owned()
    }
}

fn setup_led(scratch: &Scratch) -> PathBuf {
    let led_real = scratch.0.join("fake_led");
    std::fs::create_dir_all(&led_real).unwrap();

    for (k, v) in [
        ("enabled", "true"),
        ("enabled_index", "true false"),
        ("profile", "1"),
        ("profile_range", "1-3"),
        ("mode", "custom"),
        ("mode_index", "dynamic custom"),
        ("effect", "monocolor"),
        ("effect_index", "monocolor breathe chroma rainbow"),
        ("brightness", "80"),
        ("max_brightness", "100"),
        ("multi_intensity", "128 64 32"),
        ("multi_max_intensity", "255 255 255"),
        ("multi_index", "red green blue"),
        ("speed", "40"),
        ("speed_range", "0-100"),
    ] {
        std::fs::write(led_real.join(k), format!("{v}\n")).unwrap();
    }
    led_real
}

fn decode_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn pure_functions_and_aml_match_2_5_0_vectors() {
    let all: Value = serde_json::from_str(include_str!("../testdata/vectors.json")).unwrap();
    let suite = &all["rgb_pure"];

    for case in suite["normalise"].as_array().unwrap() {
        let attr = case["attr"].as_str().unwrap();
        let val = case["value"].as_str().unwrap();
        let res = normalise_attr(attr, val);
        if case["ok"].as_bool().unwrap() {
            assert_eq!(res.unwrap(), case["out"].as_str().unwrap(), "{attr}:{val}");
        } else {
            assert!(res.is_err(), "{attr}:{val}");
        }
    }

    for case in suite["snapshots"].as_array().unwrap() {
        let actual = RgbSnapshot::sanitize(&case["raw"]).map(|s| s.to_json());
        let expected = if case["out"].is_null() {
            None
        } else {
            Some(case["out"].clone())
        };
        assert_eq!(actual, expected, "{}", case["raw"]);
    }

    for case in suite["states"].as_array().unwrap() {
        let actual = RgbState::sanitize(&case["raw"], true).to_json();
        assert_eq!(actual, case["out"], "{}", case["raw"]);
    }

    for case in suite["seeds"].as_array().unwrap() {
        let snap = RgbSnapshot::sanitize(&case["snapshot"]).unwrap();
        let mut st = RgbState::default();
        st.seed_from_snapshot(&snap);
        assert_eq!(st.hue, case["hue"].as_i64().unwrap());
        assert_eq!(st.saturation, case["saturation"].as_i64().unwrap());
        assert_eq!(st.brightness, case["brightness"].as_i64().unwrap());
        assert_eq!(st.speed, case["speed"].as_i64().unwrap());
        assert_eq!(st.effect, case["effect"].as_str().unwrap());
    }

    for case in suite["targets"].as_array().unwrap() {
        let state = RgbState::sanitize(&case["raw"], true);
        let maxima = [0, 1, 2].map(|i| case["max"][i].as_i64().unwrap());
        let target = state.target_for_maxima(maxima, case["brightness_max"].as_i64().unwrap());
        assert_eq!(target.to_json(), case["out"], "{case}");
    }

    for case in suite["dsdt"].as_array().unwrap() {
        let bytes = decode_hex(case["dsdt_hex"].as_str().unwrap());
        assert_eq!(
            power_led_layout_ok(&bytes, POWER_LED_GO2),
            case["ok"].as_bool().unwrap()
        );
    }
    let _ = vectors("app_ids"); // keep helper imported
}

#[test]
fn power_led_model_gates_and_dsdt_layouts() {
    for (layout, model) in [
        (POWER_LED_GO2, "83N0"),
        (POWER_LED_GOS, "83L3"),
        (POWER_LED_GO1, "83E1"),
    ] {
        let dsdt = make_dsdt(layout);
        assert!(power_led_layout_ok(&dsdt, layout), "model {model}");
        let mut wrong = dsdt.clone();
        *wrong.last_mut().unwrap() = 2; // width 2 instead of 1
        assert!(!power_led_layout_ok(&wrong, layout), "model {model}");
    }
    let dev = Device {
        console: Some(Console::Go2),
        model: "83N1".into(),
        ..Device::default()
    };
    assert_eq!(
        power_led_layout("Legion Go 8AHP2", "83N1", "", &dev),
        Some(POWER_LED_GO2)
    );
    assert_eq!(power_led_layout("Wrong", "83N0", "LNVNB161216", &dev), None);
}

/// Each way a DSDT can differ from the layout closes the light's control, and only the models named open it.
#[test]
fn the_power_led_is_written_only_where_everything_matches() {
    let good = make_dsdt(POWER_LED_GO2);
    let changed = |at: usize, value: u8| {
        let mut dsdt = good.clone();
        dsdt[at] = value;
        dsdt
    };
    let region = 36 + 2 + 4 + 1; // the DWord of the base, then the Word of the length
    let mut short = good.clone();
    short[region + 6..region + 8].copy_from_slice(&0x10u16.to_le_bytes());
    let mut longer = good.clone();
    longer.push(0);
    let mut twice = good.clone();
    let field = good[good.len() - 25..].to_vec(); // the whole Field, once more
    twice.extend_from_slice(&field);
    let total = (twice.len() as u32).to_le_bytes();
    twice[4..8].copy_from_slice(&total);
    for (dsdt, what) in [
        (changed(0, b'S'), "another table"),
        (longer, "a length the header does not give"),
        (changed(region + 1, 0x01), "another base"),
        (short, "a region that ends at the byte"),
        (changed(good.len() - 6, 0x10), "another bit"),
        (twice, "the field twice"),
    ] {
        assert!(!power_led_layout_ok(&dsdt, POWER_LED_GO2), "{what}");
    }
    assert!(!power_led_layout_ok(&good[..6], POWER_LED_GO2));
    assert_eq!((POWER_LED_GO2.mask(), POWER_LED_GO1.mask()), (0x40, 0x20));
    assert_eq!(POWER_LED_GO1.address(), 0xFE0B_0352);

    let on = |model: &str| Device {
        model: model.into(),
        ..Device::default()
    };
    for (family, product, board, model, layout) in [
        ("Legion Go 8AHP2", "83N1", "", "83N1", Some(POWER_LED_GO2)),
        ("Legion Go S", "83N1", "", "83N1", None),
        ("", "83N6", "", "83N6", Some(POWER_LED_GOS)),
        ("", "83L3", "", "83L3", Some(POWER_LED_GOS)),
        ("", "83E1", "", "83E1", Some(POWER_LED_GO1)),
        ("", "83L3", "", "83N6", None),
        ("", "83Q2", "", "83Q2", None),
        ("", "", "", "", None),
    ] {
        let found = power_led_layout(family, product, board, &on(model));
        assert_eq!(found, layout, "{family} {product} {model}");
    }
}

#[test]
fn enabling_control_takes_over_and_restore_returns_original() {
    run(async {
        let rig = Rig::go2();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();

        let res = rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.attr("profile"), "3");
        assert_eq!(res["state"]["settings"]["control_enabled"], json!(true));
        // Existing color (128,64,32) has V=128/255 (~0.502), so brightness 80 -> 40.
        assert_eq!(res["state"]["settings"]["brightness"], json!(40));

        let res = rig.call("rgb_set_effect", vec![json!("rainbow")]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.attr("effect"), "rainbow");

        let res = rig.call("rgb_set_rings_enabled", vec![json!(false)]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.attr("enabled"), "false");

        let res = rig.call("rgb_restore_original", vec![]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.attr("profile"), "1");
        assert_eq!(rig.attr("effect"), "monocolor");
        assert_eq!(rig.attr("enabled"), "true");
        assert_eq!(res["state"]["settings"]["control_enabled"], json!(false));

        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_damaged_original_keeps_the_settings_and_writes_nothing() {
    run(async {
        let most = i64::MAX;
        for (key, max_key, value) in [
            ("brightness", "brightness_max", json!(most)),
            ("rgb", "rgb_max", json!([most, most, most])),
        ] {
            let rig = Rig::go2();
            let mut state = json!({
                "configured": true, "control_enabled": true, "effect": "breathe", "hue": 12, "brightness": 37,
                "original_rgb": {
                    "profile": 1, "mode": "custom", "effect": "monocolor", "brightness": 80, "brightness_max": 100,
                    "rgb": [128, 64, 32], "rgb_max": [255, 255, 255], "speed": 40, "enabled": true,
                },
            });
            state["original_rgb"][key] = value.clone();
            state["original_rgb"][max_key] = value;
            let file = json!({ "state": state }).to_string();
            rig._scratch.write("settings/rgb_settings.json", &file);

            rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
            assert!(rig.written().is_empty(), "{key}");
            let settings = rig.call("rgb_get_status", vec![]).await["settings"].take();
            assert_eq!(settings["effect"], json!("breathe"));
            assert_eq!(settings["hue"], json!(12));
            assert_eq!(settings["brightness"], json!(37));
        }
    });
}

#[test]
fn enabling_control_with_out_of_range_profile_seeds_profile_3_and_succeeds() {
    run(async {
        let rig = Rig::go2();
        rig.hw.lock().unwrap().out_of_range_profile = true;

        // With control off and profile out of range (EINVAL on profile/effect/speed),
        // enabling control must seed profile 3, re-read the snapshot, and succeed.
        let res = rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(true), "got: {res}");
        assert_eq!(rig.attr("profile"), "3");
        assert_eq!(res["state"]["settings"]["control_enabled"], json!(true));
    });
}

#[test]
fn restore_original_succeeds_when_current_profile_is_unreadable() {
    run(async {
        let rig = Rig::go2();
        let res = rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(true));

        // Firmware drops profile out of range while control is active.
        rig.hw.lock().unwrap().out_of_range_profile = true;

        // Withdrawing the module must still restore the saved original without needing a readable current snapshot.
        rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.attr("profile"), "1");
        let st = rig.call("rgb_get_status", vec![]).await;
        assert_eq!(st["settings"]["control_enabled"], json!(false));
    });
}

#[test]
fn reconcile_power_led_write_failure_sets_power_error_and_successful_change_clears_it() {
    run(async {
        let rig = Rig::go2();
        let res = rig.call("rgb_set_power_led", vec![json!(false)]).await;
        assert_eq!(res["ok"], json!(true));

        // External change turns power LED back on; reconcile fails to write it back.
        {
            let mut hw = rig.hw.lock().unwrap();
            *hw.mmio_bytes.get_mut(&POWER_LED_GO2.address()).unwrap() &= !POWER_LED_GO2.mask();
            hw.fail_power_write = true;
        }
        let ok = rig
            .module
            .worker()
            .reconcile(&rig.op(Kind::Work).0, false, false)
            .unwrap();
        assert!(!ok);
        let st = rig.call("rgb_get_status", vec![]).await;
        assert!(
            st["error"]
                .as_str()
                .unwrap()
                .contains("power-button light could not be updated"),
            "expected power error, got: {}",
            st["error"]
        );

        // Once the power LED write succeeds, the error clears immediately without waiting for the drift loop.
        rig.hw.lock().unwrap().fail_power_write = false;
        let res = rig.call("rgb_set_power_led", vec![json!(false)]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["state"]["error"], json!(""));
    });
}

#[test]
fn power_led_changes_only_its_bit_and_uninstall_restores_both() {
    run(async {
        let rig = Rig::go2();
        let initial_byte = rig.hw.lock().unwrap().mmio_bytes[&POWER_LED_GO2.address()];
        assert_eq!(
            rig.call("rgb_set_control_enabled", vec![json!(true)]).await["ok"],
            json!(true)
        );
        assert_eq!(
            rig.call("rgb_set_power_led", vec![json!(false)]).await["ok"],
            json!(true)
        );
        let after_byte = rig.hw.lock().unwrap().mmio_bytes[&POWER_LED_GO2.address()];
        assert_eq!(after_byte ^ initial_byte, POWER_LED_GO2.mask());

        // Uninstall restores both hardware parts while keeping saved choices for the next start.
        rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.attr("profile"), "1");
        assert_eq!(
            rig.hw.lock().unwrap().mmio_bytes[&POWER_LED_GO2.address()],
            initial_byte
        );

        let updated = Rgb::with_hw(rig.module.hw.clone());
        updated.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(rig.attr("profile"), "3");
        assert_eq!(
            rig.hw.lock().unwrap().mmio_bytes[&POWER_LED_GO2.address()],
            after_byte
        );
        updated.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn stale_readback_succeeds_without_replaying_write_and_transient_dsdt_recovers() {
    run(async {
        let rig = Rig::go2();
        assert_eq!(
            rig.call("rgb_set_control_enabled", vec![json!(true)]).await["ok"],
            json!(true)
        );
        rig.hw.lock().unwrap().writes.clear();
        rig.hw
            .lock()
            .unwrap()
            .stale_reads_left
            .insert("effect".into(), (2, "monocolor".into()));
        let res = rig.call("rgb_set_effect", vec![json!("breathe")]).await;
        assert_eq!(res["ok"], json!(true));
        let effect_writes = rig
            .hw
            .lock()
            .unwrap()
            .writes
            .iter()
            .filter(|(a, _)| a == "effect")
            .count();
        assert_eq!(effect_writes, 1, "must not replay write on stale readback");

        // Transient DSDT failure retries after POWER_CAPABILITY_RETRY (5 s) on a fresh module.
        let fresh = Rig::go2();
        fresh.hw.lock().unwrap().dsdt = None;
        let st = fresh.call("rgb_get_status", vec![]).await;
        assert_eq!(st["power_led"]["supported"], json!(false));
        fresh.hw.lock().unwrap().dsdt = Some(make_dsdt(POWER_LED_GO2));
        fresh.env.clock.advance(Duration::from_secs(6));
        let st = fresh.call("rgb_get_status", vec![]).await;
        assert_eq!(st["power_led"]["supported"], json!(true));
    });
}

/// The rings as the kernel shows them: their HID device in `folder`, bound to `driver`.
#[cfg(unix)]
fn rings(
    model: &str,
    family: &str,
    folder: &str,
    hid: &str,
    driver: &str,
) -> Result<PathBuf, String> {
    use std::os::unix::fs::symlink;
    let scratch = Scratch::go2();
    scratch.write("sys/class/dmi/id/product_name", model);
    scratch.write("sys/class/dmi/id/product_family", family);
    std::fs::create_dir_all(scratch.0.join("sys/devices")).unwrap();
    let iface = rgb_interface(&scratch.root()).unwrap();
    let link = scratch.0.join(iface.led_rel);
    let hid = scratch.0.join(format!("{folder}/0003:{hid}.0001"));
    let led = hid.join("leds").join(link.file_name().unwrap());
    let driver = scratch.0.join("sys/bus/hid/drivers").join(driver);
    for dir in [&led, &driver, link.parent().unwrap()] {
        std::fs::create_dir_all(dir).unwrap();
    }
    symlink(&driver, hid.join("driver")).unwrap();
    symlink(&led, &link).unwrap();
    let found = RealHw.resolve_led(&scratch.root(), &iface)?;
    assert_eq!(found, std::fs::canonicalize(&led).unwrap());
    Ok(found)
}

#[cfg(unix)]
#[test]
fn real_hw_resolves_led_symlink_hid_id_and_driver() {
    const USB: &str = "sys/devices/pci0000";
    const GO: (&str, &[&str], &str) = (
        "hid-lenovo-go",
        &["17EF:61EB", "17EF:61EC", "17EF:61ED", "17EF:61EE"],
        "17EF:61EF",
    );
    const GO_S: (&str, &[&str], &str) =
        ("hid-lenovo-go-s", &["1A86:E310", "1A86:E311"], "1A86:E312");
    let foreign = "The joystick-ring interface does not belong to the expected controller.";
    for (model, family, (driver, ids, other)) in [
        ("83N0", "Legion Go 8ASP2", GO),
        ("83N1", "Legion Go 8AHP2", GO),
        ("83E1", "", GO),
        ("83L3", "", GO_S),
        ("83N6", "", GO_S),
    ] {
        let found = |folder, hid, driver| rings(model, family, folder, hid, driver);
        for hid in ids {
            found(USB, hid, driver).unwrap();
        }
        let refused = |folder, hid, driver| found(folder, hid, driver).unwrap_err();
        assert_eq!(refused(USB, other, driver), foreign, "{model}");
        assert_eq!(refused("sys/fake", ids[0], driver), foreign, "{model}");
        assert_eq!(
            refused(USB, ids[0], "hid-generic"),
            format!("The controller is bound to hid-generic, not {driver}."),
            "{model}"
        );
    }
}

#[test]
fn resume_and_restore_round_trip() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        rig.call("rgb_set_power_led", vec![json!(false)]).await;

        let saved = rig.module.resume(rig.op(Kind::Work).0).await.unwrap();
        assert_eq!(saved.get("control_enabled"), Some(&json!(true)));
        assert_eq!(saved.get("power_led_managed"), Some(&json!(true)));
        assert_eq!(saved.get("power_led_enabled"), Some(&json!(false)));

        let light = async || {
            let status = rig.call("rgb_get_status", vec![]).await;
            status["power_led"]["current"].clone()
        };
        assert_eq!(light().await, false);
        rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.attr("profile"), "1");
        assert_eq!(light().await, true);

        rig.module
            .restore(rig.op(Kind::Work).0, saved)
            .await
            .unwrap();
        assert_eq!(rig.attr("profile"), "3");
        assert_eq!(light().await, false);
    });
}

/// The order of a whole profile.
const PROFILE_WRITES: [&str; 7] = [
    "profile",
    "speed",
    "multi_intensity",
    "brightness",
    "effect",
    "mode",
    "enabled",
];

impl Rig {
    /// The attributes written since the last call.
    fn written(&self) -> Vec<String> {
        let writes = std::mem::take(&mut self.hw.lock().unwrap().writes);
        writes.into_iter().map(|(attr, _)| attr).collect()
    }

    fn set_attr(&self, name: &str, value: &str) {
        std::fs::write(self.led_real.join(name), format!("{value}\n")).unwrap();
    }

    /// Run the periodic check for this long.
    async fn drift_for(&self, seconds: u64) {
        let (op, stop) = self.op(Kind::Work);
        let task = tokio::task::spawn_local(drift_loop(op, self.module.worker()));
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        stop.request();
        assert_eq!(task.await.unwrap().unwrap_err().name(), STOPPED);
    }
}

#[test]
fn switching_on_again_does_not_hide_that_the_rings_failed() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        rig.set_attr("effect", "rainbow");
        rig.hw.lock().unwrap().ignore_write_attr = Some("effect".into());
        let worker = rig.module.worker();
        let op = rig.op(Kind::Work).0;
        assert!(!worker.reconcile(&op, false, false).unwrap());
        let failed = rig.call("rgb_get_status", vec![]).await["error"].clone();
        assert_ne!(failed, json!(""));
        let answer = rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        assert_eq!(answer["state"]["error"], failed);

        // A confirmed check clears it.
        rig.hw.lock().unwrap().ignore_write_attr = None;
        assert!(worker.reconcile(&op, false, false).unwrap());
        let status = rig.call("rgb_get_status", vec![]).await;
        assert_eq!(status["error"], json!(""));
    });
}

#[test]
fn a_start_writes_controlled_rings_once_and_leaves_the_others_alone() {
    run(async {
        for control in [true, false] {
            let rig = Rig::go2();
            if control {
                rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
            }
            rig.written();
            rig.module.start(rig.op(Kind::Start).0).await.unwrap();
            // Everything matched already: what is written is the forced pass alone.
            let expected = if control { &PROFILE_WRITES[..] } else { &[] };
            assert_eq!(rig.written(), expected);
            rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
        }
    });
}

#[test]
fn a_returned_controller_is_settled_by_one_forced_pass() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        rig.written();
        rig.module.controller_event();
        rig.drift_for(STARTUP_SETTLE.as_secs() - 6).await;
        assert!(rig.written().is_empty());
        rig.drift_for(600).await;
        assert_eq!(rig.written(), PROFILE_WRITES);
    });
}

#[test]
fn a_missing_controller_is_looked_for_promptly_but_not_hammered() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        rig.hw.lock().unwrap().gone = true;
        rig.hw.lock().unwrap().looks = 0;
        rig.drift_for(600).await;
        let looks = rig.hw.lock().unwrap().looks;
        assert!((5..=20).contains(&looks), "{looks} in ten minutes");

        rig.module.controller_event();
        rig.hw.lock().unwrap().gone = false;
        rig.set_attr("effect", "rainbow");
        rig.drift_for(6).await;
        assert_eq!(rig.attr("effect"), "monocolor");
    });
}

#[test]
fn a_change_interrupted_by_a_crash_is_undone_at_the_next_start() {
    run(async {
        let rig = Rig::go2();
        let worker = rig.module.worker();
        let op = rig.op(Kind::Work).0;
        let before = worker.read_rgb_snapshot(&op, &rig.led_real).unwrap();
        let previous = RgbState::default();
        let mut staged = previous.clone();
        staged.pending = Some(PendingTx {
            previous: Box::new(previous),
            before_rgb: Some(before),
            before_power: None,
        });
        worker.save_state(&rig.env, &staged).unwrap();
        rig.set_attr("enabled", "false");
        rig.set_attr("brightness", "99");

        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(
            (rig.attr("enabled"), rig.attr("brightness")),
            ("true".into(), "80".into())
        );
        assert!(worker.load_state(&rig.env).unwrap().pending.is_none());
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

/// The change is undone by the monitor, not only at the next start, and works when it is made again.
#[test]
fn a_change_interrupted_by_a_bug_is_undone_by_the_monitor() {
    let attrs = [
        "enabled",
        "profile",
        "mode",
        "effect",
        "brightness",
        "multi_intensity",
    ];
    for (rpc, args) in [
        ("rgb_set_control_enabled", json!([true])),
        ("rgb_set_effect", json!(["breathe"])),
        ("rgb_set_power_led", json!([true])),
        ("rgb_restore_original", json!([])),
    ] {
        run(async {
            for step in 0.. {
                let rig = Rig::go2();
                rig.module.start(rig.op(Kind::Start).0).await.unwrap();
                if rpc != "rgb_set_control_enabled" {
                    let on = rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
                    assert_eq!(on["ok"], true, "{on}");
                    rig.call("rgb_set_brightness", vec![json!(20)]).await;
                    let off = rig.call("rgb_set_power_led", vec![json!(false)]).await;
                    assert_eq!(off["ok"], true, "{off}");
                }
                let power = || rig.hw.lock().unwrap().mmio_bytes[&POWER_LED_GO2.address()];
                let look = || (attrs.map(|attr| rig.attr(attr)), power());
                let before = look();
                rig.hw.lock().unwrap().breaks_after = Some(step);
                let op = rig.op(Kind::Work).0;
                let args = args.as_array().unwrap().clone();
                let answer = rig.module.call(op, rpc, args.clone()).await;
                if rig.hw.lock().unwrap().breaks_after.take().is_some() {
                    assert!(step > 0, "{rpc}: never");
                    rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
                    break;
                }
                assert_eq!(
                    answer.unwrap_err().name(),
                    crate::diag::PANIC,
                    "{rpc} {step}"
                );
                tokio::time::sleep(Duration::from_secs(60)).await;
                assert_eq!(look(), before, "{rpc} {step}");
                let status = rig.call("rgb_get_status", vec![]).await;
                assert_eq!(status["recovery_required"], false, "{rpc} {step}: {status}");
                let again = rig.call(rpc, args).await;
                assert_eq!(again["ok"], true, "{rpc} {step}: {again}");
                rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
            }
        });
    }
}

#[test]
fn the_older_led_interface_works_and_an_unknown_one_is_refused() {
    run(async {
        let rig = Rig::go2();
        std::fs::remove_file(rig.led_real.join("multi_max_intensity")).unwrap();
        let answer = rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        assert_eq!(answer["ok"], json!(true), "{answer}");
        // The colour of the first takeover, at full value on the 0-255 scale.
        assert_eq!(rig.attr("multi_intensity"), "255 128 64");
        rig.call("rgb_restore_original", vec![]).await;
        assert_eq!(rig.attr("multi_intensity"), "128 64 32");

        let root = &rig.env.root;
        for (attr, bad, good) in [
            ("max_brightness", "255", "100"),
            ("multi_index", "blue green red", "red green blue"),
            ("profile_range", "1-4", "1-3"),
            ("enabled_index", "true", "true false"),
            ("enabled_index", "false", "true false"),
            (
                "effect_index",
                "monocolor breathe",
                "monocolor breathe chroma rainbow",
            ),
        ] {
            rig.set_attr(attr, bad);
            assert!(
                rig.module.worker().rgb_capability(root).0.is_none(),
                "{attr}"
            );
            rig.set_attr(attr, good);
            assert!(
                rig.module.worker().rgb_capability(root).0.is_some(),
                "{attr}"
            );
        }
    });
}

#[test]
fn every_ring_setting_reaches_its_attribute_and_turning_off_gives_the_rings_back() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        for (rpc, args, attr, value) in [
            ("rgb_set_effect", vec![json!("Chroma")], "effect", "chroma"),
            (
                "rgb_set_color",
                vec![json!(120), json!(100)],
                "multi_intensity",
                "0 255 0",
            ),
            ("rgb_set_brightness", vec![json!(70)], "brightness", "70"),
            ("rgb_set_speed", vec![json!(15)], "speed", "15"),
            (
                "rgb_set_rings_enabled",
                vec![json!(false)],
                "enabled",
                "false",
            ),
            (
                "rgb_set_rings_enabled",
                vec![json!(true)],
                "enabled",
                "true",
            ),
        ] {
            let answer = rig.call(rpc, args).await;
            assert_eq!(answer["ok"], true, "{rpc}: {answer}");
            assert_eq!(rig.attr(attr), value, "{rpc}");
        }
        rig.written();
        let before = rig.call("rgb_get_status", vec![]).await["settings"].clone();
        for (rpc, args) in [
            ("rgb_set_control_enabled", vec![json!(0)]),
            ("rgb_set_rings_enabled", vec![json!("true")]),
            ("rgb_set_effect", vec![json!("disco")]),
            ("rgb_set_color", vec![json!(360), json!(50)]),
            ("rgb_set_color", vec![json!(-1), json!(50)]),
            ("rgb_set_color", vec![json!(10), json!(101)]),
            ("rgb_set_color", vec![json!(10)]),
            ("rgb_set_brightness", vec![json!(101)]),
            ("rgb_set_brightness", vec![json!(-1)]),
            ("rgb_set_speed", vec![json!(101)]),
            ("rgb_set_speed", vec![json!("5")]),
            ("rgb_set_power_led", vec![]),
        ] {
            let answer = rig.call(rpc, args.clone()).await;
            assert_eq!(answer["ok"], false, "{rpc} {args:?}");
            assert_eq!(answer["state"]["settings"], before, "{rpc} {args:?}");
        }
        assert!(rig.written().is_empty());

        let answer = rig
            .call("rgb_set_control_enabled", vec![json!(false)])
            .await;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(answer["state"]["settings"]["control_enabled"], false);
        let given_back = [
            "profile",
            "effect",
            "multi_intensity",
            "brightness",
            "speed",
        ];
        assert_eq!(
            given_back.map(|attr| rig.attr(attr)),
            ["1", "monocolor", "128 64 32", "80", "40"]
        );
    });
}

#[test]
fn dark_lights_that_were_taken_over_light_up_with_a_color_an_effect_or_the_switch() {
    run(async {
        for (rpc, args) in [
            ("rgb_set_color", vec![json!(120), json!(100)]),
            ("rgb_set_effect", vec![json!("rainbow")]),
            ("rgb_set_effect", vec![json!("breathe")]),
            ("rgb_set_rings_enabled", vec![json!(true)]),
        ] {
            for (attr, dark) in [("multi_intensity", "0 0 0"), ("brightness", "0")] {
                let rig = Rig::go2();
                rig.set_attr(attr, dark);
                let on = rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
                assert_eq!(
                    on["state"]["settings"]["brightness"], 0,
                    "taken over as found"
                );
                let answer = rig.call(rpc, args.clone()).await;
                assert_eq!(answer["ok"], true, "{answer}");
                assert_eq!(rig.attr("brightness"), "50", "{rpc} {attr}");
                assert_ne!(rig.attr("multi_intensity"), "0 0 0", "{rpc} {attr}");
            }
        }
    });
}

#[test]
fn a_change_the_rings_refuse_puts_the_previous_colors_back() {
    run(async {
        let rig = Rig::go2();
        rig.call("rgb_set_control_enabled", vec![json!(true)]).await;
        rig.call("rgb_set_color", vec![json!(0), json!(100)]).await;
        rig.hw.lock().unwrap().ignore_write_attr = Some("effect".into());
        let answer = rig.call("rgb_set_effect", vec![json!("rainbow")]).await;
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["state"]["settings"]["effect"], "monocolor");
        assert_eq!(rig.attr("effect"), "monocolor");
        assert_eq!(rig.attr("multi_intensity"), "255 0 0");
        rig.hw.lock().unwrap().ignore_write_attr = None;
        let answer = rig.call("rgb_set_effect", vec![json!("rainbow")]).await;
        assert_eq!(answer["ok"], true, "nothing is left to recover: {answer}");
    });
}

#[test]
fn lost_settings_stop_the_start_and_touch_nothing() {
    run(async {
        let rig = Rig::go2();
        let files = ["", ".last-good"].map(|end| format!("settings/rgb_settings.json{end}"));
        for file in &files {
            rig._scratch.write(file, "{broken");
        }
        assert!(rig.module.start(rig.op(Kind::Start).0).await.is_err());
        // Whether there is something to put back is not known: that is not "restored".
        assert!(rig.module.withdraw(rig.op(Kind::Cleanup).0).await.is_err());
        // No pause of the controllers, which would pass by itself.
        rig.drift_for(120).await;
        assert!(rig.env.diag.find("drift_verification_failed").is_some());
        assert!(rig.written().is_empty());
        assert_eq!(rig.hw.lock().unwrap().power_write_calls, 0);
        for file in &files {
            assert_eq!(rig._scratch.read(file), "{broken");
        }
    });
}

#[cfg(unix)]
mod real_files {
    use super::*;
    use std::os::unix::fs::{FileExt, PermissionsExt, symlink};

    #[test]
    fn the_power_light_changes_only_its_bit() {
        for layout in [POWER_LED_GO2, POWER_LED_GOS, POWER_LED_GO1] {
            let scratch = Scratch::go2();
            let root = scratch.root();
            assert!(!RealHw.dev_mem_ready(&root));
            scratch.write(DEV_MEM_REL, "");
            assert!(RealHw.dev_mem_ready(&root));
            let memory = std::fs::OpenOptions::new()
                .write(true)
                .read(true)
                .open(root.path(DEV_MEM_REL))
                .unwrap();
            let around = [0x5A, 0xA5 & !layout.mask(), 0xC3];
            let start = layout.address() - 1;
            memory.write_all_at(&around, start).unwrap();
            let bytes = || {
                let mut now = [0; 3];
                memory.read_exact_at(&mut now, start).unwrap();
                now
            };
            // The bit is set while the light is off.
            assert!(RealHw.write_power_mmio(&root, layout, false).unwrap());
            assert_eq!(bytes(), [around[0], around[1] | layout.mask(), around[2]]);
            assert_eq!(RealHw.read_power_mmio(&root, layout).unwrap(), bytes()[1]);
            assert!(RealHw.write_power_mmio(&root, layout, true).unwrap());
            assert_eq!(bytes(), around);
        }
    }

    #[test]
    fn the_power_light_waits_for_nobody_and_trusts_no_planted_lock() {
        let scratch = Scratch::go2();
        let root = scratch.root();
        let lock = root.path(POWER_LOCK_REL);
        let refused = || {
            let mut entered = false;
            let answer = with_power_lock(&root, || {
                entered = true;
                Ok(())
            });
            assert!(!entered);
            answer.unwrap_err()
        };
        with_power_lock(&root, || Ok(())).unwrap();
        let held = std::fs::File::open(&lock).unwrap();
        let held = nix::fcntl::Flock::lock(held, nix::fcntl::FlockArg::LockExclusive).unwrap();
        let asked = std::time::Instant::now();
        assert!(refused().message().contains("is busy"));
        assert!(asked.elapsed() >= POWER_LOCK_WAIT, "it gave up at once");
        drop(held);
        with_power_lock(&root, || Ok(())).unwrap();

        let open = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(&lock, open).unwrap();
        assert!(refused().message().starts_with("Unsafe"));
        std::fs::remove_file(&lock).unwrap();
        nix::unistd::mkfifo(&lock, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        assert!(refused().message().starts_with("Unsafe"));
        std::fs::remove_file(&lock).unwrap();
        // A file only its owner can open would pass as the lock, were it not under another name too.
        scratch.write("victim", "keep");
        let victim = scratch.0.join("victim");
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&victim, &lock).unwrap();
        refused();
        std::fs::remove_file(&lock).unwrap();
        std::fs::hard_link(&victim, &lock).unwrap();
        assert!(refused().message().starts_with("Unsafe"));
        assert_eq!(scratch.read("victim"), "keep");
    }
}
