// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use serde_json::json;

use super::Tdp;
use super::cpu::{CpuIo, RealCpuIo};
use super::hw::{ApplyResult, RaplTracker, TdpHw};
use super::presets::{WmiCaps, limits_match_target, parse_ryzenadj_output};
use crate::core::device::Device;
use crate::core::root::Root;
use crate::core::testing::{Scratch, env, op, run};
use crate::core::work::{Kind, Op};
use crate::core::{Module, Name};

struct BusyCpuIo {
    inner: RealCpuIo,
    busy_paths: Arc<Mutex<HashSet<PathBuf>>>,
}

impl CpuIo for BusyCpuIo {
    fn read_text(&self, path: &Path) -> io::Result<String> {
        if self.busy_paths.lock().unwrap().contains(path) {
            return Err(io::Error::from_raw_os_error(16)); // EBUSY
        }
        self.inner.read_text(path)
    }

    fn write_text(&self, path: &Path, value: &str) -> io::Result<()> {
        if self.busy_paths.lock().unwrap().contains(path) {
            return Err(io::Error::from_raw_os_error(16)); // EBUSY
        }
        self.inner.write_text(path, value)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }
}

struct FakeState {
    caps: Option<WmiCaps>,
    wmi_current: (i64, i64, i64),
    profile: String,
    ac_online: bool,
    rapl_uj: u64,
    ryzenadj_avail: bool,
    ryzenadj_limits: BTreeMap<String, f64>,
    ryzenadj_apply_calls: Vec<(i64, i64, i64)>,
    wmi_apply_calls: Vec<(i64, i64, i64)>,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            caps: Some(WmiCaps {
                spl: (5, 35),
                sppt: (5, 37),
                fppt: (5, 45),
            }),
            wmi_current: (16, 25, 30),
            profile: "balanced".into(),
            ac_online: true,
            rapl_uj: 1_000_000,
            ryzenadj_avail: false,
            ryzenadj_limits: BTreeMap::new(),
            ryzenadj_apply_calls: Vec::new(),
            wmi_apply_calls: Vec::new(),
        }
    }
}

struct FakeHw {
    state: Arc<Mutex<FakeState>>,
    cpu: BusyCpuIo,
}

type BusySet = Arc<Mutex<HashSet<PathBuf>>>;

impl FakeHw {
    fn new() -> (Arc<Self>, Arc<Mutex<FakeState>>, BusySet) {
        let state = Arc::new(Mutex::new(FakeState::default()));
        let busy = Arc::new(Mutex::new(HashSet::new()));
        let hw = Arc::new(Self {
            state: state.clone(),
            cpu: BusyCpuIo {
                inner: RealCpuIo,
                busy_paths: busy.clone(),
            },
        });
        (hw, state, busy)
    }
}

impl TdpHw for FakeHw {
    fn cpu_io(&self) -> &dyn CpuIo {
        &self.cpu
    }

    fn wmi_caps(&self, _op: &Op) -> Option<WmiCaps> {
        self.state.lock().unwrap().caps
    }

    fn wmi_read_current(&self, _op: &Op) -> Option<(i64, i64, i64)> {
        Some(self.state.lock().unwrap().wmi_current)
    }

    fn profile_exists(&self, _root: &Root) -> bool {
        true
    }

    fn profile_read(&self, _op: &Op) -> Option<String> {
        Some(self.state.lock().unwrap().profile.clone())
    }

    fn profile_choices(&self, _root: &Root) -> Vec<String> {
        vec![
            "low-power".into(),
            "balanced".into(),
            "performance".into(),
            "custom".into(),
        ]
    }

    fn profile_write(&self, _op: &Op, value: &str) -> bool {
        self.state.lock().unwrap().profile = value.to_owned();
        true
    }

    fn apply_wmi(&self, _op: &Op, spl_w: i64, sppt_w: i64, fppt_w: i64) -> ApplyResult {
        let mut s = self.state.lock().unwrap();
        s.profile = "custom".into();
        s.wmi_current = (spl_w, sppt_w, fppt_w);
        s.wmi_apply_calls.push((spl_w, sppt_w, fppt_w));
        ApplyResult::ok()
    }

    fn read_ac_online(&self, _op: &Op) -> bool {
        self.state.lock().unwrap().ac_online
    }

