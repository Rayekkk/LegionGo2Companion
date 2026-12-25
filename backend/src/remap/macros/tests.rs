// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

use std::collections::BTreeSet;
use std::io::{self, Write};

use super::*;

fn a_macro(keys: &[&str], gap: u16, together: bool) -> Value {
    json!({"keys": keys, "gap_ms": gap, "together": together})
}

#[test]
fn the_keys_are_known_once_and_make_a_whole_keyboard() {
    let ids = BTreeSet::from(KEYS.map(|(id, ..)| id));
    let labels = BTreeSet::from(KEYS.map(|(_, label, _)| label));
    let codes = BTreeSet::from(KEYS.map(|(.., code)| code));
    assert_eq!([ids.len(), labels.len(), codes.len()], [KEYS.len(); 3]);
    // udev calls it a keyboard only with all of these
    assert!((1..=31).all(|code| codes.contains(&code)));
    // SysRq, the volume and power keys, sleep and wake up, F13 to F24
    let refused = [99, 113, 114, 115, 116, 142, 143]
        .into_iter()
        .chain(183..=194);
    assert!(refused.into_iter().all(|code| !codes.contains(&code)));
    // the two of the first macro
    assert_eq!(
        Macro::read(&Macro::default().to_json()),
        Ok(Macro::default())
    );
}

#[test]
fn a_macro_has_2_to_5_known_keys_and_a_gap_within_its_limits() {
    let all = ["a", "b", "c", "d", "e", "f"];
    for (count, good) in [(0, false), (1, false), (2, true), (5, true), (6, false)] {
        let read = Macro::read(&a_macro(&all[..count], 50, false));
        assert_eq!(read.is_ok(), good, "{count}");
    }
    for (gap, good) in [(9, false), (10, true), (1000, true), (1001, false)] {
        let given = a_macro(&["a", "a"], gap, true);
        let read = Macro::read(&given).map(|read| read.to_json());
        assert_eq!(read.ok(), good.then_some(given), "{gap}");
    }
    for (key, bad) in [
        ("keys", json!(["a", "jump"])),
        ("keys", json!(["a", 1])),
        ("keys", json!("ab")),
        ("gap_ms", json!("50")),
        ("gap_ms", json!(50.5)),
        ("gap_ms", json!(-50)),
        ("gap_ms", json!(65_586)),
        ("gap_ms", Value::Null),
        ("together", json!(1)),
        ("together", Value::Null),
    ] {
        let mut given = a_macro(&["a", "b"], 50, false);
        given[key] = bad.clone();
        assert!(Macro::read(&given).unwrap_err().is_refusal(), "{key} {bad}");
    }
    assert!(Macro::read(&json!("macro")).is_err());
}

#[test]
fn what_the_system_takes_with_ctrl_and_alt_is_refused_only_together() {
    let system = |keys: &[&str], together| Macro::read(&a_macro(keys, 50, together)).is_err();
    for key in ["delete", "f1", "f10", "f11", "f12"] {
        assert!(system(&["ctrl", "alt", key], true), "{key}");
        assert!(system(&[key, "alt", "a", "ctrl"], true), "{key}");
        assert!(!system(&["ctrl", "alt", key], false), "{key}");
        assert!(!system(&["ctrl", "shift", key], true), "{key}");
        assert!(!system(&["alt", key], true), "{key}");
    }
    for key in ["f", "insert", "backspace"] {
        assert!(!system(&["ctrl", "alt", key], true), "{key}");
    }
}

/// A keyboard that takes this many events, then fails for `fails` of them.
struct Keyboard {
    events: Vec<(u16, u8)>,
    good: usize,
    fails: usize,
}

