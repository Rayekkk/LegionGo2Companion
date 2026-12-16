// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use serde_json::{Value, json};

use super::profile::{
    ACTION_LABELS, PROFILE_NAME, RemapState, build_profile, mapping_blocks, profile_matches,
    profile_name, render_mapping, restore_confirmed, valid_profile,
};
use super::{Remap, RemapHw, remap_err};
use crate::core::device::Device;
use crate::core::testing::{Scratch, env, op, run};
use crate::core::work::Kind;
use crate::core::{Module, Name};

const BASELINE_YAML: &str = "\
version: 1
kind: DeviceProfile
name: Legion Go 2 Default
mapping:
- name: Desktop
  source_event:
    gamepad:
      button: Keyboard
  target_events:
  - gamepad:
      button: Guide
  - gamepad:
      button: North
- name: Page
  source_event:
    gamepad:
      button: QuickAccess2
  target_events:
  - gamepad:
      button: Screenshot
- name: Other
  source_event:
    gamepad:
      button: East
  target_events:
  - gamepad:
      button: East
";

struct FakeState {
    profile: String,
    tree: String,
    name: String,
    caps: Vec<String>,
    version: String,
    stopping: bool,
    load_calls: usize,
    fail_bus: Option<String>,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            profile: BASELINE_YAML.to_owned(),
            tree: "/org/shadowblip/InputPlumber/CompositeDevice0\n".to_owned(),
            name: "Lenovo Legion Go 2".to_owned(),
            caps: vec![
                "Gamepad:Button:Keyboard".to_owned(),
                "Gamepad:Button:QuickAccess2".to_owned(),
            ],
            version: "inputplumber 0.55.0".to_owned(),
            stopping: false,
            load_calls: 0,
            fail_bus: None,
        }
    }
}

struct FakeHw {
    state: Arc<Mutex<FakeState>>,
}

impl FakeHw {
    fn new() -> (Arc<Self>, Arc<Mutex<FakeState>>) {
        let state = Arc::new(Mutex::new(FakeState::default()));
        (
            Arc::new(Self {
                state: state.clone(),
            }),
            state,
        )
    }
}

impl RemapHw for FakeHw {
    fn busctl_text(&self, args: &[&str], _timeout: Duration) -> Result<String, Error> {
        let mut s = self.state.lock().unwrap();
        if let Some(err) = &s.fail_bus {
            return Err(remap_err(err.clone()));
        }
        match args.first().copied() {
            Some("tree") => Ok(s.tree.clone()),
            Some("call") if args.get(4) == Some(&"LoadProfileFromYaml") => {
                s.profile = args[6].to_owned();
                s.load_calls += 1;
                Ok(String::new())
            }
            _ => Err(remap_err(format!("unexpected busctl_text: {args:?}"))),
        }
    }

    fn busctl_json(&self, args: &[&str]) -> Result<Value, Error> {
        let s = self.state.lock().unwrap();
        if let Some(err) = &s.fail_bus {
            return Err(remap_err(err.clone()));
        }
        match args.first().copied() {
            Some("get-property") => match args.get(4).copied() {
                Some("Name") => Ok(json!(s.name)),
                Some("Capabilities") => Ok(json!(s.caps)),
                _ => Err(remap_err("unknown property")),
            },
            Some("call") if args.get(4) == Some(&"GetProfileYaml") => Ok(json!([s.profile])),
            Some("call") if args.get(4) == Some(&"GetConnectionUnixProcessID") => Ok(json!([0])),
            _ => Err(remap_err(format!("unexpected busctl_json: {args:?}"))),
        }
    }

    fn inputplumber_version(&self) -> String {
        self.state.lock().unwrap().version.clone()
    }

    fn system_stopping(&self) -> bool {
        self.state.lock().unwrap().stopping
    }
}

#[test]
fn pure_profile_building_and_empty_mapping_roundtrip() {
    assert_eq!(ACTION_LABELS.len(), 30);
    for (id, _) in ACTION_LABELS {
        let rendered = render_mapping("desktop", id).expect("render desktop");
        assert!(rendered.contains("button: Keyboard"));
        let rendered_p = render_mapping("page", id).expect("render page");
        assert!(rendered_p.contains("button: QuickAccess2"));
    }

    let empty = "version: 1\nkind: DeviceProfile\nname: Empty\nmapping: []\n";
    assert!(valid_profile(empty));
    let (hdr, blocks) = mapping_blocks(empty).unwrap();
    assert!(hdr.ends_with("mapping:\n"));
    assert!(blocks.is_empty());

    let state = RemapState {
        enabled: true,
        desktop_action: "escape".into(),
        page_action: "default".into(),
        baseline_profile: Some(empty.into()),
        previous_actions: None,
    };
    let built = build_profile(empty, &state).unwrap();
    assert_eq!(profile_name(&built), PROFILE_NAME);
    assert!(profile_matches(&built, &state));
    assert!(built.contains("keyboard: KeyEsc"));
    assert!(!built.contains("QuickAccess2"));
}

