// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod random;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::{Error, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::*;
use crate::core::testing::{Scratch, env, run};
use crate::core::{Env, Fut, Module, Name, Op};

/// A module this console does not have. It notes when it is told of a controller event.
#[derive(Default)]
struct Absent(RefCell<Vec<Instant>>);

impl Module for Absent {
    fn controller_event(&self) {
        self.0.borrow_mut().push(Instant::now());
    }
    fn applicable<'a>(&'a self, _env: &'a Env, _device: &'a Device) -> Fut<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn start(&self, _op: Op) -> Fut<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn call(&self, _op: Op, _rpc: &'static str, _args: Vec<Value>) -> Fut<'_, Value> {
        Box::pin(async { Ok(Value::Null) })
    }
    fn unload(&self, _op: Op) -> Fut<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn uninstall(&self, _op: Op) -> Fut<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn withdraw(&self, _op: Op) -> Fut<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// The plugin with this module only.
pub(crate) fn core_of(env: &Env, name: Name, module: Rc<dyn Module>) -> Rc<Core> {
    let modules = Name::ALL.map(|other| match other == name {
        true => module.clone(),
        false => Rc::new(Absent::default()),
    });
    Core::new(env.clone(), modules.into())
}

#[derive(Default)]
struct FakeOps {
    lost: AtomicBool,
    busy: AtomicBool,
    /// Whether a restart brings the controller back.
    cures: AtomicBool,
    checks: Mutex<Vec<Instant>>,
    restarts: Mutex<Vec<Instant>>,
}

impl RecoveryOps for FakeOps {
    fn lost_controller(&self, _root: &Root) -> Option<Option<String>> {
        self.checks.lock().unwrap().push(Instant::now());
        let lost = self.lost.load(Ordering::SeqCst);
        lost.then(|| Some("enabled".into()))
    }

    fn updating_or_fwupd_busy(&self, _root: &Root) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn restart_service(&self) -> Result<i32, Error> {
        self.restarts.lock().unwrap().push(Instant::now());
        if self.cures.load(Ordering::SeqCst) {
            self.lost.store(false, Ordering::SeqCst);
        }
        Ok(0)
    }
}

/// The running watch over a modelled InputPlumber.
struct Watched {
    began: Instant,
    core: Rc<Core>,
    ops: Arc<FakeOps>,
    modules: Rc<Absent>,
    wake: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
    _scratch: Scratch,
}

impl Watched {
    fn over(core: Rc<Core>, modules: Rc<Absent>, scratch: Scratch, lost: bool) -> Self {
        let ops = Arc::new(FakeOps::default());
        ops.lost.store(lost, Ordering::SeqCst);
        let wake = Arc::new(Notify::new());
        let (c, o, w) = (core.clone(), ops.clone(), wake.clone());
        Self {
            began: Instant::now(),
            task: tokio::task::spawn_local(async move { recover(&c, o, &w).await }),
            core,
            ops,
            modules,
            wake,
            _scratch: scratch,
        }
    }

    fn new(lost: bool) -> Self {
        let scratch = Scratch::go2();
        let env = env(&scratch);
        let modules = Rc::new(Absent::default());
        let core = core_of(&env, Name::Rgb, modules.clone());
        Self::over(core, modules, scratch, lost)
    }

    /// Until this second since the begin.
    async fn until(&self, second: u64) {
        // half a second on: what is due then has happened
        let at = Duration::from_secs(second) + Duration::from_millis(500);
        tokio::time::sleep_until(self.began + at).await;
    }

    fn seconds(&self, at: &[Instant]) -> Vec<u64> {
        let since = |at: &Instant| (*at - self.began).as_millis().div_ceil(1000) as u64;
        at.iter().map(since).collect()
    }

    fn checks(&self) -> Vec<u64> {
        self.seconds(&self.ops.checks.lock().unwrap())
    }

    fn restarts(&self) -> Vec<u64> {
        self.seconds(&self.ops.restarts.lock().unwrap())
    }

    fn events(&self) -> Vec<u64> {
        self.seconds(&self.modules.0.borrow())
    }

    fn logged(&self, event: &str) -> bool {
        self.core.env.diag.find(event).is_some()
    }
}

mod the_watch {
    use super::*;

    #[test]
    fn restarts_inputplumber_once_for_a_loss_that_holds() {
        run(async {
            let before = restart_count();
            let w = Watched::new(true);
            w.ops.cures.store(true, Ordering::SeqCst);
            w.until(3600).await;
            assert_eq!(w.checks(), [12, 17, 29]);
            assert_eq!(w.restarts(), [17]);
            assert!(restart_count() > before, "the device report counts it");
            assert!(w.logged("controller_recovered_after_restart"));
        });
    }

    #[test]
    fn leaves_a_loss_alone_that_inputplumber_repairs_itself() {
        run(async {
            let w = Watched::new(true);
            w.until(14).await;
            w.ops.lost.store(false, Ordering::SeqCst);
            w.until(3600).await;
            assert_eq!(w.checks(), [12, 17]);
            assert!(w.restarts().is_empty());
        });
    }

    #[test]
    fn tells_the_modules_of_the_start_and_of_each_settled_event_once() {
        run(async {
            let w = Watched::new(false);
            w.until(100).await;
            w.wake.notify_one();
            w.until(105).await;
            w.wake.notify_one();
            w.until(3600).await;
            assert_eq!(w.events(), [12, 118]);
            assert_eq!(w.checks(), w.events());
        });
    }

    #[test]
    fn waits_for_fwupd_and_gives_up_after_30_minutes_until_the_next_event() {
        run(async {
            let w = Watched::new(true);
            w.ops.busy.store(true, Ordering::SeqCst);
            w.until(3 * 3600).await;
            assert!(w.restarts().is_empty());
            assert_eq!(w.checks().len(), 2 * 31);
            assert_eq!(w.checks()[..6], [12, 17, 77, 82, 142, 147]); // a minute apart
            assert_eq!(w.events(), [12]);
            assert!(w.logged("recovery_held_too_long"));
            w.ops.busy.store(false, Ordering::SeqCst);
            w.wake.notify_one();
            w.until(3 * 3600 + 20).await;
            assert_eq!(w.restarts().len(), 1);
        });
    }

    #[test]
    fn restarts_as_soon_as_a_hold_ends() {
        run(async {
            let w = Watched::new(true);
            w.until(14).await;
            w.core.env.shared.pause(); // between the two looks
            w.until(130).await;
            assert!(w.restarts().is_empty());
            w.core.env.shared.resume();
            w.until(200).await;
            assert_eq!(w.restarts(), [142]);
        });
    }

    #[test]
    fn touches_nothing_while_another_plugin_holds_companion_closed() {
        run(async {
            for broken in [false, true] {
                let scratch = Scratch::go2();
                match broken {
                    false => scratch.write("plugins/LeGoTDP/plugin.json", "{}"),
                    // the plugins cannot be listed
                    true => {
                        let _ = std::fs::remove_dir_all(scratch.0.join("plugins"));
                        scratch.write("plugins", "");
                    }
                }
                let env = env(&scratch);
                let modules = Rc::new(Absent::default());
                let core = core_of(&env, Name::Rgb, modules.clone());
                core.start().await;
                assert!(core.shut(), "{broken}");
                let w = Watched::over(core, modules, scratch, true);
                w.until(3600).await;
                assert!(w.checks().is_empty());
                assert!(w.restarts().is_empty());
            }
        });
    }

    /// Paused as during a firmware update, so that nothing of this machine is asked or restarted.
    #[cfg(target_os = "linux")]
    #[test]
    fn runs_on_the_console_until_the_plugin_stops() {
        run(async {
            let scratch = Scratch::go2();
            let env = Env {
                root: Root::system(),
                ..env(&scratch)
            };
            env.shared.pause();
            let modules = Rc::new(Absent::default());
            let core = core_of(&env, Name::Rgb, modules.clone());
            let task = tokio::task::spawn_local(watch(core.clone()));
            let told = async {
                while modules.0.borrow().is_empty() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            };
            let told = tokio::time::timeout(Duration::from_secs(3600), told).await;
            assert!(told.is_ok(), "the modules never heard of the start");
            assert!(!task.is_finished());
            core.closing().request();
            task.await.unwrap();
        });
    }

    #[test]
    fn ends_at_once_when_the_plugin_stops() {
        run(async {
            for second in [5, 14, 100] {
                let w = Watched::new(true);
                w.ops.busy.store(second == 100, Ordering::SeqCst);
                w.until(second).await;
                w.core.unload().await;
                tokio::task::yield_now().await;
                assert!(w.task.is_finished(), "{second}");
                tokio::time::sleep(Duration::from_secs(600)).await;
                assert!(w.restarts().is_empty());
            }
        });
    }

    #[test]
    fn does_not_repeat_a_restart_that_did_not_help() {
        run(async {
            let w = Watched::new(true);
            w.until(1000).await;
            w.wake.notify_one();
            w.until(3600).await;
            assert_eq!(w.restarts(), [17]);
            assert!(w.logged("restart_did_not_recover_controller"));
        });
    }

    #[test]
    fn spaces_restarts_by_ten_minutes_and_stops_after_three() {
        run(async {
            let w = Watched::new(true);
            w.ops.cures.store(true, Ordering::SeqCst);
            for (second, restarts) in [
                (60, &[17, 622][..]), // asked for at 78, done when the ten minutes are over
                (2000, &[17, 622, 2018]),
                (4000, &[17, 622, 2018]),
            ] {
                w.until(second).await;
                w.ops.lost.store(true, Ordering::SeqCst);
                let told = w.events().len();
                w.wake.notify_one();
                w.until(second + 900).await;
                assert_eq!(w.restarts(), restarts);
                assert_eq!(w.events().len(), told + 1, "a later try is no event");
            }
            assert!(w.logged("restart_limited"));
        });
    }

    #[test]
    fn restarts_again_when_the_ten_minutes_are_just_over() {
        run(async {
            let w = Watched::new(true);
            w.ops.cures.store(true, Ordering::SeqCst);
            w.until(60).await;
            w.ops.lost.store(true, Ordering::SeqCst);
            let first = w.ops.restarts.lock().unwrap()[0];
            // the event settles and the loss is confirmed right then
            tokio::time::sleep_until(first + RESTART_SPACING - SETTLE - CONFIRM).await;
            w.wake.notify_one();
            w.until(900).await;
            assert_eq!(w.restarts(), [17, 617]);
        });
    }

    #[test]
    fn looks_again_twelve_seconds_after_a_wake() {
        run(async {
            let w = Watched::new(false);
            let clock = w.core.env.clock.clone();
            let slept = |hours: u64| clock.sleep_until(Some(Duration::from_secs(hours * 3600)));
            // during the start: the modules still hear of it
            w.until(5).await;
            slept(1);
            w.until(40).await;
            assert_eq!(w.events(), [24]);
            // alone: noticed within 30 s, no controller event
            slept(2);
            w.until(90).await;
            assert_eq!(w.checks().len(), 2);
            assert_eq!(w.events(), [24]);
            // together with an event: one wait, one event
            w.until(100).await;
            slept(3);
            w.wake.notify_one();
            w.until(200).await;
            assert_eq!(w.events(), [24, 113]);
            assert_eq!(w.checks().len(), 3);
        });
    }

    #[test]
    fn starts_over_after_a_wake_during_a_hold() {
        run(async {
            let w = Watched::new(true);
            w.ops.busy.store(true, Ordering::SeqCst);
            w.until(1700).await;
            let clock = &w.core.env.clock;
            clock.sleep_until(Some(Duration::from_secs(3600)));
            let checks = w.checks().len();
            w.until(7200).await;
            assert_eq!(w.checks().len(), checks + 2 * 31);
        });
    }
}

#[test]
fn only_a_pad_of_the_console_or_a_lost_event_is_a_controller_event() {
    let event = |path: &str, subsystem: &str| {
        let text = format!("add@{path}\0SUBSYSTEM={subsystem}\0");
        is_controller_event(&Uevent::parse(text.as_bytes()).unwrap())
    };
    assert!(event("/devices/usb3/3-1:1.2/0003:17EF:61EB.0005", "hid"));
    assert!(event("/devices/usb3/3-1:1.2/0003:17EF:61EE.001F", "hid"));
    assert!(!event("/devices/usb3/3-1:1.2/0003:17EF:61EB.0005", "usb"));
    assert!(!event("/devices/usb3/3-1:1.2/0003:17EF:6182.0005", "hid"));
    assert!(!event(
        "/devices/0003:17EF:61EB.0005/hidraw/hidraw0",
        "hidraw"
    ));
    assert!(is_controller_event(&Uevent::lost()));
}

#[test]
fn pure_parsers_match_expected_contract() {
    assert!(is_composite_device_path(
        "/org/shadowblip/InputPlumber/CompositeDevice0"
    ));
    assert!(!is_composite_device_path(
        "/org/shadowblip/InputPlumber/CompositeDevice"
    ));
    assert!(is_dbus_owner(":1.42"));
    assert!(!is_dbus_owner("org.shadowblip.InputPlumber"));
    assert!(is_controller_hid("0003:17EF:61EB.0001"));
    assert!(!is_controller_hid("0003:17EF:6182.0001"));

    let active = "LoadState=loaded\nActiveState=active\nUnitFileState=enabled\n";
    let disabled = "LoadState=loaded\nActiveState=active\nUnitFileState=disabled\n";
    let tree_empty = "/org/shadowblip/InputPlumber\n/org/shadowblip/InputPlumber/Manager\n";
    let tree_has_dev = "/org/shadowblip/InputPlumber/CompositeDevice0\n";
    assert_eq!(
        parse_lost_controller(true, true, active, Some(tree_empty)),
        Some(Some("enabled".into()))
    );
    assert_eq!(
        parse_lost_controller(true, true, active, Some(tree_has_dev)),
        None
    );
    assert_eq!(
        parse_lost_controller(true, true, disabled, Some(tree_empty)),
        None
    );
    assert_eq!(parse_lost_controller(true, true, active, None), None);

    // fwupd status 3 (DECOMPRESSING) is stale/idle; 5 (WRITE) is busy.
    assert!(!parse_fwupd_busy(Some("u 3"), None));
    assert!(parse_fwupd_busy(Some("u 5"), None));
    assert!(parse_fwupd_busy(Some("bad"), None));
    assert!(!parse_fwupd_busy(None, Some("b false")));
    assert!(parse_fwupd_busy(None, Some("b true")));
    assert!(parse_fwupd_busy(None, None));
}

#[test]
fn process_watch_detects_exit_and_pid_reuse() {
    let scratch = Scratch::new();
    let stat_line = "42 (inputplumber) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0\n";
    scratch.write("proc/42/stat", stat_line);
    assert_eq!(read_process(&scratch.root(), 42), Some(("S".into(), 12345)));

    let watch = ProcessWatch::default();
    watch.capture(
        &scratch.root(),
        |args| {
            if args.contains(&"GetNameOwner") {
                Ok(json!([":1.10"]))
            } else {
                Ok(json!([42]))
            }
        },
        None,
    );
    assert!(!watch.consume_exit(&scratch.root()));

    // Different start time (PID reused) triggers exit once.
    scratch.write(
        "proc/42/stat",
        "42 (other) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 99999 0 0\n",
    );
    assert!(watch.consume_exit(&scratch.root()));
    assert!(!watch.consume_exit(&scratch.root()));
}

#[test]
fn a_processes_state_is_read_from_a_whole_line_of_its_own() {
    let read = |line: &str| {
        let scratch = Scratch::new();
        scratch.write("proc/42/stat", line);
        read_process(&scratch.root(), 42)
    };
    // up to its start time, which is the twentieth field after the name
    let line = "42 (x) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345";
    let found = Some(("S".to_owned(), 12345));
    assert_eq!(read(line), found);
    assert_eq!(read(line.rsplit_once(' ').unwrap().0), None);
    assert_eq!(read(&format!("{line:<4096}")), found);
    assert_eq!(read(&format!("{line:<4097}")), None);
}

/// What the bus says of InputPlumber: its connection and that one's process.
fn bus(owner: &str, pid: u64) -> impl Fn(&[&str]) -> Result<Value, Error> {
    move |args| match args.contains(&"GetNameOwner") {
        true => Ok(json!([owner])),
        false => Ok(json!([pid])),
    }
}

/// InputPlumber's two processes, 42 and then 43.
fn processes() -> Scratch {
    let scratch = Scratch::new();
    for pid in [0, 42, 43] {
        let stat = format!("{pid} (x) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0\n");
        scratch.write(&format!("proc/{pid}/stat"), &stat);
    }
    scratch
}

fn exits(scratch: &Scratch, pid: u32) {
    std::fs::remove_dir_all(scratch.0.join(format!("proc/{pid}"))).unwrap();
}

#[test]
fn process_watch_follows_inputplumber_to_its_new_process() {
    let scratch = processes();
    let root = scratch.root();
    let watch = ProcessWatch::default();
    watch.capture(&root, bus(":1.10", 42), None);
    // it is known already: nothing is asked again
    let no_question = |_: &[&str]| -> Result<Value, Error> { panic!("asked again") };
    watch.capture(&root, no_question, None);
    watch.capture(&root, no_question, Some(":1.10"));
    watch.capture(&root, bus(":1.11", 43), Some(":1.11"));
    exits(&scratch, 42);
    assert!(!watch.consume_exit(&root), "the old one");
    exits(&scratch, 43);
    assert!(watch.consume_exit(&root));
}

#[test]
fn process_watch_forgets_a_cleared_process() {
    let scratch = processes();
    let watch = ProcessWatch::default();
    watch.capture(&scratch.root(), bus(":1.10", 42), None);
    watch.clear();
    exits(&scratch, 42);
    assert!(!watch.consume_exit(&scratch.root()));
}

/// The bus is asked without the lock: an answer that was overtaken does not count.
#[test]
fn process_watch_keeps_the_newest_of_two_captures() {
    let scratch = processes();
    let root = scratch.root();
    let watch = ProcessWatch::default();
    let overtaken = |args: &[&str]| {
        watch.capture(&root, bus(":1.11", 43), Some(":1.11"));
        bus(":1.10", 42)(args)
    };
    watch.capture(&root, overtaken, Some(":1.10"));
    exits(&scratch, 42);
    assert!(!watch.consume_exit(&root), "the older answer");
    exits(&scratch, 43);
    assert!(watch.consume_exit(&root));
}

/// It ends while the bus is still asked about it.
#[test]
fn process_watch_takes_no_answer_from_before_it_was_cleared() {
    let scratch = processes();
    let root = scratch.root();
    let watch = ProcessWatch::default();
    let cleared = |args: &[&str]| {
        watch.clear();
        bus(":1.10", 42)(args)
    };
    watch.capture(&root, cleared, Some(":1.10"));
    exits(&scratch, 42);
    assert!(!watch.consume_exit(&root));
}

#[test]
fn process_watch_takes_no_older_answer_after_an_exit() {
    let scratch = processes();
    let root = scratch.root();
    let watch = ProcessWatch::default();
    let overtaken = |args: &[&str]| {
        watch.capture(&root, bus(":1.11", 43), Some(":1.11"));
        exits(&scratch, 43);
        assert!(watch.consume_exit(&root));
        bus(":1.10", 42)(args)
    };
    watch.capture(&root, overtaken, Some(":1.10"));
    exits(&scratch, 42);
    assert!(!watch.consume_exit(&root), "the older answer");
}

#[test]
fn process_watch_takes_only_the_number_of_a_process() {
    for pid in [0, (1 << 32) + 42] {
        let scratch = processes();
        let watch = ProcessWatch::default();
        watch.capture(&scratch.root(), bus(":1.10", pid), None);
        exits(&scratch, 0);
        exits(&scratch, 42);
        assert!(!watch.consume_exit(&scratch.root()), "{pid}");
    }
}

/// With what busctl answers without a bus.
#[test]
fn busctl_gives_its_output_or_the_reason_of_its_failure() {
    let long = Duration::from_secs(20);
    let version = run_busctl(&["--version"], long);
    let refused = run_busctl(&["--no-such-option"], long).unwrap_err();
    assert_eq!(refused.name(), "InputPlumberError");
    if Path::new(BUSCTL).is_file() {
        assert!(version.unwrap().starts_with("systemd "));
        assert!(refused.message().contains("no-such-option"), "{refused:?}");
    } else {
        let text = "InputPlumber control interface is unavailable.";
        assert_eq!(version.unwrap_err().message(), text);
        assert_eq!(refused.message(), text);
    }
}

#[cfg(unix)]
#[test]
fn a_bus_that_does_not_answer_counts_as_a_running_update() {
    let mut test = crate::core::testing::alone("inputplumber::tests::without_a_bus");
    let done = test
        .env("DBUS_SYSTEM_BUS_ADDRESS", NO_BUS)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&done.stdout);
    assert!(done.status.success() && text.contains("1 passed"), "{text}");
}