    fn rapl_energy(&self, _root: &Root) -> Option<(u64, Option<u64>)> {
        Some((self.state.lock().unwrap().rapl_uj, Some(u64::MAX)))
    }

    fn ryzenadj_verified(&self) -> bool {
        self.state.lock().unwrap().ryzenadj_avail
    }

    fn ryzenadj_info(&self, _op: &Op) -> BTreeMap<String, f64> {
        self.state.lock().unwrap().ryzenadj_limits.clone()
    }

    fn ryzenadj_apply(&self, _op: &Op, spl_mw: i64, sppt_mw: i64, fppt_mw: i64) -> ApplyResult {
        let mut s = self.state.lock().unwrap();
        s.ryzenadj_apply_calls.push((spl_mw, sppt_mw, fppt_mw));
        s.ryzenadj_limits
            .insert("spl_limit".into(), spl_mw as f64 / 1000.0);
        s.ryzenadj_limits
            .insert("sppt_limit".into(), sppt_mw as f64 / 1000.0);
        s.ryzenadj_limits
            .insert("fppt_limit".into(), fppt_mw as f64 / 1000.0);
        ApplyResult::ok()
    }

    fn ryzenadj_max_performance(&self, _op: &Op) -> ApplyResult {
        ApplyResult::ok()
    }

    fn ensure_ryzenadj(&self, _download: bool) -> Result<bool, Error> {
        Ok(self.state.lock().unwrap().ryzenadj_avail)
    }
}

#[test]
fn pure_ryzenadj_parser_and_tdp2_asymmetric_drift_tolerance() {
    let sample = "\
| STAPM LIMIT | 31.000 |
| STAPM VALUE | 24.500 |
| PPT LIMIT FAST | 49.000 |
| PPT LIMIT SLOW | 45.000 |
";
    let parsed = parse_ryzenadj_output(sample);
    assert_eq!(parsed["spl_limit"], 31.0);
    assert_eq!(parsed["sppt_limit"], 45.0);
    assert_eq!(parsed["fppt_limit"], 49.0);

    // TDP 2: on ryzenadj, SPL has 6 W tolerance, while SPPT/FPPT use 1 W tolerance.
    assert!(limits_match_target(
        (30.0, 50.0, 50.0),
        (35.0, 50.0, 50.0),
        "ryzenadj"
    ));
    assert!(!limits_match_target(
        (35.0, 45.0, 50.0),
        (35.0, 50.0, 50.0),
        "ryzenadj"
    ));
    assert!(!limits_match_target(
        (35.0, 50.0, 45.0),
        (35.0, 50.0, 50.0),
        "ryzenadj"
    ));
}

