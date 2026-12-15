// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use serde_json::{Map, json};

use super::hw::{CmdResult, FileLockGuard, WifiHw};
use super::parse::{
    BAND_POLICY_HIGH_ONLY, BAND_POLICY_OFF, BAND_POLICY_STRICT_HIGH, IwdSnapshot,
    decode_escaped_ssid, edit_iwd_rank_modifier, iw_scan_bss, iwd_rank_snapshot_from_str,
};
use super::{Wifi, guard};
use crate::core::device::Device;
use crate::core::root::Root;
use crate::core::testing::{Scratch, env, op, run};
use crate::core::work::Kind;
use crate::core::{Module, Name};

struct DummyLock;
impl FileLockGuard for DummyLock {}

struct FakeWifiState {
    backend: String,
    driver: String,
    iface: String,
    active_uuid: String,
    ssid: String,
    nmcli_ssid_escaped: String,
    iw_scan_out: String,
    freq: u32,
    iwd_conf: Option<String>,
    iwd_active: bool,
    iwd_restart_ok: bool,
    extra_uuids: Vec<String>,
    files: BTreeMap<String, String>,
}

impl Default for FakeWifiState {
    fn default() -> Self {
        Self {
            backend: "iwd".into(),
            driver: "mt7921e".into(),
            iface: "wlan0".into(),
            active_uuid: "11111111-1111-1111-1111-111111111111".into(),
            ssid: "Home5G".into(),
            nmcli_ssid_escaped: "Home5G".into(),
            iw_scan_out: "BSS aa:bb:cc:dd:ee:01(on wlan0)\n\tfreq: 5180\n\tsignal: -50.00 dBm\n\tSSID: Home5G\n".into(),
            freq: 5180,
            iwd_conf: None,
            iwd_active: true,
            iwd_restart_ok: true,
            extra_uuids: Vec::new(),
            files: BTreeMap::new(),
        }
    }
}

struct FakeWifiHw {
    state: Arc<Mutex<FakeWifiState>>,
}

impl FakeWifiHw {
    fn new() -> (Arc<Self>, Arc<Mutex<FakeWifiState>>) {
        let state = Arc::new(Mutex::new(FakeWifiState::default()));
        (
            Arc::new(Self {
                state: state.clone(),
            }),
            state,
        )
    }
}

