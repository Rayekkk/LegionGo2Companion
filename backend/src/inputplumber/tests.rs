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
struct Absent {
    events: RefCell<Vec<Instant>>,
    /// When it was told to look at the virtual pad.
    pads: RefCell<Vec<Instant>>,
}

impl Module for Absent {
    fn controller_event(&self) {
        self.events.borrow_mut().push(Instant::now());
    }
    fn virtual_pad(&self) {
        self.pads.borrow_mut().push(Instant::now());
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
    /// Whether systemd refuses the restart.
    fails: AtomicBool,
    checks: Mutex<Vec<Instant>>,
    restarts: Mutex<Vec<Instant>>,
    udevadm: Mutex<Vec<(Instant, String)>>,
    /// Whether udev answers each call with an error.
    refuses: AtomicBool,
    /// The node that udev gives its usual rights back.
    shows: Mutex<Option<std::path::PathBuf>>,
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
        if self.fails.load(Ordering::SeqCst) {
            return Ok(1);
        }
        if self.cures.load(Ordering::SeqCst) {
            self.lost.store(false, Ordering::SeqCst);
        }
        Ok(0)
    }

    fn udevadm(&self, args: &[&str]) -> Result<(), Error> {
        let call = (Instant::now(), args.join(" "));
        self.udevadm.lock().unwrap().push(call);
        #[cfg(unix)]
        if let ("trigger", Some(node)) = (args[0], &*self.shows.lock().unwrap()) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(node, std::fs::Permissions::from_mode(0o660)).unwrap();
        }
        match self.refuses.load(Ordering::SeqCst) {
            true => Err(ip_err("refused")),
            false => Ok(()),
        }
    }
}

/// The running watch over a modelled InputPlumber.
struct Watched {
    began: Instant,
    core: Rc<Core>,
    ops: Arc<FakeOps>,
    modules: Rc<Absent>,
    wake: Arc<Notify>,
    pads: Arc<Notify>,
    gone: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
    scratch: Scratch,
}

