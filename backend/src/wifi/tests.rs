// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod fake;
mod hw;
mod link;
mod monitor;
mod policy;
#[cfg(target_os = "linux")]
mod program;
mod pure;
mod random;
mod recovery;
mod scan;
mod status;

use std::time::Duration;

use dk::{Map, Value, json};

use super::Wifi;
use crate::core::testing::{op, run};
use crate::core::work::{Kind, Op, STOPPED};
use crate::core::{Module, Name, refusal_code};
use fake::{HOME, Rig, Seen};

const PREFER: &str = "five_six_no_24";

async fn choose(module: &Wifi, op: &Op, policy: &str) -> Value {
    let args = vec![json!(policy), json!(false)];
    let answer = module.call(op.clone(), "wifi_set_band_policy", args).await;
    answer.unwrap()
}

fn saved(policy: &str) -> Map<String, Value> {
    let saved = json!({"band_policy": policy});
    saved.as_object().unwrap().clone()
}

#[test]
fn the_module_starts_changes_the_policy_and_ends_with_the_systems_settings() {
    run(async {
        let rig = Rig::iwd();
        let module = rig.module();
        module.start(rig.op.clone()).await.unwrap();
        assert!(module.monitor.borrow().is_none(), "nothing to watch");
        let answer = choose(&module, &rig.op, PREFER).await;
        assert_eq!(answer["ok"], true);
        assert_eq!(answer["state"]["band_policy"], PREFER);
        assert!(module.monitor.borrow().is_some());
        let guard = "var/lib/legiongo2companion-wifi/wifi-guard";
        assert!(rig.env.root.path(guard).exists());

        let kept = module.resume(rig.op.clone()).await.unwrap();
        assert_eq!(kept, saved(PREFER));
        module.unload(rig.op.clone()).await.unwrap();
        assert!(module.monitor.borrow().is_none());
        // as the core does: the monitor's thread may still hold the lock
        rig.env.shared.drain(Name::Wifi).await;
        let (cleanup, _) = op(&rig.env, Name::Wifi, Kind::Cleanup);
        module.uninstall(cleanup).await.unwrap();
        assert!(module.monitor.borrow().is_none(), "unloaded");
        assert_eq!((rig.conf(), rig.policy()), (None, json!("off")));
        assert!(!rig.env.root.path(guard).exists());
        rig.assert_closed();
    });
}

#[test]
fn a_refused_restore_keeps_its_code() {
    run(async {
        let rig = Rig::iwd();
        rig.world().backend = "wpa_supplicant";
        let module = rig.module();
        module.start(rig.op.clone()).await.unwrap();
        let error = module.restore(rig.op.clone(), saved(PREFER)).await;
        let error = error.unwrap_err();
        assert_eq!(refusal_code(&error), Some("unsupported_backend"));
        for nothing in ["off", "sixty_ghz"] {
            module
                .restore(rig.op.clone(), saved(nothing))
                .await
                .unwrap();
        }
        assert_eq!(rig.policy(), "off");
        module.unload(rig.op.clone()).await.unwrap();
    });
}

/// NetworkManager names the connection, which is the network's name, in its error.
#[test]
fn the_log_never_names_a_network_a_failed_restore_quotes() {
    run(async {
        let rig = Rig::wpa();
        let said = "Error: Connection 'Home-Net' is not available on device wlan0.";
        rig.world().fails.push(("con up", said));
        let module = rig.module();
        module.start(rig.op.clone()).await.unwrap();
        let restored = module.restore(rig.op.clone(), saved("six_ghz_only")).await;
        let error = restored.unwrap_err();
        assert!(error.message().contains("Home-Net"), "{error}");
        let event = rig.env.diag.event("wifi", "band_policy_restore_postponed");
        event.error(&error).log();
        let log = format!("{:?}", rig.env.diag.records());
        assert!(!log.contains("Home-Net"), "{log}");
        module.unload(rig.op.clone()).await.unwrap();
    });
}

#[test]
fn a_change_that_failed_leaves_the_monitor_running() {
    run(async {
        let rig = Rig::iwd();
        let module = rig.module();
        module.start(rig.op.clone()).await.unwrap();
        choose(&module, &rig.op, PREFER).await;
        rig.world()
            .fails
            .push(("try-restart iwd", "iwd restart failed"));
        assert!(module.withdraw(rig.op.clone()).await.is_err());
        assert!(module.monitor.borrow().is_some(), "Prefer is still on");
        module.unload(rig.op.clone()).await.unwrap();
    });
}

#[test]
fn the_start_undoes_a_cut_off_change_and_refuses_what_it_cannot() {
    run(async {
        let rig = Rig::iwd();
        rig.killed_before("try-restart iwd", |net| {
            drop(net.set_band_policy(&json!(PREFER), &json!(false)));
        });
        let module = rig.module();
        module.start(rig.op.clone()).await.unwrap();
        assert_eq!(rig.conf(), None);
        rig.assert_closed();

        rig.save_journal(json!({"schema": 1, "phase": "dreaming"}));
        let module = rig.module();
        let error = module.start(rig.op.clone()).await.unwrap_err();
        let expected = "Unresolved WiFi recovery state remains on disk.";
        assert_eq!(crate::diag::shown(&error), expected);
        assert!(module.monitor.borrow().is_none());
    });
}

