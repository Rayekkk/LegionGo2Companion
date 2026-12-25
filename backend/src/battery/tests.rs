// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod random;

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::{Error, Value, json};

use super::*;
use crate::core::testing::{Fakes, Scratch, env, op, run, vectors};
use crate::core::work::Kind;
use crate::core::{Core, Device, Name, Source};

#[derive(Default)]
struct Faults {
    writes: Vec<String>,
    conflict: bool,
    read_only: bool,
    ignore_write_for: Option<String>,
    fail_write_for: Option<String>,
    fail_read_once_after_write: bool,
    failed_read_once: bool,
    fail_detect_count: usize,
    detect_calls: Vec<Duration>,
    /// Told of each read before it asks for the lock.
    reading: Option<std::sync::mpsc::Sender<()>>,
    /// The process ends at this write, before or after it: nothing that follows happens.
    dies_at: Option<(&'static str, bool)>,
    stop_after_write: Option<(String, crate::core::Stop)>,
}

struct FakeSysfs {
    real: RealSysfs,
    faults: Arc<Mutex<Faults>>,
}

impl FakeSysfs {
    fn new() -> (Arc<Self>, Arc<Mutex<Faults>>) {
        let faults = Arc::new(Mutex::new(Faults::default()));
        (
            Arc::new(Self {
                real: RealSysfs,
                faults: faults.clone(),
            }),
            faults,
        )
    }
}

impl Sysfs for FakeSysfs {
    fn read_attr(&self, env: &Env, op: Option<&Op>, path: &Path) -> Result<String, Error> {
        if let Some(reading) = &self.faults.lock().unwrap().reading {
            let _ = reading.send(());
        }
        let is_charge_types = path.file_name().and_then(|n| n.to_str()) == Some("charge_types");
        if is_charge_types {
            let mut f = self.faults.lock().unwrap();
            if let Some(op) = op {
                f.detect_calls.push(op.env.clock.now());
            }
            if f.fail_detect_count > 0 {
                f.fail_detect_count -= 1;
                return Err(Error::os(Some(EINVAL), "Invalid argument"));
            }
            if f.conflict {
                return Err(Error::os(Some(EINVAL), "Invalid argument"));
            }
            if f.fail_read_once_after_write && !f.writes.is_empty() && !f.failed_read_once {
                f.failed_read_once = true;
                return Err(Error::os(None, "temporary firmware read failure"));
            }
        }
        self.real.read_attr(env, op, path)
    }

    fn write_mode(&self, root: &Root, op: &Op, path: &Path, mode: &str) -> Result<(), Error> {
        let dies = self.faults.lock().unwrap().dies_at;
        let dies = dies.filter(|(at, _)| *at == mode).map(|(_, after)| after);
        assert_ne!(dies, Some(false), "killed before the write");
        let stop = {
            let mut f = self.faults.lock().unwrap();
            if f.fail_write_for.as_deref() == Some(mode) {
                return Err(Error::os(None, "firmware restore failed"));
            }
            f.writes.push(mode.to_owned());
            if f.ignore_write_for.as_deref() == Some(mode) {
                return Ok(());
            }
            f.conflict = false;
            f.stop_after_write
                .as_ref()
                .filter(|(m, _)| m == mode)
                .map(|(_, s)| s.clone())
        };
        let _held = op.firmware()?;
        let content = ["Fast", "Standard", "Long_Life"]
            .map(|opt| {
                if opt == mode {
                    format!("[{opt}]")
                } else {
                    opt.to_owned()
                }
            })
            .join(" ");
        std::fs::write(path, content)?;
        drop(_held);
        assert_ne!(dies, Some(true), "killed after the write");
        if let Some(stop) = stop {
            stop.request();
        }
        let _ = root;
        Ok(())
    }

    fn is_writable(&self, root: &Root, path: &Path) -> Result<bool, Error> {
        if self.faults.lock().unwrap().read_only {
            return Ok(false);
        }
        self.real.is_writable(root, path)
    }
}

struct Rig {
    scratch: Scratch,
    env: Env,
    module: Battery,
    faults: Arc<Mutex<Faults>>,
    charge_types: PathBuf,
}

impl Rig {
    fn new() -> Self {
        Self::for_dmi(&[
            ("sys_vendor", "LENOVO"),
            ("product_name", "83N0"),
            ("product_version", "Legion Go 8ASP2"),
        ])
    }

    fn for_dmi(dmi: &[(&str, &str)]) -> Self {
        let scratch = Scratch::new();
        for (k, v) in dmi {
            scratch.write(&format!("sys/class/dmi/id/{k}"), &format!("{v}\n"));
        }
        make_battery(&scratch, "BAT0", None);
        let env = env(&scratch);
        let (sysfs, faults) = FakeSysfs::new();
        let charge_types = scratch.0.join("sys/class/power_supply/BAT0/charge_types");
        Self {
            scratch,
            env,
            module: Battery::with_sysfs(sysfs),
            faults,
            charge_types,
        }
    }

    fn op(&self, kind: Kind) -> (Op, crate::core::Stop) {
        op(&self.env, Name::Battery, kind)
    }

    fn current(&self) -> String {
        let raw = std::fs::read_to_string(&self.charge_types).unwrap();
        parse_modes(&raw).unwrap().1
    }

    fn externally_select(&self, mode: &str) {
        let content = ["Fast", "Standard", "Long_Life"]
            .map(|opt| {
                if opt == mode {
                    format!("[{opt}]")
                } else {
                    opt.to_owned()
                }
            })
            .join(" ");
        std::fs::write(&self.charge_types, content).unwrap();
    }

    fn writes(&self) -> Vec<String> {
        self.faults.lock().unwrap().writes.clone()
    }

    /// The plugin started anew.
    fn restarted(&self) -> Battery {
        let mut faults = self.faults.lock().unwrap();
        faults.dies_at = None;
        faults.fail_write_for = None;
        Battery::with_sysfs(self.module.sysfs.clone())
    }

    fn saved(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.settings_path()).unwrap()).unwrap()
    }

    /// Nothing can be saved until [`Self::free_disk`].
    fn fill_disk(&self) {
        let folder = &self.env.settings;
        std::fs::rename(folder, folder.with_extension("old")).unwrap();
        std::fs::write(folder, "").unwrap();
    }

    fn free_disk(&self) {
        let folder = &self.env.settings;
        std::fs::remove_file(folder).unwrap();
        std::fs::rename(folder.with_extension("old"), folder).unwrap();
    }

    /// The monitor looks at the mode meanwhile.
    async fn wait(&self, seconds: u64) {
        for _ in 0..seconds {
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.env.shared.drain(Name::Battery).await;
        }
    }

    fn settings_path(&self) -> PathBuf {
        self.env.settings.join("battery_settings.json")
    }

    async fn call(&self, rpc: &'static str, args: Vec<Value>) -> Value {
        let (op, _) = self.op(Kind::Work);
        self.module.call(op, rpc, args).await.unwrap()
    }
}

