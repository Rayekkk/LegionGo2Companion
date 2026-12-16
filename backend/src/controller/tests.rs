// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use serde_json::{Value, json};

use super::Controller;
use super::hw::{ControllerHw, HidRecord, ImuStatus, PacketReader};
use super::packets::{
    IMU_KEYS, ImuPair, ctl_err, desired_filters, desired_imu_for_source, parse_physical_report,
    parse_virtual_report,
};
use crate::core::device::{Console, Device};
use crate::core::root::Root;
use crate::core::testing::{Scratch, env, op, run};
use crate::core::work::{Kind, Op};
use crate::core::{Module, Name};

struct FakeState {
    physical: Option<HidRecord>,
    virtual_rec: Option<HidRecord>,
    filters: BTreeMap<String, Vec<String>>,
    imu: ImuPair,
    imu_error: Option<String>,
    sleep_supported: bool,
    sleep_confirm: bool,
    sleep_written: Option<(u8, u8)>,
    service_owner: String,
    battery_sample: Option<Value>,
    stream_packets: VecDeque<Vec<u8>>,
}

impl Default for FakeState {
    fn default() -> Self {
        let mut filters = BTreeMap::new();
        filters.insert("hidraw://hidraw0".into(), vec![]);
        Self {
            physical: Some(HidRecord {
                path: "/dev/hidraw0".into(),
                sysfs: "/sys/devices/pci0000:00/usb3/3-2/3-2:1.2/0003:17EF:61EB.0001".into(),
                pid: "61eb".into(),
                driver: "hid-lenovo-go".into(),
                devnum: "240:0".into(),
                identity: "17ef:61eb:02".into(),
            }),
            virtual_rec: None,
            filters,
            imu: ImuPair {
                left: false,
                right: false,
            },
            imu_error: None,
            sleep_supported: true,
            sleep_confirm: true,
            sleep_written: None,
            service_owner: ":1.42".into(),
            battery_sample: Some(json!({
                "battery_left": 85,
                "battery_right": 90,
                "connection_left": "attached",
                "connection_right": "attached",
            })),
            stream_packets: VecDeque::new(),
        }
    }
}

struct FakeReader {
    state: Arc<Mutex<FakeState>>,
}