#[test]
fn temporary_firmware_ceiling_never_mutates_saved_limits_on_go_s() {
    run(async {
        let scratch = Scratch::new();
        scratch.write("sys/class/dmi/id/sys_vendor", "LENOVO");
        scratch.write("sys/class/dmi/id/product_name", "83L3");
        let e = env(&scratch);
        let (hw, st, _busy) = FakeHw::new();
        // Start on AC with 30/35/40 W ceilings (Go S).
        st.lock().unwrap().caps = Some(WmiCaps {
            spl: (5, 30),
            sppt: (5, 35),
            fppt: (5, 40),
        });
        let module = Tdp::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Tdp, Kind::Work);
        module.start(o.clone()).await.unwrap();

        // Save 30/35/40 W.
        let r = module
            .call(
                o.clone(),
                "apply_tdp",
                vec![
                    json!(30_000),
                    json!(35_000),
                    json!(40_000),
                    json!(""),
                    json!("performance"),
                    json!(null),
                    json!(false),
                ],
            )
            .await
            .unwrap();
        assert_eq!(r["ok"], json!(true));

        // Firmware temporarily lowers ceiling to 20/25/30 W (e.g. battery / thermal limit).
        st.lock().unwrap().caps = Some(WmiCaps {
            spl: (5, 20),
            sppt: (5, 25),
            fppt: (5, 30),
        });
        let _ = module.call(o.clone(), "get_caps", vec![]).await.unwrap();
        // Toggle an unrelated setting so settings are loaded and saved while ceiling is low.
        let r = module
            .call(o.clone(), "set_advanced_tdp_control", vec![json!(false)])
            .await
            .unwrap();
        assert_eq!(r["ok"], json!(true));

        // TDP 1: saved limits must still be 30/35/40 W, NOT permanently clamped to 20/25/30 W!
        let settings = module
            .call(o.clone(), "get_settings", vec![])
            .await
            .unwrap();
        assert_eq!(settings["state"]["spl"], json!(30_000));
        assert_eq!(settings["state"]["sppt"], json!(35_000));
        assert_eq!(settings["state"]["fppt"], json!(40_000));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn ryzenadj_drift_detects_reverted_sppt_within_6w_band() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st, _busy) = FakeHw::new();
        st.lock().unwrap().ryzenadj_avail = true;
        let module = Tdp::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Tdp, Kind::Work);
        module.start(o.clone()).await.unwrap();
        let _ = module
            .call(o.clone(), "set_extras_unlocked", vec![json!(true)])
            .await
            .unwrap();
        let r = module
            .call(
                o.clone(),
                "apply_tdp",
                vec![
                    json!(35_000),
                    json!(50_000),
                    json!(50_000),
                    json!(""),
                    json!("custom"),
                    json!(null),
                    json!(false),
                ],
            )
            .await
            .unwrap();
        assert_eq!(r["ok"], json!(true));
        let before_calls = st.lock().unwrap().ryzenadj_apply_calls.len();

        // Firmware reverts SPPT from 50 W to 46 W (only 4 W difference: inside 6 W, outside 1 W).
        st.lock()
            .unwrap()
            .ryzenadj_limits
            .insert("sppt_limit".into(), 46.0);
        e.clock.advance(Duration::from_secs(20));

        // Run enforce pass — TDP 2 must detect the 4 W SPPT drop and re-apply via RyzenAdj.
        module.worker().enforce_target(&o, (35_000, 50_000, 50_000));
        assert_eq!(
            st.lock().unwrap().ryzenadj_apply_calls.len(),
            before_calls + 1
        );

        module.unload(o).await.unwrap();
    });
}

#[test]
fn stale_rapl_sample_is_dropped_after_long_gap() {
    let mut tracker = RaplTracker::new();
    // First reading seeds the baseline.
    assert_eq!(
        tracker.sample(10_000_000, None, Duration::from_secs(100)),
        None
    );
    // Normal 2 s interval: 30 J / 2 s = 15.0 W.
    let w = tracker
        .sample(40_000_000, None, Duration::from_secs(102))
        .expect("fresh sample");
    assert!((w - 15.0).abs() < 0.01);
    // Panel closed for 10 minutes (600 s > 10 s max age): TDP 3 drops the stale sample.
    assert_eq!(
        tracker.sample(500_000_000, None, Duration::from_secs(702)),
        None
    );
    // Next 2 s tick returns the accurate current draw (20 J / 2 s = 10.0 W).
    let w2 = tracker
        .sample(520_000_000, None, Duration::from_secs(704))
        .expect("recovered sample");
    assert!((w2 - 10.0).abs() < 0.01);
}

