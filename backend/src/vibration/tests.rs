// SPDX-License-Identifier: GPL-3.0-or-later AND MIT
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Portions copyright (c) 2026 piyush-tyagi-13 and M4ttiA, MIT - see LICENSE.MIT

mod profiles;
mod random;
mod watch;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::{Error, Value, json};

use super::*;
use crate::core::Name;
use crate::core::testing::{Scratch, env, op, run};
use crate::core::work::Kind;

#[derive(Default)]
struct FakeState {
    dev_dir: Option<PathBuf>,
    go_s_dir: Option<PathBuf>,
    attrs: HashMap<String, String>,
    stale_reads: HashMap<String, Vec<String>>,
    fail_reads: bool,
    silent_after_write: bool,
    next_read_times_out: bool,
    drop_writes: bool,
    write_errno: Option<i32>,
    writes: Vec<(String, String)>,
    go_s_frames: Vec<[u8; GO_S_FRAME_SIZE]>,
    go_s_fails: usize,
    hhd: bool,
    ff_node: Option<PathBuf>,
    rumble_calls: Vec<(u16, u16)>,
    /// Done once, when the pad is looked for.
    on_search: Option<Box<dyn FnOnce() + Send>>,
}

struct FakeHw {
    state: Arc<Mutex<FakeState>>,
}

impl FakeHw {
    fn go2(dev_dir: PathBuf) -> (Arc<Self>, Arc<Mutex<FakeState>>) {
        let mut attrs = HashMap::new();
        attrs.insert("rumble_intensity".into(), "low".into());
        attrs.insert(
            "rumble_intensity_index".into(),
            "off low medium high".into(),
        );
        attrs.insert("left_handle/rumble_mode".into(), "standard".into());
        attrs.insert(
            "left_handle/rumble_mode_index".into(),
            "fps racing standard spg rpg".into(),
        );
        attrs.insert("right_handle/rumble_mode".into(), "standard".into());
        attrs.insert("touchpad/vibration_intensity".into(), "low".into());
        attrs.insert(
            "touchpad/vibration_intensity_index".into(),
            "off low medium high".into(),
        );
        attrs.insert("touchpad/vibration_enabled".into(), "false".into());
        let st = Arc::new(Mutex::new(FakeState {
            dev_dir: Some(dev_dir),
            attrs,
            ..FakeState::default()
        }));
        (Arc::new(Self { state: st.clone() }), st)
    }

    fn go_s(hid_dir: PathBuf) -> (Arc<Self>, Arc<Mutex<FakeState>>) {
        let st = Arc::new(Mutex::new(FakeState {
            go_s_dir: Some(hid_dir),
            ..FakeState::default()
        }));
        (Arc::new(Self { state: st.clone() }), st)
    }

    fn rel_key(dev: &Path, path: &Path) -> String {
        path.strip_prefix(dev)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }
}

impl VibeHw for FakeHw {
    fn discover_go2(&self, _root: &Root) -> Option<(PathBuf, &'static str)> {
        let mut st = self.state.lock().unwrap();
        if let Some(then) = st.on_search.take() {
            then();
        }
        st.dev_dir.clone().map(|p| (p, "fake"))
    }

    fn discover_go_s(&self, _root: &Root) -> Option<PathBuf> {
        self.state.lock().unwrap().go_s_dir.clone()
    }

    fn attr_exists(&self, path: &Path) -> bool {
        let st = self.state.lock().unwrap();
        st.dev_dir.as_ref().is_some_and(|d| path.starts_with(d))
    }

    fn read_attr(&self, path: &Path) -> Result<String, Error> {
        let mut st = self.state.lock().unwrap();
        if st.fail_reads {
            return Err(Error::os(None, "pad sleeping"));
        }
        if std::mem::take(&mut st.next_read_times_out) {
            return Err(Error::os(Some(110), "Connection timed out"));
        }
        let dev = st.dev_dir.clone().unwrap_or_default();
        let key = Self::rel_key(&dev, path);
        if let Some(queue) = st.stale_reads.get_mut(&key)
            && !queue.is_empty()
        {
            return Ok(queue.remove(0));
        }
        st.attrs
            .get(&key)
            .cloned()
            .ok_or_else(|| Error::os(Some(2), "No such file"))
    }

    fn write_attr(&self, path: &Path, value: &str) -> Result<(), Error> {
        let mut st = self.state.lock().unwrap();
        let dev = st.dev_dir.clone().unwrap_or_default();
        let key = Self::rel_key(&dev, path);
        st.writes.push((key.clone(), value.to_owned()));
        st.next_read_times_out = st.silent_after_write;
        if !st.drop_writes {
            st.attrs.insert(key, value.to_owned());
        }
        match st.write_errno {
            Some(errno) => Err(Error::os(Some(errno), "write failed")),
            None => Ok(()),
        }
    }

    fn go_s_hidraw(&self, _root: &Root, _hid: &Path) -> Option<(PathBuf, String)> {
        Some((PathBuf::from("/dev/hidraw0"), "240:0".into()))
    }

    fn go_s_send(
        &self,
        _node: &Path,
        _dev_num: &str,
        frame: &[u8; GO_S_FRAME_SIZE],
    ) -> Result<bool, Error> {
        let mut st = self.state.lock().unwrap();
        if st.go_s_fails > 0 {
            st.go_s_fails -= 1;
            return Ok(false);
        }
        st.go_s_frames.push(*frame);
        Ok(true)
    }

    fn hhd_running(&self, _root: &Root) -> bool {
        self.state.lock().unwrap().hhd
    }

    fn find_ff_device(&self, _root: &Root, _want: &(String, String)) -> Option<PathBuf> {
        self.state.lock().unwrap().ff_node.clone()
    }

    fn ff_matches(&self, _root: &Root, node: &Path, _want: &(String, String)) -> bool {
        self.state.lock().unwrap().ff_node.as_deref() == Some(node)
    }

    fn play_rumble(
        &self,
        _node: &Path,
        _want: &(String, String),
        duration_ms: u16,
        magnitude: u16,
    ) -> Result<(), Error> {
        self.state
            .lock()
            .unwrap()
            .rumble_calls
            .push((duration_ms, magnitude));
        Ok(())
    }
}

struct Rig {
    _scratch: Scratch,
    env: Env,
    module: Vibration,
    hw: Arc<Mutex<FakeState>>,
}

impl Rig {
    fn go2() -> Self {
        let scratch = Scratch::go2();
        let dev_dir = scratch.0.join("fake_hid");
        std::fs::create_dir_all(&dev_dir).unwrap();
        let env = env(&scratch);
        let (hw, state) = FakeHw::go2(dev_dir);
        Self {
            _scratch: scratch,
            env,
            module: Vibration::with_hw(hw),
            hw: state,
        }
    }

    /// Where vibration was set to its defaults before, although the pads have other values.
    fn used() -> Self {
        let rig = Self::go2();
        let saved =
            json!({"baseline": {"pending": true}, "game_profiles": {"0": {"settings": {}}}});
        rig._scratch
            .write("settings/vibration_settings.json", &saved.to_string());
        rig
    }

    fn go_s() -> Self {
        let scratch = Scratch::new();
        scratch.write("sys/class/dmi/id/sys_vendor", "LENOVO\n");
        scratch.write("sys/class/dmi/id/product_name", "83L3\n");
        let hid_dir = scratch.0.join("fake_gos");
        std::fs::create_dir_all(&hid_dir).unwrap();
        let env = env(&scratch);
        let (hw, state) = FakeHw::go_s(hid_dir);
        Self {
            _scratch: scratch,
            env,
            module: Vibration::with_hw(hw),
            hw: state,
        }
    }

    fn op(&self, kind: Kind) -> (Op, crate::core::Stop) {
        op(&self.env, Name::Vibration, kind)
    }

    async fn call(&self, rpc: &'static str, args: Vec<Value>) -> Value {
        self.module
            .call(self.op(Kind::Work).0, rpc, args)
            .await
            .unwrap()
    }

    fn writes(&self) -> Vec<(String, String)> {
        self.hw.lock().unwrap().writes.clone()
    }