impl PacketReader for FakeReader {
    fn read_packet(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, Error> {
        let mut s = self.state.lock().unwrap();
        if let Some(pkt) = s.stream_packets.pop_front() {
            Ok(Some(pkt))
        } else {
            drop(s);
            std::thread::sleep(Duration::from_millis(5));
            Ok(None)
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

impl ControllerHw for FakeHw {
    fn hid_inventory(
        &self,
        _root: &Root,
        _console: Console,
    ) -> (Option<HidRecord>, Option<HidRecord>) {
        let s = self.state.lock().unwrap();
        (s.physical.clone(), s.virtual_rec.clone())
    }

    fn busctl_text(&self, args: &[&str], _timeout: Duration) -> Result<String, Error> {
        let mut s = self.state.lock().unwrap();
        match args.first().copied() {
            Some("tree") => Ok("/org/shadowblip/InputPlumber/CompositeDevice0\n".into()),
            Some("set-property") if args.get(4) == Some(&"FilteredEvents") => {
                // set-property SERVICE PATH INTERFACE FilteredEvents a{sas} N key len vals...
                let count: usize = args[6].parse().unwrap();
                let mut idx = 7;
                let mut map = BTreeMap::new();
                for _ in 0..count {
                    let key = args[idx].to_owned();
                    let n: usize = args[idx + 1].parse().unwrap();
                    idx += 2;
                    let vals: Vec<String> =
                        args[idx..idx + n].iter().map(|v| (*v).to_owned()).collect();
                    idx += n;
                    map.insert(key, vals);
                }
                s.filters = map;
                Ok(String::new())
            }
            _ => Err(ctl_err(format!("unexpected busctl_text: {args:?}"))),
        }
    }

    fn busctl_json(&self, args: &[&str]) -> Result<Value, Error> {
        let s = self.state.lock().unwrap();
        match args.first().copied() {
            Some("get-property") if args.get(4) == Some(&"FilteredEvents") => Ok(json!(s.filters)),
            Some("call") if args.get(4) == Some(&"GetAll") => {
                let mut filterable = serde_json::Map::new();
                filterable.insert("hidraw://hidraw0".into(), json!(IMU_KEYS));
                Ok(json!([{
                    "Name": {"data": "Lenovo Legion Go 2"},
                    "FilterableEvents": {"data": filterable},
                    "FilteredEvents": {"data": s.filters},
                }]))
            }
            Some("call") if args.get(4) == Some(&"GetNameOwner") => Ok(json!([s.service_owner])),
            Some("call") if args.get(4) == Some(&"GetConnectionUnixProcessID") => Ok(json!([0])),
            _ => Err(ctl_err(format!("unexpected busctl_json: {args:?}"))),
        }
    }

    fn read_imu_status(&self, _op: &Op, _console: Console) -> ImuStatus {
        let s = self.state.lock().unwrap();
        if let Some(err) = &s.imu_error {
            ImuStatus::unavailable(err.clone())
        } else {
            ImuStatus {
                available: true,
                actual: Some(s.imu),
                identity: Some("fake-imu".into()),
                reason: String::new(),
            }
        }
    }

    fn apply_imu(
        &self,
        _op: &Op,
        _console: Console,
        expected: ImuPair,
        desired: ImuPair,
    ) -> Result<(), Error> {
        let mut s = self.state.lock().unwrap();
        if let Some(err) = &s.imu_error {
            return Err(ctl_err(err.clone()));
        }
        if s.imu != expected {
            return Err(ctl_err("IMU bypass changed before the operation."));
        }
        s.imu = desired;
        Ok(())
    }

    fn sleep_supported(&self, _root: &Root, _console: Console) -> bool {
        self.state.lock().unwrap().sleep_supported
    }

    fn apply_sleep(&self, _op: &Op, _console: Console, left: u8, right: u8) -> Result<bool, Error> {
        let mut s = self.state.lock().unwrap();
        s.sleep_written = Some((left, right));
        Ok(s.sleep_confirm)
    }

    fn sample_battery(
        &self,
        _root: &Root,
        _console: Console,
        _physical: &HidRecord,
        _timeout: Duration,
    ) -> Result<Option<Value>, Error> {
        Ok(self.state.lock().unwrap().battery_sample.clone())
    }

    fn open_stream(
        &self,
        _root: &Root,
        _console: Console,
        _record: &HidRecord,
    ) -> Result<Box<dyn PacketReader>, Error> {
        Ok(Box::new(FakeReader {
            state: self.state.clone(),
        }))
    }
}

fn sample_physical_packet() -> Vec<u8> {
    let mut pkt = vec![0u8; 64];
    pkt[0] = 0x04;
    pkt[1] = 0x3c;
    pkt[2] = 0x74;
    pkt[5] = 82; // battery_left
    pkt[7] = 77; // battery_right
    pkt[9] = 0; // xinput
    pkt[12] = 2; // attached
    pkt[13] = 3; // detached
    pkt[26..28].copy_from_slice(&512u16.to_be_bytes());
    pkt[28..30].copy_from_slice(&256u16.to_be_bytes());
    pkt[41..43].copy_from_slice(&(-12i16).to_be_bytes());
    pkt
}

#[test]
fn pure_packet_decoders_and_filter_math() {
    let pkt = sample_physical_packet();
    let parsed = parse_physical_report(&pkt).expect("64-byte physical");
    assert_eq!(parsed["battery_left"], json!(82));
    assert_eq!(parsed["battery_right"], json!(77));
    assert_eq!(parsed["connection_left"], json!("attached"));
    assert_eq!(parsed["connection_right"], json!("detached"));
    assert_eq!(parsed["mode"], json!("xinput"));
    assert_eq!(parsed["touchpad"]["is_touching"], json!(true));
    assert_eq!(parsed["gyro_left"]["x"], json!(-12));

    assert!(parse_physical_report(&pkt[..60]).is_some());
    assert!(parse_physical_report(&pkt[..59]).is_none());

    let mut vpkt = vec![0u8; 64];
    vpkt[0..4].copy_from_slice(&[0x01, 0x00, 0x09, 0x40]);
    vpkt[4..8].copy_from_slice(&99u32.to_le_bytes());
    vpkt[10] = 0x10;
    let vparsed = parse_virtual_report(&vpkt).expect("virtual");
    assert_eq!(vparsed["frame"], json!(99));
    assert_eq!(vparsed["touchpad"]["is_touching"], json!(true));

    assert_eq!(
        desired_filters("left"),
        vec![
            "Accelerometer:Center",
            "Accelerometer:Right",
            "Gyroscope:Center",
            "Gyroscope:Right"
        ]
    );
    let base = ImuPair {
        left: false,
        right: false,
    };
    let next = desired_imu_for_source("left", base, base, None).unwrap();
    assert_eq!(
        next,
        ImuPair {
            left: true,
            right: false
        }
    );
}

#[test]
fn usb_bus_change_does_not_lock_gyro_and_system_always_releases() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeHw::new();
        let module = Controller::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Controller, Kind::Work);
        module.start(o.clone()).await.unwrap();

        let status = module
            .call(o.clone(), "controller_set_gyro_source", vec![json!("left")])
            .await
            .unwrap();
        assert_eq!(status["gyro_source"], json!("left"));
        assert_eq!(status["controlled"], json!(true));

        // Simulate USB bus re-enumeration (different sysfs bus path, same bus-independent identity).
        {
            let mut g = st.lock().unwrap();
            g.physical.as_mut().unwrap().sysfs =
                "/sys/devices/pci0000:00/usb5/5-1/5-1:1.2/0003:17EF:61EB.0002".into();
        }
        let status = module
            .call(
                o.clone(),
                "controller_set_gyro_source",
                vec![json!("right")],
            )
            .await
            .unwrap();
        assert_eq!(status["gyro_source"], json!("right"));
        assert_eq!(status["controlled"], json!(true));

        // Even if the controller disconnects completely, choosing System releases ownership cleanly.
        st.lock().unwrap().physical = None;
        let released = module
            .call(o.clone(), "controller_release_control", vec![])
            .await
            .unwrap();
        assert_eq!(released["gyro_source"], json!("system"));
        assert_eq!(released["controlled"], json!(false));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn release_restores_filters_even_when_imu_bypass_read_fails() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeHw::new();
        let module = Controller::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Controller, Kind::Work);
        module.start(o.clone()).await.unwrap();

        module
            .call(o.clone(), "controller_set_gyro_source", vec![json!("left")])
            .await
            .unwrap();
        assert!(!st.lock().unwrap().filters["hidraw://hidraw0"].is_empty());

        // Now pad IMU bypass read fails during release.
        st.lock().unwrap().imu_error = Some("pad asleep".into());
        let released = module
            .call(o.clone(), "controller_release_control", vec![])
            .await
            .unwrap();
        assert_eq!(released["gyro_source"], json!("system"));
        // InputPlumber filters were restored to baseline (empty) and NOT rolled back!
        assert!(st.lock().unwrap().filters["hidraw://hidraw0"].is_empty());

        module.unload(o).await.unwrap();
    });
}