#[test]
fn offline_cpu_policy_returning_ebusy_does_not_disable_epp() {
    run(async {
        let scratch = Scratch::go2();
        scratch.write(
            "sys/devices/system/cpu/cpufreq/policy0/energy_performance_preference",
            "balance_performance",
        );
        scratch.write(
            "sys/devices/system/cpu/cpufreq/policy0/energy_performance_available_preferences",
            "default performance balance_performance balance_power power",
        );
        scratch.write(
            "sys/devices/system/cpu/cpufreq/policy1/energy_performance_preference",
            "balance_performance",
        );
        scratch.write(
            "sys/devices/system/cpu/cpufreq/policy1/energy_performance_available_preferences",
            "default performance balance_performance balance_power power",
        );
        let e = env(&scratch);
        let (hw, _st, busy) = FakeHw::new();
        // Simulate policy1 being offline (EBUSY).
        busy.lock().unwrap().insert(
            e.root
                .path("sys/devices/system/cpu/cpufreq/policy1/energy_performance_preference"),
        );

        let module = Tdp::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());
        let (o, _stop) = op(&e, Name::Tdp, Kind::Work);
        module.start(o.clone()).await.unwrap();

        // TDP 4: EPP stays available and writable on policy0 despite policy1 returning EBUSY.
        let status = module
            .call(
                o.clone(),
                "get_cpu_power_controls",
                vec![json!(""), json!(false)],
            )
            .await
            .unwrap();
        assert_eq!(status["ok"], json!(true));
        assert_eq!(status["state"]["epp"]["available"], json!(true));
        assert_eq!(
            status["state"]["epp"]["value"],
            json!("balance_performance")
        );

        let set = module
            .call(
                o.clone(),
                "set_epp",
                vec![
                    json!("performance"),
                    json!(""),
                    json!(false),
                    json!(null),
                    json!(false),
                ],
            )
            .await
            .unwrap();
        assert_eq!(set["ok"], json!(true));
        assert_eq!(set["state"]["epp"]["value"], json!("performance"));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn set_advanced_tdp_control_off_immediately_syncs_custom_limits() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st, _busy) = FakeHw::new();
        let module = Tdp::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());
        let (o, _stop) = op(&e, Name::Tdp, Kind::Work);
        module.start(o.clone()).await.unwrap();

        // Set a split custom triplet (18/25/30 W).
        let applied = module
            .call(
                o.clone(),
                "apply_tdp",
                vec![
                    json!(18_000),
                    json!(25_000),
                    json!(30_000),
                    json!(""),
                    json!("custom"),
                    json!(null),
                    json!(false),
                ],
            )
            .await
            .unwrap();
        assert_eq!(applied["ok"], json!(true));
        assert_eq!(st.lock().unwrap().wmi_current, (18, 25, 30));

        // Turning advanced_tdp_control off applies derived (spl, spl+10W, spl+15W) = (18, 28, 33)
        // without destroying the saved custom sppt/fppt.
        let res = module
            .call(o.clone(), "set_advanced_tdp_control", vec![json!(false)])
            .await
            .unwrap();
        assert_eq!(res["ok"], json!(true));
        assert_eq!(st.lock().unwrap().wmi_current, (18, 28, 33));

        // Re-enabling advanced_tdp_control restores the saved custom (18, 25, 30).
        let res = module
            .call(o.clone(), "set_advanced_tdp_control", vec![json!(true)])
            .await
            .unwrap();
        assert_eq!(res["ok"], json!(true));
        assert_eq!(st.lock().unwrap().wmi_current, (18, 25, 30));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn pure_helpers_match_2_5_0_vectors() {
    use super::presets::{HARD_MIN_MW, canonical_epp_syntax, clamp_triplet, parse_ryzenadj_output};
    let all: serde_json::Value =
        serde_json::from_str(include_str!("../testdata/vectors.json")).unwrap();
    let v = &all["tdp_pure"];
    for case in v["clamp"].as_array().unwrap() {
        let a = case["args"].as_array().unwrap();
        let c = a[3].as_array().unwrap();
        let mins = (HARD_MIN_MW, HARD_MIN_MW, HARD_MIN_MW);
        let ceils = (
            c[0].as_i64().unwrap(),
            c[1].as_i64().unwrap(),
            c[2].as_i64().unwrap(),
        );
        let got = clamp_triplet(
            a[0].as_i64().unwrap(),
            a[1].as_i64().unwrap(),
            a[2].as_i64().unwrap(),
            mins,
            ceils,
        );
        let exp = case["out"].as_array().unwrap();
        assert_eq!(
            (got.0, got.1, got.2),
            (
                exp[0].as_i64().unwrap(),
                exp[1].as_i64().unwrap(),
                exp[2].as_i64().unwrap(),
            )
        );
    }
    let ryzen_out = "| STAPM LIMIT | 25.000 | stapm-limit |\n\
                     | PPT LIMIT FAST | 35.000 | fast-limit |\n\
                     | PPT LIMIT SLOW | 30.000 | slow-limit |\n\
                     | STAPM VALUE | 14.500 | stapm-value |\n";
    let parsed = parse_ryzenadj_output(ryzen_out);
    for (k, val) in v["ryzenadj"].as_object().unwrap() {
        assert!((parsed[k] - val.as_f64().unwrap()).abs() < 1e-6);
    }
    for case in v["epp"].as_array().unwrap() {
        let got = canonical_epp_syntax(Some(&case["raw"]));
        let exp = case["out"].as_str().map(str::to_owned);
        assert_eq!(got, exp, "epp({:?})", case["raw"]);
    }
    let bad = parse_ryzenadj_output(
        "| STAPM LIMIT | nan | stapm-limit |\n| PPT LIMIT FAST | inf | fast-limit |\n",
    );
    assert!(bad.is_empty(), "NaN/inf must be ignored: {bad:?}");
}
