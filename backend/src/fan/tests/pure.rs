// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The decisions and the accesses to the EC, against the answers and traces of 2.5.0 (tests/vectors.py).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use dk::{Error, Value, json};

use crate::core::testing::{Scratch, env, vectors};
use crate::diag::Diag;
use crate::fan::ec::{
    Baseline, Ec, Ports, TIMED_OUT, fault, model_check, outcome_of, pause, retry, transition_bytes,
};
use crate::fan::measured_readings;
use crate::fan::policy::*;

/// One list of `fan_pure`: a line of JSON text.
pub fn pure(what: &str) -> Value {
    serde_json::from_str(vectors("fan_pure")[0][what].as_str().unwrap()).unwrap()
}

pub fn cases(what: &str) -> Vec<Value> {
    pure(what).as_array().unwrap().clone()
}

/// The same value or the same text of the error.
pub fn same(case: &Value, ours: Result<Value, Error>) {
    match ours {
        Ok(value) => assert_eq!(case.get("value"), Some(&value), "{case}"),
        Err(error) => assert_eq!(case["error"], error.message(), "{case}"),
    }
}

#[test]
fn curves_and_settings_are_judged_as_before() {
    for case in cases("curves") {
        same(&case, validate_curve(&case["curve"]).map(|c| json!(c)));
    }
    for case in cases("settings") {
        same(&case, Settings::parse(&case["saved"]).map(|s| s.to_json()));
    }
    assert_eq!(Settings::default().to_json(), pure("defaults"));
    assert_eq!(
        pure("templates"),
        json!({"silent": SILENT, "balanced": BALANCED, "aggressive": AGGRESSIVE})
    );
    assert_eq!(pure("presets"), json!(PRESETS));
}

#[test]
fn a_curve_asks_for_the_same_speeds() {
    for case in cases("targets") {
        let curve = validate_curve(&case["curve"]).unwrap();
        let target = target_for(&curve, case["temperature"].as_f64().unwrap());
        assert_eq!(case["target"], target, "{case}");
    }
    for case in cases("encoded") {
        same(
            &case,
            encode_target(case["rpm"].as_i64().unwrap()).map(|v| json!(v)),
        );
    }
    for case in cases("stops") {
        let arg = |i: usize| case["args"][i].as_f64().unwrap();
        let late = stop_timed_out(arg(0) as i64, arg(1) as i64, arg(2), 20.0);
        assert_eq!(case["late"], late, "{case}");
    }
}

/// The last point may ask for as little as 2000 RPM.
#[test]
fn a_hundred_degrees_is_full_speed_at_once() {
    let mut curve = BALANCED.map(|[t, _]| [t, 0]);
    curve[7][1] = 2000;
    validate_curve(&json!(curve)).unwrap();
    for hot in [100.0, 105.0] {
        assert_eq!(target_for(&curve, hot), 4800);
        let mut control = CurveControl::new(0.0, 40.0, &curve);
        assert_eq!(control.target, 0);
        assert_eq!(control.step(&curve, hot, 0.25), 4800);
    }
    assert!(target_for(&curve, 99.9) <= 2000);
    curve[7][1] = 1999;
    assert!(validate_curve(&json!(curve)).is_err());
}

/// From one look to the next it rises by 2000 RPM at most.
#[test]
fn a_sudden_heat_speeds_the_fan_up_in_steps() {
    let curve = BALANCED.map(|[t, _]| [t, if t < 80 { 1500 } else { 4800 }]);
    let mut control = CurveControl::new(0.0, 45.0, &curve);
    let speeds = [0.25, 0.5].map(|now| control.step(&curve, 90.0, now));
    assert_eq!(speeds, [3500, 4800]);
}

/// Long random days: every command and every verdict about a stalled fan.
#[test]
fn the_speed_follows_the_temperature_as_before() {
    for walk in cases("walks") {
        let mut curve = validate_curve(&walk["curve"]).unwrap();
        let mut control = CurveControl::new(0.0, walk["start"].as_f64().unwrap(), &curve);
        let seen = walk["seen"].as_array().unwrap();
        for (i, step) in walk["steps"].as_array().unwrap().iter().enumerate() {
            let (now, temperature) = (step[0].as_f64().unwrap(), step[1].as_f64().unwrap());
            match step.get(3) {
                Some(Value::String(_)) => control.force_max(now, HARD_MAX_C),
                Some(new) => {
                    curve = validate_curve(new).unwrap();
                    control.retarget(temperature, now);
                }
                None => {}
            }
            let target = control.step(&curve, temperature, now);
            let stalled = control.is_stalled(step[2].as_i64().unwrap(), now, 12.0);
            assert_eq!(seen[i], json!([target, stalled]), "step {i}: {step}");
            assert!(temperature < 100.0 || target == MAX_RPM);
        }
    }
}