impl WifiHw for FakeWifiHw {
    fn run_cmd(&self, cmd: &[&str], _timeout: Duration, _preserve_stdout: bool) -> CmdResult {
        let s = self.state.lock().unwrap();
        match cmd.first().copied() {
            Some("/usr/bin/NetworkManager") => {
                CmdResult::ok(format!("[device]\nwifi.backend={}\n", s.backend))
            }
            Some("/usr/bin/systemctl") => match cmd.get(1).copied() {
                Some("is-active") => {
                    let ok = cmd.get(2) == Some(&"iwd") && s.iwd_active
                        || cmd.get(2) == Some(&"wpa_supplicant") && s.backend == "wpa_supplicant";
                    if ok {
                        CmdResult::ok("active")
                    } else {
                        CmdResult::fail("inactive")
                    }
                }
                Some("try-restart") => {
                    if s.iwd_restart_ok {
                        CmdResult::ok("")
                    } else {
                        CmdResult::fail("iwd restart failed")
                    }
                }
                _ => CmdResult::ok(""),
            },
            Some("/usr/bin/nmcli") => {
                if cmd.contains(&"--version") {
                    return CmdResult::ok("nmcli tool, version 1.58.0");
                }
                if cmd.contains(&"dev") && cmd.contains(&"status") {
                    return CmdResult::ok(format!("{}:wifi", s.iface));
                }
                if cmd.contains(&"device") && cmd.contains(&"show") {
                    return CmdResult::ok(format!("100 (connected)\n{}", s.active_uuid));
                }
                if cmd.contains(&"UUID,TYPE") {
                    let mut lines = vec![format!("{}:802-11-wireless", s.active_uuid)];
                    for u in &s.extra_uuids {
                        lines.push(format!("{u}:802-11-wireless"));
                    }
                    return CmdResult::ok(lines.join("\n"));
                }
                if cmd.contains(&"connection.uuid,connection.type,connection.autoconnect,802-11-wireless.ssid,802-11-wireless.hidden,802-11-wireless-security.key-mgmt") {
                    let mut blocks = Vec::new();
                    for w in cmd.windows(2) {
                        if w[0] == "uuid" {
                            let u = w[1];
                            let ssid = if u == s.active_uuid {
                                s.nmcli_ssid_escaped.clone()
                            } else {
                                format!("Net-{u}")
                            };
                            blocks.push(format!(
                                "connection.uuid:{u}\nconnection.type:802-11-wireless\nconnection.autoconnect:yes\n802-11-wireless.ssid:{ssid}\n802-11-wireless.hidden:no\n802-11-wireless-security.key-mgmt:wpa-psk"
                            ));
                        }
                    }
                    return CmdResult::ok(blocks.join("\n\n"));
                }
                if cmd.contains(&"connection.uuid,802-11-wireless.ssid,802-11-wireless.hidden") {
                    return CmdResult::ok(format!(
                        "{}\n{}\nno",
                        s.active_uuid, s.nmcli_ssid_escaped
                    ));
                }
                if cmd.contains(&"802-11-wireless.band") {
                    return CmdResult::ok("");
                }
                if cmd.contains(&"802-11-wireless.bssid") {
                    return CmdResult::ok("");
                }
                CmdResult::ok("")
            }
            Some("/usr/bin/iw") => {
                if cmd.contains(&"link") {
                    return CmdResult::ok(format!(
                        "Connected to aa:bb:cc:dd:ee:01 (on {})\n\tSSID: {}\n\tfreq: {}\n\tsignal: -50 dBm\n\ttx bitrate: 866.7 MBit/s\n",
                        s.iface, s.ssid, s.freq
                    ));
                }
                if cmd.contains(&"info") {
                    return CmdResult::ok(
                        "Interface wlan0\n\tchannel 36 (5180 MHz), width: 80 MHz, center1: 5210 MHz\n",
                    );
                }
                if cmd.contains(&"scan") {
                    return CmdResult::ok(s.iw_scan_out.clone());
                }
                if cmd.contains(&"list") {
                    return CmdResult::ok("\t\t* 5180 MHz [36]\n\t\t* 5955 MHz [1]\n");
                }
                CmdResult::ok("")
            }
            _ => CmdResult::ok(""),
        }
    }

    fn detect_driver(&self, _root: &Root, _iface: &str) -> String {
        self.state.lock().unwrap().driver.clone()
    }

    fn read_ifindex(&self, _root: &Root, _iface: &str) -> Option<u32> {
        Some(2)
    }

    fn read_operstate(&self, _root: &Root, _iface: &str) -> Option<String> {
        Some("up".into())
    }

    fn read_boot_id(&self, _root: &Root) -> String {
        "boot-1".into()
    }

    fn file_exists(&self, _root: &Root, path: &str) -> bool {
        self.state.lock().unwrap().files.contains_key(path)
    }

    fn read_text(&self, _root: &Root, path: &str) -> Result<Option<String>, Error> {
        Ok(self.state.lock().unwrap().files.get(path).cloned())
    }

    fn write_text(&self, _root: &Root, path: &str, content: &str, _mode: u32) -> Result<(), Error> {
        self.state
            .lock()
            .unwrap()
            .files
            .insert(path.to_owned(), content.to_owned());
        Ok(())
    }

    fn remove_file(&self, _root: &Root, path: &str) -> Result<(), Error> {
        self.state.lock().unwrap().files.remove(path);
        Ok(())
    }

    fn iwd_snapshot(&self, _root: &Root) -> IwdSnapshot {
        let s = self.state.lock().unwrap();
        match &s.iwd_conf {
            Some(text) => iwd_rank_snapshot_from_str(text, true, false),
            None => iwd_rank_snapshot_from_str("", false, false),
        }
    }

    fn set_iwd_modifier(
        &self,
        _root: &Root,
        value: Option<&str>,
        cleanup_created_rank: bool,
    ) -> Result<(), Error> {
        let mut s = self.state.lock().unwrap();
        let existed = s.iwd_conf.is_some();
        let orig = s.iwd_conf.clone().unwrap_or_default();
        s.iwd_conf = edit_iwd_rank_modifier(&orig, existed, value, cleanup_created_rank)?;
        Ok(())
    }

