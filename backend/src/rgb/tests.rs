// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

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
    dsdt: Option<Vec<u8>>,
    dev_mem_ok: bool,
    mmio_bytes: HashMap<u64, u8>,
    fail_power_write: bool,
    power_write_calls: usize,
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
            dsdt: Some(make_dsdt(POWER_LED_GO2)),
            dev_mem_ok: true,
            mmio_bytes,
            fail_power_write: false,
            power_write_calls: 0,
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
        Ok(self.led_dir.clone())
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
        {
            let mut st = self.state.lock().unwrap();
            st.writes.push((attr.clone(), text.clone()));
            if st.ignore_write_attr.as_deref() == Some(attr.as_str()) {
                return Ok(payload.len());
            }
            if attr == "profile" && matches!(text.as_str(), "1" | "2" | "3") {
                st.out_of_range_profile = false;
            }
        }
        std::fs::write(path, payload)?;
        Ok(payload.len())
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
            .ok_or_else(|| Error::os(Some(ENOENT), "No such file"))
    }

    fn dev_mem_ready(&self, _root: &Root) -> bool {
        self.state.lock().unwrap().dev_mem_ok
    }

    fn read_power_mmio(&self, _root: &Root, layout: PowerLedLayout) -> Result<u8, Error> {
        Ok(*self
            .state
            .lock()
            .unwrap()
            .mmio_bytes
            .get(&layout.address())
            .unwrap_or(&0))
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

#[cfg(unix)]
#[test]
fn real_hw_resolves_led_symlink_hid_id_and_driver() {
    let scratch = Scratch::go2();
    let hid_dir = scratch.0.join("sys/devices/pci0000/0003:17EF:61EB.0001");
    let led_real = hid_dir.join("leds/go:rgb:joystick_rings");
    let drv_dir = scratch.0.join("sys/bus/hid/drivers/hid-lenovo-go");
    std::fs::create_dir_all(&led_real).unwrap();
    std::fs::create_dir_all(&drv_dir).unwrap();
    std::os::unix::fs::symlink(&drv_dir, hid_dir.join("driver")).unwrap();
    let class_link = scratch.0.join("sys/class/leds/go:rgb:joystick_rings");
    std::fs::create_dir_all(class_link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&led_real, &class_link).unwrap();

    let iface = rgb_interface(&scratch.root()).unwrap();
    let resolved = RealHw.resolve_led(&scratch.root(), &iface).unwrap();
    assert_eq!(resolved, std::fs::canonicalize(&led_real).unwrap());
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

        rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.attr("profile"), "1");

        rig.module
            .restore(rig.op(Kind::Work).0, saved)
            .await
            .unwrap();
        assert_eq!(rig.attr("profile"), "3");
    });
}