/// A lower curve slows the fan while it gets no more than 2 °C warmer: a sensor can say exactly that.
#[test]
fn two_degrees_more_do_not_end_the_way_down_to_a_lower_curve() {
    for (warmer, slower) in [(2.0, true), (2.125, false)] {
        let high = BALANCED.map(|[t, rpm]| [t, rpm.max(3000)]);
        let mut control = CurveControl::new(0.0, 45.0, &high);
        assert_eq!(control.target, 3000);
        control.retarget(45.0, 0.0);
        for quarter in 1..=20 {
            control.step(&BALANCED, 45.0 + warmer, f64::from(quarter) * 0.25);
        }
        assert_eq!(control.target < 3000, slower, "{warmer}");
    }
}

#[test]
fn a_fan_is_stalled_only_after_its_whole_grace() {
    let control = CurveControl::new(0.0, 45.0, &BALANCED);
    assert!(!control.is_stalled(0, 12.0, 12.0));
    assert!(control.is_stalled(0, 12.25, 12.0));
}

/// The lowest speed is 1500 RPM: the fan has to reach six tenths of it.
#[test]
fn a_fan_is_stalled_below_six_tenths_of_its_speed() {
    let control = CurveControl::new(0.0, 45.0, &BALANCED.map(|[t, _]| [t, MIN_RPM]));
    assert!(control.is_stalled(899, 13.0, 12.0));
    assert!(!control.is_stalled(900, 13.0, 12.0));
}

/// Where the curve is flat the temperature falls without a change of the speed: that counts as cooled down.
#[test]
fn a_fall_along_a_flat_part_of_the_curve_counts() {
    let mut curve = BALANCED.map(|[t, _]| [t, 3000]);
    curve[3] = [50, 3000];
    curve[2] = [49, 2000];
    (curve[0][1], curve[1][1]) = (1500, 1500);
    let mut control = CurveControl::new(0.0, 60.0, &curve);
    assert_eq!(control.step(&curve, 50.0, 1.0), 3000);
    for quarter in 8..28 {
        control.step(&curve, 49.0, f64::from(quarter) * 0.25);
    }
    assert_eq!(control.target, 3000);
    assert!(control.step(&curve, 49.0, 7.0) < 3000); // after its five seconds
}

/// Issue #11: a fan that had to start again runs for a minute and stops only 5 °C below where it started.
#[test]
fn a_restarted_fan_stops_late() {
    let mut curve = SILENT;
    curve[2] = [45, 0];
    let mut control = CurveControl::new(0.0, 40.0, &curve);
    assert_eq!(control.target, 0);
    assert!(control.step(&curve, 46.0, 1.0) >= MIN_RPM);
    let mut now = 1.0;
    while now < 60.0 {
        now += 0.25;
        assert!(control.step(&curve, 38.0, now) >= MIN_RPM, "at {now} s");
    }
    while now < 200.0 {
        now += 0.25;
        control.step(&curve, 41.5, now); // 4.5 °C below
    }
    assert_eq!(control.target, MIN_RPM);
    for _ in 0..40 {
        now += 0.25;
        control.step(&curve, 40.9, now);
    }
    assert_eq!(control.target, 0);
}

#[test]
fn bytes_between_two_targets_are_never_zero_or_too_slow() {
    for case in cases("transitions") {
        let (from, to) = (case["from"].as_i64().unwrap(), case["to"].as_i64().unwrap());
        same(&case, transition_bytes(from, to).map(|steps| json!(steps)));
        let mut value = from;
        for (address, byte) in transition_bytes(from, to).unwrap_or_default() {
            value = match address {
                0xC6C9 => i64::from(byte) << 8 | value & 255,
                _ => value & 0xff00 | i64::from(byte),
            };
            let running = from >= MIN_RPM && to >= MIN_RPM;
            let slowest = if running { MIN_RPM } else { 1 };
            assert!((slowest..=MAX_RPM).contains(&value), "{case}");
        }
    }
}