#[test]
fn enable_change_disable_and_restore_original_profile() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeHw::new();
        let module = Remap::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Remap, Kind::Work);
        module.start(o.clone()).await.unwrap();

        let reply = module
            .call(o.clone(), "remap_set_enabled", vec![json!(true)])
            .await
            .unwrap();
        assert_eq!(reply["ok"], json!(true));
        assert_eq!(reply["state"]["active"], json!(true));
        assert_eq!(profile_name(&st.lock().unwrap().profile), PROFILE_NAME);

        let reply = module
            .call(
                o.clone(),
                "remap_set_action",
                vec![json!("desktop"), json!("show_desktop")],
            )
            .await
            .unwrap();
        assert_eq!(reply["ok"], json!(true));
        assert!(st.lock().unwrap().profile.contains("KeyLeftMeta"));
        assert!(st.lock().unwrap().profile.contains("KeyD"));

        // Preserves unrelated mappings verbatim.
        assert!(st.lock().unwrap().profile.contains("button: East"));

        // Invalid button/action returns fail with state.
        let bad = module
            .call(
                o.clone(),
                "remap_set_action",
                vec![json!("invalid"), json!("escape")],
            )
            .await
            .unwrap();
        assert_eq!(bad["ok"], json!(false));
        assert!(bad["state"]["supported"].as_bool().unwrap());

        // Disable restores original profile name and mappings.
        let off = module
            .call(o.clone(), "remap_set_enabled", vec![json!(false)])
            .await
            .unwrap();
        assert_eq!(off["ok"], json!(true));
        assert_eq!(off["state"]["enabled"], json!(false));
        let final_yaml = st.lock().unwrap().profile.clone();
        assert_eq!(profile_name(&final_yaml), "Legion Go 2 Default");
        assert!(restore_confirmed(&final_yaml, BASELINE_YAML));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn unload_defers_restore_when_system_is_stopping() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeHw::new();
        let module = Remap::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Remap, Kind::Work);
        module.start(o.clone()).await.unwrap();
        let reply = module
            .call(o.clone(), "remap_set_enabled", vec![json!(true)])
            .await
            .unwrap();
        assert_eq!(reply["ok"], json!(true));

        // InputPlumber stopped during system shutdown.
        {
            let mut g = st.lock().unwrap();
            g.fail_bus = Some("Failed to connect to bus".into());
            g.stopping = true;
        }
        module.unload(o).await.unwrap();
    });
}

#[test]
fn controller_event_opens_fast_check_window_and_repairs_within_30s() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeHw::new();
        let module = Remap::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Remap, Kind::Work);
        module.start(o.clone()).await.unwrap();
        let reply = module
            .call(o.clone(), "remap_set_enabled", vec![json!(true)])
            .await
            .unwrap();
        assert_eq!(reply["ok"], json!(true));
        let reply = module
            .call(
                o.clone(),
                "remap_set_action",
                vec![json!("page"), json!("f12")],
            )
            .await
            .unwrap();
        assert_eq!(reply["ok"], json!(true));

        // Advance past the initial 30 s settle window so the watchdog is on the 60 s slow interval.
        for _ in 0..7 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            tokio::task::yield_now().await;
            e.shared.drain(Name::Remap).await;
        }

        // Controller reattach resets InputPlumber to the default profile.
        st.lock().unwrap().profile = BASELINE_YAML.to_owned();
        assert_eq!(
            profile_name(&st.lock().unwrap().profile),
            "Legion Go 2 Default"
        );

        // Controller event notifies Remap and opens a 30 s fast-check window.
        module.controller_event();
        tokio::task::yield_now().await;
        e.shared.drain(Name::Remap).await;
        assert_eq!(profile_name(&st.lock().unwrap().profile), PROFILE_NAME);
        assert!(st.lock().unwrap().profile.contains("KeyF12"));

        // A second drift 5 s later (still inside the 30 s window) is repaired on the 5 s tick,
        // without waiting 60 s.
        st.lock().unwrap().profile = BASELINE_YAML.to_owned();
        tokio::time::sleep(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        e.shared.drain(Name::Remap).await;
        assert_eq!(profile_name(&st.lock().unwrap().profile), PROFILE_NAME);
        assert!(st.lock().unwrap().profile.contains("KeyF12"));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn pure_helpers_match_2_5_0_vectors() {
    let all: Value = serde_json::from_str(include_str!("../testdata/vectors.json")).unwrap();
    let v = &all["remap_pure"];
    let sample_yaml = "version: 1\nkind: DeviceProfile\nname: Legion Go 2\nmapping:\n  - name: Desktop\n    source_event:\n      gamepad:\n        button: Keyboard\n    target_events:\n      - gamepad:\n          button: Guide\n";
    assert_eq!(
        profile_name(sample_yaml),
        v["profile_name"].as_str().unwrap()
    );
    assert_eq!(
        valid_profile(sample_yaml),
        v["valid_profile"].as_bool().unwrap()
    );
    assert_eq!(
        valid_profile("just: text\n"),
        v["invalid_profile"].as_bool().unwrap()
    );
    let state = RemapState::default();
    assert_eq!(
        super::profile::expected_mapping(&state, "desktop", Some("steam"))
            .unwrap()
            .as_deref(),
        v["expected_steam"].as_str()
    );
    assert_eq!(
        super::profile::expected_mapping(&state, "page", Some("screenshot"))
            .unwrap()
            .as_deref(),
        v["expected_screenshot"].as_str()
    );
    assert!(super::profile::remap_err("x").is_refusal());
}
