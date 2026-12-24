// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Macros: a button that types several keys. InputPlumber only says that the button was pressed (the event
//! `dbus: companion_<button>` of its profile); the keys come from a virtual keyboard of ours.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
#[cfg(any(target_os = "linux", test))]
use std::time::Duration;

use dk::Error;
use serde_json::{Value, json};

use super::profile::remap_err;

/// The keys a macro can have: the id, the name in the panel and the kernel's code. Nothing that turns the console off,
/// puts it to sleep or talks to the kernel (SysRq).
pub(crate) const KEYS: [(&str, &str, u16); 78] = [
    ("ctrl", "Ctrl", 29),
    ("shift", "Shift", 42),
    ("alt", "Alt", 56),
    ("super", "Super", 125),
    ("space", "Space", 57),
    ("enter", "Enter", 28),
    ("escape", "Escape", 1),
    ("tab", "Tab", 15),
    ("backspace", "Backspace", 14),
    ("insert", "Insert", 110),
    ("delete", "Delete", 111),
    ("home", "Home", 102),
    ("end", "End", 107),
    ("page_up", "Page Up", 104),
    ("page_down", "Page Down", 109),
    ("up", "Up arrow", 103),
    ("down", "Down arrow", 108),
    ("left", "Left arrow", 105),
    ("right", "Right arrow", 106),
    ("a", "A", 30),
    ("b", "B", 48),
    ("c", "C", 46),
    ("d", "D", 32),
    ("e", "E", 18),
    ("f", "F", 33),
    ("g", "G", 34),
    ("h", "H", 35),
    ("i", "I", 23),
    ("j", "J", 36),
    ("k", "K", 37),
    ("l", "L", 38),
    ("m", "M", 50),
    ("n", "N", 49),
    ("o", "O", 24),
    ("p", "P", 25),
    ("q", "Q", 16),
    ("r", "R", 19),
    ("s", "S", 31),
    ("t", "T", 20),
    ("u", "U", 22),
    ("v", "V", 47),
    ("w", "W", 17),
    ("x", "X", 45),
    ("y", "Y", 21),
    ("z", "Z", 44),
    ("1", "1", 2),
    ("2", "2", 3),
    ("3", "3", 4),
    ("4", "4", 5),
    ("5", "5", 6),
    ("6", "6", 7),
    ("7", "7", 8),
    ("8", "8", 9),
    ("9", "9", 10),
    ("0", "0", 11),
    ("f1", "F1", 59),
    ("f2", "F2", 60),
    ("f3", "F3", 61),
    ("f4", "F4", 62),
    ("f5", "F5", 63),
    ("f6", "F6", 64),
    ("f7", "F7", 65),
    ("f8", "F8", 66),
    ("f9", "F9", 67),
    ("f10", "F10", 68),
    ("f11", "F11", 87),
    ("f12", "F12", 88),
    ("minus", "Minus (-)", 12),
    ("equal", "Equals (=)", 13),
    ("left_bracket", "Left bracket ([)", 26),
    ("right_bracket", "Right bracket (])", 27),
    ("semicolon", "Semicolon (;)", 39),
    ("apostrophe", "Apostrophe (')", 40),
    ("backtick", "Backtick (`)", 41),
    ("comma", "Comma (,)", 51),
    ("period", "Period (.)", 52),
    ("slash", "Slash (/)", 53),
    ("backslash", "Backslash (\\)", 43),
];

/// How long a key stays down: a game that looks at the keyboard 30 times a second still sees it.
#[cfg(any(target_os = "linux", test))]
const HOLD: Duration = Duration::from_millis(50);

/// The keys for the panel.
pub(crate) fn keys_json() -> Value {
    KEYS.iter()
        .map(|(id, label, _)| json!({"id": id, "label": label}))
        .collect()
}

/// What a button types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Macro {
    /// Ids from [`KEYS`].
    keys: Vec<&'static str>,
    /// From the release of a key to the next press; not used when they are pressed together.
    gap_ms: u16,
    together: bool,
}

impl Default for Macro {
    fn default() -> Self {
        Self {
            keys: vec!["1", "2"],
            gap_ms: 50,
            together: false,
        }
    }
}