fn make_battery(scratch: &Scratch, name: &str, scope: Option<&str>) {
    for (k, v) in [
        ("type", "Battery"),
        ("present", "1"),
        ("capacity", "98"),
        ("status", "Not charging"),
        ("charge_types", "[Fast] Standard Long_Life"),
    ] {
        scratch.write(&format!("sys/class/power_supply/{name}/{k}"), v);
    }
    if let Some(scope) = scope {
        scratch.write(&format!("sys/class/power_supply/{name}/scope"), scope);
    }
}

#[test]
fn parse_modes_and_validated_state_match_2_5_0_vectors() {
    for case in vectors("battery_modes") {
        let raw = case["raw"].as_str().unwrap();
        let actual = parse_modes(raw);
        if case["ok"].as_bool().unwrap() {
            let (options, active) = actual.unwrap_or_else(|e| panic!("{raw:?}: {e}"));
            let want_opts: Vec<String> = case["options"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect();
            assert_eq!(options, want_opts, "{raw:?}");
            assert_eq!(active, case["active"].as_str().unwrap(), "{raw:?}");
        } else {
            let err = actual.expect_err(raw);
            assert_eq!(err.message(), case["error"].as_str().unwrap(), "{raw:?}");
        }
    }

    for case in vectors("battery_states") {
        let actual = BatteryState::parse(&case["raw"]);
        if case["ok"].as_bool().unwrap() {
            let state = actual.unwrap_or_else(|e| panic!("{}: {e}", case["raw"]));
            assert_eq!(state.to_json(), case["state"], "{}", case["raw"]);
        } else {
            let err = actual.expect_err(&case["raw"].to_string());
            assert_eq!(
                err.message(),
                case["error"].as_str().unwrap(),
                "{}",
                case["raw"]
            );
        }
    }
}

#[test]
fn unconfigured_start_status_and_shutdown_never_write() {
    run(async {
        let rig = Rig::new();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let status = rig.call("battery_get_status", vec![]).await;
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
        rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(status["ok"], json!(true));
        let st = &status["state"];
        assert_eq!(st["supported"], json!(true));
        assert_eq!(st["managed"], json!(false));
        assert_eq!(st["enabled"], json!(false));
        assert_eq!(st["requested_enabled"], Value::Null);
        assert_eq!(st["capacity"], json!(98));
        assert_eq!(st["charging_status"], json!("Not charging"));
        assert!(rig.writes().is_empty());
        assert!(!rig.settings_path().exists());
    });
}

#[test]
fn lost_settings_fail_init_and_recover_when_restored() {
    run(async {
        let rig = Rig::new();
        std::fs::create_dir_all(&rig.env.settings).unwrap();
        std::fs::write(rig.settings_path(), "{\"state\":").unwrap();
        rig.externally_select("Long_Life");

        assert!(rig.module.start(rig.op(Kind::Start).0).await.is_err());
        assert_eq!(
            rig.call("battery_release_control", vec![]).await["ok"],
            json!(false)
        );
        assert_eq!(
            rig.call("battery_set_enabled", vec![json!(false)]).await["ok"],
            json!(false)
        );
        assert_eq!(rig.current(), "Long_Life");
        assert!(rig.writes().is_empty());

        std::fs::write(
            rig.settings_path(),
            json!({"state": BatteryState::default().to_json()}).to_string(),
        )
        .unwrap();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(
            rig.call("battery_get_status", vec![]).await["ok"],
            json!(true)
        );
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn enable_disable_and_first_disabled_choice_preserve_fast() {
    run(async {
        let rig = Rig::new();
        let res = rig.call("battery_set_enabled", vec![json!(false)]).await;
        assert_eq!(res["ok"], json!(true));
        assert!(rig.writes().is_empty());
        assert_eq!(res["state"]["baseline"], json!("Fast"));
        assert_eq!(res["state"]["requested_enabled"], json!(false));

        let res = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.current(), "Long_Life");
        assert_eq!(res["state"]["enabled"], json!(true));
        let res = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(true));

        let res = rig.call("battery_set_enabled", vec![json!(false)]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.current(), "Fast");
        assert_eq!(rig.writes(), vec!["Long_Life", "Fast"]);
    });
}

#[test]
fn baseline_long_life_is_preserved_without_inventing_fast() {
    run(async {
        let rig = Rig::new();
        rig.externally_select("Long_Life");
        let res = rig.call("battery_set_enabled", vec![json!(false)]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.current(), "Standard");
        let res = rig.call("battery_release_control", vec![]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.current(), "Long_Life");
    });
}

#[test]
fn readback_mismatch_and_read_error_roll_back_hardware_and_settings() {
    run(async {
        let rig = Rig::new();
        rig.faults.lock().unwrap().ignore_write_for = Some("Long_Life".into());
        let res = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(false));
        assert!(res["error"].as_str().unwrap().contains("did not confirm"));
        assert_eq!(rig.current(), "Fast");
        assert_eq!(res["state"]["managed"], json!(false));

        rig.faults.lock().unwrap().ignore_write_for = None;
        rig.faults.lock().unwrap().writes.clear();
        rig.faults.lock().unwrap().fail_read_once_after_write = true;
        let res = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(false));
        assert_eq!(rig.current(), "Fast");
        assert_eq!(rig.writes(), vec!["Long_Life", "Fast"]);
        assert_eq!(res["state"]["managed"], json!(false));
    });
}

#[test]
fn stop_during_startup_repair_rolls_back_and_leaves_no_pending_recovery() {
    run(async {
        let rig = Rig::new();
        assert_eq!(
            rig.call("battery_set_enabled", vec![json!(true)]).await["ok"],
            json!(true)
        );
        rig.externally_select("Fast");
        let (start_op, stop) = rig.op(Kind::Start);
        rig.faults.lock().unwrap().stop_after_write = Some(("Long_Life".into(), stop));
        let err = rig.module.start(start_op).await.unwrap_err();
        assert_eq!(err.name(), STOPPED);
        let writes = rig.writes();
        assert_eq!(&writes[writes.len() - 2..], &["Long_Life", "Fast"]);
        assert_eq!(rig.current(), "Fast");
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(rig.settings_path()).unwrap()).unwrap();
        assert!(saved.get("pending").is_none());
    });
}

#[test]
fn release_restores_fast_only_while_own_setting_is_active() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        let res = rig.call("battery_release_control", vec![]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.current(), "Fast");
        assert_eq!(res["state"]["managed"], json!(false));

        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.externally_select("Standard");
        let before = rig.writes().len();
        let res = rig.call("battery_release_control", vec![]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.current(), "Standard");
        assert_eq!(rig.writes().len(), before);
        assert_eq!(res["state"]["managed"], json!(false));
    });
}