#[test]
fn only_the_known_consoles_pass() {
    for case in cases("platforms") {
        let read = |name: &str| Ok(case["dmi"][name].as_str().unwrap().to_owned());
        same(&case, model_check(&read).map(|(_, bios)| json!(bios)));
    }
    let betas = crate::fan::ec::MODELS.map(|m| (m.product, m.beta));
    assert_eq!(
        betas,
        [
            ("83N0", false),
            ("83N1", true),
            ("83N6", true),
            ("83L3", true)
        ]
    );
}

#[test]
fn only_fresh_measurements_are_readings() {
    for case in cases("readings") {
        let sample = case["sample"].as_object().unwrap();
        let mut reading = measured_readings(sample, "passive", 100.0);
        reading["error"] = json!(reading["error"] != "");
        assert_eq!(case["reading"], reading, "{case}");
    }
}

#[test]
fn how_a_session_ended_decides_what_comes_next() {
    let system = |errno| Error::os(Some(errno), "");
    for (error, outcome) in [
        (pause(""), "pause"),
        (system(32), "pause"),
        (system(103), "pause"),
        (system(104), "pause"),
        (system(108), "pause"),
        (system(111), "pause"),
        (retry(""), "retry"),
        (Error::new(TIMED_OUT, ""), "retry"),
        (system(110), "retry"),
        (fault(""), "fault"),
        (Error::new(dk::INVALID, ""), "fault"),
        (system(5), "fault"),
        (system(13), "fault"),
        (Error::os(None, ""), "fault"),
    ] {
        assert_eq!(outcome_of(&error), outcome, "{error:?}");
    }
}

/// The EC behind the two ports as in tests/vectors.py; it writes down every access.
#[derive(Default)]
pub struct Model {
    /// Primary, secondary, address high and low.
    pub selectors: [u8; 4],
    pub memory: HashMap<u16, u8>,
    disturbed: HashMap<u64, u8>,
    broken: u64,
    pub count: u64,
    trace: Vec<String>,
    /// Attempts of the lock another process has it for.
    busy: u32,
}

pub struct ModelPorts(pub Arc<Mutex<Model>>);

/// A console at 45 °C with this override.
pub fn model(own: u16) -> Arc<Mutex<Model>> {
    let [low, high] = own.to_le_bytes();
    Arc::new(Mutex::new(Model {
        selectors: [0xAA, 0x12, 0xC6, 0xC9],
        memory: HashMap::from([(0xC307, 45), (0xC6C8, low), (0xC6C9, high)]),
        ..Model::default()
    }))
}

impl Model {
    fn access(&mut self) -> Result<(), Error> {
        self.count += 1;
        match self.count == self.broken {
            true => Err(Error::os(Some(5), "")),
            false => Ok(()),
        }
    }

    fn cell(&mut self, port: u16) -> &mut u8 {
        assert!([0x4E, 0x4F].contains(&port), "port {port:#x}");
        let [primary, secondary, high, low] = self.selectors;
        match (port, primary, secondary) {
            (0x4E, ..) => &mut self.selectors[0],
            (_, 0x2E, _) => &mut self.selectors[1],
            (_, _, 0x10) => &mut self.selectors[3],
            (_, _, 0x11) => &mut self.selectors[2],
            _ => self
                .memory
                .entry(u16::from_be_bytes([high, low]))
                .or_default(),
        }
    }
}

impl Ports for ModelPorts {
    fn read(&mut self, port: u16) -> Result<u8, Error> {
        let mut model = self.0.lock().unwrap();
        model.access()?;
        let noise = model.disturbed.get(&model.count).copied().unwrap_or(0);
        let value = *model.cell(port) ^ noise;
        model.trace.push(format!("r{port:02x}{value:02x}"));
        Ok(value)
    }

    fn write(&mut self, port: u16, value: u8) -> Result<(), Error> {
        let mut model = self.0.lock().unwrap();
        model.access()?;
        model.trace.push(format!("w{port:02x}{value:02x}"));
        *model.cell(port) = value;
        Ok(())
    }

    fn try_lock(&mut self) -> Result<bool, Error> {
        let mut model = self.0.lock().unwrap();
        if model.busy > 0 {
            model.busy -= 1;
            return Ok(false);
        }
        model.trace.push("lock".into());
        Ok(true)
    }

    fn unlock(&mut self) -> Result<(), Error> {
        self.0.lock().unwrap().trace.push("unlock".into());
        Ok(())
    }
}

fn diag() -> Diag {
    env(&Scratch::new()).diag
}

/// Between the two readings before the first write another program or the firmware changes one register.
struct Unsteady {
    ports: ModelPorts,
    register: (u16, u8),
    readings: u32,
}