impl Macro {
    /// From the panel or the file; the error is for the user.
    pub(crate) fn read(value: &Value) -> Result<Self, Error> {
        let keys = value["keys"].as_array().into_iter().flatten();
        let keys = keys.map(|key| {
            let key = key.as_str()?;
            KEYS.iter().find(|(id, ..)| *id == key).map(|(id, ..)| *id)
        });
        let keys = keys.collect::<Option<Vec<_>>>();
        let keys = keys.filter(|keys| (2..=5).contains(&keys.len()));
        let keys = keys.ok_or_else(|| remap_err("A macro needs 2 to 5 keys from the list."))?;
        let gap = value["gap_ms"].as_u64().and_then(|ms| ms.try_into().ok());
        let gap_ms = gap.filter(|ms| (10..=1000).contains(ms));
        let gap_ms =
            gap_ms.ok_or_else(|| remap_err("The gap between keys must be 10 to 1000 ms."))?;
        let together = value["together"].as_bool();
        let together = together.ok_or_else(|| remap_err("The macro is invalid."))?;
        let all = |wanted: [&str; 2]| wanted.iter().all(|key| keys.contains(key));
        let function = |code| (59..=68).contains(&code) || matches!(code, 87 | 88);
        let system = |(id, _, code): &(&str, _, u16)| {
            keys.contains(id) && (*id == "delete" || function(*code))
        };
        if together && all(["ctrl", "alt"]) && KEYS.iter().any(system) {
            return Err(remap_err(
                "Ctrl+Alt with Delete or a function key is reserved for the system.",
            ));
        }
        Ok(Self {
            keys,
            gap_ms,
            together,
        })
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({"keys": self.keys, "gap_ms": self.gap_ms, "together": self.together})
    }
}

/// The macros in effect, by button.
pub(crate) type Macros = BTreeMap<&'static str, Macro>;

/// Types the macros. Dropped, it stops at once and releases its keys.
pub(crate) trait MacroPlayer: Send {
    /// Play these from now on. The same ones change nothing while it works; others, or another game, end a macro that
    /// is being typed.
    fn set(&mut self, game: &str, macros: &Macros) -> Result<(), Error>;
    /// False: it ended by itself, or could not be set.
    fn works(&self) -> bool;
}

