// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Switches, hardware that comes, updaters, maintenance, failed scans, a full disk and a predecessor in random order
//! beside each other, over modules whose work takes random time. Then it gets quiet, and what must always hold is
//! checked.

use proptest::prelude::*;
use proptest::sample::select;

use super::*;
use crate::core::testing::random::cases;

#[derive(Clone, Debug)]
enum Event {
    Switch(Name, bool),
    HardwareComes,
    Updater { seconds: u64 },
    Maintenance { seconds: u64 },
    ScanFails,
    DiskFull { seconds: u64 },
    Predecessor,
}

fn event() -> impl Strategy<Value = Event> {
    let switched = vec![
        Name::Rgb,
        Name::Vibration,
        Name::Remap,
        Name::Controller,
        Name::Fan,
        Name::Wifi,
    ];
    prop_oneof![
        10 => (select(switched), any::<bool>()).prop_map(|(name, on)| Event::Switch(name, on)),
        2 => Just(Event::HardwareComes),
        2 => (0..20u64).prop_map(|seconds| Event::Updater { seconds }),
        2 => (0..20u64).prop_map(|seconds| Event::Maintenance { seconds }),
        1 => Just(Event::ScanFails),
        2 => (0..20u64).prop_map(|seconds| Event::DiskFull { seconds }),
        1 => Just(Event::Predecessor),
    ]
}

#[derive(Clone, Debug)]
struct Round {
    /// Each with the milliseconds before it.
    events: Vec<(u64, Event)>,
    /// How long the modules' work takes and whether a start fails, used in turn.
    work: Vec<(usize, bool)>,
    /// RGB's and Vibration's hardware is there from the beginning.
    present: [bool; 2],
    /// Seconds from the last event until all work is short.
    tail: u64,
}

fn round() -> impl Strategy<Value = Round> {
    let wait = select(vec![0, 1, 100, 1500, 9000]);
    let events = prop::collection::vec((wait, event()), 2..16);
    let work = prop::collection::vec((0..4usize, prop::bool::weighted(0.1)), 1..40);
    (events, work, any::<[bool; 2]>(), 0..60u64).prop_map(|(events, work, present, tail)| Round {
        events,
        work,
        present,
        tail,
    })
}

/// What a module was seen doing.
#[derive(Default)]
struct Seen {
    runs: Cell<bool>,
    inside: Cell<bool>,
    wrong: RefCell<Vec<String>>,
}

/// Every module takes its time and writes down what must never happen.
fn watch(
    fakes: &Fakes,
    name: Name,
    round: &Round,
    quiet: &Rc<Cell<bool>>,
    turn: &Rc<Cell<usize>>,
) -> Rc<Seen> {
    let seen = Rc::new(Seen::default());
    for method in ["start", "unload", "withdraw", "restore", "resume"] {
        let (seen, work, quiet, turn) = (
            seen.clone(),
            round.work.clone(),
            quiet.clone(),
            turn.clone(),
        );
        let core = Rc::downgrade(&fakes.core);
        fakes.module(name).on(method, move |op, _| {
            let (time, fails) = work[turn.replace(turn.get() + 1) % work.len()];
            let long = match method {
                "unload" | "resume" => [0, 10, 200, 900],
                _ => [0, 300, 2000, 20_000],
            };
            let time = if quiet.get() { 1 } else { long[time] };
            let fails = fails && method == "start" && !quiet.get();
            let wrong = |what: &str| {
                seen.wrong
                    .borrow_mut()
                    .push(format!("{name:?}: {method} {what}"))
            };
            // reading what the user had may go on beside a start
            let alone = method != "resume";
            if alone && seen.inside.replace(true) {
                wrong("beside other work");
            }
            if method == "start" {
                if seen.runs.replace(true) {
                    wrong("while it runs");
                }
                if core.upgrade().is_some_and(|core| core.shut()) {
                    wrong("while the guard is closed");
                }
            }
            let seen = seen.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(time)).await;
                if alone {
                    seen.inside.set(false);
                }
                match method {
                    "unload" => seen.runs.set(false),
                    "start" | "restore" => op.check()?,
                    _ => {}
                }
                match (fails, method) {
                    (true, _) => Err(Error::refusal("Busy.")),
                    (_, "resume") => Ok(json!({"chosen": true})),
                    _ => Ok(Value::Null),
                }
            }
        });
    }
    seen
}