#[test]
fn unload_keeps_mode_and_uninstall_restores_baseline_keeping_choice() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.current(), "Long_Life");
        rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.current(), "Fast");

        // Fresh module after update reapplies saved choice with baseline intact.
        let updated = Battery::with_sysfs(rig.module.sysfs.clone());
        updated.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(rig.current(), "Long_Life");
        let st = updated
            .call(rig.op(Kind::Work).0, "battery_get_status", vec![])
            .await
            .unwrap()["state"]
            .clone();
        assert_eq!(st["managed"], json!(true));
        assert_eq!(st["requested_enabled"], json!(true));
        assert_eq!(st["baseline"], json!("Fast"));
        updated.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn mode_conflict_reset_restores_saved_choice_and_refuses_when_readable() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.faults.lock().unwrap().conflict = true;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();

        let status = rig.call("battery_get_status", vec![]).await;
        assert_eq!(status["ok"], json!(false));
        assert_eq!(status["state"]["supported"], json!(false));
        assert_eq!(status["state"]["mode_conflict"], json!(true));
        assert_eq!(status["state"]["reason"], json!(MODE_CONFLICT));
        assert_eq!(rig.writes(), vec!["Long_Life"]);

        let res = rig.call("battery_reset_charging_mode", vec![]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.writes(), vec!["Long_Life", "Standard", "Long_Life"]);
        assert_eq!(res["state"]["mode_conflict"], json!(false));
        assert_eq!(res["state"]["enabled"], json!(true));
        assert_eq!(res["state"]["error"], json!(""));

        let refused = rig.call("battery_reset_charging_mode", vec![]).await;
        assert_eq!(refused["ok"], json!(false));
        assert!(refused["error"].as_str().unwrap().contains("can be read"));
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn release_in_mode_conflict_clears_conflict_and_restores_baseline() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.faults.lock().unwrap().conflict = true;

        // Disabling the module (withdraw) during ModeConflict must clear the conflict
        // with Standard, restore the baseline (Fast), and release ownership cleanly.
        rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.writes(), vec!["Long_Life", "Standard", "Fast"]);
        assert_eq!(rig.current(), "Fast");
        let st = rig.call("battery_get_status", vec![]).await;
        assert_eq!(st["ok"], json!(true));
        assert_eq!(st["state"]["managed"], json!(false));
        assert_eq!(st["state"]["mode_conflict"], json!(false));
    });
}

#[test]
fn uninstall_in_mode_conflict_clears_conflict_and_keeps_choice() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.faults.lock().unwrap().conflict = true;

        rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.writes(), vec!["Long_Life", "Standard", "Fast"]);
        assert_eq!(rig.current(), "Fast");
        let st = rig.call("battery_get_status", vec![]).await;
        assert_eq!(st["ok"], json!(true));
        assert_eq!(st["state"]["managed"], json!(true));
        assert_eq!(st["state"]["requested_enabled"], json!(true));
    });
}

#[test]
fn applicable_stays_true_on_go1_and_gos_during_mode_conflict() {
    run(async {
        for model in ["83E1", "83L3"] {
            let rig = Rig::for_dmi(&[("sys_vendor", "LENOVO"), ("product_name", model)]);
            let device = Device::detect(&rig.env.root);
            rig.faults.lock().unwrap().conflict = true;
            assert!(
                rig.module.applicable(&rig.env, &device).await.unwrap(),
                "model {model} should stay applicable during ModeConflict"
            );

            // Without charge_types at all, Go 1 / Go S hides the module.
            rig.faults.lock().unwrap().conflict = false;
            std::fs::remove_file(&rig.charge_types).unwrap();
            assert!(!rig.module.applicable(&rig.env, &device).await.unwrap());
        }
    });
}

#[test]
fn monitor_retries_after_wake_and_backs_off_on_persistent_error() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.externally_select("Standard");
        rig.faults.lock().unwrap().fail_detect_count = 1;

        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(rig.current(), "Standard");
        assert!(rig.module.worker().has_error());

        // Failed startup retries within 5 s (not 60 s).
        tokio::time::sleep(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        rig.env.shared.drain(Name::Battery).await;
        tokio::task::yield_now().await;
        assert_eq!(rig.current(), "Long_Life");
        assert!(!rig.module.worker().has_error());

        // Simulate suspend/resume: immediate repair on next 5 s tick.
        rig.externally_select("Standard");
        rig.env.clock.sleep_until(Some(Duration::from_secs(20)));
        tokio::time::sleep(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        rig.env.shared.drain(Name::Battery).await;
        tokio::task::yield_now().await;
        assert_eq!(rig.current(), "Long_Life");

        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_lasting_error_is_looked_at_ever_more_rarely() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.faults.lock().unwrap().conflict = true;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let checks = async |seconds| {
            rig.faults.lock().unwrap().detect_calls.clear();
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            rig.env.shared.drain(Name::Battery).await;
            rig.faults.lock().unwrap().detect_calls.len()
        };
        let one = checks(6).await;
        assert!(one > 0 && rig.module.worker().has_error());
        checks(150).await;
        // Every minute by now, not every five seconds.
        assert!((4 * one..=6 * one).contains(&checks(300).await));
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn device_detection_and_validation_edge_cases() {
    run(async {
        let rig = Rig::new();
        // Controller batteries with scope=Device are ignored.
        make_battery(&rig.scratch, "hid-controller", Some("Device"));
        make_battery(&rig.scratch, "BAT2", Some("Device"));
        // So are those that do not say whose they are, unless the name is ACPI's.
        for name in ["hidpp_battery_0", "BAT", "BATX"] {
            make_battery(&rig.scratch, name, None);
        }
        assert_eq!(
            rig.call("battery_get_status", vec![]).await["state"]["supported"],
            json!(true)
        );

        // Second system battery causes ambiguity.
        make_battery(&rig.scratch, "BAT1", Some("System"));
        let res = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(false));
        assert!(res["error"].as_str().unwrap().contains("More than one"));
        std::fs::remove_dir_all(rig.scratch.0.join("sys/class/power_supply/BAT1")).unwrap();

        // Read-only attribute is rejected.
        rig.faults.lock().unwrap().read_only = true;
        let st = rig.call("battery_get_status", vec![]).await["state"].clone();
        assert_eq!(st["supported"], json!(false));
        assert!(st["reason"].as_str().unwrap().contains("read-only"));
        rig.faults.lock().unwrap().read_only = false;

        // Non-boolean input is rejected without writing.
        for bad in [json!(1), json!("true"), Value::Null, json!({})] {
            let res = rig.call("battery_set_enabled", vec![bad]).await;
            assert_eq!(res["ok"], json!(false));
        }
        assert!(rig.writes().is_empty());
    });
}

#[test]
fn setting_the_saved_choice_finishes_an_interrupted_change_and_keeps_it() {
    run(async {
        let rig = Rig::new();
        std::fs::create_dir_all(&rig.env.settings).unwrap();
        // Turning protection off was cut short after its write.
        let mut journal = json!({"state": {"schema_version": 1, "managed": true, "baseline": "Fast",
            "normal_mode": "Fast", "requested_enabled": true, "last_applied": "Long_Life"}});
        journal["pending"] = json!({"version": 1, "before_mode": "Long_Life", "target": "Fast",
            "previous": journal.clone()});
        std::fs::write(rig.settings_path(), journal.to_string()).unwrap();
        rig.externally_select("Fast");
        let status = rig.call("battery_get_status", vec![]).await;
        assert_eq!(status["state"]["recovery_pending"], json!(true));
        assert_eq!(status["state"]["requested_enabled"], json!(true));

        let res = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(true), "{res}");
        assert_eq!(res["state"]["recovery_pending"], json!(false));
        assert_eq!(rig.current(), "Long_Life");
        assert_eq!(rig.saved()["state"]["requested_enabled"], json!(true));
        assert_eq!(rig.saved()["state"]["baseline"], json!("Fast"));
    });
}