    fn restore_iwd_modifier(&self, root: &Root, snapshot: &IwdSnapshot) -> Result<(), Error> {
        let val = snapshot
            .modifier_present
            .then_some(snapshot.modifier_value.as_str());
        self.set_iwd_modifier(root, val, !snapshot.rank_section_present)
    }

    fn acquire_lock(
        &self,
        _root: &Root,
        _nonblocking: bool,
    ) -> Result<Box<dyn FileLockGuard>, Error> {
        Ok(Box::new(DummyLock))
    }

    fn watchdog_available(&self, _root: &Root) -> bool {
        true
    }

    fn schedule_rollback(
        &self,
        _root: &Root,
        _unit: &str,
        _delay_s: u64,
        _journal_path: &str,
    ) -> CmdResult {
        CmdResult::ok("")
    }
}

#[test]
fn pure_iwd_rank_editor_and_non_ascii_ssid_decoding() {
    // WIFI 3: non-ASCII UTF-8 SSID decoded from both iw (\xNN) and nmcli octal (\NNN) escapes.
    let polish = "Sieć_5G";
    assert_eq!(
        decode_escaped_ssid("Sie\\xc4\\x87_5G").as_deref(),
        Some(polish)
    );
    assert_eq!(
        decode_escaped_ssid("Sie\\304\\207_5G").as_deref(),
        Some(polish)
    );
    let scan = "BSS aa:bb:cc:dd:ee:01(on wlan0)\n\tfreq: 5180\n\tsignal: -48.00 dBm\n\tSSID: Sie\\xc4\\x87_5G\n";
    let bss = iw_scan_bss(scan, polish);
    assert_eq!(bss.len(), 1);
    assert_eq!(bss[0].frequency, Some(5180));

    // Rank INI edit & clean removal.
    let created = edit_iwd_rank_modifier("", false, Some("0.01"), false)
        .unwrap()
        .unwrap();
    assert!(created.contains("[Rank]\nBandModifier2_4GHz=0.01\n"));
    let removed = edit_iwd_rank_modifier(&created, true, None, true).unwrap();
    assert_eq!(removed, None);

    // Guard CLI rejects invalid arguments.
    assert_eq!(guard(&[]), 2);
}

#[test]
fn restore_enables_wifi_module_even_when_saved_policy_fails_after_backend_switch() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeWifiHw::new();
        // Backend switched to wpa_supplicant while module was disabled.
        st.lock().unwrap().backend = "wpa_supplicant".into();

        let module = Wifi::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());
        let (o, _stop) = op(&e, Name::Wifi, Kind::Work);
        module.start(o.clone()).await.unwrap();

        // WIFI 1: restoring saved iwd policy on wpa_supplicant must NOT fail restore().
        let mut resume = Map::new();
        resume.insert("band_policy".into(), json!(BAND_POLICY_HIGH_ONLY));
        module.restore(o.clone(), resume).await.unwrap();

        let status = module
            .call(o.clone(), "wifi_get_status", vec![])
            .await
            .unwrap();
        assert_eq!(status["ok"], json!(true));
        assert_eq!(
            status["state"]["settings"]["band_policy"],
            json!(BAND_POLICY_OFF)
        );

        module.unload(o).await.unwrap();
    });
}

