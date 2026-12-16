// SPDX-License-Identifier: GPL-3.0-or-later AND MIT
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Portions copyright (c) 2026 piyush-tyagi-13 and M4ttiA, MIT - see LICENSE.MIT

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
    drop_writes: bool,
    writes: Vec<(String, String)>,
    go_s_frames: Vec<[u8; GO_S_FRAME_SIZE]>,
    hhd: bool,
    ff_node: Option<PathBuf>,
    rumble_calls: Vec<(u16, u16)>,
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
        self.state
            .lock()
            .unwrap()
            .dev_dir
            .clone()
            .map(|p| (p, "fake"))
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
        if !st.drop_writes {
            st.attrs.insert(key, value.to_owned());
        }
        Ok(())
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
        self.state.lock().unwrap().go_s_frames.push(*frame);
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

#[test]
fn heartbeat_without_app_or_profile_change_never_writes_even_when_unconfirmed() {
    run(async {
        let rig = Rig::go2();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.hw.lock().unwrap().writes.clear();

        // Pad stops accepting writes and last_applied_values is cleared (e.g. sleeping pad).
        rig.hw.lock().unwrap().drop_writes = true;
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
fn rejected_field_write_reverts_and_offline_write_keeps_choice() {
    run(async {
        let rig = Rig::go2();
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