#[test]
fn pending_recovery_and_third_mode_preservation() {
    run(async {
        let rig = Rig::new();
        std::fs::create_dir_all(&rig.env.settings).unwrap();
        // Simulate a crash after hardware write (Long_Life written, previous was unmanaged).
        let journal = json!({
            "pending": {
                "version": 1,
                "before_mode": "Fast",
                "target": "Long_Life",
                "previous": {},
            }
        });
        std::fs::write(rig.settings_path(), journal.to_string()).unwrap();
        rig.externally_select("Long_Life");

        // Status read never recovers.
        let st = rig.call("battery_get_status", vec![]).await;
        assert_eq!(st["ok"], json!(false));
        assert_eq!(st["state"]["recovery_pending"], json!(true));
        assert_eq!(rig.current(), "Long_Life");
        assert!(rig.writes().is_empty());

        // Start recovers hardware to Fast and clears pending.
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(rig.current(), "Fast");
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(rig.settings_path()).unwrap()).unwrap();
        assert!(saved.get("pending").is_none());
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();

        // If a third mode was selected externally, recovery keeps it without writing.
        std::fs::write(rig.settings_path(), journal.to_string()).unwrap();
        rig.externally_select("Standard");
        let writes_before = rig.writes().len();
        let fresh = Battery::with_sysfs(rig.module.sysfs.clone());
        fresh.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(rig.current(), "Standard");
        assert_eq!(rig.writes().len(), writes_before);
        fresh.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn resume_and_restore_round_trip() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        let saved = rig.module.resume(rig.op(Kind::Work).0).await.unwrap();
        assert_eq!(saved.get("managed"), Some(&json!(true)));
        assert_eq!(saved.get("enabled"), Some(&json!(true)));

        rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.current(), "Fast");

        rig.module
            .restore(rig.op(Kind::Work).0, saved)
            .await
            .unwrap();
        assert_eq!(rig.current(), "Long_Life");
    });
}

#[test]
fn a_mode_the_kernel_stopped_offering_is_not_written() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.faults.lock().unwrap().writes.clear();
        std::fs::write(&rig.charge_types, "Standard [Long_Life]").unwrap();
        let answer = rig.call("battery_set_enabled", vec![json!(false)]).await;
        assert_eq!(answer["ok"], json!(false));
        let text = "The original charging mode is no longer supported by the kernel.";
        assert!(answer["error"].as_str().unwrap().contains(text), "{answer}");
        assert!(rig.writes().is_empty());
        assert_eq!(rig.saved()["state"]["requested_enabled"], json!(true));
    });
}

#[test]
fn unsafe_paths_outside_sysfs_and_directories_are_rejected() {
    let rig = Rig::new();
    let real = RealSysfs;
    let dir = rig.scratch.0.join("sys/class/power_supply/BAT0");
    assert!(real.read_attr(&rig.env, None, &dir).is_err());

    let outside = rig.scratch.0.join("outside");
    std::fs::write(&outside, "x").unwrap();
    assert!(real.read_attr(&rig.env, None, &outside).is_err());
    let (op, _) = rig.op(Kind::Work);
    let root = &rig.env.root;
    for path in [&dir, &outside] {
        assert!(real.write_mode(root, &op, path, "Standard").is_err());
    }
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "x");
    let before = std::fs::read_to_string(&rig.charge_types).unwrap();
    let refused = real.write_mode(root, &op, &rig.charge_types, "Bypass");
    assert_eq!(refused.unwrap_err().message(), "Unsupported battery mode.");
    assert_eq!(std::fs::read_to_string(&rig.charge_types).unwrap(), before);
    std::fs::write(&rig.charge_types, "").unwrap(); // a kernel attribute takes one write, a file keeps its rest
    real.write_mode(root, &op, &rig.charge_types, "Long_Life")
        .unwrap();
    let written = std::fs::read_to_string(&rig.charge_types).unwrap();
    assert_eq!(written, "Long_Life\n");
}

#[test]
fn a_conflict_behind_an_interrupted_change_can_still_be_left() {
    run(async {
        // killed while protection was turned on for the first time, or off again later
        for first in [true, false] {
            let rig = Rig::new();
            if first {
                rig.faults.lock().unwrap().dies_at = Some(("Long_Life", true));
                let died = rig.call("battery_set_enabled", vec![json!(true)]).await;
                assert_eq!(died["ok"], json!(false));
            } else {
                rig.call("battery_set_enabled", vec![json!(true)]).await;
                rig.faults.lock().unwrap().dies_at = Some(("Fast", true));
                rig.call("battery_set_enabled", vec![json!(false)]).await;
            }
            assert!(rig.saved().get("pending").is_some());
            let fresh = rig.restarted();
            rig.faults.lock().unwrap().conflict = true;
            rig.faults.lock().unwrap().writes.clear();
            fresh.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
            assert_eq!(rig.writes(), vec!["Standard", "Fast"]);
            assert_eq!(rig.current(), "Fast");
            assert!(rig.saved().get("pending").is_none());
            assert_ne!(rig.saved()["state"]["managed"], json!(true));
        }
    });
}

#[test]
fn leaving_a_conflict_goes_on_after_a_kill() {
    run(async {
        for (mode, after) in [
            ("Standard", false),
            ("Standard", true),
            ("Fast", false),
            ("Fast", true),
        ] {
            let rig = Rig::new();
            rig.call("battery_set_enabled", vec![json!(true)]).await;
            rig.faults.lock().unwrap().conflict = true;
            rig.faults.lock().unwrap().dies_at = Some((mode, after));
            let died = rig.call("battery_release_control", vec![]).await;
            assert_eq!(died["ok"], json!(false), "{mode} {after}");
            let fresh = rig.restarted();
            fresh.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
            assert_eq!(rig.current(), "Fast", "{mode} {after}");
            assert!(!rig.faults.lock().unwrap().conflict);
            assert_ne!(rig.saved()["state"]["managed"], json!(true));
            assert!(rig.saved().get("pending").is_none());
        }
    });
}