#[cfg(unix)]
const NO_BUS: &str = "unix:path=/nowhere/bus";

#[cfg(unix)]
#[test]
#[ignore = "started by the test above"]
fn without_a_bus() {
    // never this machine's fwupd
    assert_eq!(std::env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap(), NO_BUS);
    assert!(fwupd_busy());
    let root = Scratch::new();
    assert!(RealOps.updating_or_fwupd_busy(&root.root()));
}

/// Nothing is asked then: the driver comes first.
#[test]
fn without_its_driver_a_controller_is_not_lost() {
    let root = Scratch::go2();
    assert_eq!(RealOps.lost_controller(&root.root()), None);
}

#[cfg(unix)]
#[test]
fn a_killed_program_is_no_success_and_a_hanging_one_is_ended() {
    let shell = |script: &str, limit| run_cmd("/bin/sh", &["-c", script], limit);
    let killed = shell("kill -9 $$", Duration::from_secs(20)).unwrap();
    assert_eq!(killed.code, -1);
    let late = shell("exec sleep 30", Duration::from_millis(50));
    assert_eq!(late.err().unwrap().name(), "TimeoutError");
}

#[test]
fn a_programs_output_is_read_to_its_end_and_kept_up_to_four_mebibytes() {
    use std::io::Read;
    // one byte first: no read ends exactly at the limit
    let most = 4 << 20;
    let output = std::io::repeat(b'a').take(1);
    let output = output.chain(std::io::repeat(b'b').take(most + 100_000));
    let kept = drain_pipe(Some(output)).join().unwrap();
    assert_eq!(kept.len() as u64, most);
}

#[test]
fn run_cmd_drains_large_stdout_without_pipe_deadlock() {
    #[cfg(unix)]
    let out = run_cmd(
        "/bin/sh",
        &["-c", "awk 'BEGIN{for(i=0;i<160000;i++) printf \"A\"}'"],
        Duration::from_secs(5),
    )
    .unwrap();
    #[cfg(windows)]
    let out = run_cmd(
        "powershell",
        &["-NoProfile", "-Command", "[Console]::Write('A' * 160000)"],
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout.len(), 160_000);
}