impl Ports for Unsteady {
    fn read(&mut self, port: u16) -> Result<u8, Error> {
        let version = [0x2F, 0x12, 0xC3, 0x00]; // what a reading begins with
        if port == 0x4F && self.ports.0.lock().unwrap().selectors == version {
            self.readings += 1;
            if self.readings == 2 {
                let (address, value) = self.register;
                let mut model = self.ports.0.lock().unwrap();
                model.memory.insert(address, value);
            }
        }
        self.ports.read(port)
    }

    fn write(&mut self, port: u16, value: u8) -> Result<(), Error> {
        self.ports.write(port, value)
    }

    fn try_lock(&mut self) -> Result<bool, Error> {
        self.ports.try_lock()
    }

    fn unlock(&mut self) -> Result<(), Error> {
        self.ports.unlock()
    }
}

#[test]
fn two_different_readings_are_no_ground_for_a_first_write() {
    for (register, steady) in [
        ((0xC307, 47), true), // it was 45 °C
        ((0xC307, 43), true),
        ((0xC307, 48), false),
        ((0xC307, 42), false),
        ((0xC6C8, 1), false),
    ] {
        let ports = Unsteady {
            ports: ModelPorts(model(0)),
            register,
            readings: 0,
        };
        let mut ec = Ec::new(Box::new(ports), &diag(), None);
        let seen = ec.transaction(Ec::plausible);
        assert_eq!(seen.is_ok(), steady, "{register:?}");
        if let Err(error) = seen {
            let text = "EC fan readings are unstable; Fan Control stays on automatic.";
            assert_eq!(error.message(), text);
        }
    }
}

/// Every read and write of a port, in order, is the one 2.5.0 made: also after an error, a disturbed read, a stop.
#[test]
fn the_ec_is_accessed_byte_for_byte_as_before() {
    let all = vectors("fan_ec");
    assert!(all.len() > 100);
    for case in all {
        let case: Value = serde_json::from_str(case.as_str().unwrap()).unwrap();
        let bytes = |key: &str| -> Vec<u8> {
            let all = case[key].as_array().unwrap().iter();
            all.map(|v| v.as_u64().unwrap() as u8).collect()
        };
        let pairs = |key: &str| -> Vec<(u64, u8)> {
            let all = case[key].as_array().unwrap().iter();
            all.map(|p| (p[0].as_u64().unwrap(), p[1].as_u64().unwrap() as u8))
                .collect()
        };
        let mut memory = HashMap::from([(0xC300, 1), (0xC301, 16), (0xC307, 45)]);
        memory.extend(pairs("registers").into_iter().map(|(a, v)| (a as u16, v)));
        let model = Arc::new(Mutex::new(Model {
            selectors: bytes("selectors").try_into().unwrap(),
            memory,
            disturbed: pairs("disturbed").into_iter().collect(),
            broken: case["broken"].as_u64().unwrap(),
            ..Model::default()
        }));
        let mut ec = Ec::new(Box::new(ModelPorts(model.clone())), &diag(), None);
        let asked = std::cell::Cell::new(0);
        let stopped = || {
            asked.set(asked.get() + 1);
            case["stop_at"] == asked.get()
        };
        let results = case["results"].as_array().unwrap();
        for (step, result) in case["steps"].as_array().unwrap().iter().zip(results) {
            let ours = ec.transaction(|ec| match step.as_str() {
                None => ec
                    .set_target(step.as_i64().unwrap(), &stopped)
                    .map(|()| Value::Null),
                Some("status") => ec.status().map(|s| Value::Object(s.to_map())),
                Some("plausible") => ec.plausible().map(|s| Value::Object(s.to_map())),
                Some("release") => ec.release().map(|()| Value::Null),
                _ => Ok(Value::Null),
            });
            if let Err(error) = &ours {
                let class = match error.name() {
                    "Fault" => "RuntimeError", // its name in 2.5.0
                    class => class,
                };
                assert_eq!(result["type"], class, "{step}");
            }
            same(result, ours);
        }
        let model = model.lock().unwrap();
        assert_eq!(case["trace"], model.trace.join(" "), "{}", case["steps"]);
        let mut left = model.selectors.to_vec();
        left.extend([0xC6C8, 0xC6C9].map(|a| model.memory[&a]));
        assert_eq!(bytes("left"), left);
    }
}