#[test]
fn a_conflict_that_stays_changes_no_settings() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        let saved = rig.saved();
        rig.faults.lock().unwrap().conflict = true;
        rig.faults.lock().unwrap().fail_write_for = Some("Standard".into());
        let res = rig.call("battery_release_control", vec![]).await;
        assert_eq!(res["ok"], json!(false));
        assert_eq!(res["state"]["recovery_pending"], json!(false));
        assert_eq!(rig.saved(), saved);

        // one that is not ours is never written without the button
        let rig = Rig::new();
        rig.faults.lock().unwrap().conflict = true;
        rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
        assert!(rig.writes().is_empty());
        let res = rig.call("battery_reset_charging_mode", vec![]).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rig.writes(), vec!["Standard"]);
        assert_eq!(res["state"]["managed"], json!(false));
    });
}

#[test]
fn a_release_that_fails_keeps_the_protection_and_its_settings() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        let saved = rig.saved();
        rig.faults.lock().unwrap().fail_write_for = Some("Fast".into());
        let res = rig.call("battery_release_control", vec![]).await;
        assert_eq!(res["ok"], json!(false));
        let error = res["error"].as_str().unwrap();
        assert!(
            error.ends_with("Previous settings were restored."),
            "{error}"
        );
        assert_eq!(res["state"]["managed"], json!(true));
        assert_eq!(rig.current(), "Long_Life");
        assert_eq!(rig.saved(), saved);
        let record = rig.env.diag.find("transaction_recovery").unwrap();
        assert_eq!(record["context"]["restored"], json!(true));
        assert_eq!(record["context"]["pending"], json!(false));
        assert!(rig.module.withdraw(rig.op(Kind::Cleanup).0).await.is_err());
        // nor does an update stop for it
        rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
        assert!(rig.env.diag.find("restore_failed").is_some());
    });
}

const OFF_UNSAVED: &str = "Battery protection is off, but the choice could not be saved: ";
const RELEASED_UNSAVED: &str = "Companion no longer limits charging, but this could not be saved: ";

#[test]
fn protection_is_turned_off_also_while_the_disk_is_full() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.fill_disk();
        let off = rig.call("battery_set_enabled", vec![json!(false)]).await;
        assert_eq!(rig.current(), "Fast");
        assert_eq!(off["ok"], json!(false));
        let error = off["error"].as_str().unwrap();
        assert!(error.starts_with(OFF_UNSAVED), "{error}");
        assert_eq!(off["state"]["requested_enabled"], json!(false));
        assert_eq!(off["state"]["recovery_pending"], json!(false));
        let choice = rig.module.resume(rig.op(Kind::Work).0).await.unwrap();
        assert_eq!(choice["enabled"], json!(false));

        // on again cannot be saved either, which changes nothing
        let on = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(on["ok"], json!(false));
        rig.wait(130).await;
        assert_eq!(rig.writes(), ["Long_Life", "Fast"]);
        let status = rig.call("battery_get_status", vec![]).await;
        assert_eq!(status["error"], json!(error), "told until it is saved");

        // the firmware's own change is not kept from being turned off
        rig.externally_select("Long_Life");
        rig.call("battery_set_enabled", vec![json!(false)]).await;
        assert_eq!(rig.current(), "Fast");

        rig.free_disk();
        rig.wait(130).await;
        assert_eq!(rig.current(), "Fast", "not turned on again");
        assert_eq!(rig.saved()["state"]["requested_enabled"], json!(false));
        let status = rig.call("battery_get_status", vec![]).await;
        assert_eq!(status["ok"], json!(true), "{status}");
        let on = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(on["ok"], json!(true), "{on}");
        assert_eq!(rig.current(), "Long_Life");
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_full_disk_never_keeps_the_mode_from_being_given_back() {
    run(async {
        for conflict in [false, true] {
            let ready = async || {
                let rig = Rig::new();
                rig.call("battery_set_enabled", vec![json!(true)]).await;
                rig.module.start(rig.op(Kind::Start).0).await.unwrap();
                rig.faults.lock().unwrap().conflict = conflict;
                rig.fill_disk();
                rig
            };
            let rig = ready().await;
            let res = rig.call("battery_release_control", vec![]).await;
            assert_eq!(rig.current(), "Fast", "{conflict}");
            let error = res["error"].as_str().unwrap();
            assert!(error.starts_with(RELEASED_UNSAVED), "{error}");
            assert_eq!(res["state"]["managed"], json!(false));
            rig.free_disk();
            rig.wait(130).await;
            assert_eq!(rig.current(), "Fast", "{conflict}");
            assert_eq!(rig.saved()["state"]["managed"], json!(false));
            rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();

            let rig = ready().await;
            let withdrawn = rig.module.withdraw(rig.op(Kind::Cleanup).0).await;
            let error = withdrawn.unwrap_err();
            assert!(error.message().starts_with(RELEASED_UNSAVED), "{error}");
            assert_eq!(rig.current(), "Fast", "{conflict}");
            rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();

            // the choice stays, so nothing is left to save
            let rig = ready().await;
            rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
            assert_eq!(rig.current(), "Fast", "{conflict}");
            assert!(rig.env.diag.find("restore_failed").is_none());
        }

        // a conflict that comes after the unsaved choice
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.fill_disk();
        rig.call("battery_set_enabled", vec![json!(false)]).await;
        rig.free_disk();
        rig.faults.lock().unwrap().conflict = true;
        rig.module.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.current(), "Fast");

        // protection that is off goes back to Fast after a reset
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(false)]).await;
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        rig.faults.lock().unwrap().conflict = true;
        rig.fill_disk();
        let res = rig.call("battery_reset_charging_mode", vec![]).await;
        assert_eq!(res["state"]["error"], json!(""), "{res}");
        assert_eq!(rig.current(), "Fast");
        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

/// The plugin over `rig`, with its battery and fakes for the other modules.
async fn plugin(rig: &Rig) -> Rc<Core> {
    let mut modules: Vec<Rc<dyn Module>> = vec![];
    for (name, fake) in Name::ALL.into_iter().zip(Fakes::new().modules) {
        modules.push(match name {
            Name::Battery => Rc::new(rig.restarted()),
            _ => fake,
        });
    }
    let core = Core::new(rig.env.clone(), modules);
    core.start().await;
    core
}