/// Type the keys once. `rest` waits, and says whether to go on. Whatever happens, each pressed key is released.
#[cfg(any(target_os = "linux", test))]
fn play(
    out: &mut dyn std::io::Write,
    keys: &Macro,
    rest: &mut dyn FnMut(Duration) -> bool,
) -> std::io::Result<()> {
    let code = |key: &&str| {
        KEYS.iter()
            .find(|(id, ..)| id == key)
            .map(|(.., code)| *code)
    };
    let codes = Vec::from_iter(keys.keys.iter().filter_map(code));
    let step = if keys.together { codes.len() } else { 1 };
    for (i, step) in codes.chunks(step).enumerate() {
        if i > 0 && !rest(Duration::from_millis(keys.gap_ms.into())) {
            break;
        }
        let mut press = step.iter();
        let mut done = press.try_for_each(|code| out.write_all(&legion_sys::key_event(*code, 1)));
        let go_on = done.is_ok() && rest(HOLD);
        for code in step.iter().rev() {
            done = done.and(out.write_all(&legion_sys::key_event(*code, 0)));
        }
        done?;
        if !go_on {
            break;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) use linux::Player;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::File;
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::thread::JoinHandle;

    use dk::Error;

    use super::{KEYS, MacroPlayer, Macros, play};
    use crate::core::dbus::{BUS, BUS_PATH, Bus, Message};
    use crate::core::{Env, ResumeWatch, Stop};
    use crate::diag::Key;

    const NAME: &str = "Legion Go 2 Companion Macros";
    const NO_KEYBOARD: &str = "The keyboard for macros is unavailable.";
    const NO_BUS: &str = "Macros cannot listen to InputPlumber.";
    const INTERFACE: &str = "org.shadowblip.Input.DBusDevice";
    const MEMBER: &str = "InputEvent";
    /// One wait for a signal: poll() takes no endless one here. Nothing happens in between.
    const IDLE_S: f64 = 3600.0;

    pub(crate) struct Player {
        pub(super) env: Env,
        /// Kept while any macro is in effect, so that games see no keyboard come and go.
        pub(super) keyboard: Option<File>,
        listener: Option<Listener>,
    }

    struct Listener {
        game: String,
        macros: Macros,
        stop: Stop,
        /// Ends its wait for a signal.
        socket: UnixStream,
        thread: JoinHandle<()>,
    }

    impl Player {
        pub(crate) fn new(env: &Env) -> Self {
            Self {
                env: env.clone(),
                keyboard: None,
                listener: None,
            }
        }

        fn stop(&mut self) {
            let Some(listener) = self.listener.take() else {
                return;
            };
            // ended by itself: the keyboard may be what failed
            if listener.thread.is_finished() {
                self.keyboard = None;
            }
            listener.stop.request();
            let _ = listener.socket.shutdown(Shutdown::Both);
            let _ = listener.thread.join();
        }

        fn keyboard(&mut self) -> Result<File, Error> {
            let failed = |e: std::io::Error| Error::os(e.raw_os_error().or(Some(5)), NO_KEYBOARD);
            if self.keyboard.is_none() {
                let path = self.env.root.path("dev/uinput");
                let keys = KEYS.map(|(.., code)| code);
                let made = legion_sys::uinput_keyboard(&path, NAME, &keys);
                self.keyboard = Some(made.map_err(failed)?);
            }
            let keyboard = self.keyboard.as_ref().expect("made above");
            keyboard.try_clone().map_err(failed)
        }
    }

    impl MacroPlayer for Player {
        fn set(&mut self, game: &str, macros: &Macros) -> Result<(), Error> {
            let same = |l: &Listener| l.game == game && l.macros == *macros;
            if self.works() && self.listener.as_ref().is_some_and(same) {
                return Ok(());
            }
            self.stop();
            let keyboard = self.keyboard()?;
            let socket = self.env.root.path("run/dbus/system_bus_socket");
            let mut bus = Bus::open(&socket, NO_BUS)?;
            // by its well-known name: it still counts after InputPlumber restarts
            let rule = format!(
                "type='signal',sender='{}',interface='{INTERFACE}',member='{MEMBER}'",
                crate::inputplumber::SERVICE
            );
            bus.call(BUS, BUS_PATH, BUS, "AddMatch", &[&rule])?;
            let socket = bus.closer()?;
            let stop = Stop::default();
            let (env, given, stopped) = (self.env.clone(), macros.clone(), stop.clone());
            let thread = std::thread::Builder::new()
                .name("companion-macros".into())
                .spawn(move || {
                    let ended = listen(&env, bus, keyboard, &given, &stopped);
                    if let Err((stage, error)) = ended
                        && !stopped.requested()
                    {
                        let event = env.diag.event("remap", "macros_stopped").warning();
                        event.error(&error).with(Key::Stage, stage).log();
                    }
                })?;
            self.listener = Some(Listener {
                game: game.to_owned(),
                macros: macros.clone(),
                stop,
                socket,
                thread,
            });
            Ok(())
        }

        fn works(&self) -> bool {
            let listener = self.listener.as_ref();
            listener.is_some_and(|listener| !listener.thread.is_finished())
        }
    }

    impl Drop for Player {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// Until it is stopped, or the bus or the keyboard fails.
    fn listen(
        env: &Env,
        mut bus: Bus,
        mut keyboard: File,
        macros: &Macros,
        stop: &Stop,
    ) -> Result<(), (&'static str, Error)> {
        let mut next = |seconds| bus.next(seconds).map_err(|error| ("bus", error));
        loop {
            let message = next(IDLE_S)?;
            if stop.requested() {
                return Ok(());
            }
            let Some(keys) = message.and_then(|m| macros.get(&*pressed(&m)?)) else {
                continue;
            };
            let mut resume = ResumeWatch::new(&env.clock);
            // a macro does not go on after the console slept
            play(&mut keyboard, keys, &mut |time| {
                !stop.sleep(time) && !resume.resumed()
            })
            .map_err(|error| ("keyboard", error.into()))?;
            // presses that came meanwhile do not count
            while next(0.0)?.is_some() {}
        }
    }

    /// The button of ours that InputPlumber says is pressed. A release may come before its press, so it says nothing.
    fn pressed(message: &Message) -> Option<String> {
        // one sent to us alone does not come through the rule, and anybody on the bus could have sent it
        if message.directed || !message.is_signal(INTERFACE, MEMBER) {
            return None;
        }
        let mut body = message.reader("sd")?;
        let (name, value) = (body.string()?, body.f64()?);
        (value > 0.5).then_some(())?;
        name.strip_prefix("companion_").map(str::to_owned)
    }
}