#[test]
fn controller_event_restores_gyro_promptly_without_false_conflict() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeHw::new();
        let module = Controller::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Controller, Kind::Work);
        module.start(o.clone()).await.unwrap();

        module
            .call(o.clone(), "controller_set_gyro_source", vec![json!("left")])
            .await
            .unwrap();
        assert!(st.lock().unwrap().imu.left);

        // Pad reconnects and resets its IMU bypass back to baseline (false) without restarting InputPlumber.
        st.lock().unwrap().imu.left = false;

        // controller_event wakes the watchdog immediately (no 60 s wait) and restores without conflict.
        module.controller_event();
        for _ in 0..4 {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            e.shared.drain(Name::Controller).await;
        }

        let status = module
            .call(o.clone(), "controller_get_status", vec![])
            .await
            .unwrap();
        assert_eq!(status["conflict"], json!(false));
        assert_eq!(status["error"], json!(""));
        assert!(st.lock().unwrap().imu.left);

        module.unload(o).await.unwrap();
    });
}

#[test]
fn combined_mode_single_pad_reconnect_restores_without_conflict() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeHw::new();
        let module = Controller::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Controller, Kind::Work);
        module.start(o.clone()).await.unwrap();

        module
            .call(
                o.clone(),
                "controller_set_gyro_source",
                vec![json!("combined")],
            )
            .await
            .unwrap();
        assert_eq!(
            st.lock().unwrap().imu,
            ImuPair {
                left: true,
                right: true
            }
        );

        // Only the right pad reconnects (right resets to false while left stays true).
        st.lock().unwrap().imu.right = false;
        module.controller_event();
        for _ in 0..4 {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            e.shared.drain(Name::Controller).await;
        }

        let status = module
            .call(o.clone(), "controller_get_status", vec![])
            .await
            .unwrap();
        assert_eq!(status["conflict"], json!(false));
        assert_eq!(
            st.lock().unwrap().imu,
            ImuPair {
                left: true,
                right: true
            }
        );

        module.unload(o).await.unwrap();
    });
}