/// Make it happen beside everything else.
async fn happen(fakes: Rc<Fakes>, event: Event, refused: Rc<Cell<bool>>) {
    let root = &fakes.root.0;
    match event {
        Event::Switch(name, on) => refused.set(fakes.switch(name.as_str(), on).await.is_err()),
        Event::HardwareComes => {
            for name in [Name::Rgb, Name::Vibration] {
                fakes.module(name).applies.set(true);
            }
            fakes.core.controller_event().await;
        }
        Event::Updater { seconds: time } => {
            fakes.root.write("proc/77/comm", "fwupdtool\n");
            let env = &fakes.core.env;
            env.clock.advance(Duration::from_secs(5));
            let _ = op(env, Name::Rgb, Kind::Work).0.controller();
            seconds(time).await;
            let _ = std::fs::remove_dir_all(root.join("proc/77"));
        }
        Event::Maintenance { seconds: time } => {
            let maintenance = fakes.core.maintenance().await;
            seconds(time).await;
            drop(maintenance);
        }
        Event::ScanFails => {
            let (plugins, away) = (root.join("plugins"), root.join("away"));
            if std::fs::rename(&plugins, &away).is_ok() {
                seconds(6).await;
                std::fs::rename(&away, &plugins).unwrap();
            }
        }
        Event::DiskFull { seconds: time } => {
            let (settings, away) = (root.join("settings"), root.join("no-space"));
            let saving = fakes.core.saving.lock().await;
            if settings.is_dir() {
                std::fs::rename(&settings, &away).unwrap();
                fakes.root.write("settings", "a full disk");
                drop(saving);
                seconds(time).await;
                let _saving = fakes.core.saving.lock().await;
                std::fs::remove_file(&settings).unwrap();
                std::fs::rename(&away, &settings).unwrap();
            }
        }
        Event::Predecessor => {
            let _ = std::fs::create_dir(root.join("plugins/LeGoTDP"));
        }
    }
}

/// Everything that is wrong in the end.
async fn play(round: Round) -> Vec<String> {
    let fakes = Rc::new(Fakes::new());
    for (name, present) in [Name::Rgb, Name::Vibration].into_iter().zip(round.present) {
        fakes.module(name).applies.set(present);
    }
    let (quiet, turn) = (Rc::new(Cell::new(false)), Rc::default());
    let seen = Name::ALL.map(|name| watch(&fakes, name, &round, &quiet, &turn));
    fakes.core.start().await;
    let full = |(_, event): &(u64, Event)| matches!(event, Event::DiskFull { .. });
    let was_full = round.events.iter().any(full);
    let mut last: [Option<(bool, Rc<Cell<bool>>)>; 9] = Default::default();
    let mut running = vec![];
    for (wait, event) in round.events {
        tokio::time::sleep(Duration::from_millis(wait)).await;
        let refused = Rc::new(Cell::new(false));
        if let Event::Switch(name, on) = event {
            last[name as usize] = Some((on, refused.clone()));
        }
        running.push(tokio::task::spawn_local(happen(
            fakes.clone(),
            event,
            refused,
        )));
        tokio::task::yield_now().await; // asked in this order
    }
    for event in running {
        event.await.unwrap();
    }
    seconds(round.tail).await;
    quiet.set(true);
    seconds(90).await;

    let mut wrong: Vec<String> = seen.iter().flat_map(|s| s.wrong.take()).collect();
    let latched = fakes.core.status()["latched"] == true;
    if fakes.core.env.shared.paused() {
        wrong.push("the controllers are still paused".into());
    }
    for (name, seen) in Name::ALL.into_iter().zip(&seen) {
        let (slot, status) = (fakes.core.slot(name), fakes.status(name.as_str()));
        let choice = slot.choice();
        let runs = seen.runs.get();
        let failed = !status["error"].as_str().unwrap().is_empty();
        let mut check = |holds: bool, what: &str| {
            if !holds {
                wrong.push(format!("{name:?}: {what}; runs: {runs}, {status}"));
            }
        };
        check(slot.queue.try_lock().is_ok(), "busy for ever");
        check(status.get("starting").is_none(), "starting for ever");
        let saved = slot.choice.borrow().as_ref().map(Choice::to_json);
        let file = fakes.root.0.join("settings/module_settings.json");
        if file.exists() {
            check(
                // that the hardware is not given back counts also when it could not be saved
                fakes.saved(name.as_str()) == saved.unwrap_or_default()
                    || was_full && choice.pending,
                "not saved",
            );
        }
        if latched {
            check(!runs, "runs beside a predecessor");
            continue;
        }
        check(!choice.pending || failed, "nobody gives it back");
        check(slot.enabled() || !runs, "off but runs");
        if slot.enabled() && slot.applies() {
            check(runs || failed, "on but does not run");
            check(
                // a band policy that could not be saved as brought back waits for the next start
                !runs || choice == Choice::on() || was_full && name == Name::Wifi,
                "its choices did not come back",
            );
            check(status["ready"] == (runs && !failed), "the status is wrong");
        }
        if let Some((on, refused)) = &last[name as usize]
            && !refused.get()
            && !failed
        {
            check(*on == slot.enabled(), "not what was asked last");
        }
    }
    let began = Instant::now();
    fakes.core.unload().await;
    fakes.core.uninstall().await;
    if began.elapsed() > Duration::from_millis(4800) {
        wrong.push(format!("the stop took {:?}", began.elapsed()));
    }
    for (name, seen) in Name::ALL.iter().zip(&seen) {
        if seen.runs.get() {
            wrong.push(format!("{name:?}: runs after the stop"));
        }
    }
    wrong
}

proptest! {
    #![proptest_config(cases(32))]

    #[test]
    fn in_the_end_every_module_is_what_the_user_chose_last(round in round()) {
        let wrong = run(play(round));
        prop_assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