    fn settings_json(&self) -> Value {
        let text =
            std::fs::read_to_string(self.env.settings.join("vibration_settings.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    }
}

fn decode_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn pure_functions_and_evdev_structs_match_2_5_0_vectors() {
    let all: Value = serde_json::from_str(include_str!("../testdata/vectors.json")).unwrap();
    let suite = &all["vibe_pure"];

    for case in suite["ids"].as_array().unwrap() {
        let actual = device_ids(Path::new(case["path"].as_str().unwrap()));
        let expected = case["out"].as_array().map(|a| {
            (
                a[0].as_str().unwrap().to_owned(),
                a[1].as_str().unwrap().to_owned(),
            )
        });
        assert_eq!(actual, expected);
    }

    for case in suite["profiles"].as_array().unwrap() {
        let raw = if case["raw"].is_null() {
            None
        } else {
            Some(&case["raw"])
        };
        assert_eq!(Profile::coerce(raw).to_json(), case["out"]);
    }

    for case in suite["frames"].as_array().unwrap() {
        let setting = case["setting"].as_str().unwrap();
        let value = case["value"].as_i64().unwrap();
        let res = go_s_frame(setting, value);
        if case["ok"].as_bool().unwrap() {
            assert_eq!(
                res.unwrap().as_slice(),
                decode_hex(case["hex"].as_str().unwrap()).as_slice()
            );
        } else {
            assert!(res.is_err());
        }
    }

    assert_eq!(
        legion_sys::pack_ff_effect(500, 43253).as_slice(),
        decode_hex(suite["ff_effect"].as_str().unwrap()).as_slice()
    );
    assert_eq!(
        legion_sys::pack_input_event(1_700_000_000, 123_456, 7, 1).as_slice(),
        decode_hex(suite["input_event"].as_str().unwrap()).as_slice()
    );
}

#[cfg(unix)] // the name of the rings has colons
#[test]
fn a_go_s_needs_its_driver_and_its_rings() {
    run(async {
        for (driver, rings) in [(false, false), (true, false), (false, true), (true, true)] {
            let rig = Rig::go_s();
            if driver {
                rig._scratch.write(&format!("{GO_S_DRIVERS_REL}/bind"), "");
            }
            if rings {
                rig._scratch.write(GO_S_LED_REL, "");
            }
            let device = Device::detect(&rig.env.root);
            let applies = rig.module.applicable(&rig.env, &device).await.unwrap();
            assert_eq!(applies, driver && rings, "driver {driver}, rings {rings}");
        }
    });
}

#[test]
fn the_page_is_told_whether_the_module_is_ready() {
    run(async {
        let rig = Rig::go2();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let ready = rig.call("vibe_is_ready", vec![]).await;
        assert_eq!(ready, json!({"ready": true, "error": ""}));
        rig.module.worker().lock().setup_error = Some("Not saved.".into());
        let ready = rig.call("vibe_is_ready", vec![]).await;
        assert_eq!(ready, json!({"ready": false, "error": "Not saved."}));
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_pad_that_went_away_takes_only_its_own_values_along() {
    let mut inner = Inner::new();
    let [gone, here] = ["/sys/one", "/sys/two"].map(PathBuf::from);
    for pad in [&gone, &here] {
        let key = (pad.clone(), "rumble_intensity".to_owned());
        inner.attr_cache.insert(key, "low".into());
    }
    inner.device_path = Some(gone);
    inner.forget_device();
    let left: Vec<&PathBuf> = inner.attr_cache.keys().map(|(pad, _)| pad).collect();
    assert_eq!(left, [&here]);
}

#[test]
fn heartbeat_without_app_or_profile_change_never_writes_even_when_unconfirmed() {
    run(async {
        let rig = Rig::go2();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.hw.lock().unwrap().writes.clear();

        // Pad stops accepting writes and last_applied_values is cleared (e.g. sleeping pad).
        {
            let mut hw = rig.hw.lock().unwrap();
            hw.drop_writes = true;
            hw.attrs.insert("rumble_intensity".into(), "off".into()); // so that an apply would write
        }
        rig.module.worker().lock().last_applied_values = None;

        // 5 heartbeats for the same app must ONLY renew the lease: zero hardware writes.
        for _ in 0..5 {
            let res = rig.call("vibe_set_active_app", vec![json!("0")]).await;
            assert_eq!(res["ok"], json!(true));
            assert_eq!(res["state"]["changed"], json!(false));
        }
        assert!(
            rig.writes().is_empty(),
            "heartbeat must not write to unresponsive pad, got: {:?}",
            rig.writes()
        );
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn app_change_applies_with_verify_and_skips_matching_attributes() {
    run(async {
        let rig = Rig::go2();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();

        // Create a game profile for app 250900 that only changes intensity (same rumble_mode).
        assert_eq!(
            rig.call(
                "vibe_set_profile_overwrite",
                vec![json!("250900"), json!(true), json!("Game")]
            )
            .await["ok"],
            json!(true)
        );
        assert_eq!(
            rig.call("vibe_set_active_app", vec![json!("250900")]).await["ok"],
            json!(true)
        );
        assert_eq!(
            rig.call(
                "vibe_set_intensity",
                vec![json!(3), json!("250900"), json!("250900")]
            )
            .await["ok"],
            json!(true)
        );

        // Switch back to desktop ("0"), then back to "250900" with cache cleared:
        // verify=true must skip rumble_mode (already "fps") and only write rumble_intensity.
        assert_eq!(
            rig.call("vibe_set_active_app", vec![json!("0")]).await["ok"],
            json!(true)
        );
        rig.hw.lock().unwrap().writes.clear();
        rig.module.worker().lock().attr_cache.clear();
        let res = rig.call("vibe_set_active_app", vec![json!("250900")]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["state"]["changed"], json!(true));
        assert_eq!(
            rig.writes(),
            vec![("rumble_intensity".into(), "high".into())],
            "verify=true must not rewrite matching rumble_mode"
        );
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn baseline_capture_uses_settled_read_and_blocks_first_write_on_error() {
    run(async {
        let rig = Rig::go2();
        // Pad is asleep at first startup: reads fail.
        rig.hw.lock().unwrap().fail_reads = true;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();

        // Baseline must remain {"pending": true} (not "{}") and zero writes occurred.
        assert_eq!(rig.settings_json()["baseline"], json!({"pending": true}));
        assert!(rig.writes().is_empty());

        // Wake the pad, but inject one stale value on rumble_intensity: settled_read must
        // ignore the single stale value and capture the true stable value ("low").
        {
            let mut hw = rig.hw.lock().unwrap();
            hw.fail_reads = false;
            hw.stale_reads
                .insert("rumble_intensity".into(), vec!["high".into()]);
        }
        let ok = rig
            .module
            .worker()
            .apply_settings(
                &rig.op(Kind::Work).0,
                &Profile::default(),
                None,
                false,
                &[],
                true,
            )
            .unwrap();
        assert!(ok);
        assert_eq!(
            rig.settings_json()["baseline"]["rumble_intensity"],
            json!("low")
        );

        // Withdrawing restores the true captured baseline ("low", "standard", "false").
        rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "low");
        assert_eq!(
            rig.hw.lock().unwrap().attrs["left_handle/rumble_mode"],
            "standard"
        );
        assert_eq!(
            rig.hw.lock().unwrap().attrs["touchpad/vibration_enabled"],
            "false"
        );
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_pad_that_misses_the_first_read_after_a_write_keeps_the_new_value() {
    run(async {
        let rig = Rig::go2();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.hw.lock().unwrap().silent_after_write = true;
        let res = rig
            .call("vibe_set_intensity", vec![json!(3), json!("0"), json!("0")])
            .await;
        assert_eq!(res["ok"], json!(true), "{res}");
        assert_eq!(res["state"]["settings"]["level"], json!(3));
        assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "high");
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn only_a_write_that_timed_out_is_settled_by_what_the_pad_reports() {
    run(async {
        for (errno, dropped, kept) in [(110, false, true), (110, true, false), (5, false, false)] {
            let rig = Rig::used();
            rig.module.start(rig.op(Kind::Start).0).await.unwrap();
            {
                let mut hw = rig.hw.lock().unwrap();
                hw.writes.clear();
                hw.write_errno = Some(errno);
                hw.drop_writes = dropped;
            }
            let res = rig.call("vibe_set_intensity", vec![json!(3)]).await;
            assert_eq!(res["ok"], json!(kept), "errno {errno}: {res}");
            let level = if kept { 3 } else { 2 };
            assert_eq!(res["state"]["settings"]["level"], json!(level));
            if kept {
                assert_eq!(rig.writes().len(), 1, "written once");
            } else {
                assert_eq!(res["error"], json!(NOT_CONFIRMED));
                let records = rig.env.diag.records();
                let failed = records
                    .iter()
                    .find(|r| r["event"] == json!("attribute_write"));
                assert_eq!(failed.unwrap()["error"]["errno"], json!(errno));
            }
            rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
        }
    });
}

#[test]
fn rejected_field_write_reverts_and_offline_write_keeps_choice() {
    run(async {
        let rig = Rig::used();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();

        // Rejected write while connected rolls back saved profile to previous value.
        rig.hw.lock().unwrap().drop_writes = true;
        let res = rig
            .call("vibe_set_intensity", vec![json!(3), json!("0"), json!("0")])
            .await;
        assert_eq!(res["ok"], json!(false));
        assert_eq!(res["error"], json!(NOT_CONFIRMED));
        assert_eq!(res["state"]["settings"]["level"], json!(2));

        // Disconnected controller keeps the saved choice and returns NOT_CONNECTED.
        rig.hw.lock().unwrap().drop_writes = false;
        rig.hw.lock().unwrap().dev_dir = None;
        let res = rig
            .call("vibe_set_intensity", vec![json!(1), json!("0"), json!("0")])
            .await;
        assert_eq!(res["ok"], json!(false));
        assert_eq!(res["error"], json!(NOT_CONNECTED));
        assert_eq!(res["state"]["settings"]["level"], json!(1));

        // Stale expected_app_id is refused.
        let res = rig
            .call(
                "vibe_set_intensity",
                vec![json!(2), json!("999"), json!("0")],
            )
            .await;
        assert_eq!(res["ok"], json!(false));
        assert!(
            res["error"]
                .as_str()
                .unwrap()
                .contains("Active profile changed")
        );
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn go_s_sends_only_changed_settings_and_respects_hhd_guard() {
    run(async {
        let rig = Rig::go_s();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        // Fresh Go S sends nothing until the user changes a setting.
        assert!(rig.hw.lock().unwrap().go_s_frames.is_empty());

        // Mode, touchpad intensity, and test vibration are refused on Go S.
        assert_eq!(
            rig.call("vibe_set_rumble_mode", vec![json!(1)]).await["ok"],
            json!(false)
        );
        assert_eq!(
            rig.call("vibe_set_touchpad_intensity", vec![json!(1)])
                .await["ok"],
            json!(false)
        );
        assert_eq!(
            rig.call("vibe_test_vibration", vec![json!(500)]).await["ok"],
            json!(false)
        );

        // Changing strength sends only the strength frame (08 01 03).
        let res = rig
            .call("vibe_set_intensity", vec![json!(3), json!("0"), json!("0")])
            .await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["state"]["configured"], json!(true));
        let frames = rig.hw.lock().unwrap().go_s_frames.clone();
        assert_eq!(frames.len(), 1);
        assert_eq!(&frames[0][..3], &[0x08, 0x01, 0x03]);

        // When hhd is running, Go S writes are refused.
        rig.hw.lock().unwrap().hhd = true;
        let res = rig
            .call("vibe_set_intensity", vec![json!(1), json!("0"), json!("0")])
            .await;
        assert_eq!(res["ok"], json!(false));

        // Uninstall skips restore on Go S (no extra frames).
        rig.hw.lock().unwrap().hhd = false;
        let before = rig.hw.lock().unwrap().go_s_frames.len();
        // nor does the module send anything when it is turned off
        rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
        rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.hw.lock().unwrap().go_s_frames.len(), before);
    });
}

#[test]
fn test_vibration_validates_level_and_plays_rumble() {
    run(async {
        let rig = Rig::go2();
        // Give dev_dir a valid HID name (virtual path so it works on Windows NTFS too).
        rig.hw.lock().unwrap().dev_dir = Some(PathBuf::from("/fake/0003:17EF:61EB.0001"));
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let ff_node = rig._scratch.0.join("event0");
        std::fs::write(&ff_node, "").unwrap();
        rig.hw.lock().unwrap().ff_node = Some(ff_node);

        // Off level refuses test.
        rig.call("vibe_set_intensity", vec![json!(0), json!("0"), json!("0")])
            .await;
        let res = rig.call("vibe_test_vibration", vec![json!(500)]).await;
        assert_eq!(res["ok"], json!(false));
        assert!(res["error"].as_str().unwrap().contains("Off"));

        // Non-zero level with valid device_ids path plays rumble.
        rig.call("vibe_set_intensity", vec![json!(3), json!("0"), json!("0")])
            .await;
        let res = rig.call("vibe_test_vibration", vec![json!(500)]).await;
        assert_eq!(res["ok"], json!(true), "unexpected failure: {res}");
        assert_eq!(rig.hw.lock().unwrap().rumble_calls.len(), 1);
        assert_eq!(rig.hw.lock().unwrap().rumble_calls[0].0, 500);
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

/// The pads of [`FakeHw::go2`], as a profile.
fn own() -> Value {
    json!({"level": 1, "mode": 2, "touchpadIntensity": 1, "touchpadEnabled": false})
}

#[test]
fn a_new_installation_takes_the_values_of_the_pads_over() {
    run(async {
        // also when they sleep at the start and refuse the first change
        for asleep in [false, true] {
            let rig = Rig::go2();
            rig.hw.lock().unwrap().fail_reads = asleep;
            rig.module.start(rig.op(Kind::Start).0).await.unwrap();
            if asleep {
                for level in [3, 0] {
                    let answer = rig.call("vibe_set_intensity", vec![json!(level)]).await;
                    assert_eq!(answer["error"], NO_ANSWER);
                }
                rig.hw.lock().unwrap().fail_reads = false;
                let answer = rig.call("vibe_set_active_app", vec![json!("1")]).await;
                assert_eq!(answer["state"]["settings"], own());
            }
            assert_eq!(rig.writes(), [], "asleep: {asleep}");
            assert_eq!(
                rig.call("vibe_get_settings", vec![]).await["settings"],
                own()
            );
            // the reset is Companion's own
            rig.call("vibe_reset_to_default", vec![]).await;
            assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "medium");
            rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
        }

        // two handles with different patterns get one, a value the driver does not list the default
        let rig = Rig::go2();
        {
            let mut hw = rig.hw.lock().unwrap();
            let mut set = |attr: &str, value: &str| hw.attrs.insert(attr.into(), value.into());
            set("right_handle/rumble_mode", "racing");
            set("rumble_intensity", "extreme");
        }
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let wrote = [
            ("rumble_intensity", "medium"),
            ("right_handle/rumble_mode", "standard"),
        ];
        assert_eq!(rig.writes(), wrote.map(|(a, v)| (a.into(), v.into())));
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

/// Nothing was written yet, so nothing keeps the module from being turned off and on.
#[test]
fn the_module_can_be_turned_off_before_the_pads_answered() {
    for connected in [true, false] {
        run(async {
            let rig = Rig::go2();
            rig.hw.lock().unwrap().fail_reads = true;
            if !connected {
                rig.hw.lock().unwrap().dev_dir = None;
            }
            rig.module.start(rig.op(Kind::Start).0).await.unwrap();
            rig.call("vibe_set_intensity", vec![json!(3)]).await;
            rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
            rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
            assert_eq!(rig.writes(), [], "{connected}");
            assert_eq!(rig.settings_json()["baseline"], json!({"pending": true}));
        });
    }
}

/// The first look at the pads may fail and the next one, in the same call, work.
#[test]
fn a_profile_switch_answers_with_the_values_just_taken_over() {
    run(async {
        let rig = Rig::go2();
        rig.hw.lock().unwrap().fail_reads = true;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.call("vibe_set_active_app", vec![json!("7")]).await;
        {
            let mut hw = rig.hw.lock().unwrap();
            (hw.fail_reads, hw.next_read_times_out) = (false, true);
        }
        let args = vec![json!("7"), json!(true)];
        let answer = rig.call("vibe_set_profile_overwrite", args).await;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(answer["state"]["settings"], own());
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

fn set_mode(rig: &Rig, side: &str, value: &str) {
    let attr = format!("{side}_handle/rumble_mode");
    rig.hw.lock().unwrap().attrs.insert(attr, value.into());
}

/// hid-lenovo-go answers "unknown" for a pad that has not answered yet.
#[test]
fn an_unknown_mode_is_no_value_of_a_pad() {
    run(async {
        let rig = Rig::go2();
        set_mode(&rig, "left", "unknown");
        set_mode(&rig, "right", "unknown");
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(rig.settings_json()["baseline"], json!({"pending": true}));
        let answer = rig.call("vibe_set_intensity", vec![json!(3)]).await;
        assert_eq!(answer["error"], NO_ANSWER);
        set_mode(&rig, "left", "standard");
        set_mode(&rig, "right", "standard");
        rig.call("vibe_set_active_app", vec![json!("1")]).await;
        assert_eq!(rig.writes(), []);
        let state = rig.call("vibe_get_settings", vec![]).await;
        assert_eq!(state["settings"], own());
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

/// The other pad is left alone until its own value was read, and gets that back.
#[test]
fn one_pad_that_answers_is_enough() {
    for (awake, asleep) in [("right", "left"), ("left", "right")] {
        run(async {
            let rig = Rig::go2();
            set_mode(&rig, asleep, "unknown");
            let mode = |side: &str| {
                rig.hw.lock().unwrap().attrs[&format!("{side}_handle/rumble_mode")].clone()
            };
            let sleeper = format!("{asleep}_handle/rumble_mode");
            let written = || rig.writes().iter().any(|(attr, _)| *attr == sleeper);
            let check = || {
                let (op, _stop) = rig.op(Kind::Work);
                assert!(rig.module.worker().check_profile(&op).unwrap());
            };
            rig.module.start(rig.op(Kind::Start).0).await.unwrap();
            let state = rig.call("vibe_get_settings", vec![]).await;
            assert_eq!(state["settings"], own(), "{awake}");
            for (rpc, value) in [("vibe_set_intensity", 3), ("vibe_set_rumble_mode", 4)] {
                let answer = rig.call(rpc, vec![json!(value)]).await;
                assert_eq!(answer["ok"], true, "{awake}: {answer}");
            }
            assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "high");
            assert_eq!(mode(awake), "rpg");
            rig.call("vibe_reset_to_default", vec![]).await;
            check();
            assert!(!written(), "{awake}");
            assert_eq!(rig.settings_json()["baseline"].get(&sleeper), None);

            // it answers for the first time: its own value is kept, then it follows the other
            set_mode(&rig, asleep, "racing");
            check();
            assert_eq!(rig.settings_json()["baseline"][&sleeper], "racing");
            assert_eq!([mode(awake), mode(asleep)], ["fps", "fps"]);

            // later a pad that says nothing since a restart of the console holds nothing up either
            set_mode(&rig, asleep, "unknown");
            let answer = rig.call("vibe_set_rumble_mode", vec![json!(4)]).await;
            assert_eq!(answer["ok"], true, "{answer}");
            assert_eq!([mode(awake), mode(asleep)], ["rpg", "unknown"]);
            set_mode(&rig, asleep, "fps");
            check();
            assert_eq!(mode(asleep), "rpg");
            rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
            assert_eq!([mode(awake), mode(asleep)], ["standard", "racing"]);
            assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "low");
        });
    }
}

/// The pads are checked again and again: without a new value of theirs nothing is written to the disk.
#[test]
fn a_check_that_learns_nothing_saves_nothing() {
    run(async {
        let rig = Rig::go2();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(rig.settings_json()["baseline"]["rumble_intensity"], "low");
        let file = rig.env.settings.join("vibration_settings.json");
        std::fs::remove_file(&file).unwrap();
        let (op, _stop) = rig.op(Kind::Work);
        rig.module.worker().check_profile(&op).unwrap();
        assert!(!file.exists());
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

/// An uninstall gives back what was read and writes nothing to the pad that never answered.
#[test]
fn a_pad_that_never_answered_is_not_written_by_an_uninstall() {
    run(async {
        let rig = Rig::go2();
        set_mode(&rig, "left", "unknown");
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.call("vibe_set_rumble_mode", vec![json!(4)]).await;
        rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
        let writes = rig.writes();
        assert!(!writes.iter().any(|(attr, _)| attr.starts_with("left")));
        let attrs = &rig.hw.lock().unwrap().attrs;
        assert_eq!(attrs["right_handle/rumble_mode"], "standard");
    });
}

/// Before the pads were first read only what was chosen is Companion's; the rest is theirs.
#[test]
fn a_change_before_the_pads_were_read_leaves_the_rest_to_them() {
    let with = |key: &str, value: Value| {
        let mut all = own();
        all[key] = value;
        all
    };
    run(async {
        // the pads woke, and no check came yet
        let rig = Rig::go2();
        rig.hw.lock().unwrap().fail_reads = true;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.hw.lock().unwrap().fail_reads = false;
        let answer = rig
            .call("vibe_set_touchpad_intensity", vec![json!(3)])
            .await;
        assert_eq!(answer["ok"], true, "{answer}");
        let attr = |name: &str| rig.hw.lock().unwrap().attrs[name].clone();
        assert_eq!(attr("touchpad/vibration_intensity"), "high");
        assert_eq!(attr("rumble_intensity"), "low");
        assert_eq!(attr("right_handle/rumble_mode"), "standard");
        assert_eq!(attr("touchpad/vibration_enabled"), "false");
        // one that is refused then gives back what the pad had
        rig.hw.lock().unwrap().drop_writes = true;
        let answer = rig.call("vibe_set_intensity", vec![json!(3)]).await;
        assert_eq!(answer["error"], NOT_CONFIRMED);
        assert_eq!(
            answer["state"]["settings"],
            with("touchpadIntensity", json!(3))
        );
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();

        // no controller, or one that sleeps, while Per-game profile is switched on
        for connected in [false, true] {
            let rig = Rig::go2();
            let dir = rig.hw.lock().unwrap().dev_dir.clone();
            rig.hw.lock().unwrap().fail_reads = true;
            if !connected {
                rig.hw.lock().unwrap().dev_dir = None;
            }
            rig.module.start(rig.op(Kind::Start).0).await.unwrap();
            rig.call("vibe_set_active_app", vec![json!("7")]).await;
            let mut level = 1;
            if !connected {
                let answer = rig.call("vibe_set_intensity", vec![json!(3)]).await;
                assert_eq!(answer["error"], NOT_CONNECTED);
                level = 3;
            }
            let args = vec![json!("7"), json!(true)];
            rig.call("vibe_set_profile_overwrite", args).await;
            if !connected {
                let args = vec![json!(false)];
                rig.call("vibe_set_touchpad_enabled", args).await;
                rig.call("vibe_set_touchpad_intensity", vec![json!(0)])
                    .await;
            }
            assert_eq!(rig.writes(), [], "{connected}");
            {
                let mut hw = rig.hw.lock().unwrap();
                (hw.dev_dir, hw.fail_reads) = (dir, false);
            }
            let (op, _stop) = rig.op(Kind::Work);
            assert!(rig.module.worker().check_profile(&op).unwrap());
            let saved = rig.settings_json();
            let mut game = with("level", json!(level));
            assert_eq!(saved["game_profiles"]["0"]["settings"], game, "{connected}");
            if !connected {
                game["touchpadIntensity"] = json!(0);
            }
            assert_eq!(saved["game_profiles"]["7"]["settings"], game, "{connected}");
            assert_eq!(saved["game_profiles"]["7"]["overwrite"], true);
            assert_eq!(saved["baseline"]["rumble_intensity"], "low");
            // from now on every value there is a choice
            assert_eq!(saved["chosen"], Value::Null);
            rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
        }

        // the reset is a choice of every value
        let rig = Rig::go2();
        rig.hw.lock().unwrap().fail_reads = true;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.call("vibe_reset_to_default", vec![]).await;
        rig.hw.lock().unwrap().fail_reads = false;
        let (op, _stop) = rig.op(Kind::Work);
        assert!(rig.module.worker().check_profile(&op).unwrap());
        assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "medium");
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn an_existing_installation_keeps_its_vibration() {
    run(async {
        let profile = |level: i64| {
            json!({"overwrite": false, "settings": {"level": level, "mode": 0,
                "touchpadIntensity": 2, "touchpadEnabled": true}})
        };
        // as 2.5.0 left them: with and without a choice, and one made before the pads ever answered
        for (saved, level) in [
            (json!({"baseline": {}}), "medium"),
            (json!({"game_profiles": {"0": profile(3)}}), "high"),
            (
                json!({"baseline": {"pending": true}, "game_profiles": {"0": profile(3)}}),
                "high",
            ),
        ] {
            let rig = Rig::go2();
            let text = saved.to_string();
            let folder = &rig.env.settings;
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join("vibration_settings.json"), text).unwrap();
            rig.module.start(rig.op(Kind::Start).0).await.unwrap();
            let held = rig.hw.lock().unwrap().attrs["rumble_intensity"].clone();
            assert_eq!(held, level, "{saved}");
            rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
        }
    });
}

#[test]
fn a_game_profile_without_a_controller_is_saved_and_said_so() {
    run(async {
        let rig = Rig::go2();
        rig.hw.lock().unwrap().dev_dir = None;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let args = vec![json!("250900"), json!(true)];
        let answer = rig.call("vibe_set_profile_overwrite", args).await;
        assert_eq!(answer["error"], NOT_CONNECTED);
        let saved = &rig.settings_json()["game_profiles"]["250900"];
        assert_eq!(saved["overwrite"], true);
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn restore_baseline_skips_defaults_when_pending_capture_fails() {
    run(async {
        let rig = Rig::go2();
        // Controller reads fail from the start, so baseline stays {"pending": true} and we never wrote to it.
        rig.hw.lock().unwrap().fail_reads = true;
        let (op, _stop) = rig.op(Kind::Cleanup);
        let worker = rig.module.worker();
        let restored = worker.restore_baseline(&op).unwrap();
        assert!(!restored);
        assert!(
            rig.hw.lock().unwrap().writes.is_empty(),
            "must not overwrite untouched controller with DEFAULT_PROFILE"
        );
    });
}

#[test]
fn drift_loop_survives_controller_maintenance_pause() {
    run(async {
        let rig = Rig::go2();
        let (op, stop) = rig.op(Kind::Work);
        let worker = rig.module.worker();
        // Hold maintenance pause while wait_stop runs inside drift_loop.
        assert!(rig.env.shared.pause());
        let handle = tokio::task::spawn_local(async move { drift_loop(op, worker).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !handle.is_finished(),
            "drift_loop must survive controller maintenance pause"
        );
        rig.env.shared.resume();
        stop.request();
        let res = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(res.unwrap_err().name(), STOPPED);
    });
}

fn event(action: &str, path: &str) -> std::io::Result<Uevent> {
    let text = format!("{action}@{path}\0ACTION={action}\0SUBSYSTEM=hid\0");
    Ok(Uevent::parse(text.as_bytes()).unwrap())
}

const PAD: &str = "/devices/usb1/0003:17EF:61EB.0001";

impl Rig {
    /// The pad where an event says it is.
    fn at_pad(self) -> Self {
        let dir = self.env.root.path(&format!("sys{PAD}"));
        self.hw.lock().unwrap().dev_dir = Some(dir);
        self
    }

    /// Run the watch over these events; it is stopped when it asks for one more, so it outlived them.
    async fn hotplug(&self, events: Vec<std::io::Result<Uevent>>) {
        let (op, stop) = self.op(Kind::Work);
        let queue = Mutex::new(std::collections::VecDeque::from(events));
        let next = async move || {
            let event = queue.lock().unwrap().pop_front();
            if event.is_none() {
                tokio::time::sleep(Duration::from_secs(5)).await;
                stop.request();
            }
            event.unwrap_or_else(|| Ok(Uevent::lost()))
        };
        let end = hotplug_loop(op, self.module.worker(), next).await;
        assert_eq!(end.unwrap_err().name(), STOPPED);
    }

    fn logged(&self, action: &str) -> usize {
        self.env
            .diag
            .records()
            .iter()
            .filter(|r| r["event"] == json!(action))
            .count()
    }
}

/// Run the periodic check for this long.
async fn drift_for(rig: &Rig, seconds: u64) {
    let (op, stop) = rig.op(Kind::Work);
    let task = tokio::task::spawn_local(drift_loop(op, rig.module.worker()));
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    stop.request();
    assert_eq!(task.await.unwrap().unwrap_err().name(), STOPPED);
}

#[test]
fn go_s_sends_a_failed_setting_again_with_back_off_and_nothing_after_it_arrived() {
    run(async {
        let rig = Rig::go_s();
        rig.call("vibe_set_intensity", vec![json!(3), json!("0"), json!("0")])
            .await;
        rig.hw.lock().unwrap().go_s_frames.clear();
        drift_for(&rig, 3600).await;
        assert!(rig.hw.lock().unwrap().go_s_frames.is_empty());

        // Refused now and at the next two tries, 30 and 60 s later; the third, 120 s later, arrives.
        let args = vec![json!("250900"), json!(true), json!("Game")];
        rig.call("vibe_set_profile_overwrite", args).await;
        rig.hw.lock().unwrap().go_s_frames.clear();
        rig.hw.lock().unwrap().go_s_fails = 3;
        let answer = rig.call("vibe_set_active_app", vec![json!("250900")]).await;
        assert_eq!(answer["error"], json!(NOT_CONFIRMED));
        let (op, stop) = rig.op(Kind::Work);
        let task = tokio::task::spawn_local(drift_loop(op, rig.module.worker()));
        let left = || rig.hw.lock().unwrap().go_s_fails;
        tokio::time::sleep(Duration::from_secs(25)).await;
        assert_eq!(left(), 2);
        tokio::time::sleep(Duration::from_secs(15)).await;
        assert_eq!(left(), 1);
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert_eq!(left(), 1);
        tokio::time::sleep(Duration::from_secs(25)).await;
        assert_eq!(left(), 0);
        assert!(rig.hw.lock().unwrap().go_s_frames.is_empty());
        tokio::time::sleep(Duration::from_secs(3600)).await;
        stop.request();
        assert!(task.await.unwrap().is_err());
        let frames = rig.hw.lock().unwrap().go_s_frames.clone();
        assert_eq!(frames.len(), 1, "one frame arrived and none after it");
        assert_eq!(&frames[0][..2], &[0x08, 0x01]);
    });
}

#[test]
fn an_untouched_go_s_never_gets_a_frame() {
    run(async {
        let rig = Rig::go_s();
        let worker = rig.module.worker();
        let start = worker.apply_active(&rig.op(Kind::Start).0, None);
        assert!(start.unwrap().0);
        rig.call("vibe_set_active_app", vec![json!("250900")]).await;
        rig.hotplug(vec![event("bind", PAD)]).await;
        drift_for(&rig, 3600).await;
        assert!(rig.hw.lock().unwrap().go_s_frames.is_empty());
    });
}

/// After a restart only what was changed here is sent, and never while hhd owns the controller.
#[test]
fn a_restarted_go_s_gets_only_the_settings_changed_here() {
    run(async {
        let rig = Rig::go_s();
        let args = vec![json!(false), json!("0"), json!("0")];
        let answer = rig.call("vibe_set_touchpad_enabled", args).await;
        assert_eq!(answer["ok"], json!(true), "{answer}");
        let sent = std::mem::take(&mut rig.hw.lock().unwrap().go_s_frames);
        let again = Vibration::with_hw(rig.module.hw.clone()).worker();
        rig.hw.lock().unwrap().hhd = true;
        let start = || again.apply_active(&rig.op(Kind::Start).0, None).unwrap().0;
        assert!(!start());
        assert!(rig.hw.lock().unwrap().go_s_frames.is_empty());
        rig.hw.lock().unwrap().hhd = false;
        assert!(start());
        assert_eq!(rig.hw.lock().unwrap().go_s_frames, sent);
        assert_eq!(&sent[0][..3], &[0x08, 0x03, 0x00]);
        assert_eq!(sent.len(), 1);
    });
}

#[test]
fn a_stop_ends_a_check_before_the_next_attribute() {
    run(async {
        let rig = Rig::go2();
        let worker = rig.module.worker();
        assert!(worker.check_profile(&rig.op(Kind::Work).0).unwrap());
        rig.hw.lock().unwrap().writes.clear();
        let (op, stop) = rig.op(Kind::Work);
        stop.request();
        let applied = worker.apply_settings(&op, &Profile::default(), None, true, &[], true);
        assert!(!applied.unwrap_or(false));
        assert!(rig.writes().is_empty());
    });
}

#[test]
fn every_setting_reaches_the_pad_and_the_reset_takes_them_all_back() {
    run(async {
        let rig = Rig::used();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let attr = |name: &str| rig.hw.lock().unwrap().attrs[name].clone();
        let pad = || {
            [
                "rumble_intensity",
                "left_handle/rumble_mode",
                "right_handle/rumble_mode",
                "touchpad/vibration_intensity",
                "touchpad/vibration_enabled",
            ]
            .map(attr)
        };
        let before = pad();
        let defaults = rig.call("vibe_get_settings", vec![]).await["settings"].clone();
        for (rpc, value, field) in [
            ("vibe_set_intensity", json!(3), "level"),
            ("vibe_set_rumble_mode", json!(1), "mode"),
            ("vibe_set_touchpad_intensity", json!(3), "touchpadIntensity"),
            ("vibe_set_touchpad_enabled", json!(false), "touchpadEnabled"),
        ] {
            let answer = rig.call(rpc, vec![value.clone()]).await;
            assert_eq!(answer["ok"], true, "{rpc}: {answer}");
            assert_eq!(answer["state"]["settings"][field], value, "{rpc}");
        }
        assert_eq!(pad(), ["high", "racing", "racing", "high", "false"]);
        rig.hw.lock().unwrap().writes.clear();
        for (rpc, value) in [
            ("vibe_set_intensity", json!("3")),
            ("vibe_set_rumble_mode", json!(true)),
            ("vibe_set_touchpad_intensity", Value::Null),
            ("vibe_set_touchpad_enabled", json!(1)),
        ] {
            assert_eq!(rig.call(rpc, vec![value]).await["ok"], false, "{rpc}");
        }
        let elsewhere = vec![json!("42"), json!("42")];
        let refused = rig.call("vibe_reset_to_default", elsewhere).await;
        assert_eq!(refused["ok"], false, "another game's page");
        assert!(rig.writes().is_empty());

        let answer = rig.call("vibe_reset_to_default", vec![]).await;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(answer["state"]["settings"], defaults);
        assert_eq!(pad(), before);
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_full_profile_list_takes_edits_but_no_new_game() {
    run(async {
        let rig = Rig::go2();
        let worker = rig.module.worker();
        let mut profiles = worker.load_profiles(&rig.env).unwrap();
        let entry = |_| ProfileEntry {
            overwrite: true,
            settings: Profile::default(),
            name: None,
        };
        for id in 1..=MAX_GAME_PROFILES {
            profiles.insert(id.to_string(), entry(id));
        }
        worker.save_profiles(&rig.env, &profiles).unwrap();
        let count = worker.load_profiles(&rig.env).unwrap().len();
        assert!(count >= MAX_GAME_PROFILES);
        let overwrite = |id: &str| vec![json!(id), json!(true), json!("Game")];
        let answer = rig
            .call("vibe_set_profile_overwrite", overwrite("999999"))
            .await;
        let limit = "The vibration profile limit has been reached.";
        assert_eq!(answer["error"], json!(limit));
        rig.call("vibe_set_active_app", vec![json!("7")]).await;
        let edit = vec![json!(3), json!("7"), json!("7")];
        let answer = rig.call("vibe_set_intensity", edit).await;
        assert_eq!(answer["ok"], json!(true), "{answer}");
        let after = worker.load_profiles(&rig.env).unwrap();
        assert_eq!((after.len(), after["7"].settings.level), (count, 3));
    });
}

#[test]
fn a_go_s_that_just_appeared_gets_its_settings_after_the_drivers_setup() {
    run(async {
        let rig = Rig::go_s();
        let answer = rig
            .call("vibe_set_intensity", vec![json!(3), json!("0"), json!("0")])
            .await;
        assert_eq!(answer["ok"], json!(true));
        assert_eq!(rig.env.clock.now(), Duration::from_secs(1000) + GO_S_SETTLE);
        // Known by now: no second wait.
        rig.call("vibe_set_intensity", vec![json!(2), json!("0"), json!("0")])
            .await;
        assert_eq!(rig.env.clock.now(), Duration::from_secs(1000) + GO_S_SETTLE);

        // A stop during the wait sends nothing.
        rig.module.worker().lock().go_s_seen = None;
        rig.hw.lock().unwrap().go_s_frames.clear();
        let (op, stop) = rig.op(Kind::Work);
        stop.request();
        let worker = rig.module.worker();
        let sent = worker.apply_settings(&op, &Profile::default(), None, false, &[], true);
        assert!(!sent.unwrap_or(false));
        assert!(rig.hw.lock().unwrap().go_s_frames.is_empty());
    });
}

#[test]
fn the_check_of_a_silent_pad_backs_off_and_an_app_change_starts_it_over() {
    run(async {
        let rig = Rig::go2();
        let worker = rig.module.worker();
        rig.hw.lock().unwrap().fail_reads = true;
        let mut intervals = Vec::new();
        for _ in 0..5 {
            assert!(!worker.check_profile(&rig.op(Kind::Work).0).unwrap());
            intervals.push(worker.lock().drift_interval.as_secs());
        }
        assert_eq!(intervals, [60, 120, 240, 300, 300]);
        // A report of the same app leaves it alone; another app's does not wait five minutes.
        rig.call("vibe_set_active_app", vec![json!("0")]).await;
        assert_eq!(worker.lock().drift_interval.as_secs(), 300);
        rig.call("vibe_set_active_app", vec![json!("250900")]).await;
        assert_eq!(worker.lock().drift_interval, DRIFT_INTERVAL);

        worker.check_profile(&rig.op(Kind::Work).0).unwrap();
        let args = vec![json!("250900"), json!(true), json!("Game")];
        rig.call("vibe_set_profile_overwrite", args).await;
        assert_eq!(worker.lock().drift_interval, DRIFT_INTERVAL);

        rig.hw.lock().unwrap().fail_reads = false;
        assert!(worker.check_profile(&rig.op(Kind::Work).0).unwrap());
        assert_eq!(worker.lock().drift_interval, DRIFT_INTERVAL);
    });
}

#[test]
fn the_profile_is_read_under_the_lock_an_edit_holds() {
    run(async {
        let rig = Rig::go2();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let worker = rig.module.worker();
        let (w, held) = (worker.clone(), worker.settings_guard());
        let op = rig.op(Kind::Work).0;
        let pass = std::thread::spawn(move || w.apply_active(&op, None).unwrap().1);
        std::thread::sleep(Duration::from_millis(50)); // only makes a wrong order show
        let mut profiles = worker.load_profiles(&rig.env).unwrap();
        profiles.get_mut("0").unwrap().settings.level = 3;
        worker.save_profiles(&rig.env, &profiles).unwrap();
        drop(held);
        assert_eq!(pass.join().unwrap().level, 3);
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_pad_that_comes_back_gets_its_profile_and_the_panel_its_status() {
    run(async {
        let mut rig = Rig::go2().at_pad();
        let sent: Arc<Mutex<Vec<String>>> = Arc::default();
        let events = sent.clone();
        rig.env.emit = Arc::new(move |name, _| events.lock().unwrap().push(name.to_owned()));
        let worker = rig.module.worker();
        worker.lock().drift_interval = DRIFT_MAX_INTERVAL;
        rig.hotplug(vec![event("bind", PAD)]).await;
        assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "medium");
        assert_eq!(worker.lock().discovery_method.as_deref(), Some("udev-bind"));
        assert_eq!(worker.lock().drift_interval, DRIFT_INTERVAL);
        assert_eq!(sent.lock().unwrap().len(), 1);

        // Another HID device, or a removal that arrives after the rebind, changes nothing.
        let other = "/devices/usb1/0003:046D:C52B.0002";
        rig.hotplug(vec![event("change", other), event("remove", PAD)])
            .await;
        assert!(worker.lock().device_path.is_some());
        assert_eq!(sent.lock().unwrap().len(), 1);

        rig.hw.lock().unwrap().dev_dir = None;
        rig.hotplug(vec![event("remove", PAD)]).await;
        assert!(worker.lock().device_path.is_none());
        assert_eq!(sent.lock().unwrap().len(), 2);
    });
}

#[test]
fn lost_events_are_followed_by_one_look_for_the_pad() {
    run(async {
        let rig = Rig::go2().at_pad();
        let lost = || Err(std::io::Error::other("no buffer space"));
        rig.hotplug(vec![lost(), Ok(Uevent::lost())]).await;
        assert_eq!(rig.hw.lock().unwrap().attrs["rumble_intensity"], "medium");
        assert_eq!(rig.logged("hotplug_read_failed"), 1);
        assert_eq!(rig.logged("hotplug"), 1);

        // The Go S: once too, however many reads failed.
        let rig = Rig::go_s();
        rig.call("vibe_set_intensity", vec![json!(3), json!("0"), json!("0")])
            .await;
        rig.hw.lock().unwrap().go_s_frames.clear();
        rig.hotplug(vec![lost(), lost(), lost()]).await;
        assert_eq!(rig.hw.lock().unwrap().go_s_frames.len(), 1);
    });
}

#[test]
fn a_failed_event_does_not_end_the_watch() {
    run(async {
        let rig = Rig::go2().at_pad();
        let files = ["", ".last-good"].map(|end| format!("settings/vibration_settings.json{end}"));
        for file in &files {
            rig._scratch.write(file, "{broken"); // the settings are lost
        }
        rig.hotplug(vec![event("bind", PAD)]).await;
        assert_eq!(rig.logged("hotplug_event_failed"), 1);
        assert!(rig.writes().is_empty());
        for file in &files {
            std::fs::remove_file(rig._scratch.0.join(file)).unwrap();
        }
        rig.hotplug(vec![event("bind", PAD)]).await;
        assert!(!rig.writes().is_empty());
    });
}

#[test]
fn a_rebound_go_s_waits_for_the_drivers_setup_again() {
    run(async {
        let rig = Rig::go_s();
        let dir = rig.env.root.path(&format!("sys{PAD}"));
        rig.hw.lock().unwrap().go_s_dir = Some(dir);
        rig.call("vibe_set_intensity", vec![json!(3), json!("0"), json!("0")])
            .await;
        let before = rig.env.clock.now();
        rig.hotplug(vec![event("unbind", PAD), event("bind", PAD)])
            .await;
        assert_eq!(rig.env.clock.now() - before, GO_S_SETTLE);
        let frames = rig.hw.lock().unwrap().go_s_frames.clone();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], frames[1]);
    });
}

#[test]
fn a_wake_writes_only_what_the_pad_lost() {
    run(async {
        let rig = Rig::used();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        {
            let mut hw = rig.hw.lock().unwrap();
            hw.writes.clear();
            hw.attrs.insert("rumble_intensity".into(), "off".into());
        }
        let op = rig.op(Kind::Work).0;
        let answer = run_reapply(&op, &rig.module.worker(), true).await.unwrap();
        assert_eq!(answer["ok"], json!(true));
        assert_eq!(rig.writes(), [("rumble_intensity".into(), "medium".into())]);
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

/// The later pad gets its mode when it answers, not at the next check; the button does not wait for one that sleeps.
#[test]
fn a_wake_waits_for_the_later_pad_and_the_button_does_not() {
    run(async {
        let rig = Rig::used();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let mode = || rig.hw.lock().unwrap().attrs["left_handle/rumble_mode"].clone();
        let wanted = mode();
        assert_ne!(wanted, "racing");
        let worker = rig.module.worker();
        let op = rig.op(Kind::Work).0;

        set_mode(&rig, "left", "unknown");
        let began = Instant::now();
        let answer = run_reapply(&op, &worker, false).await.unwrap();
        assert_eq!(answer["ok"], json!(true));
        assert!(began.elapsed() < REAPPLY_STEP, "{:?}", began.elapsed());

        let answers = async {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            set_mode(&rig, "left", "racing");
        };
        let (answer, ()) = tokio::join!(run_reapply(&op, &worker, true), answers);
        assert_eq!(answer.unwrap()["ok"], json!(true));
        assert_eq!(mode(), wanted);
        assert!(began.elapsed() < Duration::from_secs(3));

        // one that stays asleep ends the wait, and is no failure
        set_mode(&rig, "left", "unknown");
        let began = Instant::now();
        let answer = run_reapply(&op, &worker, true).await.unwrap();
        assert_eq!(answer["ok"], json!(true));
        assert!(began.elapsed() < REAPPLY_WAIT + 2 * REAPPLY_STEP);
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn the_test_rumble_takes_the_first_node_with_the_ids_and_rumble() {
    let scratch = Scratch::new();
    let node = |name: &str, vendor: Option<&str>, product: Option<&str>| {
        scratch.write(&format!("dev/input/{name}"), "");
        for (file, id) in [("vendor", vendor), ("product", product)] {
            if let Some(id) = id {
                let path = format!("sys/class/input/{name}/device/id/{file}");
                scratch.write(&path, &format!("{id}\n"));
            }
        }
    };
    node("js0", Some("17ef"), Some("61eb"));
    node("eventx", Some("17ef"), Some("61eb"));
    node("event1", Some("046d"), Some("61eb"));
    node("event2", Some("17ef"), Some("61ec"));
    node("event3", None, Some("61eb"));
    node("event4", Some("17ef"), None);
    node("event5", Some("17ef"), Some("61eb")); // the pad's other node, without rumble
    node("event10", Some("17ef"), Some("61eb"));
    node("event9", Some("17EF"), Some("61EB"));
    let want = ("17ef".to_owned(), "61eb".to_owned());
    let pick = |rumble: &[&str]| {
        let opened = Mutex::new(Vec::new());
        let name = |node: &Path| node.file_name().unwrap().to_str().unwrap().to_owned();
        let found = RealHw.first_ff_device(&scratch.root(), &want, |node| {
            opened.lock().unwrap().push(name(node));
            rumble.contains(&name(node).as_str())
        });
        (found.as_deref().map(name), opened.into_inner().unwrap())
    };
    let all = [
        "js0", "eventx", "event1", "event2", "event3", "event4", "event9", "event10",
    ];
    assert_eq!(
        pick(&all),
        (
            Some("event9".to_owned()),
            vec!["event5".to_owned(), "event9".to_owned()]
        )
    );
    assert_eq!(pick(&["event10"]).0.as_deref(), Some("event10"));
    assert_eq!(
        pick(&[]),
        (
            None,
            ["event5", "event9", "event10"].map(str::to_owned).to_vec()
        )
    );
}

#[cfg(unix)]
mod real_files {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn the_pad_is_found_under_the_path_the_kernel_reports() {
        let scratch = Scratch::go2();
        scratch.write(&format!("sys{PAD}/rumble_intensity"), "low\n");
        scratch.write("sys/devices/usb1/0003:046D:C52B.0002/name", "mouse\n");
        let bus = scratch.0.join("sys/bus/hid/devices");
        std::fs::create_dir_all(&bus).unwrap();
        for name in ["0003:17EF:61EB.0001", "0003:046D:C52B.0002"] {
            let device = std::path::Path::new("../../../devices/usb1").join(name);
            symlink(device, bus.join(name)).unwrap();
        }
        let found = RealHw.discover_go2(&scratch.root()).unwrap();
        let reported = scratch.root().path(&format!("sys{PAD}"));
        assert_eq!(found, (std::fs::canonicalize(&reported).unwrap(), "pyudev"));
        assert_eq!(found.0, reported);
    }

    /// The Go S as its driver shows it.
    fn go_s() -> (Scratch, PathBuf) {
        go_s_as("sys/devices/usb3", "1A86:E310", GO_S_DRIVER)
    }

    /// The same with its HID device in `folder`, with this identity and driver.
    fn go_s_as(folder: &str, id: &str, driver: &str) -> (Scratch, PathBuf) {
        let scratch = Scratch::new();
        std::fs::create_dir_all(scratch.0.join("sys/devices")).unwrap();
        let hid = &format!("{folder}/0003:{id}.0003");
        scratch.write(&format!("{hid}/touchpad/linux_mode"), "auto\n");
        std::fs::write(
            scratch.0.join(hid).join("report_descriptor"),
            GO_S_USAGE_PAGE,
        )
        .unwrap();
        scratch.write(&format!("{hid}/hidraw/hidraw4/dev"), "240:4\n");
        let led = Path::new(GO_S_LED_REL).file_name().unwrap();
        let leds = scratch.0.join(hid).join("leds").join(led);
        std::fs::create_dir_all(&leds).unwrap();
        let link = scratch.0.join(GO_S_LED_REL);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&leds, link).unwrap();
        let driver = scratch.0.join("sys/bus/hid/drivers").join(driver);
        std::fs::create_dir_all(&driver).unwrap();
        symlink(driver, scratch.0.join(hid).join("driver")).unwrap();
        let hid = std::fs::canonicalize(scratch.0.join(hid)).unwrap();
        (scratch, hid)
    }

    #[test]
    fn the_go_s_interface_needs_every_mark_of_its_driver() {
        let (scratch, hid) = go_s();
        let root = scratch.root();
        assert_eq!(RealHw.discover_go_s(&root), Some(hid.clone()));
        let node = root.path("dev/hidraw4");
        assert_eq!(
            RealHw.go_s_hidraw(&root, &hid),
            Some((node, "240:4".into()))
        );

        std::fs::create_dir(hid.join("hidraw/hidraw5")).unwrap();
        assert_eq!(RealHw.go_s_hidraw(&root, &hid), None, "which of the two?");

        std::fs::write(hid.join("report_descriptor"), [0x05, 0x01]).unwrap();
        assert_eq!(RealHw.discover_go_s(&root), None);
        std::fs::write(hid.join("report_descriptor"), GO_S_USAGE_PAGE).unwrap();
        std::fs::remove_file(hid.join("touchpad/linux_mode")).unwrap();
        assert_eq!(RealHw.discover_go_s(&root), None);

        const USB: &str = "sys/devices/usb3";
        for (folder, id, driver, ours) in [
            (USB, "1A86:E310", GO_S_DRIVER, true),
            (USB, "1A86:E311", GO_S_DRIVER, true),
            (USB, "1A86:E312", GO_S_DRIVER, false),
            (USB, "17EF:E310", GO_S_DRIVER, false),
            (USB, "1A86:E310", "hid-generic", false),
            ("sys/fake", "1A86:E310", GO_S_DRIVER, false),
        ] {
            let (scratch, hid) = go_s_as(folder, id, driver);
            let found = RealHw.discover_go_s(&scratch.root());
            assert_eq!(found, ours.then_some(hid), "{folder} {id} {driver}");
        }
    }

    #[test]
    fn a_go_s_frame_goes_only_to_the_device_node_that_was_found() {
        let scratch = Scratch::new();
        scratch.write("dev/hidraw4", "");
        let file = scratch.0.join("dev/hidraw4");
        let frame = [0; GO_S_FRAME_SIZE];
        assert!(!RealHw.go_s_send(&file, "240:4", &frame).unwrap());
        assert_eq!(scratch.read("dev/hidraw4"), "");
        // A character device of another number, and a link to one.
        let null = Path::new("/dev/null");
        assert!(!RealHw.go_s_send(null, "240:4", &frame).unwrap());
        assert!(RealHw.go_s_send(null, "1:3", &frame).unwrap());
        let link = scratch.0.join("dev/link");
        symlink(null, &link).unwrap();
        assert!(RealHw.go_s_send(&link, "1:3", &frame).is_err());
    }

    #[test]
    fn a_go_s_node_that_nobody_reads_is_refused_at_once() {
        let scratch = Scratch::new();
        let pipe = scratch.0.join("hidraw4");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let (done, answer) = std::sync::mpsc::channel();
        // In a thread: opened without O_NONBLOCK it would wait for a reader for ever.
        std::thread::spawn(move || {
            let sent = RealHw.go_s_send(&pipe, "240:4", &[0; GO_S_FRAME_SIZE]);
            done.send(sent.is_err())
        });
        assert_eq!(answer.recv_timeout(Duration::from_secs(10)), Ok(true));
    }

    #[test]
    fn a_hidraw_node_without_a_proper_name_and_number_is_not_used() {
        for (name, number, ours) in [
            ("hidraw4", "240:4", true),
            ("hidraw", "240:4", false),
            ("hidraw4x", "240:4", false),
            ("hidraw4", "240", false),
            ("hidraw4", ":4", false),
            ("hidraw4", "240:", false),
            ("hidraw4", "x:4", false),
            ("hidraw4", "240:x", false),
        ] {
            let scratch = Scratch::new();
            scratch.write(&format!("pad/hidraw/{name}/dev"), &format!("{number}\n"));
            let found = RealHw.go_s_hidraw(&scratch.root(), &scratch.0.join("pad"));
            assert_eq!(found.is_some(), ours, "{name} {number}");
        }
    }

    #[test]
    fn the_drivers_files_are_read_and_written_as_they_are() {
        let scratch = Scratch::new();
        scratch.write("pad/rumble_intensity", "medium\n");
        let file = scratch.0.join("pad/rumble_intensity");
        let none = scratch.0.join("pad/none");
        assert!(RealHw.attr_exists(&file) && !RealHw.attr_exists(&none));
        assert_eq!(RealHw.read_attr(&file).unwrap(), "medium");
        RealHw.write_attr(&file, "low").unwrap();
        assert_eq!(scratch.read("pad/rumble_intensity"), "low\n");
        assert!(RealHw.read_attr(&none).is_err() && RealHw.write_attr(&none, "low").is_err());
        assert!(!none.exists());
    }

    #[test]
    fn only_a_running_hhd_is_one() {
        let scratch = Scratch::new();
        assert!(!RealHw.hhd_running(&scratch.root()));
        scratch.write("proc/7/comm", "hhd-ui\n");
        assert!(!RealHw.hhd_running(&scratch.root()));
        scratch.write("proc/8/comm", "hhd\n");
        assert!(RealHw.hhd_running(&scratch.root()));
    }

    #[test]
    fn a_node_that_is_no_input_device_gets_no_test_rumble() {
        let scratch = Scratch::new();
        scratch.write("dev/input/event5", "");
        for (file, id) in [("vendor", "17ef"), ("product", "61eb")] {
            scratch.write(&format!("sys/class/input/event5/device/id/{file}"), id);
        }
        let want = ("17ef".to_owned(), "61eb".to_owned());
        assert_eq!(RealHw.find_ff_device(&scratch.root(), &want), None);
        let node = scratch.0.join("dev/input/event5");
        assert!(RealHw.play_rumble(&node, &want, 100, 1).is_err());
        assert_eq!(scratch.read("dev/input/event5"), "");
    }
}