#[test]
fn a_module_that_cannot_be_saved_as_off_keeps_the_choice_of_protection() {
    run(async {
        for again in ["turned off again", "restarted"] {
            let rig = Rig::new();
            let core = plugin(&rig).await;
            let call = |rpc, args| core.call(Source::Decky, rpc, args);
            let switch = |on: bool| call("modules_set_enabled", vec![json!("battery"), json!(on)]);
            let on = call("battery_set_enabled", vec![json!(true)]).await;
            assert_eq!(on.unwrap()["ok"], json!(true));
            rig.fill_disk();
            let error = switch(false).await.unwrap_err();
            let error = error.message();
            assert!(error.starts_with(RELEASED_UNSAVED), "{error}");
            assert_eq!(rig.current(), "Fast");
            rig.wait(130).await;
            rig.free_disk();
            rig.wait(130).await;
            assert_eq!(rig.writes(), ["Long_Life", "Fast"], "not turned on again");
            assert_eq!(rig.saved()["state"]["requested_enabled"], json!(true));
            let status = call("battery_get_status", vec![]).await.unwrap();
            assert_eq!(status["error"], json!(error), "told until it is off");
            assert_eq!(status["state"]["requested_enabled"], json!(false));
            if again == "restarted" {
                core.unload().await;
                let core = plugin(&rig).await;
                assert_eq!(rig.current(), "Long_Life", "the module is still on");
                core.unload().await;
                continue;
            }
            switch(false).await.unwrap();
            assert_eq!(rig.current(), "Fast");
            switch(true).await.unwrap();
            assert_eq!(rig.current(), "Long_Life");
            let status = call("battery_get_status", vec![]).await.unwrap();
            assert_eq!(status["ok"], json!(true), "{status}");
            // the monitor looks after it as before
            rig.externally_select("Fast");
            rig.wait(70).await;
            assert_eq!(rig.current(), "Long_Life");
            core.unload().await;
        }
    });
}

#[test]
fn protection_chosen_after_the_module_could_not_be_turned_off_holds() {
    run(async {
        let rig = Rig::new();
        let core = plugin(&rig).await;
        let call = |rpc, args| core.call(Source::Decky, rpc, args);
        let off = vec![json!("battery"), json!(false)];
        // nothing to give back: only the disk's error is told
        rig.fill_disk();
        let error = call("modules_set_enabled", off.clone()).await.unwrap_err();
        assert!(!error.message().contains("charging"), "{error}");
        assert!(rig.writes().is_empty());
        rig.free_disk();
        call("battery_set_enabled", vec![json!(true)])
            .await
            .unwrap();
        rig.fill_disk();
        call("modules_set_enabled", off).await.unwrap_err();
        rig.free_disk();
        let on = call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(on.unwrap()["ok"], json!(true));
        rig.externally_select("Fast");
        rig.wait(70).await;
        assert_eq!(rig.current(), "Long_Life");
        core.unload().await;
    });
}

#[test]
fn a_module_whose_battery_refuses_the_mode_is_not_reported_as_off() {
    run(async {
        let rig = Rig::new();
        let core = plugin(&rig).await;
        let call = |rpc, args| core.call(Source::Decky, rpc, args);
        let on = call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(on.unwrap()["ok"], json!(true));
        rig.fill_disk();
        rig.faults.lock().unwrap().fail_write_for = Some("Fast".into());
        let off = vec![json!("battery"), json!(false)];
        let error = call("modules_set_enabled", off).await.unwrap_err();
        let error = error.message();
        assert!(error.starts_with("Battery setting failed: "), "{error}");
        assert_eq!(rig.current(), "Long_Life");
        let status = call("battery_get_status", vec![]).await.unwrap();
        assert_eq!(status["state"]["requested_enabled"], json!(true));
        rig.free_disk();
        core.unload().await;
    });
}

#[test]
fn control_released_after_the_module_could_not_be_turned_off_leaves_no_error() {
    run(async {
        let rig = Rig::new();
        let core = plugin(&rig).await;
        let call = |rpc, args| core.call(Source::Decky, rpc, args);
        call("battery_set_enabled", vec![json!(true)])
            .await
            .unwrap();
        rig.fill_disk();
        let off = vec![json!("battery"), json!(false)];
        call("modules_set_enabled", off).await.unwrap_err();
        let released = call("battery_release_control", vec![]).await.unwrap();
        assert_eq!(released["ok"], json!(false), "it cannot be saved");
        rig.free_disk();
        rig.wait(130).await;
        assert_eq!(rig.saved()["state"]["managed"], json!(false));
        let status = call("battery_get_status", vec![]).await.unwrap();
        assert_eq!(status["ok"], json!(true), "{status}");
        assert_eq!(rig.current(), "Fast");
        core.unload().await;
    });
}

#[test]
fn an_interrupted_change_on_a_full_disk_does_not_keep_the_protection_on() {
    run(async {
        // turned off by the user, or given back because its module cannot be saved as off
        for (rpc, arg, text, choice) in [
            ("battery_set_enabled", json!(false), OFF_UNSAVED, false),
            (GIVE_BACK, json!("the disk is full"), RELEASED_UNSAVED, true),
        ] {
            let rig = Rig::new();
            rig.call("battery_set_enabled", vec![json!(true)]).await;
            rig.faults.lock().unwrap().dies_at = Some(("Fast", true));
            rig.call("battery_set_enabled", vec![json!(false)]).await;
            let fresh = rig.restarted();
            fresh.worker().status(&rig.op(Kind::Work).0); // the settings are read, which a full disk allows
            rig.fill_disk();
            fresh.start(rig.op(Kind::Start).0).await.unwrap();
            let (op, _) = rig.op(Kind::Work);
            let off = fresh.call(op, rpc, vec![arg]).await.unwrap();
            let error = off["error"].as_str().unwrap();
            assert!(error.starts_with(text), "{error}");
            assert_eq!(off["state"]["recovery_pending"], json!(false));
            assert_eq!(rig.current(), "Fast");
            rig.free_disk();
            rig.wait(130).await;
            assert_eq!(rig.current(), "Fast");
            assert!(rig.saved().get("pending").is_none());
            assert_eq!(rig.saved()["state"]["requested_enabled"], json!(choice));
            fresh.unload(rig.op(Kind::Cleanup).0).await.unwrap();
        }
    });
}

#[test]
fn protection_is_never_turned_on_while_the_disk_is_full() {
    run(async {
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(false)]).await;
        rig.fill_disk();
        let on = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(on["ok"], json!(false));
        assert!(rig.writes().is_empty(), "{:?}", rig.writes());

        // nor while an interrupted change cannot be settled
        let rig = Rig::new();
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        rig.faults.lock().unwrap().dies_at = Some(("Fast", true));
        rig.call("battery_set_enabled", vec![json!(false)]).await;
        let fresh = rig.restarted();
        fresh.worker().status(&rig.op(Kind::Work).0);
        rig.fill_disk();
        let (op, _) = rig.op(Kind::Work);
        let on = fresh.call(op, "battery_set_enabled", vec![json!(true)]);
        let on = on.await.unwrap();
        let error = on["error"].as_str().unwrap();
        assert!(
            error.starts_with("Battery recovery could not be saved: "),
            "{error}"
        );
    });
}