impl Write for Keyboard {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        assert_eq!(data.len(), 48, "a whole report at once");
        if self.events.len() == self.good && self.fails > 0 {
            self.fails -= 1;
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.events.push(event(data));
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The key of a report, and whether it goes down.
fn event(report: &[u8]) -> (u16, u8) {
    (u16::from_le_bytes([report[18], report[19]]), report[20])
}

/// What is typed, the waits, and how it ended, when the wait `stop` says to stop and the events `bad` fail.
fn typed(
    given: &Value,
    stop: usize,
    bad: (usize, usize),
) -> (Vec<(u16, u8)>, Vec<u128>, io::Result<()>) {
    let mut keyboard = Keyboard {
        events: vec![],
        good: bad.0,
        fails: bad.1,
    };
    let mut waits = vec![];
    let ended = play(&mut keyboard, &Macro::read(given).unwrap(), &mut |time| {
        waits.push(time.as_millis());
        waits.len() != stop
    });
    (keyboard.events, waits, ended)
}

/// The keys left down.
fn held(events: &[(u16, u8)]) -> BTreeSet<u16> {
    let mut held = BTreeSet::new();
    for (code, down) in events {
        match down {
            1 => held.insert(*code),
            _ => held.remove(code),
        };
    }
    held
}

#[test]
fn keys_go_one_after_another_or_together() {
    let (events, waits, ended) = typed(&a_macro(&["a", "b", "a"], 70, false), 0, (0, 0));
    assert_eq!(
        events,
        [(30, 1), (30, 0), (48, 1), (48, 0), (30, 1), (30, 0)]
    );
    assert_eq!(waits, [50, 70, 50, 70, 50]);
    assert!(ended.is_ok());

    let (events, waits, ended) = typed(&a_macro(&["ctrl", "shift", "c"], 70, true), 0, (0, 0));
    assert_eq!(
        events,
        [(29, 1), (42, 1), (46, 1), (46, 0), (42, 0), (29, 0)]
    );
    assert_eq!(waits, [50]);
    assert!(ended.is_ok());
}

#[test]
fn a_macro_that_ends_early_leaves_no_key_down() {
    for together in [false, true] {
        let given = a_macro(&["ctrl", "a", "b"], 10, together);
        let (whole, waits, _) = typed(&given, 0, (0, 0));
        for stop in 1..=waits.len() {
            let (events, seen, ended) = typed(&given, stop, (0, 0));
            assert!(held(&events).is_empty(), "{together} {stop}: {events:?}");
            assert_eq!(seen.len(), stop, "nothing goes on after a stop");
            assert!(ended.is_ok());
        }
        // a report that fails once: a press ends the macro, and a release is the only one that can stay down
        for good in 0..whole.len() {
            let (events, _, ended) = typed(&given, 0, (good, 1));
            assert!(ended.is_err());
            let failed = BTreeSet::from_iter((whole[good].1 == 0).then_some(whole[good].0));
            assert_eq!(held(&events), failed, "{together} {good}: {events:?}");
            assert!(events.len() < whole.len());
        }
    }
}

/// The real thread, on a bus and a keyboard of the test.
#[cfg(target_os = "linux")]
mod thread {
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::Instant;

    use super::*;
    use crate::core::Env;
    use crate::core::dbus::tests::{listened_to, message};
    use crate::core::testing::{Scratch, env};

    const SIGNAL: u8 = 4;
    const RECEIVER: (u8, u8, &str) = (6, b's', ":1.9");

    struct Rig {
        scratch: Scratch,
        env: Env,
        player: Player,
        listener: UnixListener,
        bus: Option<UnixStream>,
    }

    impl Rig {
        fn new(keys: &[&str], gap: u16) -> Self {
            let scratch = Scratch::new();
            for file in ["run/dbus/x", "keys"] {
                scratch.write(file, "");
            }
            let env = env(&scratch);
            let socket = env.root.path("run/dbus/system_bus_socket");
            let mut player = Player::new(&env);
            let mut append = std::fs::File::options();
            let keyboard = append.append(true).open(env.root.path("keys"));
            player.keyboard = Some(keyboard.unwrap());
            let mut rig = Self {
                listener: UnixListener::bind(socket).unwrap(),
                scratch,
                env,
                player,
                bus: None,
            };
            rig.set("", keys, gap);
            rig
        }

        /// A player with a new connection.
        fn set(&mut self, game: &str, keys: &[&str], gap: u16) {
            let macros = one(keys, gap);
            let (player, listener) = (&mut self.player, &self.listener);
            let (bus, rule) = std::thread::scope(|scope| {
                let bus = scope.spawn(|| listened_to(listener));
                player.set(game, &macros).unwrap();
                bus.join().unwrap()
            });
            assert_eq!(
                rule,
                "type='signal',sender='org.shadowblip.InputPlumber',\
                 interface='org.shadowblip.Input.DBusDevice',member='InputEvent'"
            );
            self.bus = Some(bus);
        }

        fn sends(&self, signals: &[Vec<u8>]) {
            let mut bus = self.bus.as_ref().unwrap();
            bus.write_all(&signals.concat()).unwrap();
        }

        fn typed(&self) -> Vec<(u16, u8)> {
            let bytes = std::fs::read(self.env.root.path("keys")).unwrap();
            bytes.as_chunks::<48>().0.iter().map(|b| event(b)).collect()
        }

        #[track_caller]
        fn until(&self, what: impl Fn(&Self) -> bool) {
            let start = Instant::now();
            while !what(self) {
                assert!(start.elapsed().as_secs() < 30, "{:?}", self.typed());
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    fn one(keys: &[&str], gap: u16) -> Macros {
        let keys = Macro::read(&a_macro(keys, gap, false)).unwrap();
        BTreeMap::from([("m1", keys)])
    }

    /// A signal of InputPlumber's.
    fn signal(name: &str, value: f64, more: &[(u8, u8, &str)]) -> Vec<u8> {
        let mut body = (name.len() as u32).to_le_bytes().to_vec();
        body.extend(name.bytes());
        body.push(0);
        body.resize(body.len().next_multiple_of(8), 0);
        body.extend(value.to_le_bytes());
        let texts = [
            (2, b's', "org.shadowblip.Input.DBusDevice"),
            (3, b's', "InputEvent"),
            (8, b'g', "sd"),
        ];
        message(true, SIGNAL, (5, 0), &[&texts, more].concat(), &body)
    }

    fn press() -> Vec<u8> {
        signal("companion_m1", 1.0, &[])
    }

    const TYPED: [(u16, u8); 4] = [(30, 1), (30, 0), (48, 1), (48, 0)];

    #[test]
    fn only_a_press_of_a_button_with_a_macro_types() {
        let rig = Rig::new(&["a", "b"], 10);
        rig.sends(&[
            signal("companion_m1", 0.0, &[]),
            signal("companion_m2", 1.0, &[]),
            signal("ui_accept", 1.0, &[]),
            signal("companion_m1", 1.0, &[RECEIVER]),
            message(true, SIGNAL, (5, 0), &[], &[]),
        ]);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(rig.typed(), []);
        rig.sends(&[press()]);
        rig.until(|rig| rig.typed() == TYPED);
        assert!(rig.player.works());
    }

    #[test]
    fn presses_during_a_macro_do_not_count() {
        let rig = Rig::new(&["a", "b"], 10);
        rig.sends(&[press(), press(), press()]);
        rig.until(|rig| rig.typed().len() == 4);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(rig.typed(), TYPED);
        rig.sends(&[press()]);
        rig.until(|rig| rig.typed().len() == 8);
    }

    #[test]
    fn the_same_macros_go_on_and_others_or_another_game_end_the_one_typed() {
        let mut rig = Rig::new(&["a", "b"], 1000);
        // no second connection, which nobody would answer
        rig.player.set("", &one(&["a", "b"], 1000)).unwrap();
        for (game, keys) in [("10", ["a", "b"]), ("10", ["a", "c"])] {
            let before = rig.typed().len();
            rig.sends(&[press()]);
            rig.until(|rig| rig.typed().len() > before);
            let start = Instant::now();
            rig.set(game, &keys, 1000);
            assert!(start.elapsed() < Duration::from_millis(900));
            assert_eq!(rig.typed()[before..], TYPED[..2]);
        }
        let start = Instant::now();
        drop(rig.player);
        assert!(
            start.elapsed() < Duration::from_millis(900),
            "nothing waits"
        );
        let sent = rig.bus.unwrap().write_all(&press());
        assert!(sent.is_err(), "nobody listens any more");
    }

    #[test]
    fn a_lost_bus_or_keyboard_is_seen_and_everything_made_again() {
        let mut rig = Rig::new(&["a", "b"], 10);
        rig.bus = None;
        rig.until(|rig| !rig.player.works());
        let logged = rig.env.diag.find("macros_stopped").unwrap();
        assert_eq!(logged["context"]["stage"], "bus");
        assert!(!logged.to_string().contains("\"a\""), "never the keys");
        // the keyboard too, and an ordinary file is none
        rig.scratch.write("dev/uinput", "");
        let failed = rig.player.set("", &one(&["a", "b"], 10)).unwrap_err();
        assert!(
            failed
                .message()
                .ends_with("The keyboard for macros is unavailable.")
        );
        assert!(!rig.player.works());

        let read_only = std::fs::File::open(rig.env.root.path("keys"));
        rig.player.keyboard = Some(read_only.unwrap());
        rig.set("", &["a", "b"], 10);
        rig.sends(&[press()]);
        rig.until(|rig| !rig.player.works());
        let logged = rig.env.diag.records();
        let of = |stage: &str| {
            logged
                .iter()
                .any(|event| event["context"]["stage"] == stage)
        };
        assert!(of("bus") && of("keyboard"));
    }

    #[test]
    fn a_console_without_the_bus_says_so() {
        let mut rig = Rig::new(&["a", "b"], 10);
        std::fs::remove_file(rig.env.root.path("run/dbus/system_bus_socket")).unwrap();
        let failed = rig.player.set("10", &one(&["a", "b"], 10)).unwrap_err();
        assert!(
            failed
                .message()
                .ends_with("Macros cannot listen to InputPlumber.")
        );
        assert_eq!(failed.errno(), Some(2));
    }

    #[test]
    fn a_console_that_slept_types_no_further_key() {
        let rig = Rig::new(&["a", "b"], 1000);
        rig.sends(&[press()]);
        rig.until(|rig| rig.typed().len() == 2);
        rig.env.clock.sleep_until(Some(Duration::from_secs(60)));
        std::thread::sleep(Duration::from_millis(1300));
        assert_eq!(rig.typed(), TYPED[..2]);
        assert!(rig.player.works());
    }
}