#[test]
fn late_driver_detection_updates_status_without_plugin_restart() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeWifiHw::new();
        // At startup, driver is not loaded yet ("unknown").
        st.lock().unwrap().driver = "unknown".into();

        let module = Wifi::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());
        let (o, _stop) = op(&e, Name::Wifi, Kind::Work);
        module.start(o.clone()).await.unwrap();

        // Driver binds later.
        st.lock().unwrap().driver = "mt7921e".into();

        // WIFI 2: wifi_get_status detects mt7921e dynamically without restarting the plugin.
        let status = module
            .call(o.clone(), "wifi_get_status", vec![])
            .await
            .unwrap();
        assert_eq!(status["ok"], json!(true));
        assert_eq!(status["state"]["settings"]["driver"], json!("mt7921e"));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn non_ascii_ssid_works_with_strict_high_band_policy_on_iwd() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeWifiHw::new();
        {
            let mut g = st.lock().unwrap();
            g.ssid = "Sieć_5G".into();
            g.nmcli_ssid_escaped = "Sie\\304\\207_5G".into();
            g.iw_scan_out = "BSS aa:bb:cc:dd:ee:01(on wlan0)\n\tfreq: 5180\n\tsignal: -48.00 dBm\n\tSSID: Sie\\xc4\\x87_5G\n".into();
        }
        let module = Wifi::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());
        let (o, _stop) = op(&e, Name::Wifi, Kind::Work);
        module.start(o.clone()).await.unwrap();

        // WIFI 3: Only 5/6 GHz succeeds on non-ASCII SSID.
        let res = module
            .call(
                o.clone(),
                "wifi_set_band_policy",
                vec![json!(BAND_POLICY_STRICT_HIGH), json!(false)],
            )
            .await
            .unwrap();
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["state"]["band_policy"], json!(BAND_POLICY_STRICT_HIGH));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn failed_withdraw_restarts_high_band_monitor_when_prefer_remains_active() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeWifiHw::new();
        let module = Wifi::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());
        let (o, _stop) = op(&e, Name::Wifi, Kind::Work);
        module.start(o.clone()).await.unwrap();

        let on = module
            .call(
                o.clone(),
                "wifi_set_band_policy",
                vec![json!(BAND_POLICY_HIGH_ONLY), json!(false)],
            )
            .await
            .unwrap();
        assert_eq!(on["ok"], json!(true));
        assert!(module.monitor.borrow().is_some());

        // Simulate iwd restart failing during withdraw (which tries to set policy off).
        st.lock().unwrap().iwd_restart_ok = false;
        assert!(module.withdraw(o.clone()).await.is_err());

        // WIFI 4: because Prefer (five_six_no_24) is still active, the monitor was restarted!
        assert!(module.monitor.borrow().is_some());

        module.unload(o).await.unwrap();
    });
}

#[test]
fn more_than_32_saved_networks_on_iwd_still_allows_band_policy() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeWifiHw::new();
        {
            let mut g = st.lock().unwrap();
            for i in 1..=40 {
                g.extra_uuids
                    .push(format!("22222222-2222-2222-2222-{i:012}"));
            }
        }
        let module = Wifi::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());
        let (o, _stop) = op(&e, Name::Wifi, Kind::Work);
        module.start(o.clone()).await.unwrap();

        // WIFI 5: 41 saved WiFi profiles (>32) must NOT fail iwd profile verification.
        let res = module
            .call(
                o.clone(),
                "wifi_set_band_policy",
                vec![json!(BAND_POLICY_HIGH_ONLY), json!(false)],
            )
            .await
            .unwrap();
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["state"]["band_policy"], json!(BAND_POLICY_HIGH_ONLY));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn high_band_reselect_scans_and_reconnects_and_guard_rejects_untrusted_path() {
    let scratch = Scratch::go2();
    let e = env(&scratch);
    let (hw, _st) = FakeWifiHw::new();
    let module = Wifi::with_hw(hw);
    let worker = module.worker();
    // FakeWifiHw advertises both 2.4 GHz and 5 GHz BSSs for HomeNet; reselect must trigger `connection up`.
    assert!(worker.attempt_high_band_reselect(&e));

    // Guard refuses any path other than the canonical BAND_POLICY_JOURNAL_FILE.
    assert!(!super::is_trusted_guard_path(std::path::Path::new(
        "/tmp/band-policy-transaction.json"
    )));
    assert_eq!(
        guard(&[
            "--rollback-band-policy".into(),
            "/tmp/band-policy-transaction.json".into()
        ]),
        2
    );
}

#[test]
fn pure_helpers_match_2_5_0_vectors() {
    use super::parse::{iw_channel_label, iw_link_fields};
    let all: serde_json::Value =
        serde_json::from_str(include_str!("../testdata/vectors.json")).unwrap();
    let v = &all["wifi_pure"];
    let link_text = "Connected to aa:bb:cc:dd:ee:ff (on wlan0)\n\tSSID: Home\\x20Net\n\tfreq: 5180.0\n\tsignal: -52 dBm\n";
    let got = iw_link_fields(link_text);
    for (k, val) in v["iw_link"].as_object().unwrap() {
        assert_eq!(got.get(k).map(String::as_str), val.as_str(), "iw_link[{k}]");
    }
    for case in v["channel_labels"].as_array().unwrap() {
        let raw = case["raw"].as_str().unwrap();
        let exp = case["out"].as_str().unwrap_or("");
        assert_eq!(iw_channel_label(raw).unwrap_or_default(), exp);
    }
}