#[test]
fn a_first_change_on_a_full_disk_writes_nothing() {
    run(async {
        let rig = Rig::new();
        rig.externally_select("Long_Life");
        std::fs::create_dir_all(&rig.env.settings).unwrap();
        rig.fill_disk();
        let off = rig.call("battery_set_enabled", vec![json!(false)]).await;
        assert_eq!(off["ok"], json!(false));
        assert!(rig.writes().is_empty(), "the mode before is saved nowhere");
        assert_eq!(off["state"]["managed"], json!(false));
    });
}

#[test]
fn a_hardware_rollback_that_fails_is_told_and_recovered_later() {
    run(async {
        let rig = Rig::new();
        // Long_Life is written, not confirmed, and Fast is refused
        rig.faults.lock().unwrap().fail_read_once_after_write = true;
        rig.faults.lock().unwrap().fail_write_for = Some("Fast".into());
        let res = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(false));
        let error = res["error"].as_str().unwrap();
        assert!(error.contains("Hardware rollback failed: "), "{error}");
        assert_eq!(res["state"]["recovery_pending"], json!(true));
        assert_eq!(res["state"]["managed"], json!(false));
        assert_eq!(rig.saved()["pending"]["before_mode"], json!("Fast"));

        let fresh = rig.restarted();
        fresh.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(rig.current(), "Fast");
        assert!(rig.saved().get("pending").is_none());
        fresh.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_kill_during_a_change_goes_back_to_what_was_saved() {
    run(async {
        // before the first write: nothing to undo
        let rig = Rig::new();
        rig.faults.lock().unwrap().dies_at = Some(("Long_Life", false));
        rig.call("battery_set_enabled", vec![json!(true)]).await;
        let fresh = rig.restarted();
        fresh.start(rig.op(Kind::Start).0).await.unwrap();
        assert!(rig.writes().is_empty());
        assert!(rig.saved().get("pending").is_none());
        fresh.unload(rig.op(Kind::Cleanup).0).await.unwrap();

        // in a release: protection is still what was chosen
        fresh
            .call(
                rig.op(Kind::Work).0,
                "battery_set_enabled",
                vec![json!(true)],
            )
            .await
            .unwrap();
        rig.faults.lock().unwrap().dies_at = Some(("Fast", true));
        rig.module.uninstall(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.current(), "Fast");
        let fresh = rig.restarted();
        fresh.start(rig.op(Kind::Start).0).await.unwrap();
        assert_eq!(rig.current(), "Long_Life");
        fresh.withdraw(rig.op(Kind::Cleanup).0).await.unwrap();
        assert_eq!(rig.current(), "Fast");
        fresh.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn a_damaged_record_or_choice_is_never_written_to_the_hardware() {
    run(async {
        let good = json!({
            "version": 1, "before_mode": "Fast", "target": "Long_Life", "previous": {},
        });
        let mut records = vec![json!("x"), json!([])];
        for (key, value) in [
            ("version", json!(2)),
            ("before_mode", json!("Bypass")),
            ("target", Value::Null),
            ("previous", json!({"pending": {}})),
            (
                "previous",
                json!({"state": {"managed": true, "baseline": "Fast"}}),
            ),
        ] {
            let mut record = good.clone();
            record[key] = value;
            records.push(record);
        }
        for record in records {
            for conflict in [false, true] {
                let rig = Rig::new();
                std::fs::create_dir_all(&rig.env.settings).unwrap();
                let text = json!({"pending": record}).to_string();
                std::fs::write(rig.settings_path(), text).unwrap();
                rig.externally_select("Long_Life");
                rig.faults.lock().unwrap().conflict = conflict;
                rig.module.start(rig.op(Kind::Start).0).await.unwrap();
                let res = rig.call("battery_release_control", vec![]).await;
                assert_eq!(res["ok"], json!(false), "{record}");
                assert!(rig.writes().is_empty(), "{record}");
                assert_eq!(rig.saved()["pending"], record);
                rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
            }
        }
    });
}

/// While another module holds the firmware's lock the battery is a mains supply: only a read without the lock sees it.
#[test]
fn choosing_the_modules_reads_the_battery_under_the_firmware_lock() {
    run(async {
        let rig = Rig::for_dmi(&[("sys_vendor", "LENOVO"), ("product_name", "83E1")]);
        let kind = rig.scratch.0.join("sys/class/power_supply/BAT0/type");
        let (reading, begun) = std::sync::mpsc::channel();
        rig.faults.lock().unwrap().reading = Some(reading);
        std::fs::write(&kind, "Mains").unwrap();
        let (held, go) = std::sync::mpsc::channel();
        let shared = rig.env.shared.clone();
        let other = std::thread::spawn(move || {
            let _lock = shared.firmware(Duration::ZERO).unwrap();
            held.send(()).unwrap();
            begun.recv().unwrap();
            std::thread::sleep(Duration::from_millis(20)); // an unlocked read is over by now
            std::fs::write(kind, "Battery").unwrap();
        });
        go.recv().unwrap();
        let device = Device::detect(&rig.env.root);
        assert!(rig.module.applicable(&rig.env, &device).await.unwrap());
        other.join().unwrap();
    });
}

/// Every step of saving is the last the disk takes: the mode goes back at once, and the next start finds the mode and
/// the settings in agreement.
#[test]
fn a_disk_that_stops_taking_writes_leaves_a_mode_the_next_start_can_settle() {
    use dk::fs::fault;
    run(async {
        let turn_on = |rig: &Rig| {
            let (op, _) = rig.op(Kind::Work);
            // on this thread: the faults are armed for it only
            rig.module.worker().set_enabled(&op, Some(&json!(true)))
        };
        let rig = Rig::new();
        fault::record();
        turn_on(&rig).unwrap();
        let steps = fault::steps().len();
        fault::clear();
        assert_eq!(rig.current(), "Long_Life");
        let mut journals = 0;
        for step in 0..steps {
            let rig = Rig::new();
            fault::kill_at_step(step);
            let failed = turn_on(&rig);
            fault::clear();
            if let Err(error) = &failed {
                let text = "Settings rollback failed: ";
                assert!(error.message().contains(text), "{step}: {error}");
                assert_eq!(rig.current(), "Fast", "{step}");
                let record = rig.env.diag.find("transaction_recovery").unwrap();
                assert_eq!(record["context"]["restored"], json!(false), "{step}");
                assert_eq!(record["context"]["pending"], json!(true), "{step}");
            } else {
                assert_eq!(step, steps - 1, "only its last fsync may be missing");
            }
            if rig.settings_path().exists() && rig.saved().get("pending").is_some() {
                journals += 1;
            }

            let fresh = rig.restarted();
            fresh.start(rig.op(Kind::Start).0).await.unwrap();
            assert!(!fresh.worker().has_error(), "{step}");
            let saved = match rig.settings_path().exists() {
                true => rig.saved(),
                false => json!({}),
            };
            assert!(saved.get("pending").is_none(), "{step}");
            let on = saved["state"]["managed"] == json!(true);
            let mode = if on { "Long_Life" } else { "Fast" };
            assert_eq!(rig.current(), mode, "{step}");
            fresh.unload(rig.op(Kind::Cleanup).0).await.unwrap();
        }
        assert!(journals > 0, "some steps are after the journal");
    });
}

/// The same with turning off and giving back: the mode is the normal one after every step and stays so in this run, and
/// the next start agrees with what was saved.
#[test]
fn a_disk_that_stops_taking_writes_never_keeps_the_protection_on() {
    use dk::fs::fault;
    run(async {
        for release in [false, true] {
            let turn_off = |rig: &Rig| {
                let (op, _) = rig.op(Kind::Work);
                match release {
                    true => rig.module.worker().release(&op, false),
                    false => rig.module.worker().set_enabled(&op, Some(&json!(false))),
                }
            };
            let turned_on = async || {
                let rig = Rig::new();
                rig.call("battery_set_enabled", vec![json!(true)]).await;
                rig.module.start(rig.op(Kind::Start).0).await.unwrap();
                rig
            };
            let rig = turned_on().await;
            fault::record();
            turn_off(&rig).unwrap();
            let steps = fault::steps().len();
            fault::clear();
            rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
            for step in 0..steps {
                for restart in [false, true] {
                    let rig = turned_on().await;
                    fault::kill_at_step(step);
                    let done = turn_off(&rig);
                    fault::clear();
                    assert_eq!(rig.current(), "Fast", "{step}: {done:?}");
                    let fresh = rig.restarted();
                    if restart {
                        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
                        fresh.start(rig.op(Kind::Start).0).await.unwrap();
                        assert!(!fresh.worker().has_error(), "{step}");
                    } else {
                        rig.wait(65).await;
                        assert_eq!(rig.current(), "Fast", "{step}");
                    }
                    assert!(rig.saved().get("pending").is_none(), "{step}");
                    let on = rig.saved()["state"]["requested_enabled"] == json!(true);
                    assert!(restart || !on, "{step}: saved as soon as it can be");
                    let mode = if on { "Long_Life" } else { "Fast" };
                    assert_eq!(rig.current(), mode, "{step}");
                    let last = if restart { &fresh } else { &rig.module };
                    last.unload(rig.op(Kind::Cleanup).0).await.unwrap();
                }
            }
        }
    });
}

#[test]
fn an_empty_record_of_an_interrupted_change_stops_nothing() {
    run(async {
        let rig = Rig::new();
        let text = json!({"pending": null}).to_string();
        std::fs::create_dir_all(&rig.env.settings).unwrap();
        std::fs::write(rig.settings_path(), text).unwrap();
        let res = rig.call("battery_set_enabled", vec![json!(true)]).await;
        assert_eq!(res["ok"], json!(true), "{res}");
        assert_eq!(rig.current(), "Long_Life");
        assert!(rig.saved().get("pending").is_none());
    });
}

/// A battery that cannot say whose it is may be a controller's.
#[test]
fn a_battery_whose_scope_or_presence_cannot_be_read_is_not_used() {
    run(async {
        for attribute in ["scope", "present"] {
            let rig = Rig::new();
            let path = rig.charge_types.with_file_name(attribute);
            let _ = std::fs::remove_file(&path);
            assert_eq!(
                rig.call("battery_get_status", vec![]).await["state"]["supported"],
                json!(true),
                "{attribute} may be missing"
            );
            std::fs::create_dir(&path).unwrap();
            let res = rig.call("battery_set_enabled", vec![json!(true)]).await;
            assert_eq!(res["ok"], json!(false), "{attribute}");
            assert!(rig.writes().is_empty());
        }
    });
}

#[test]
fn a_read_only_attribute_and_a_folder_in_its_place_are_seen() {
    let rig = Rig::new();
    let root = &rig.env.root;
    let set = |read_only| {
        let mut mode = std::fs::metadata(&rig.charge_types).unwrap().permissions();
        mode.set_readonly(read_only);
        std::fs::set_permissions(&rig.charge_types, mode).unwrap();
    };
    assert!(RealSysfs.is_writable(root, &rig.charge_types).unwrap());
    set(true);
    let writable = RealSysfs.is_writable(root, &rig.charge_types);
    set(false); // Windows removes no read-only file
    assert!(!writable.unwrap());
    let folder = rig.charge_types.parent().unwrap();
    let refused = RealSysfs.is_writable(root, folder).unwrap_err();
    let text = "Battery interface is not a regular sysfs attribute.";
    assert_eq!(refused.message(), text);
}

/// The attribute becomes a link while the write waits for the firmware's lock.
#[cfg(unix)]
#[test]
fn a_link_put_in_the_attributes_place_is_not_written_through() {
    let rig = Rig::new();
    let victim = rig.charge_types.with_file_name("victim");
    std::fs::write(&victim, "x").unwrap();
    let (op, _) = rig.op(Kind::Work);
    let held = op.firmware().unwrap();
    let (begins, begun) = std::sync::mpsc::channel();
    let (root, path, writer) = (rig.env.root.clone(), rig.charge_types.clone(), op.clone());
    let write = std::thread::spawn(move || {
        begins.send(()).unwrap();
        RealSysfs.write_mode(&root, &writer, &path, "Standard")
    });
    begun.recv().unwrap();
    // it checks the path, then waits for the lock; a link it already meets at the check is refused too
    std::thread::sleep(Duration::from_millis(20));
    std::fs::remove_file(&rig.charge_types).unwrap();
    std::os::unix::fs::symlink(&victim, &rig.charge_types).unwrap();
    drop(held);
    assert!(write.join().unwrap().is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "x");
}

/// The firmware took the write and chose a mode of its own.
#[test]
fn a_reset_that_ends_in_another_mode_is_not_reported_as_done() {
    run(async {
        let rig = Rig::new();
        {
            let mut faults = rig.faults.lock().unwrap();
            faults.fail_detect_count = 1; // the conflict, gone with the write
            faults.ignore_write_for = Some("Standard".into());
        }
        let res = rig.call("battery_reset_charging_mode", vec![]).await;
        assert_eq!(rig.writes(), ["Standard"]);
        assert_eq!(rig.current(), "Fast");
        assert_eq!(res["ok"], json!(false), "{res}");
        let text = "The battery did not confirm the Standard charging mode.";
        assert!(res["error"].as_str().unwrap().contains(text), "{res}");
    });
}