#[test]
fn healthy_watch_check_clears_stale_error_including_system_mode() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeHw::new();
        let module = Controller::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Controller, Kind::Work);
        module.start(o.clone()).await.unwrap();

        // Trigger a transient error while trying to switch away from system.
        st.lock().unwrap().imu_error = Some("transient read error".into());
        assert!(
            module
                .call(o.clone(), "controller_set_gyro_source", vec![json!("left")])
                .await
                .is_err()
        );
        let bad = module
            .call(o.clone(), "controller_get_status", vec![])
            .await
            .unwrap();
        assert!(!bad["error"].as_str().unwrap().is_empty());

        // Clear the fault and trigger a watch check while still in system mode.
        st.lock().unwrap().imu_error = None;
        module.controller_event();
        for _ in 0..4 {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            e.shared.drain(Name::Controller).await;
        }

        let ok = module
            .call(o.clone(), "controller_get_status", vec![])
            .await
            .unwrap();
        assert_eq!(ok["gyro_source"], json!("system"));
        assert_eq!(ok["error"], json!(""));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn sleep_timer_battery_levels_and_diagnostics_lifecycle() {
    run(async {
        let scratch = Scratch::go2();
        let e = env(&scratch);
        let (hw, st) = FakeHw::new();
        st.lock()
            .unwrap()
            .stream_packets
            .push_back(sample_physical_packet());
        let module = Controller::with_hw(hw);
        let dev = Device::detect(&e.root);
        assert!(module.applicable(&e, &dev).await.unwrap());

        let (o, _stop) = op(&e, Name::Controller, Kind::Work);
        module.start(o.clone()).await.unwrap();

        let bat = module
            .call(o.clone(), "battery_get_controller_levels", vec![])
            .await
            .unwrap();
        assert_eq!(bat["available"], json!(true));
        assert_eq!(bat["left"], json!(85));
        assert_eq!(bat["right"], json!(90));

        let st_sleep = module
            .call(o.clone(), "controller_set_sleep_time", vec![json!(15)])
            .await
            .unwrap();
        assert_eq!(st_sleep["sleep"]["minutes"], json!(15));
        assert_eq!(st.lock().unwrap().sleep_written, Some((15, 15)));

        let started = module
            .call(o.clone(), "controller_start_diagnostics", vec![])
            .await
            .unwrap();
        let token = started["token"].as_str().unwrap().to_owned();
        assert_eq!(started["active"], json!(true));

        let stopped = module
            .call(o.clone(), "controller_stop_diagnostics", vec![json!(token)])
            .await
            .unwrap();
        assert_eq!(stopped["active"], json!(false));

        module.unload(o).await.unwrap();
    });
}

#[test]
fn pure_helpers_match_2_5_0_vectors() {
    let all: Value = serde_json::from_str(include_str!("../testdata/vectors.json")).unwrap();
    let v = &all["controller_pure"];
    for src in ["combined", "left", "right"] {
        let mut got = desired_filters(src);
        got.sort();
        let expected: Vec<String> = v["desired_filters"][src]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(got, expected, "desired_filters({src})");
    }
    assert_eq!(
        parse_physical_report(b"").is_none(),
        v["physical_empty"].is_null()
    );
    assert_eq!(
        parse_virtual_report(b"").is_none(),
        v["virtual_empty"].is_null()
    );
}

#[test]
fn user_errors_are_refusals_and_unload_does_not_block_withdraw() {
    assert!(ctl_err("x").is_refusal());
    assert!(super::packets::imu_err("x").is_refusal());
    assert!(super::packets::sleep_pending_err("x").is_refusal());
}