/// Whatever access of a change fails, the next release gives the fan back and leaves the selectors as they were.
#[test]
fn an_interruption_anywhere_is_recovered_from() {
    for (from, to) in [
        (0, 4000),
        (1500, 1600),
        (1500, 4800),
        (4800, 1500),
        (1500, 0),
        (256, 1500),
    ] {
        let mut broken = 1;
        loop {
            let model = Arc::new(Mutex::new(Model {
                selectors: [0xAA, 0x12, 0xC6, 0xC9],
                memory: HashMap::from([(0xC6C8, from as u8), (0xC6C9, (from >> 8) as u8)]),
                broken,
                ..Model::default()
            }));
            let known = Some(Baseline([0xAA, 0x12, 0xC6, 0xC9]));
            let mut ec = Ec::new(Box::new(ModelPorts(model.clone())), &diag(), known);
            let set = ec.transaction(|ec| ec.set_target(to, &|| false));
            let count = model.lock().unwrap().count;
            model.lock().unwrap().broken = 0;
            ec.transaction(Ec::release).unwrap();
            let model = model.lock().unwrap();
            assert_eq!(model.selectors, [0xAA, 0x12, 0xC6, 0xC9]);
            assert_eq!((model.memory[&0xC6C8], model.memory[&0xC6C9]), (0, 0));
            if count < broken {
                break;
            }
            assert!(set.is_err());
            broken += 1;
        }
        assert!(broken > 60);
    }
}

#[test]
fn a_selector_lost_with_the_power_is_reported_once() {
    let diag = diag();
    let model = Arc::new(Mutex::new(Model {
        selectors: [0x2E, 0xFF, 1, 2],
        ..Model::default()
    }));
    let mut ec = Ec::new(Box::new(ModelPorts(model.clone())), &diag, None);
    ec.transaction(Ec::status).unwrap();
    ec.transaction(Ec::status).unwrap();
    assert_eq!(model.lock().unwrap().selectors, [0x2E, 0x12, 1, 2]);
    let event = diag.find("ec_selector_reset").unwrap();
    assert_eq!(
        (event["context"]["previous"].clone(), diag.records().len()),
        (json!(255), 1)
    );
}

#[test]
fn a_busy_ec_is_waited_for_and_then_given_up() {
    let model = Arc::new(Mutex::new(Model {
        busy: 3,
        ..Model::default()
    }));
    let mut ec = Ec::new(Box::new(ModelPorts(model.clone())), &diag(), None);
    ec.transaction(Ec::status).unwrap();
    let before = model.lock().unwrap().count;
    model.lock().unwrap().busy = u32::MAX;
    let error = ec.transaction(Ec::status).unwrap_err();
    assert_eq!(
        (error.name(), error.message()),
        (TIMED_OUT, "EC transaction ownership timeout.")
    );
    assert_eq!(model.lock().unwrap().count, before); // not one access without the lock
}

#[test]
fn the_ec_version_may_not_change_within_a_session() {
    let model = Arc::new(Mutex::new(Model::default()));
    let mut ec = Ec::new(Box::new(ModelPorts(model.clone())), &diag(), None);
    ec.transaction(Ec::status).unwrap();
    model.lock().unwrap().memory.insert(0xC301, 17);
    let error = ec.transaction(Ec::status).unwrap_err();
    assert_eq!(error.message(), "EC version changed during the session.");
    let error = ec.transaction(|ec| ec.byte(0xC400)).unwrap_err();
    assert_eq!(error.message(), "EC address outside the fan whitelist.");
    let error = ec.transaction(|ec| ec.write_byte(0xC683, 1, &|| false));
    assert_eq!(error.unwrap_err().message(), "Unsafe EC data write.");
}

#[test]
fn only_a_possible_speed_is_read_or_written() {
    let model = model(1800);
    let mut ec = Ec::new(Box::new(ModelPorts(model.clone())), &diag(), None);
    for address in [0xC6C0, 0xC6C2] {
        let set = |rpm: u16| {
            let [low, high] = rpm.to_le_bytes();
            let mut model = model.lock().unwrap();
            model.memory.extend([(address, low), (address + 1, high)]);
        };
        set(10000);
        ec.transaction(Ec::status).unwrap();
        set(10001);
        let error = ec.transaction(Ec::status).unwrap_err();
        assert_eq!(error.message(), "Implausible EC fan telemetry.");
        set(0);
    }
    // the high byte of 4800 is the highest there is
    let mut write = |byte| ec.transaction(|ec| ec.write_byte(0xC6C9, byte, &|| false));
    write(18).unwrap();
    assert_eq!(write(19).unwrap_err().message(), "Unsafe EC data write.");
    assert_eq!(model.lock().unwrap().memory[&0xC6C9], 18);
}