#[test]
fn a_connection_the_monitor_could_not_bring_back_does_not_keep_the_module_off() {
    run(async {
        let rig = Rig::iwd().with(PREFER);
        {
            let mut world = rig.world();
            for bssid in [fake::LOW, fake::FIVE, fake::SIX] {
                world.ap(bssid).seen = Seen::Never;
            }
            world.link = None;
        }
        let settings = rig.net().load_settings().unwrap();
        rig.save_journal(json!({
            "schema": 1, "phase": "rollback_failed", "operation": "automatic_high_band_reconnect",
            "mutations": {}, "settings_before": {"band_policy": PREFER,
                "band_policy_state": settings["band_policy_state"]},
            "profile_before": {"uuid": HOME}, "automatic_iface": "wlan0", "automatic_ifindex": 3,
            "automatic_boot_id": "this-boot",
            "rollback_reconnect_required": true, "rollback_reconnect_uuid": HOME,
        }));
        let module = rig.module();
        module.start(rig.op.clone()).await.unwrap();
        assert!(module.monitor.borrow().is_some());
        module.unload(rig.op.clone()).await.unwrap();
    });
}

/// The guard holds the same lock: whoever comes second waits, and does not change the network beside it.
#[cfg(unix)]
#[test]
fn a_change_waits_for_the_guard_and_says_so_when_it_takes_too_long() {
    let rig = Rig::iwd();
    let net = rig.net();
    let held = net.lock(Duration::ZERO).unwrap().unwrap();
    assert!(net.lock(Duration::from_secs(5)).unwrap().is_none());
    run(async {
        let module = rig.module();
        let answer = choose(&module, &rig.op, PREFER).await;
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["state"]["error"], "band_policy_lock_failed");
    });
    assert_eq!(rig.ran("try-restart"), 0);
    drop(held);
    assert!(net.lock(Duration::ZERO).unwrap().is_some());
}

#[test]
fn a_wait_for_the_network_ends_with_the_stop() {
    let rig = Rig::iwd();
    let net = rig.net();
    rig.stop.request();
    assert!(net.wait(Duration::from_secs(60)).is_err());
    assert!(net.changing().wait(Duration::from_secs(60)).is_err());
    assert!(net.finishing().wait(Duration::from_secs(60)).is_ok());
}

#[test]
fn the_panels_calls_reach_the_module() {
    run(async {
        let rig = Rig::wpa();
        let module = rig.module();
        let status = module.call(rig.op.clone(), "wifi_get_status", vec![]);
        let status = status.await.unwrap();
        assert_eq!(status["ok"], true, "{status}");
        assert_eq!(status["state"]["connected"], true);
        let up = module.call(rig.op.clone(), "wifi_rescan_and_reconnect", vec![]);
        let up = up.await.unwrap();
        assert_eq!(up["ok"], true, "{up}");
        assert_eq!(rig.world().on(), Some((HOME, 5180)));
        let unknown = module.call(rig.op.clone(), "wifi_dream", vec![]);
        assert!(unknown.await.is_err());
    });
}

#[test]
fn a_console_nobody_knows_gets_no_band_policy() {
    let rig = Rig::iwd();
    rig.memory.lock().unwrap().console = None;
    assert_eq!(rig.set(PREFER)["error"], "unsupported_device");
    assert_eq!(rig.ran("systemd-run"), 0);
}

/// The panel gets a reason and the state; a stop is no failure and is not logged as one.
#[test]
fn an_unexpected_failure_is_answered_and_a_stop_is_passed_on() {
    run(async {
        let rig = Rig::iwd();
        for name in ["wifi_settings.json", "wifi_settings.json.last-good"] {
            rig.scratch.write(&format!("settings/{name}"), "{broken");
        }
        let answer = choose(&rig.module(), &rig.op, PREFER).await;
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["state"]["error"], "unexpected");
        assert!(rig.env.diag.find("wifi_change_failed").is_some());

        let rig = Rig::iwd();
        let stop = rig.stop.clone();
        let stops = Box::new(move |_: &mut fake::World| stop.request());
        rig.world().before.push((" scan ", stops));
        let module = rig.module();
        let args = vec![json!("five_six_only"), json!(false)];
        let stopped = module.call(rig.op.clone(), "wifi_set_band_policy", args);
        assert_eq!(stopped.await.unwrap_err().name(), STOPPED);
        assert!(rig.env.diag.find("wifi_change_failed").is_none());
    });
}

#[test]
fn a_lock_that_cannot_be_made_is_answered_with_its_reason() {
    run(async {
        let rig = Rig::iwd();
        rig.scratch.write("run/wifi-optimizer-go2", "a file");
        let answer = choose(&rig.module(), &rig.op, PREFER).await;
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["state"]["error"], "band_policy_lock_failed");
        assert_ne!(answer["state"]["detail"], "");
        assert_eq!(rig.ran("try-restart"), 0);
    });
}

#[cfg(unix)]
#[test]
fn a_stop_ends_the_wait_for_the_lock() {
    run(async {
        let rig = Rig::iwd();
        let held = rig.net().lock(Duration::ZERO).unwrap();
        rig.stop.request();
        let module = rig.module();
        let args = vec![json!(PREFER), json!(false)];
        let stopped = module.call(rig.op.clone(), "wifi_set_band_policy", args);
        assert_eq!(stopped.await.unwrap_err().name(), STOPPED);
        drop(held);
    });
}