impl Watched {
    fn over(core: Rc<Core>, modules: Rc<Absent>, scratch: Scratch, lost: bool) -> Self {
        let ops = Arc::new(FakeOps::default());
        ops.lost.store(lost, Ordering::SeqCst);
        let wake = Arc::new(Notify::new());
        let pads = Arc::new(Notify::new());
        let gone = Arc::new(Notify::new());
        let (c, o, w, p) = (core.clone(), ops.clone(), wake.clone(), pads.clone());
        let g = gone.clone();
        Self {
            began: Instant::now(),
            task: tokio::task::spawn_local(async move { recover(&c, o, &w, &p, &g).await }),
            core,
            ops,
            modules,
            wake,
            pads,
            gone,
            scratch,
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
        self.seconds(&self.modules.events.borrow())
    }

    fn looks(&self) -> Vec<u64> {
        self.seconds(&self.modules.pads.borrow())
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
                while modules.events.borrow().is_empty() {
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

    /// A command that failed says nothing about whether a restart helps.
    #[test]
    fn tries_again_after_ten_minutes_when_the_restart_itself_failed() {
        run(async {
            let w = Watched::new(true);
            w.ops.fails.store(true, Ordering::SeqCst);
            w.ops.cures.store(true, Ordering::SeqCst);
            w.until(300).await;
            assert_eq!(w.restarts(), [17]);
            assert_eq!(w.checks(), [12, 17], "nothing is asked meanwhile");
            assert!(!w.logged("restart_did_not_recover_controller"));
            w.ops.fails.store(false, Ordering::SeqCst);
            w.until(3600).await;
            assert_eq!(w.restarts(), [17, 622]);
            assert!(w.logged("controller_recovered_after_restart"));

            let w = Watched::new(true);
            w.ops.fails.store(true, Ordering::SeqCst);
            w.until(3 * 3600).await;
            assert_eq!(w.restarts(), [17, 622, 1227], "three in all");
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

    /// InputPlumber's own pad may have died; the modules look first, so that they know it before a restart.
    #[test]
    fn looks_at_the_controller_twelve_seconds_after_a_virtual_pad_went() {
        run(async {
            let w = Watched::new(false);
            w.until(100).await;
            w.ops.lost.store(true, Ordering::SeqCst);
            w.ops.cures.store(true, Ordering::SeqCst);
            w.gone.notify_one();
            w.until(105).await;
            w.gone.notify_one(); // it waits already
            w.until(118).await;
            assert_eq!(w.looks(), [12, 113]);
            assert_eq!(w.restarts(), [118]);
            w.until(3600).await;
            assert_eq!(w.checks(), [12, 113, 118, 130]);
            assert_eq!(w.events(), [12], "it says nothing of a physical one");
        });
    }

    #[test]
    fn a_virtual_pad_that_went_puts_off_no_event() {
        run(async {
            let w = Watched::new(false);
            w.until(5).await;
            w.gone.notify_one();
            w.until(100).await;
            assert_eq!((w.events(), w.checks()), (vec![12], vec![12]));
        });
    }

    #[test]
    fn tells_the_modules_of_a_new_virtual_pad_a_second_after_it() {
        run(async {
            let w = Watched::new(false);
            w.until(20).await;
            w.pads.notify_one();
            w.until(100).await;
            assert_eq!(w.looks(), [12, 22]);
            assert_eq!((w.events(), w.checks()), (vec![12], vec![12]));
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

/// Paths with a colon and the rights of a node: not on Windows.
#[cfg(unix)]
mod a_hidden_virtual_pad {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const PAD: &str = "0003:28DE:12FB.001E";
    const EARLY: &str = "run/udev/rules.d/50-inputplumber-hide-hidraw4-early.rules";
    const LATE: &str = "run/udev/rules.d/96-inputplumber-hide-hidraw4-late.rules";
    const REPAIR: [&str; 2] = [
        "control --reload",
        "trigger --settle --action=add /dev/hidraw4",
    ];

    fn node(scratch: &Scratch, parent: &str, name: &str, mode: u32) {
        scratch.write(&format!("sys/devices/{parent}/hidraw/{name}/dev"), "");
        let _ = std::fs::remove_file(scratch.0.join("dev").join(name));
        scratch.write(&format!("dev/{name}"), "");
        let rights = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(scratch.0.join("dev").join(name), rights).unwrap();
    }

    fn uhid(device: &str) -> String {
        format!("virtual/misc/uhid/{device}")
    }

    /// As it was found on a Legion Go 2 with InputPlumber 0.78.0.
    fn hide(scratch: &Scratch) {
        node(scratch, &uhid(PAD), "hidraw4", 0);
        scratch.write(EARLY, "");
        scratch.write(LATE, "");
    }

    impl Watched {
        /// Past the check of the start, then with a pad that a repair shows again.
        async fn hidden() -> Self {
            let w = Self::new(false);
            w.until(20).await;
            hide(&w.scratch);
            *w.ops.shows.lock().unwrap() = Some(w.scratch.0.join("dev/hidraw4"));
            w
        }

        fn udevadm(&self) -> Vec<String> {
            let calls = self.ops.udevadm.lock().unwrap();
            calls.iter().map(|(_, call)| call.clone()).collect()
        }

        fn repaired(&self) -> Vec<u64> {
            let calls = self.ops.udevadm.lock().unwrap();
            let triggers = calls.iter().filter(|(_, call)| call.starts_with("trigger"));
            self.seconds(&triggers.map(|(at, _)| *at).collect::<Vec<_>>())
        }

        fn result(&self) -> Option<Value> {
            self.core.env.diag.find("hidden_virtual_pad_repair")
        }
    }

    #[test]
    fn is_shown_a_second_after_its_event_and_the_modules_hear_nothing() {
        run(async {
            let w = Watched::hidden().await;
            let others = [
                "run/udev/rules.d/50-inputplumber-hide-hidraw40-early.rules",
                "run/udev/rules.d/96-inputplumber-hide-hidraw3-late.rules",
            ];
            for rule in others {
                w.scratch.write(rule, "");
            }
            w.pads.notify_one();
            tokio::time::sleep(Duration::from_millis(900)).await;
            assert!(w.udevadm().is_empty(), "udev is not done yet");
            w.until(3600).await;
            assert_eq!(w.udevadm(), REPAIR);
            assert_eq!(w.repaired(), [22]);
            for rule in [EARLY, LATE] {
                assert!(!w.scratch.0.join(rule).exists());
            }
            for rule in others {
                assert!(w.scratch.0.join(rule).exists());
            }
            assert_eq!((w.events(), w.checks()), (vec![12], vec![12]));
            let result = w.result().unwrap();
            assert_eq!(result["level"], "warning");
            assert_eq!(result["context"]["restored"], true);
        });
    }

    #[test]
    fn of_a_dualsense_edge_is_shown_too() {
        run(async {
            let w = Watched::new(false);
            w.until(20).await;
            node(&w.scratch, &uhid("0003:054C:0DF2.0020"), "hidraw4", 0);
            w.scratch.write(LATE, "");
            w.pads.notify_one();
            w.until(30).await;
            assert_eq!(w.udevadm(), REPAIR);
        });
    }

    #[test]
    fn is_shown_at_the_start_after_a_controller_event_and_after_a_wake() {
        run(async {
            let w = Watched::new(false);
            hide(&w.scratch);
            w.until(20).await;
            assert_eq!(w.repaired(), [12]);

            let w = Watched::hidden().await;
            w.wake.notify_one();
            w.until(100).await;
            assert_eq!(w.repaired(), [33]);

            let w = Watched::hidden().await;
            w.core
                .env
                .clock
                .sleep_until(Some(Duration::from_secs(3600)));
            w.until(100).await;
            assert_eq!(w.repaired().len(), 1);
            assert_eq!(w.events(), [12]);
        });
    }

    /// Its event leaves the time of the other check as it was.
    #[test]
    fn does_not_put_off_a_controller_event() {
        run(async {
            let w = Watched::new(false);
            for second in [5, 11] {
                w.until(second).await;
                w.pads.notify_one();
            }
            w.until(11).await;
            hide(&w.scratch);
            w.until(3600).await;
            assert_eq!((w.events(), w.checks()), (vec![12], vec![12]));
            assert_eq!(w.repaired(), [12]);
        });
    }

    #[test]
    fn is_repaired_once_and_a_new_one_again() {
        run(async {
            let w = Watched::hidden().await;
            *w.ops.shows.lock().unwrap() = None; // the repair does not help
            w.pads.notify_one();
            w.until(30).await;
            assert_eq!(w.result().unwrap()["context"]["restored"], false);
            hide(&w.scratch);
            w.pads.notify_one();
            w.until(40).await;
            w.wake.notify_one();
            w.until(100).await;
            assert_eq!(w.udevadm(), REPAIR);
            node(&w.scratch, &uhid("0003:28DE:12FB.001F"), "hidraw5", 0);
            let rule = "run/udev/rules.d/96-inputplumber-hide-hidraw5-late.rules";
            w.scratch.write(rule, "");
            w.pads.notify_one();
            w.until(110).await;
            assert_eq!(w.repaired().len(), 2);
            assert_eq!(w.udevadm()[3], "trigger --settle --action=add /dev/hidraw5");
        });
    }

    #[test]
    fn is_shown_also_when_udev_does_not_confirm_a_step() {
        run(async {
            let w = Watched::hidden().await;
            w.ops.refuses.store(true, Ordering::SeqCst);
            w.pads.notify_one();
            w.until(30).await;
            assert_eq!(w.udevadm(), REPAIR);
            let result = w.result().unwrap();
            assert_eq!(result["context"]["restored"], true);
            assert_eq!(result["error"]["type"], "InputPlumberError");
        });
    }

    #[test]
    fn waits_while_companion_is_held() {
        run(async {
            let w = Watched::hidden().await;
            w.core.env.shared.pause();
            w.pads.notify_one();
            w.wake.notify_one();
            w.until(60).await;
            assert!(w.udevadm().is_empty() && w.scratch.0.join(EARLY).exists());
            w.core.env.shared.resume();
            w.until(200).await;
            assert_eq!(w.repaired(), [93]); // with the retry of the other check
        });
    }

    #[test]
    fn is_found_only_when_everything_fits() {
        let found = |change: &dyn Fn(&Scratch)| {
            let scratch = Scratch::new();
            change(&scratch);
            let pads = hidden_pads(&scratch.root());
            let rules = |pad: HiddenPad| (pad.device, pad.node, pad.rules.len());
            pads.into_iter().map(rules).collect::<Vec<_>>()
        };
        let pad = |rules| vec![(PAD.to_owned(), "/dev/hidraw4".to_owned(), rules)];
        let remove = |s: &Scratch, path: &str| std::fs::remove_file(s.0.join(path)).unwrap();
        let rules = |s: &Scratch| [EARLY, LATE].map(|rule| s.write(rule, ""));
        assert_eq!(found(&hide), pad(2));
        for rule in [EARLY, LATE] {
            let one = |s: &Scratch| {
                hide(s);
                remove(s, rule);
            };
            assert_eq!(found(&one), pad(1), "without {rule}");
        }
        let no_rules = |s: &Scratch| {
            node(s, &uhid(PAD), "hidraw4", 0);
            s.write(&EARLY.replace("hidraw4", "hidraw3"), "");
            s.write(&LATE.replace("hidraw4", "hidraw40"), "");
        };
        assert_eq!(found(&no_rules), []);
        for mode in [0o660, 0o600, 0o040, 0o001] {
            let open = |s: &Scratch| {
                node(s, &uhid(PAD), "hidraw4", mode);
                rules(s);
            };
            assert_eq!(found(&open), [], "{mode:o}");
        }
        for parent in [
            "virtual/misc/uhid/0005:28DE:12FB.001E", // Bluetooth
            "virtual/misc/uhid/0005:054C:0DF2.001E",
            "pci0000:00/usb3/3-1:1.2/0003:054C:0DF2.001E",
            "virtual/misc/uhid/0003:17EF:61EB.001E",
            "pci0000:00/usb3/3-1:1.2/0003:17EF:61EB.001E",
            "pci0000:00/usb3/3-1:1.2/0003:28DE:12FB.001E",
        ] {
            let other = |s: &Scratch| {
                node(s, parent, "hidraw4", 0);
                rules(s);
            };
            assert_eq!(found(&other), [], "{parent}");
        }
        for name in ["hidraw", "hidraw4x", "4"] {
            let other = |s: &Scratch| {
                node(s, &uhid(PAD), name, 0);
                s.write(&EARLY.replace("hidraw4", name), "");
            };
            assert_eq!(found(&other), [], "{name}");
        }
        let gone = |s: &Scratch| {
            hide(s);
            remove(s, "dev/hidraw4");
        };
        assert_eq!(found(&gone), []);
    }
}

#[test]
fn only_a_new_node_of_a_virtual_pad_is_its_event() {
    let event = |action: &str, device: &str, subsystem: &str| {
        let text = format!("{action}@{device}/hidraw/hidraw4\0SUBSYSTEM={subsystem}\0");
        let event = Uevent::parse(text.as_bytes()).unwrap();
        assert!(!is_controller_event(&event));
        assert_eq!(
            is_virtual_pad_gone(&event),
            action == "remove" && subsystem == "hidraw" && device.contains("uhid/0003:")
        );
        is_virtual_pad_event(&event)
    };
    let pad = "/devices/virtual/misc/uhid/0003:28DE:12FB.001E";
    assert!(event("add", pad, "hidraw"));
    assert!(!event("remove", pad, "hidraw"));
    assert!(!event("add", pad, "input"));
    let edge = "/devices/virtual/misc/uhid/0003:054C:0DF2.001E";
    assert!(event("add", edge, "hidraw"));
    assert!(!event("remove", edge, "hidraw"));
    for bluetooth in ["0005:28DE:12FB.001E", "0005:054C:0DF2.001E"] {
        let bluetooth = format!("/devices/virtual/misc/uhid/{bluetooth}");
        assert!(!event("add", &bluetooth, "hidraw"));
        assert!(!event("remove", &bluetooth, "hidraw"));
    }
    assert!(!event("add", "/devices/usb3/0003:28DE:12FB.001E", "hidraw"));
    assert!(!is_virtual_pad_event(&Uevent::lost()));
}

#[test]
fn a_virtual_pad_without_hidraw_goes_with_its_input_device() {
    let gone = |action: &str, path: &str, subsystem: &str| {
        let text = format!("{action}@{path}\0SUBSYSTEM={subsystem}\0");
        is_virtual_pad_gone(&Uevent::parse(text.as_bytes()).unwrap())
    };
    let pad = "/devices/virtual/input/input31";
    assert!(gone("remove", pad, "input"));
    assert!(!gone("add", pad, "input"));
    assert!(!gone("remove", pad, "hid"));
    for other in [
        "/devices/virtual/input/input31/event9",
        "/devices/usb3/input/input31",
    ] {
        assert!(!gone("remove", other, "input"), "{other}");
    }
    assert!(!is_virtual_pad_gone(&Uevent::lost()));
}

#[test]
fn a_pad_is_dead_only_when_its_object_is_gone() {
    let gamepad = "/org/shadowblip/InputPlumber/devices/target/gamepad0";
    let keyboard = "/org/shadowblip/InputPlumber/devices/target/keyboard0";
    let read = |targets: Value, kind: Result<Value, &str>| {
        let get = |path: &str, interface: &str, name: &str| match name {
            "TargetDevices" => {
                assert_eq!((path, interface), ("device", INTERFACE));
                Ok(targets.clone())
            }
            _ => {
                assert_eq!((path, interface, name), (gamepad, TARGET, "DeviceType"));
                kind.clone().map_err(ip_err)
            }
        };
        read_pad(get, "device").map_err(|e| e.message().to_owned())
    };
    let both = json!([keyboard, gamepad]);
    let edge = Ok(Pad::Kind("ds5-edge".into()));
    assert_eq!(read(both.clone(), Ok(json!("ds5-edge"))), edge);
    assert_eq!(read(json!([keyboard]), Err("not asked")), Ok(Pad::None));
    for gone in ["Unknown object '/x'", "Unknown interface 'x'"] {
        assert_eq!(read(both.clone(), Err(gone)), Ok(Pad::Dead));
    }
    let late = "InputPlumber did not respond: command timed out";
    assert_eq!(read(both.clone(), Err(late)), Err(late.into()));
    assert!(read(both, Ok(json!(5))).is_err());
    assert!(read(json!("x"), Ok(json!("ds5-edge"))).is_err());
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
        parse_lost_controller(true, true, active, Some(tree_empty), false),
        Some(Some("enabled".into()))
    );
    assert_eq!(
        parse_lost_controller(true, true, active, Some(tree_has_dev), false),
        None
    );
    // its virtual pad is dead
    assert_eq!(
        parse_lost_controller(true, true, active, Some(tree_has_dev), true),
        Some(Some("enabled".into()))
    );
    assert_eq!(
        parse_lost_controller(true, true, disabled, Some(tree_has_dev), true),
        None
    );
    assert_eq!(
        parse_lost_controller(true, true, disabled, Some(tree_empty), false),
        None
    );
    assert_eq!(parse_lost_controller(true, true, active, None, false), None);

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

/// With calls that change nothing.
#[test]
fn udevadm_says_whether_it_worked() {
    let known = Path::new(UDEVADM).is_file();
    assert_eq!(RealOps.udevadm(&["--version"]).is_ok(), known);
    assert!(RealOps.udevadm(&["--no-such-option"]).is_err());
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
    assert_eq!(late.err().unwrap().name(), dk::process::TIMED_OUT);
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
