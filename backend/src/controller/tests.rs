// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod random;
mod rig;
#[cfg(unix)]
mod streams;
#[cfg(unix)]
mod sysfs;

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::Error;
use dk::fs::fault;
use serde_json::{Value, json};

use super::hw::{ControllerHw, HidRecord, PacketReader, RealHw, taken};
use super::packets::{
    IMU_KEYS, SIDES, ctl_err, desired_filters, filter_map, imu_err, imu_values,
    mapped_button_pressed, parse_physical_report, parse_virtual_report, selects,
};
use super::pads::{Pads, apply_sleep};
use super::{
    Choice, Controller, ControllerState, battery_result, fresh_batteries, read_batteries,
    released_within,
};
use crate::core::device::{Console, Device};
use crate::core::root::Root;
use crate::core::testing::{Scratch, env, op, run, vectors};
use crate::core::work::{Kind, Op};
use crate::core::{Env, Module, Name};
use rig::{FOREIGN, FakeHw, NODE, OTHER_IMU, Rig, USB, filtered};

const SILENT_LEFT: &str = "The left controller returned an invalid IMU bypass state.";
const SILENT_RIGHT: &str = "The right controller returned an invalid IMU bypass state.";

/// The journal 2.5.0 wrote for "left".
fn journal_250() -> Value {
    json!({
        "gyro_source": "left",
        "ownership": {
            "identity": USB,
            "baseline": [],
            "applied": desired_filters("left"),
            "previous": desired_filters("left"),
            "pending": false,
            "imu_baseline": {"left": false, "right": false},
            "imu_applied": {"left": true, "right": false},
            "imu_previous": {"left": true, "right": false},
        }
    })
}

#[test]
fn a_source_is_set_confirmed_and_given_back() {
    run(async {
        let rig = Rig::new();
        let before = rig.hw();
        rig.start().await;
        let status = rig.choose("left").await.unwrap();
        assert_eq!(status["gyro_source"], "left");
        assert_eq!(status["applied_source"], "left");
        assert_eq!(status["controlled"], true);
        assert_eq!(status["recovery_pending"], false);
        let actual = json!({"left": true, "right": false});
        assert_eq!(status["imu"]["actual"], actual);
        assert_eq!(rig.state().ours(), filtered("left"));
        assert_eq!(rig.saved(), journal_250());
        assert_eq!(rig.writes(), ["left=true", "filters=5"]);

        rig.choose("combined").await.unwrap();
        assert_eq!(rig.state().bypass(), [true, true]);
        rig.choose("right").await.unwrap();
        assert_eq!(rig.state().bypass(), [false, true]);
        assert_eq!(rig.state().ours(), filtered("right"));

        let status = rig
            .call("controller_release_control", vec![])
            .await
            .unwrap();
        assert_eq!(status["gyro_source"], "system");
        assert_eq!(status["error"], "");
        assert_eq!(rig.hw(), before);
        let released = json!({"gyro_source": "system", "ownership": null});
        assert_eq!(rig.saved(), released);
        rig.unload().await;
    });
}

#[test]
fn what_undoes_a_change_is_on_the_disk_before_the_hardware_changes() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.choose("left").await.unwrap();
        for (saved, hw) in &rig.state().moments {
            let saved: Value = serde_json::from_str(saved).expect("saved before the first write");
            let owner = &saved["state"]["ownership"];
            assert_eq!(owner["pending"], true);
            assert_eq!(owner["baseline"], json!([]));
            let own = json!({"left": false, "right": false});
            assert_eq!(owner["imu_baseline"], own);
            assert!(hw.filters[NODE].contains(&FOREIGN.to_owned()));
        }
        rig.unload().await;
    });
}

/// Whatever moment the process dies at, the next start reaches the saved choice, and System default then gives back
/// the values from before Companion.
#[test]
fn a_death_at_any_write_is_recovered_from() {
    run(async {
        let steps: [(&[&str], bool); 5] = [
            (&["left"], false),
            (&["left", "right"], false),
            (&["combined", "system"], false),
            (&["right", "combined", "left"], false),
            (&["combined"], true),
        ];
        let mut moments = 0;
        for (choices, stop) in steps {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            for choice in choices {
                rig.choose(choice).await.unwrap();
            }
            if stop {
                rig.unload().await;
            }
            let all = rig.state().moments.clone();
            for (saved, hw) in all {
                moments += 1;
                let scratch = Scratch::go2();
                scratch.write("settings/controller_settings.json", &saved);
                let next = Rig::over(scratch, hw);
                next.start().await;
                let status = next.status().await;
                let source = status["gyro_source"].as_str().unwrap().to_owned();
                assert_eq!(status["error"], "", "{choices:?} {saved}");
                assert_eq!(status["controlled"], source != "system", "{saved}");
                if source != "system" {
                    assert_eq!(next.state().ours(), filtered(&source));
                    let wanted = SIDES.map(|side| selects(&source, side));
                    assert_eq!(next.state().bypass(), wanted);
                    next.choose("system").await.unwrap();
                }
                assert_eq!(next.hw(), before, "{choices:?} {saved}");
                next.unload().await;
            }
        }
        assert!(moments >= 40, "{moments}");
    });
}

#[test]
fn a_controller_without_the_whole_motion_sensor_is_not_used() {
    run(async {
        for key in IMU_KEYS {
            let rig = Rig::new();
            rig.start().await;
            rig.state().lacks = Some(key);
            let text = "A single supported InputPlumber controller could not be identified.";
            assert_eq!(rig.choose("left").await.unwrap_err(), text, "{key}");
            assert!(rig.writes().is_empty());
            rig.unload().await;
        }
    });
}

#[test]
fn a_stop_gives_everything_back_and_keeps_the_choice() {
    run(async {
        let rig = Rig::new();
        let before = rig.hw();
        rig.start().await;
        rig.choose("combined").await.unwrap();
        rig.unload().await;
        assert_eq!(rig.hw(), before);
        assert_eq!(rig.saved()["gyro_source"], "combined");
        let rig = rig.restart().await;
        assert_eq!(rig.status().await["controlled"], true);
        assert_eq!(rig.state().bypass(), [true, true]);
        rig.unload().await;
    });
}

#[test]
fn a_release_of_both_pads_takes_four_settled_reads_at_most() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.choose("combined").await.unwrap();
        let began = rig.env.clock.now();
        rig.unload().await;
        let took = rig.env.clock.now() - began;
        assert!(took <= Duration::from_millis(600), "{took:?}");
    });
}

/// hid-lenovo-go can report a timeout for a value the pad took: what is read afterwards decides.
#[test]
fn a_write_that_timed_out_is_read_back_before_it_counts_as_failed() {
    run(async {
        let rig = Rig::new();
        let before = rig.hw();
        rig.start().await;
        rig.state().late = true;
        let status = rig.choose("left").await.unwrap();
        assert_eq!(status["controlled"], true, "{status}");
        assert_eq!(rig.state().bypass(), [true, false]);
        rig.call("controller_set_sleep_time", vec![json!(30)])
            .await
            .unwrap();
        assert_eq!(rig.hw().pads.map(|pad| pad.sleep), [30, 30]);
        rig.call("controller_set_mouse_dpi", vec![json!(1200)])
            .await
            .unwrap();
        let written = [
            "left=true",
            "filters=5",
            "left sleep=30",
            "right sleep=30",
            "dpi=1200",
        ];
        assert_eq!(rig.writes(), written, "each once");
        rig.choose("system").await.unwrap();
        assert_eq!(rig.state().bypass(), [false, false]);

        // a pad that did not take it is still a failure, and what was before stays
        rig.state().hw.pads[0].deaf = true;
        let error = rig.choose("left").await.unwrap_err();
        let text =
            "IMU bypass update failed: The left controller did not confirm its IMU bypass setting.";
        assert!(error.starts_with(text), "{error}");
        assert_eq!(rig.hw().filters, before.filters);
        rig.unload().await;
    });
    let refused = taken(Err(std::io::ErrorKind::PermissionDenied.into()), 5);
    assert!(refused.is_err() && taken(Ok(3), 5).is_err());
}

mod a_pad_that_does_not_answer {
    use super::*;

    #[test]
    fn holds_up_neither_the_filters_nor_the_choice_of_system_default() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.choose("combined").await.unwrap();
            rig.state().hw.pads[0].asleep = true;
            let status = rig.choose("system").await.unwrap();
            assert_eq!(status["gyro_source"], "system");
            assert_eq!(status["recovery_pending"], true);
            // it waits like the choice of the other pad: no error, also after the checks that find it asleep
            assert_eq!(status["error"], "");
            rig.seconds(15).await;
            let status = rig.status().await;
            assert_eq!(status["recovery_pending"], true);
            assert_eq!(status["error"], "");
            assert_eq!(rig.state().ours(), [FOREIGN]);
            assert_eq!(rig.state().bypass(), [true, false]);
            // 2.5.0 can go on from this journal: the pad is at `previous`, on its way to `applied`
            let owner = rig.saved()["ownership"].clone();
            assert_eq!(owner["pending"], true);
            assert_eq!(owner["applied"], owner["baseline"]);
            let own = json!({"left": false, "right": false});
            assert_eq!(owner["imu_applied"], own);
            let left = json!({"left": true, "right": false});
            assert_eq!(owner["imu_previous"], left);

            // the pad wakes without an event
            rig.state().hw.pads[0].asleep = false;
            rig.seconds(65).await;
            assert_eq!(rig.hw(), before);
            let status = rig.status().await;
            assert_eq!(status["recovery_pending"], false);
            assert_eq!(status["error"], "");
            rig.unload().await;
        });
    }

    #[test]
    fn is_given_back_by_a_later_start_too() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.choose("right").await.unwrap();
            rig.state().hw.pads[1].asleep = true;
            rig.choose("system").await.unwrap();
            let rig = rig.restart().await;
            assert_eq!(rig.status().await["recovery_pending"], true);
            rig.state().hw.pads[1].asleep = false;
            let rig = rig.restart().await;
            assert_eq!(rig.hw(), before);
            assert!(rig.saved()["ownership"].is_null());
            rig.unload().await;
        });
    }

    #[test]
    fn is_given_back_soon_after_a_start_when_the_pad_wakes() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.choose("right").await.unwrap();
            rig.state().hw.pads[1].asleep = true;
            rig.choose("system").await.unwrap();
            let rig = rig.restart().await;
            rig.state().hw.pads[1].asleep = false;
            tokio::time::sleep(Duration::from_secs(11)).await;
            assert_eq!(rig.hw(), before);
            rig.unload().await;
        });
    }

    #[test]
    fn keeps_the_module_pending_when_it_is_turned_off() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.call("controller_set_sleep_time", vec![json!(10)])
                .await
                .unwrap();
            rig.choose("left").await.unwrap();
            rig.state().hw.pads[0].asleep = true;
            rig.unload().await;
            assert!(rig.env.diag.find("restore_failed").is_some());
            assert_eq!(rig.saved()["gyro_source"], "left");
            let error = rig.withdraw().await.unwrap_err();
            let text = format!("{SILENT_LEFT} Restoration remains pending.");
            assert_eq!(error.message(), text);
            assert_eq!(rig.saved()["gyro_source"], "system");
            let worker = rig.module.worker();
            assert_eq!(worker.chosen(&rig.env, Choice::Sleep), None);
            rig.state().hw.pads[0].asleep = false;
            rig.withdraw().await.unwrap();
            assert_eq!(rig.hw(), before);
        });
    }

    /// An InputPlumber that hangs uses up the time of a stop.
    #[test]
    fn is_given_back_before_inputplumber_is_asked() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.writes();
            rig.withdraw().await.unwrap();
            let writes = rig.writes();
            let at = |what: &str| writes.iter().position(|write| write.starts_with(what));
            assert!(
                at("left=false") < at("filters") && at("left=false").is_some(),
                "{writes:?}"
            );
            assert_eq!(rig.hw(), before);
        });
    }

    #[test]
    fn is_no_obstacle_to_the_other_one() {
        run(async {
            let rig = Rig::new();
            rig.state().hw.pads[0].bypass = true; // its own value
            let before = rig.hw();
            rig.state().hw.pads[0].asleep = true;
            rig.start().await;
            let status = rig.choose("right").await.unwrap();
            assert_eq!(status["available"], true);
            assert_eq!(status["controlled"], true);
            assert_eq!(status["recovery_pending"], false);
            let actual = json!({"left": null, "right": true});
            assert_eq!(status["imu"]["actual"], actual);
            assert_eq!(rig.saved()["ownership"]["imu_unread"], json!(["left"]));
            // when it answers, its value is learned
            rig.state().hw.pads[0].asleep = false;
            rig.seconds(65).await;
            let owner = rig.saved()["ownership"].clone();
            let own = json!({"left": true, "right": false});
            assert_eq!(owner["imu_baseline"], own);
            assert!(owner.get("imu_unread").is_none());
            rig.writes();
            rig.choose("system").await.unwrap();
            assert_eq!(rig.writes(), ["right=false", "filters=1"]);
            assert_eq!(rig.hw(), before);
            rig.unload().await;
        });
    }

    #[test]
    fn gets_its_value_back_later_when_the_other_one_is_chosen() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.state().hw.pads[0].asleep = true;
            let status = rig.choose("right").await.unwrap();
            assert_eq!(status["gyro_source"], "right");
            assert_eq!(status["recovery_pending"], true);
            assert_eq!(rig.state().bypass(), [true, true]);
            rig.writes();
            rig.seconds(130).await;
            assert!(rig.writes().is_empty());
            rig.state().hw.pads[0].asleep = false;
            rig.seconds(65).await;
            assert_eq!(rig.state().bypass(), [false, true]);
            assert_eq!(rig.status().await["controlled"], true);
            rig.unload().await;
        });
    }

    #[test]
    fn cannot_be_chosen_and_nothing_is_written() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.state().hw.pads[1].asleep = true;
            for source in ["right", "combined"] {
                assert_eq!(rig.choose(source).await.unwrap_err(), SILENT_RIGHT);
            }
            assert!(rig.writes().is_empty());
            assert_eq!(rig.status().await["gyro_source"], "system");
            rig.unload().await;
        });
    }

    #[test]
    fn holds_up_no_release_when_it_still_has_its_own_value() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.state().hw.pads[1].asleep = true;
            let status = rig.choose("system").await.unwrap();
            assert_eq!(status["error"], "");
            assert_eq!(status["recovery_pending"], false);
            assert_eq!(rig.state().bypass(), [false, false]);
            assert_eq!(rig.hw().filters, before.filters);
            rig.unload().await;
        });
    }

    #[test]
    fn is_given_back_without_inputplumber_once_the_filters_are() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.state().hw.pads[0].asleep = true;
            rig.choose("system").await.unwrap();
            rig.state().down = true;
            rig.state().hw.pads[0].asleep = false;
            rig.seconds(65).await;
            assert_eq!(rig.hw(), before);
            let status = rig.status().await;
            assert_eq!(status["recovery_pending"], false);
            assert_eq!(status["error"], "");
            rig.unload().await;
        });
    }

    #[test]
    fn leaves_no_motion_source_only_when_the_other_one_is_silent_too() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let status = rig.status().await;
            assert_eq!(status["available"], true);
            assert_eq!(status["reason"], "");
            rig.state().hw.pads[0].asleep = true;
            assert_eq!(rig.status().await["available"], true);
            rig.state().hw.pads[1].asleep = true;
            let status = rig.status().await;
            assert_eq!(status["available"], false);
            assert_eq!(status["reason"], SILENT_LEFT);
            let imu = json!({
                "available": false, "actual": null, "identity": null, "reason": SILENT_LEFT,
            });
            assert_eq!(status["imu"], imu);
            rig.unload().await;
        });
    }

    #[test]
    fn one_bad_or_stale_reply_does_not_count() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.state().hw.pads[0].stale = ["unknown", "true", "0"].map(str::to_owned).into();
            assert!(rig.choose("left").await.is_err(), "no two agree");
            rig.state().hw.pads[0].stale = ["unknown", "true"].map(str::to_owned).into();
            rig.choose("left").await.unwrap();
            let own = json!({"left": false, "right": false});
            assert_eq!(rig.saved()["ownership"]["imu_baseline"], own);
            rig.unload().await;
        });
    }
}

mod without {
    use super::*;

    #[test]
    fn the_controller_system_default_is_kept_and_finished_later() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.choose("left").await.unwrap();
            let physical = rig.state().physical.take();
            let status = rig.choose("system").await.unwrap();
            assert_eq!(status["gyro_source"], "system");
            assert_eq!(status["recovery_pending"], true);
            let text = "The controller is unavailable; restoration remains pending.";
            assert_eq!(status["error"], text);
            rig.state().physical = physical;
            rig.module.controller_event();
            rig.seconds(1).await;
            assert_eq!(rig.hw(), before);
            assert_eq!(rig.status().await["recovery_pending"], false);
            rig.unload().await;
        });
    }

    #[test]
    fn inputplumber_the_pads_are_given_back_at_once() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.state().down = true;
            let status = rig.choose("system").await.unwrap();
            assert_eq!(rig.state().bypass(), [false, false]);
            assert_eq!(status["gyro_source"], "system");
            let text = "The name is not activatable Restoration remains pending.";
            assert_eq!(status["error"], text);
            rig.state().down = false;
            rig.seconds(10).await;
            assert_eq!(rig.hw(), before);
            rig.unload().await;
        });
    }
}

mod a_failed_change {
    use super::*;

    #[test]
    fn of_the_second_pad_puts_the_first_one_back() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.state().hw.pads[1].deaf = true;
            let error = rig.choose("combined").await.unwrap_err();
            assert_eq!(
                error,
                "IMU bypass update failed: The right controller did not confirm its IMU bypass setting. Previous IMU values were restored."
            );
            assert_eq!(rig.writes(), ["left=true", "right=true", "left=false"]);
            assert_eq!(rig.state().hw.filters, before.filters);
            let status = rig.status().await;
            assert_eq!(status["gyro_source"], "system");
            assert_eq!(status["recovery_pending"], false);
            rig.unload().await;
        });
    }

    #[test]
    fn of_the_filters_puts_the_pads_back() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.state().stubborn = true;
            let error = rig.choose("left").await.unwrap_err();
            assert_eq!(error, "InputPlumber did not confirm the motion settings.");
            assert_eq!(rig.hw(), before);
            // what InputPlumber did although its answer was lost is taken back as well
            rig.state().stubborn = false;
            rig.state().mute = true;
            rig.writes();
            let error = rig.choose("left").await.unwrap_err();
            // the pads first: an InputPlumber that hangs uses up the time of a stop
            let order = ["left=true", "filters=5", "left=false", "filters=1"];
            assert_eq!(rig.writes(), order);
            let text = "Connection timed out Recovery is pending: Connection timed out";
            assert_eq!(error, text);
            assert_eq!(rig.state().ours(), [FOREIGN]);
            assert_eq!(rig.state().bypass(), [false, false]);
            rig.state().mute = false;
            rig.choose("left").await.unwrap();
            rig.choose("system").await.unwrap();
            assert_eq!(rig.hw(), before);
            rig.unload().await;
        });
    }

    #[test]
    fn leaves_what_another_application_set_meanwhile() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            let theirs = vec!["Gyroscope:Center".to_owned()];
            rig.state().instead = Some(theirs.clone());
            let status = rig.choose("system").await.unwrap();
            assert_eq!(status["recovery_pending"], true);
            rig.state().instead = None;
            rig.seconds(10).await;
            assert_eq!(rig.state().ours(), theirs);
            assert_eq!(rig.status().await["recovery_pending"], false);
            rig.unload().await;
        });
    }

    #[test]
    fn does_not_undo_what_another_application_set_meanwhile() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let theirs = vec!["Gyroscope:Center".to_owned()];
            rig.state().instead = Some(theirs.clone());
            let error = rig.choose("left").await.unwrap_err();
            let text = "InputPlumber did not confirm the motion settings. Recovery is pending: An external change prevents rollback.";
            assert_eq!(error, text);
            assert_eq!(rig.writes(), ["left=true", "filters=5", "left=false"]);
            assert_eq!(rig.state().ours(), theirs);
            rig.unload().await;
        });
    }

    #[test]
    fn of_the_pad_that_is_not_chosen_is_finished_later() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.state().hw.pads[0].deaf = true;
            let status = rig.choose("right").await.unwrap();
            assert_eq!(status["gyro_source"], "right");
            assert_eq!(status["recovery_pending"], true);
            assert_eq!(status["controlled"], false);
            assert_eq!(rig.state().bypass(), [true, true]);
            rig.state().hw.pads[0].deaf = false;
            rig.seconds(65).await;
            assert_eq!(rig.state().bypass(), [false, true]);
            assert_eq!(rig.status().await["recovery_pending"], false);
            rig.unload().await;
        });
    }

    #[test]
    fn of_the_filters_is_known_after_a_quarter_of_a_second() {
        let rig = Rig::new();
        let worker = rig.module.worker();
        let physical = rig.state().physical.clone().unwrap();
        let device = worker.discover(Console::Go2, &physical, true).unwrap();
        rig.state().stubborn = true;
        let began = rig.env.clock.now();
        let written = worker.write_filters(&rig.op(), &device, &[], &desired_filters("left"));
        let text = "InputPlumber did not confirm the motion settings.";
        assert_eq!(written.unwrap_err().message(), text);
        assert_eq!(rig.env.clock.now() - began, Duration::from_millis(250));
    }

    #[test]
    fn whose_answer_alone_was_lost_is_no_failure_of_a_release() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.writes();
            rig.state().mute = true;
            let status = rig.choose("system").await.unwrap();
            assert_eq!(status["error"], "");
            assert_eq!(rig.writes(), ["left=false", "filters=1"]);
            assert_eq!(rig.hw(), before);
            rig.unload().await;
        });
    }

    /// The hardware is back, but not on record as such: the panel says why the rest is still pending.
    #[test]
    fn whose_end_cannot_be_saved_is_told() {
        run(async {
            let rig = Rig::new();
            let before = rig.hw();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.state().hw.pads[0].asleep = true;
            rig.choose("system").await.unwrap();
            rig.state().hw.pads[0].asleep = false;
            let worker = rig.module.worker();
            fault::fail_after_bytes(0, fault::ENOSPC);
            let failed = worker.select(&rig.op(), Some("system"));
            fault::clear();
            let error = failed.unwrap_err();
            assert_eq!(rig.hw(), before);
            let status = rig.status().await;
            assert_eq!(status["recovery_pending"], true);
            assert_eq!(status["error"], error.message());
            rig.unload().await;
        });
    }

    /// Faults count in the thread that writes, so this one calls the work itself.
    #[test]
    fn that_cannot_be_saved_touches_nothing() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let before = rig.hw();
            let worker = rig.module.worker();
            fault::fail_after_bytes(0, fault::ENOSPC);
            assert!(worker.select(&rig.op(), Some("left")).is_err());
            fault::clear();
            assert!(rig.writes().is_empty());
            worker.select(&rig.op(), Some("left")).unwrap();
            let left = rig.hw();
            rig.writes();
            fault::fail_after_bytes(0, fault::ENOSPC);
            assert!(worker.select(&rig.op(), Some("system")).is_err());
            fault::clear();
            assert!(rig.writes().is_empty());
            assert_eq!(rig.hw(), left);
            assert_eq!(rig.status().await["gyro_source"], "left");
            worker.select(&rig.op(), Some("system")).unwrap();
            assert_eq!(rig.hw(), before);
            rig.unload().await;
        });
    }
}

mod a_journal {
    use super::*;

    async fn started_over(journal: &Value, filters: &[String], bypass: [bool; 2]) -> Rig {
        let rig = Rig::new();
        rig.save(journal);
        {
            let mut state = rig.state();
            state.hw.filters.insert(NODE.into(), filters.to_vec());
            state.hw.pads[0].bypass = bypass[0];
            state.hw.pads[1].bypass = bypass[1];
        }
        rig.start().await;
        rig
    }

    #[test]
    fn of_2_5_0_is_taken_over_under_any_path_and_stays_readable_for_it() {
        run(async {
            for identity in [
                USB,
                "/sys/devices/pci0000:00/0000:00:08.3/usb5/5-1/5-1:1.2",
                "17ef:61eb:02",
            ] {
                let mut journal = journal_250();
                journal["ownership"]["identity"] = json!(identity);
                for (filters, bypass) in [
                    (filtered("left"), [true, false]),
                    (vec![FOREIGN.to_owned()], [false, false]),
                    (filtered("left"), [false, false]),
                ] {
                    let rig = started_over(&journal, &filters, bypass).await;
                    assert_eq!(rig.status().await["controlled"], true, "{identity}");
                    assert_eq!(rig.saved(), journal_250());
                    rig.choose("system").await.unwrap();
                    assert_eq!(rig.state().ours(), [FOREIGN]);
                    assert_eq!(rig.state().bypass(), [false, false]);
                    rig.unload().await;
                }
            }
        });
    }

    #[test]
    fn of_a_release_2_5_0_did_not_finish_goes_back_to_its_owner() {
        run(async {
            let mut journal = journal_250();
            let from = journal["ownership"].clone();
            let owner = &mut journal["ownership"];
            owner["previous"] = from["applied"].clone();
            owner["applied"] = json!([]);
            owner["imu_applied"] = json!({"left": false, "right": false});
            owner["pending"] = json!(true);
            owner["release_pending"] = json!(true);
            owner["resume_owner"] = from;
            for (filters, bypass) in [
                (filtered("left"), [true, false]),
                (vec![FOREIGN.to_owned()], [true, false]),
                (vec![FOREIGN.to_owned()], [false, false]),
            ] {
                let rig = started_over(&journal, &filters, bypass).await;
                assert_eq!(rig.status().await["controlled"], true);
                let saved = ControllerState::parse(&rig.saved());
                assert_eq!(saved, ControllerState::parse(&journal_250()));
                rig.unload().await;
            }
            // filters that were another application's when the release began are still not ours
            let theirs = vec!["Gyroscope:Center".to_owned()];
            journal["ownership"]["applied"] = json!(theirs);
            journal["ownership"]["previous"] = json!(theirs);
            let rig = started_over(&journal, &theirs, [true, false]).await;
            assert_eq!(rig.status().await["conflict"], true);
            rig.choose("system").await.unwrap();
            assert_eq!(rig.state().ours(), theirs);
            assert_eq!(rig.state().bypass(), [false, false]);
            rig.unload().await;
        });
    }

    #[test]
    fn of_a_finished_change_does_not_claim_the_value_before_it() {
        run(async {
            let mut journal = journal_250();
            journal["ownership"]["imu_previous"]["right"] = json!(true);
            let rig = started_over(&journal, &filtered("left"), [true, true]).await;
            assert_eq!(rig.status().await["conflict"], true);
            assert!(rig.writes().is_empty());
            rig.unload().await;
            // while the change is pending, the pad may still have it
            journal["ownership"]["pending"] = json!(true);
            let rig = started_over(&journal, &filtered("left"), [true, true]).await;
            assert_eq!(rig.status().await["controlled"], true);
            assert_eq!(rig.state().bypass(), [true, false]);
            rig.unload().await;
        });
    }

    /// 2.5.0's journal of a console whose pads had the switch on when Companion first saw them.
    fn found_on(source: &str) -> Value {
        let on = json!({"left": true, "right": true});
        let mut journal = journal_250();
        journal["gyro_source"] = json!(source);
        let owner = &mut journal["ownership"];
        for key in ["applied", "previous"] {
            owner[key] = json!(desired_filters(source));
        }
        for key in ["imu_baseline", "imu_applied", "imu_previous"] {
            owner[key] = on.clone();
        }
        journal
    }

    /// A pad that had no power comes back with the switch off, whatever Companion found when it first saw it.
    #[test]
    fn of_pads_that_lost_their_power_is_no_conflict() {
        run(async {
            for source in ["combined", "left", "right"] {
                for bypass in [[false, true], [true, false], [false, false]] {
                    for late in [None, Some(0), Some(1)] {
                        let case = format!("{source} {bypass:?} {late:?}");
                        let rig = Rig::new();
                        rig.save(&found_on(source));
                        {
                            let mut state = rig.state();
                            state.hw.filters.insert(NODE.into(), filtered(source));
                            for (pad, bypass) in state.hw.pads.iter_mut().zip(bypass) {
                                pad.bypass = bypass;
                            }
                            if let Some(late) = late {
                                state.hw.pads[late].asleep = true;
                            }
                        }
                        rig.start().await;
                        if let Some(late) = late {
                            assert_eq!(rig.status().await["conflict"], false, "{case}");
                            rig.seconds(30).await;
                            rig.state().hw.pads[late].asleep = false;
                            rig.seconds(65).await;
                        }
                        let status = rig.status().await;
                        assert_eq!(status["error"], "", "{case}");
                        assert_eq!(status["conflict"], false, "{case}");
                        assert_eq!(status["controlled"], true, "{case}");
                        assert_eq!(rig.state().bypass(), [true, true], "{case}");
                        assert_eq!(rig.saved(), found_on(source), "{case}");
                        let first: Value = serde_json::from_str(&rig.state().moments[0].0).unwrap();
                        assert_eq!(first["state"]["ownership"]["pending"], true, "{case}");
                        // from now on it would be someone else's change
                        rig.writes();
                        rig.state().hw.pads[0].bypass = false;
                        rig.seconds(65).await;
                        assert_eq!(rig.status().await["conflict"], true, "{case}");
                        assert!(rig.writes().is_empty(), "{case}");
                        rig.state().hw.pads[0].bypass = true;
                        rig.choose("system").await.unwrap();
                        assert_eq!(rig.state().bypass(), [true, true], "{case}");
                        assert_eq!(rig.state().ours(), [FOREIGN], "{case}");
                        rig.unload().await;
                    }
                }
            }
        });
    }

    #[test]
    fn of_a_pad_that_lost_its_power_outlives_a_failed_change() {
        run(async {
            let rig = Rig::new();
            rig.save(&found_on("combined"));
            {
                let mut state = rig.state();
                let filters = filtered("combined");
                state.hw.filters.insert(NODE.into(), filters);
                state.hw.pads[1].bypass = true;
                state.hw.pads[0].deaf = true;
            }
            rig.start().await;
            let status = rig.status().await;
            assert_eq!(status["conflict"], false);
            assert_eq!(status["controlled"], false);
            assert_eq!(rig.saved(), found_on("combined"));
            rig.state().hw.pads[0].deaf = false;
            rig.seconds(10).await;
            assert_eq!(rig.status().await["controlled"], true);
            assert_eq!(rig.state().bypass(), [true, true]);
            rig.unload().await;
        });
    }

    #[test]
    fn that_is_lost_stops_the_module_until_it_is_back() {
        run(async {
            let rig = Rig::new();
            let file = "settings/controller_settings.json";
            rig.scratch.write(file, "{\"state\":");
            let error = rig.module.start(rig.op()).await.unwrap_err();
            let text = "Saved controller ownership could not be recovered.";
            assert!(error.message().starts_with(text), "{error:?}");
            assert!(rig.choose("system").await.is_err());
            assert!(rig.writes().is_empty());
            rig.save(&journal_250());
            rig.start().await;
            assert_eq!(rig.status().await["gyro_source"], "left");
            rig.unload().await;
        });
    }

    #[test]
    fn reads_as_in_2_5_0() {
        for case in vectors("controller_states") {
            let raw = &case["raw"];
            let mut expected = case["state"].clone();
            if expected["ownership"]["release_pending"] == true {
                // read as the owner the release came from
                expected["ownership"] = expected["ownership"]["resume_owner"].clone();
            }
            if let Some(owner) = expected["ownership"].as_object_mut() {
                owner.remove("release_pending");
            }
            assert_eq!(ControllerState::parse(raw).to_json(), expected, "{raw}");
        }
    }
}

mod another_application {
    use super::*;

    #[test]
    fn keeps_its_filters() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            let theirs = vec![FOREIGN.to_owned(), "Gyroscope:Center".into()];
            rig.state().hw.filters.insert(NODE.into(), theirs.clone());
            rig.writes();
            rig.seconds(65).await;
            let status = rig.status().await;
            assert_eq!(status["conflict"], true);
            let text = "Another app changed the motion settings. Use Restore previous controller settings, then choose the gyro source again.";
            assert_eq!(status["error"], text);
            assert_eq!(rig.choose("right").await.unwrap_err(), text);
            assert!(rig.writes().is_empty());
            let status = rig.choose("system").await.unwrap();
            assert_eq!(status["conflict"], false);
            assert_eq!(rig.state().ours(), theirs);
            assert_eq!(rig.state().bypass(), [false, false]);
            // after that a source can be chosen again
            rig.choose("right").await.unwrap();
            rig.choose("system").await.unwrap();
            assert_eq!(rig.state().ours(), theirs);
            rig.unload().await;
        });
    }

    #[test]
    fn that_changes_a_pad_is_not_overridden() {
        run(async {
            for side in [0, 1] {
                let rig = Rig::new();
                rig.start().await;
                rig.choose("left").await.unwrap();
                rig.state().hw.pads[side].bypass ^= true;
                rig.writes();
                rig.seconds(65).await;
                let status = rig.status().await;
                assert_eq!(status["conflict"], true);
                let text = "Another app changed the motion settings. Use Restore previous controller settings, then choose the gyro source again.";
                assert_eq!(status["error"], text);
                assert!(rig.writes().is_empty());
                rig.unload().await;
            }
        });
    }

    #[test]
    fn shows_in_the_status_before_the_next_check() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            let ours = rig.hw();
            rig.state().hw.filters.insert(NODE.into(), vec![]);
            assert_eq!(rig.status().await["controlled"], false);
            for side in [0, 1] {
                rig.state().hw = ours.clone();
                assert_eq!(rig.status().await["controlled"], true);
                rig.state().hw.pads[side].bypass ^= true;
                assert_eq!(rig.status().await["controlled"], false);
            }
            rig.unload().await;
        });
    }

    #[test]
    fn with_its_own_motion_sensor_blocks_a_source_but_not_its_release() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.state().other_imu = true;
            let text = "Another motion sensor is active in this controller; automatic selection is unavailable.";
            assert_eq!(rig.choose("right").await.unwrap_err(), text);
            assert_eq!(rig.choose("system").await.unwrap()["error"], "");
            assert_eq!(rig.state().ours(), [FOREIGN]);
            let off = vec!["Gyroscope:Center".to_owned()];
            rig.state().hw.filters.insert(OTHER_IMU.into(), off.clone());
            rig.choose("left").await.unwrap();
            assert_eq!(rig.state().hw.filters[OTHER_IMU], off);
            rig.unload().await;
        });
    }
}

mod the_watch {
    use super::*;

    #[test]
    fn restores_a_pad_that_came_back_with_its_own_value() {
        run(async {
            for reset in [&[0][..], &[1], &[0, 1]] {
                let rig = Rig::new();
                rig.start().await;
                rig.choose("combined").await.unwrap();
                for pad in reset {
                    rig.state().hw.pads[*pad].bypass = false;
                }
                rig.module.controller_event();
                rig.seconds(1).await;
                assert_eq!(rig.state().bypass(), [true, true]);
                let status = rig.status().await;
                assert_eq!(status["conflict"], false);
                assert_eq!(status["error"], "");
                rig.unload().await;
            }
        });
    }

    /// The HID id has the receiver's PID, which a detached pad changes.
    #[test]
    fn goes_on_when_the_receiver_changes_its_pid() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            if let Some(record) = &mut rig.state().physical {
                record.sysfs = format!("{USB}/0003:17EF:61ED.0006");
                record.pid = "61ed".into();
            }
            rig.state().hw.pads[0].bypass = false;
            rig.seconds(65).await;
            assert_eq!(rig.status().await["controlled"], true);
            rig.unload().await;
        });
    }

    #[test]
    fn sees_inputplumber_restart_without_any_other_sign() {
        run(async {
            let rig = Rig::new();
            let stat = "42 (inputplumber) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0\n";
            rig.scratch.write("proc/42/stat", stat);
            rig.state().pid = 42;
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.seconds(20).await;
            std::fs::remove_dir_all(rig.scratch.0.join("proc/42")).unwrap();
            {
                let mut state = rig.state();
                state.owner = ":1.77".into();
                state.hw.filters.insert(NODE.into(), vec![FOREIGN.into()]);
            }
            rig.seconds(6).await;
            assert_eq!(rig.state().ours(), filtered("left"));
            rig.unload().await;
        });
    }

    #[test]
    fn follows_inputplumber_into_its_next_process() {
        run(async {
            let rig = Rig::new();
            let process = |pid: u32, owner: &str| {
                let stat = format!(
                    "{pid} (inputplumber) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0\n"
                );
                rig.scratch.write(&format!("proc/{pid}/stat"), &stat);
                let mut state = rig.state();
                (state.pid, state.owner) = (pid, owner.into());
                state.hw.filters.insert(NODE.into(), vec![FOREIGN.into()]);
            };
            process(42, ":1.42");
            rig.start().await;
            rig.choose("left").await.unwrap();
            // the old process is still there when the new one answers
            process(43, ":1.77");
            rig.seconds(65).await;
            assert_eq!(rig.state().ours(), filtered("left"));
            process(44, ":1.99");
            std::fs::remove_dir_all(rig.scratch.0.join("proc/43")).unwrap();
            rig.seconds(6).await;
            assert_eq!(rig.state().ours(), filtered("left"));
            rig.unload().await;
        });
    }

    /// The seconds from now at which a check read the pads.
    async fn checks(rig: &Rig, seconds: u64) -> Vec<u64> {
        let began = tokio::time::Instant::now();
        rig.state().reads.clear();
        rig.seconds(seconds).await;
        let since = |at: &tokio::time::Instant| (*at - began).as_secs_f64().round() as u64;
        let mut at: Vec<u64> = rig.state().reads.iter().map(since).collect();
        at.dedup();
        at
    }

    #[test]
    fn tries_again_after_5_10_20_40_and_then_every_60_seconds() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.seconds(6).await;
            rig.state().hw.pads[0].asleep = true;
            rig.module.controller_event();
            let at = checks(&rig, 330).await;
            let gaps: Vec<u64> = at.windows(2).map(|w| w[1] - w[0]).collect();
            assert_eq!(at[0], 0);
            assert_eq!(gaps[..4], [5, 10, 20, 40]);
            assert!(
                gaps[4..].iter().all(|gap| (59..=61).contains(gap)),
                "{gaps:?}"
            );
            // an event starts over
            rig.module.controller_event();
            let at = checks(&rig, 20).await;
            assert_eq!(at.len(), 3, "{at:?}");
            // and so does a wake
            rig.seconds(300).await;
            rig.env.clock.sleep_until(Some(Duration::from_secs(100)));
            let at = checks(&rig, 22).await;
            assert_eq!(at.len(), 3, "{at:?}");
            rig.unload().await;
        });
    }

    #[test]
    fn tries_a_release_again_after_5_seconds_and_not_at_once() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            rig.seconds(7).await;
            rig.state().hw.pads[0].asleep = true;
            rig.choose("system").await.unwrap();
            assert!(checks(&rig, 4).await.is_empty());
            assert_eq!(checks(&rig, 5).await.len(), 1);
            rig.unload().await;
        });
    }

    #[test]
    fn reads_the_sleep_time_every_2_minutes_and_sooner_after_a_failure() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let set = rig.call("controller_set_sleep_time", vec![json!(30)]);
            set.await.unwrap();
            let gaps = |at: &[u64]| Vec::from_iter(at.windows(2).map(|w| w[1] - w[0]));
            let at = checks(&rig, 370).await;
            assert_eq!(gaps(&at), [120, 120, 120], "{at:?}");
            rig.state().hw.pads[0].asleep = true;
            rig.module.controller_event();
            let at = checks(&rig, 400).await;
            assert_eq!(gaps(&at), [5, 10, 20, 40, 80, 120, 120], "{at:?}");
            rig.unload().await;
        });
    }

    #[test]
    fn looks_again_a_minute_after_a_good_start_and_soon_after_a_failed_one() {
        run(async {
            for (fails, expected) in [(false, vec![60]), (true, vec![5, 10, 20])] {
                let rig = Rig::new();
                rig.start().await;
                rig.choose("left").await.unwrap();
                rig.state().hw.pads[0].asleep = fails;
                let rig = rig.restart().await;
                assert_ne!(rig.status().await["error"] == "", fails);
                let at = checks(&rig, 62).await;
                assert_eq!(at[..expected.len().min(at.len())], expected, "{fails}");
                rig.unload().await;
            }
        });
    }

    #[test]
    fn waits_the_whole_minute_when_another_application_holds_the_gyro() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            let theirs = vec![FOREIGN.to_owned(), "Gyroscope:Center".into()];
            rig.state().hw.filters.insert(NODE.into(), theirs);
            let rig = rig.restart().await;
            assert_eq!(rig.status().await["conflict"], true);
            assert_eq!(checks(&rig, 50).await, [0; 0]);
            rig.unload().await;
        });
    }

    #[test]
    fn goes_on_as_it_was_after_another_choice() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let set = rig.call("controller_set_sleep_time", vec![json!(30)]);
            set.await.unwrap();
            rig.seconds(10).await;
            rig.choose("left").await.unwrap();
            // the sleep time was just looked at, and the choice just confirmed
            assert_eq!(checks(&rig, 40).await, [0; 0]);
            rig.unload().await;
        });
    }

    /// Every write to a sleeping pad may be felt.
    #[test]
    fn tries_a_failed_sleep_time_again_after_5_seconds_and_not_at_once() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let set = |minutes: i64| rig.call("controller_set_sleep_time", vec![json!(minutes)]);
            set(30).await.unwrap();
            rig.seconds(7).await;
            rig.state().hw.pads[0].asleep = true;
            set(5).await.unwrap_err();
            assert!(checks(&rig, 4).await.is_empty());
            assert_eq!(checks(&rig, 5).await.len(), 1);
            rig.unload().await;
        });
    }

    #[test]
    fn forgets_a_failed_sleep_time_that_is_no_longer_wanted() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.state().hw.pads[0].asleep = true;
            let set = rig.call("controller_set_sleep_time", vec![json!(30)]);
            let text = set.await.unwrap_err();
            assert_eq!(rig.status().await["sleep"]["error"], text);
            let worker = rig.module.worker();
            let none = worker.save_key(&rig.env, "sleep_minutes", Value::Null);
            none.unwrap();
            assert!(worker.apply_choice(&rig.op(), Choice::Sleep));
            let sleep = json!({"available": true, "minutes": null, "error": ""});
            assert_eq!(rig.status().await["sleep"], sleep);
            rig.unload().await;
        });
    }

    #[test]
    fn writes_the_sleep_time_only_where_it_differs_and_rarely_to_a_sleeping_pad() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let set = |minutes: i64| rig.call("controller_set_sleep_time", vec![json!(minutes)]);
            let status = set(30).await.unwrap();
            let sleep = json!({"available": true, "minutes": 30, "error": ""});
            assert_eq!(status["sleep"], sleep);
            assert_eq!(rig.writes(), ["left sleep=30", "right sleep=30"]);
            rig.seconds(400).await;
            assert!(rig.writes().is_empty());
            // a pad that comes back with its own time
            rig.state().hw.pads[1].sleep = 10;
            rig.module.controller_event();
            rig.seconds(1).await;
            assert_eq!(rig.writes(), ["right sleep=30"]);
            // one that sleeps loses the write; the other one is still looked after
            rig.state().hw.pads[0].asleep = true;
            rig.state().hw.pads[1].sleep = 10;
            rig.module.controller_event();
            rig.seconds(1200).await;
            let writes = rig.writes();
            let tries = writes.iter().filter(|w| *w == "left sleep=30").count();
            assert!((2..=14).contains(&tries), "{tries}");
            assert_eq!(rig.hw().pads[1].sleep, 30);
            let text = "The controllers have not confirmed the sleep time yet. Companion tries again when they respond.";
            assert_eq!(rig.status().await["sleep"]["error"], text);
            assert_eq!(set(5).await.unwrap_err(), text);
            rig.state().hw.pads[0].asleep = false;
            rig.seconds(10).await;
            assert_eq!(rig.hw().pads.map(|pad| pad.sleep), [5, 5]);
            assert_eq!(rig.status().await["sleep"]["error"], "");
            rig.unload().await;
        });
    }

    #[test]
    fn ends_a_test_and_looks_at_the_pads_after_a_wake() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            let test = rig
                .call("controller_start_diagnostics", vec![])
                .await
                .unwrap();
            rig.env.clock.sleep_until(Some(Duration::from_secs(900)));
            rig.state().hw.pads[0].bypass = false;
            rig.seconds(6).await;
            assert_eq!(rig.state().bypass(), [true, false]);
            let token = vec![test["token"].clone()];
            let test = rig.call("controller_get_diagnostics", token).await.unwrap();
            assert_eq!(test["active"], false);
            rig.unload().await;
        });
    }
}

mod maintenance {
    use super::*;

    #[test]
    fn brings_every_choice_back_when_it_ends() {
        run(async {
            let rig = Rig::new();
            let module = rig.module.clone();
            let core = crate::inputplumber::tests::core_of(&rig.env, Name::Controller, module);
            core.start().await;
            rig.choose("combined").await.unwrap();
            rig.call("controller_set_sleep_time", vec![json!(30)])
                .await
                .unwrap();
            for pause in [1, 300] {
                let maintenance = core.maintenance().await.unwrap();
                rig.state().reads.clear();
                rig.seconds(pause).await;
                assert!(
                    rig.state().reads.is_empty(),
                    "nothing talks to the pads meanwhile"
                );
                for pad in &mut rig.state().hw.pads {
                    (pad.bypass, pad.sleep) = (false, 10);
                }
                drop(maintenance);
                rig.seconds(6).await;
                assert_eq!(rig.state().bypass(), [true, true]);
                assert_eq!(rig.hw().pads.map(|pad| pad.sleep), [30, 30]);
                assert_eq!(rig.status().await["error"], "");
            }
            assert!(rig.env.diag.find("monitor_failed").is_none());
            core.unload().await;
            assert_eq!(rig.state().bypass(), [false, false]);
        });
    }

    #[test]
    fn refuses_work_that_began_before_it() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            rig.choose("left").await.unwrap();
            let old = rig.op();
            let worker = rig.module.worker();
            rig.writes();
            rig.env.shared.pause();
            assert!(worker.select(&old, Some("combined")).is_err());
            rig.env.shared.resume();
            assert!(worker.select(&old, Some("combined")).is_err());
            assert!(rig.writes().is_empty());
            rig.unload().await;
        });
    }
}

mod diagnostics {
    use super::*;

    async fn begin(rig: &Rig) -> Vec<Value> {
        let (token, active) = start(rig).await;
        assert!(active);
        token
    }

    /// The token, and whether the test still runs: one whose pad is gone at once may be over before the answer.
    async fn start(rig: &Rig) -> (Vec<Value>, bool) {
        let test = rig.call("controller_start_diagnostics", vec![]).await;
        let test = test.unwrap();
        (vec![test["token"].clone()], test["active"] == true)
    }

    /// The test reads in a thread of its own.
    fn finished(rig: &Rig) {
        let worker = rig.module.worker();
        let thread = worker.capture_thread.lock().unwrap().take();
        thread.unwrap().join().unwrap();
    }

    #[test]
    fn end_without_their_panel_and_after_30_seconds() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let token = begin(&rig).await;
            rig.env.clock.advance(Duration::from_secs(4));
            let read = |token: &Vec<Value>| rig.call("controller_get_diagnostics", token.clone());
            let test = read(&token).await.unwrap();
            assert_eq!(test["active"], false);
            assert_eq!(test["reason"], "lease_expired");
            finished(&rig);
            let token = begin(&rig).await;
            for _ in 0..14 {
                rig.env.clock.advance(Duration::from_secs(2));
                assert_eq!(read(&token).await.unwrap()["active"], true);
            }
            rig.env.clock.advance(Duration::from_secs(2));
            assert_eq!(read(&token).await.unwrap()["reason"], "completed");
            finished(&rig);
            rig.unload().await;
        });
    }

    #[test]
    fn say_why_they_ended_also_when_nobody_asked_meanwhile() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            for (seconds, reason) in [(3, "lease_expired"), (30, "completed")] {
                let token = begin(&rig).await;
                rig.env.clock.advance(Duration::from_secs(seconds));
                finished(&rig);
                let test = rig.call("controller_get_diagnostics", token).await.unwrap();
                assert_eq!(test["reason"], reason);
            }
            rig.unload().await;
        });
    }

    #[test]
    fn count_the_reports_of_the_last_second() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let token = begin(&rig).await;
            rig.env.clock.advance(Duration::from_secs(2));
            let now = rig.env.clock.now();
            let worker = rig.module.worker();
            if let Some(test) = worker.capture.lock().unwrap().as_mut() {
                test.physical.reports = 3;
                let ago = [1001, 1000, 1].map(|ms| now - Duration::from_millis(ms));
                test.physical.times = ago.into();
            }
            let test = rig.call("controller_get_diagnostics", token).await.unwrap();
            assert_eq!(test["physical"]["received"], true);
            assert_eq!(test["physical"]["rate_hz"], 2.0);
            assert_eq!(test["virtual"]["received"], false);
            assert_eq!(test["virtual"]["rate_hz"], Value::Null);
            rig.unload().await;
        });
    }

    #[test]
    fn give_the_battery_levels_they_read() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let mut packet = vec![0; 64];
            packet[..3].copy_from_slice(&[0x04, 0x3c, 0x74]);
            (packet[5], packet[7]) = (40, 41);
            rig.state().packets = [Ok(packet), Err(ctl_err("gone"))].into();
            start(&rig).await;
            finished(&rig);
            let levels = || rig.call("battery_get_controller_levels", vec![]);
            let read = levels().await.unwrap();
            assert_eq!((&read["left"], &read["right"]), (&json!(40), &json!(41)));
            rig.env.clock.advance(Duration::from_secs(15));
            assert_eq!(levels().await.unwrap()["left"], 85, "too old");
            rig.unload().await;
        });
    }

    #[test]
    fn are_read_and_stopped_only_with_their_token() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let text = "This controller test is no longer available.";
            let first = begin(&rig).await;
            let second = begin(&rig).await;
            assert_ne!(first, second);
            for rpc in ["controller_get_diagnostics", "controller_stop_diagnostics"] {
                for wrong in [first.clone(), vec![json!("")], vec![json!(1)], vec![]] {
                    assert_eq!(rig.call(rpc, wrong).await.unwrap_err(), text);
                }
            }
            assert_eq!(rig.status().await["diagnostics_active"], true);
            let test = rig
                .call("controller_stop_diagnostics", second)
                .await
                .unwrap();
            assert_eq!(test["active"], false);
            assert_eq!(test["reason"], "stopped");
            assert_eq!(rig.status().await["diagnostics_active"], false);
            rig.unload().await;
        });
    }

    #[test]
    fn log_a_lost_stream_and_end_with_the_module() {
        run(async {
            let rig = Rig::new();
            rig.start().await;
            let mut good = vec![0; 64];
            good[..3].copy_from_slice(&[0x04, 0x3c, 0x74]);
            let gone = ctl_err("The controller disconnected.");
            rig.state().packets = [Ok(good), Ok(vec![1, 2]), Err(gone)].into();
            let (token, _) = start(&rig).await;
            finished(&rig);
            let test = rig.call("controller_get_diagnostics", token).await.unwrap();
            assert_eq!(test["reason"], "unavailable");
            assert_eq!(test["physical"]["reports"], 1);
            assert_eq!(test["physical"]["invalid_reports"], 1);
            let text = "The controller disconnected.";
            assert_eq!(test["physical"]["error"], text);
            let text =
                "Steam readings are available only while Steam sees a Steam Deck controller.";
            assert_eq!(test["virtual"]["error"], text);
            let records = rig.env.diag.records();
            let streams: Vec<_> = records
                .iter()
                .filter(|r| r["event"] == "diagnostics_stream")
                .map(|r| r["context"].clone())
                .collect();
            assert_eq!(streams.len(), 2, "{streams:?}");
            assert_eq!(streams[0]["source"], "virtual");
            assert_eq!(streams[0]["reason"], "endpoint_unavailable");
            assert_eq!(streams[1]["source"], "physical");
            assert_eq!(streams[1]["stage"], "read");
            begin(&rig).await;
            rig.unload().await;
            let worker = rig.module.worker();
            assert!(worker.capture_thread.lock().unwrap().is_none());
            let refused = rig.call("controller_start_diagnostics", vec![]).await;
            assert_eq!(refused.unwrap_err(), "Controller support is stopped.");
        });
    }
}

#[test]
fn the_module_turned_off_and_on_again_has_its_choices_back() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.choose("combined").await.unwrap();
        let sleep = vec![json!(30)];
        rig.call("controller_set_sleep_time", sleep).await.unwrap();
        let dpi = vec![json!(1800)];
        rig.call("controller_set_mouse_dpi", dpi).await.unwrap();
        let saved = rig.module.resume(rig.op()).await.unwrap();
        assert_eq!(
            json!(saved),
            json!({"source": "combined", "sleep": 30, "dpi": 1800})
        );
        rig.withdraw().await.unwrap();
        assert_eq!(rig.state().bypass(), [false, false]);
        assert_eq!(rig.status().await["mouse"]["dpi"], Value::Null);
        assert_eq!(rig.hw().dpi, "1800", "the controllers keep it");
        rig.state().hw.dpi = "500".into();
        rig.module.restore(rig.op(), saved).await.unwrap();
        assert_eq!(rig.state().bypass(), [true, true]);
        assert_eq!(rig.hw().dpi, "1800");
        assert_eq!(rig.hw().pads.map(|pad| pad.sleep), [30, 30]);

        // what a damaged file could hold is not sent to the pads
        rig.writes();
        let odd = json!({"source": "system", "sleep": 7, "dpi": 700});
        let odd = odd.as_object().unwrap().clone();
        rig.module.restore(rig.op(), odd).await.unwrap();
        assert!(rig.writes().is_empty());
        rig.unload().await;
    });
}

#[test]
fn a_choice_the_pads_have_not_confirmed_is_back_but_one_they_cannot_have_is_not() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        let saved = json!({"source": "system", "sleep": 30});
        let saved = saved.as_object().unwrap();
        let restore = || rig.module.restore(rig.op(), saved.clone());
        rig.state().hw.pads[0].asleep = true;
        restore().await.unwrap();
        assert_eq!(rig.status().await["sleep"]["minutes"], 30);
        rig.state().physical = None;
        let text = "These controllers do not offer a sleep timer.";
        assert_eq!(restore().await.unwrap_err().message(), text);
        rig.unload().await;
    });
}

#[test]
fn the_module_is_for_a_go_2_and_a_go_1_with_the_kernel_driver() {
    run(async {
        for (console, controller_driver, ours) in [
            (Some(Console::Go2), false, true),
            (Some(Console::Go1), true, true),
            (Some(Console::Go1), false, false),
            (Some(Console::GoS), true, false),
            (None, true, false),
        ] {
            let rig = Rig::new();
            rig.module.worker().lock().console = None;
            let device = Device {
                console,
                controller_driver,
                ..Device::default()
            };
            let applicable = rig.module.applicable(&rig.env, &device).await;
            assert_eq!(applicable.unwrap(), ours, "{console:?} {controller_driver}");
            let known = rig.module.worker().lock().console;
            assert_eq!(known, console.filter(|_| ours));
        }
    });
}

#[test]
fn the_status_is_kept_for_5_seconds() {
    run(async {
        let rig = Rig::new();
        let worker = rig.module.worker();
        let left = || {
            let status = worker.status(&rig.op(), false).unwrap();
            status["imu"]["actual"]["left"].clone()
        };
        assert_eq!(left(), false);
        rig.state().hw.pads[0].bypass = true;
        tokio::time::advance(Duration::from_millis(4999)).await;
        assert_eq!(left(), false);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(left(), true);
    });
}

#[test]
fn the_battery_level_of_one_pad_is_enough() {
    let read = |left: Value, right: Value| {
        let sample = json!({"battery_left": left, "battery_right": right});
        let result = battery_result(Some(&sample), "");
        (result["available"] == true, result["reason"] == "")
    };
    assert_eq!(read(json!(40), json!(41)), (true, true));
    assert_eq!(read(json!(40), Value::Null), (true, true));
    assert_eq!(read(Value::Null, json!(41)), (true, true));
    assert_eq!(read(Value::Null, Value::Null), (false, false));
}

#[test]
fn a_bypass_changes_only_from_the_value_it_was_planned_for() {
    let rig = Rig::new();
    let (hw, op) = (FakeHw(rig.state.clone()), rig.op());
    let pads = Pads::open(&hw, &op, Console::Go2).unwrap();
    // One late reply is not another value.
    rig.state().hw.pads[0].stale = ["true".to_owned()].into();
    pads.change("left", false, true).unwrap();
    assert_eq!(rig.writes(), ["left=true"]);
    // Somebody else was faster.
    let text = "IMU bypass changed before the operation; no setting was written.";
    let refused = pads.change("left", false, true).unwrap_err();
    assert_eq!(refused.message(), text);
    assert!(rig.writes().is_empty());
}

#[test]
fn a_sleep_time_is_a_plain_number_of_three_digits_at_most() {
    for reply in ["+45", "0045", "45x"] {
        let rig = Rig::new();
        for pad in &mut rig.state().hw.pads {
            pad.stale = [reply, reply].map(str::to_owned).into();
        }
        let hw = FakeHw(rig.state.clone());
        assert!(apply_sleep(&hw, &rig.op(), Console::Go2, 45).unwrap());
        let written = ["left sleep=45", "right sleep=45"];
        assert_eq!(rig.writes(), written, "{reply}");
    }
}

#[test]
fn nothing_is_written_to_the_mouse_until_a_sensitivity_is_chosen_and_then_only_where_it_differs() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        rig.module.controller_event();
        rig.seconds(400).await;
        let mouse = json!({"available": true, "dpi": null, "switch": "gamepad", "error": ""});
        assert_eq!(rig.status().await["mouse"], mouse);
        assert!(rig.writes().is_empty());
        let set = |dpi: i64| rig.call("controller_set_mouse_dpi", vec![json!(dpi)]);
        let status = set(1200).await.unwrap();
        assert_eq!(status["mouse"]["dpi"], 1200);
        assert_eq!(rig.writes(), ["dpi=1200"]);
        set(1200).await.unwrap();
        rig.seconds(400).await;
        assert!(rig.writes().is_empty());
        // the receiver comes back with its own value, also after a restart of the plugin
        rig.state().hw.dpi = "800".into();
        rig.module.controller_event();
        rig.seconds(1).await;
        assert_eq!(rig.writes(), ["dpi=1200"]);
        rig.state().hw.dpi = "500".into();
        let rig = rig.restart().await;
        rig.seconds(6).await;
        assert_eq!(rig.hw().dpi, "1200");
        rig.unload().await;
    });
}

#[test]
fn a_mouse_sensitivity_that_is_not_confirmed_is_saved_said_and_tried_again() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        for (answer, text) in [
            (
                "800",
                "The controllers have not confirmed the mouse sensitivity yet. Companion tries again when they respond.",
            ),
            (
                "0800x",
                "The controller returned an invalid mouse sensitivity.",
            ),
        ] {
            rig.state().dpi_deaf = true;
            rig.state().hw.dpi = answer.into();
            let refused = rig.call("controller_set_mouse_dpi", vec![json!(1800)]);
            assert_eq!(refused.await.unwrap_err(), text);
            let mouse = rig.status().await["mouse"].clone();
            assert_eq!(
                (&mouse["dpi"], &mouse["error"]),
                (&json!(1800), &json!(text))
            );
            rig.state().dpi_deaf = false;
            rig.state().hw.dpi = "800".into();
            rig.seconds(11).await;
            assert_eq!(rig.hw().dpi, "1800");
            assert_eq!(rig.status().await["mouse"]["error"], "");
        }
        rig.unload().await;
    });
}

/// Whether the attributes exist while the switch is at FPS is not known: without them nothing fails or is lost.
#[test]
fn a_driver_without_the_mouse_mode_is_no_error_and_keeps_the_choice() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        let set = |dpi: i64| rig.call("controller_set_mouse_dpi", vec![json!(dpi)]);
        set(1200).await.unwrap();
        rig.writes();
        rig.state().switch = None;
        rig.module.controller_event();
        rig.seconds(300).await;
        let status = rig.status().await;
        let mouse = json!({"available": false, "dpi": 1200, "switch": null, "error": ""});
        assert_eq!(status["mouse"], mouse);
        assert_eq!(
            (&status["error"], &status["available"]),
            (&json!(""), &json!(true))
        );
        let refused = set(500).await.unwrap_err();
        assert_eq!(
            refused,
            "The controllers do not offer a mouse sensitivity now."
        );
        assert!(rig.writes().is_empty());
        // turned off and on meanwhile
        let saved = rig.module.resume(rig.op()).await.unwrap();
        rig.withdraw().await.unwrap();
        rig.module.restore(rig.op(), saved).await.unwrap();
        assert!(rig.writes().is_empty());
        rig.state().switch = Some("gamepad");
        rig.state().hw.dpi = "800".into();
        rig.module.controller_event();
        rig.seconds(1).await;
        assert_eq!(rig.writes(), ["dpi=1200"]);
        rig.unload().await;
    });
}

#[test]
fn the_position_of_the_switch_is_read_again_after_an_event_of_the_controllers() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        let position = || async {
            let status = rig.call("controller_get_status", vec![]).await.unwrap();
            status["mouse"]["switch"].clone()
        };
        assert_eq!(position().await, "gamepad");
        for (read, shown) in [("fps", "fps"), ("unknown", "unknown"), ("?", "unknown")] {
            rig.state().switch = Some(read);
            rig.module.controller_event();
            assert_eq!(position().await, shown);
        }
        rig.unload().await;
    });
}

#[test]
fn a_firmware_update_is_told_when_there_is_no_controller() {
    let batteries = fresh_batteries(&env(&Scratch::go2()), Console::Go2);
    assert_eq!(batteries["available"], false);
    let text = "The supported Legion Go controller is unavailable.";
    assert_eq!(batteries["reason"], text);
}

#[test]
fn the_time_the_console_slept_makes_battery_levels_old() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        let levels = || rig.call("battery_get_controller_levels", vec![]);
        assert_eq!(levels().await.unwrap()["left"], 85);
        rig.state().battery = 20;
        rig.env.clock.sleep_until(Some(Duration::from_secs(15)));
        assert_eq!(levels().await.unwrap()["left"], 20);
        rig.unload().await;
    });
}

#[test]
fn battery_levels_are_kept_15_seconds_and_a_firmware_update_reads_them_anew() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        let levels = || rig.call("battery_get_controller_levels", vec![]);
        let expected = json!({
            "available": true, "left": 85, "right": 85,
            "connection_left": "attached", "connection_right": "detached", "reason": "",
        });
        assert_eq!(levels().await.unwrap(), expected);
        rig.state().battery = 20;
        rig.env.clock.advance(Duration::from_secs(14));
        assert_eq!(levels().await.unwrap()["left"], 85);
        let hw = FakeHw(rig.state.clone());
        let fresh = || read_batteries(&hw, &rig.env, Console::Go2);
        rig.env.shared.pause();
        assert_eq!(fresh()["left"], 20);
        rig.env.shared.resume();
        rig.env.clock.advance(Duration::from_secs(1));
        assert_eq!(levels().await.unwrap()["left"], 20);
        rig.state().physical = None;
        assert_eq!(fresh()["available"], false);
        let text = "The supported Legion Go controller is unavailable.";
        assert_eq!(fresh()["reason"], text);
        rig.unload().await;
    });
}

/// The same report for as long as it is read.
struct Pressed(Vec<u8>);

impl PacketReader for Pressed {
    fn read_packet(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, Error> {
        std::thread::sleep(Duration::from_millis(1));
        Ok(Some(self.0.clone()))
    }
}

#[test]
fn a_new_button_mapping_waits_for_the_release_but_not_for_good() {
    let rig = Rig::new();
    let hw = FakeHw(rig.state.clone());
    let released =
        |ms| released_within(&hw, &rig.env.root, Console::Go2, Duration::from_millis(ms));
    let report = |at: usize, bits: u8| {
        let mut packet = vec![0; 64];
        packet[..3].copy_from_slice(&[0x04, 0x3c, 0x74]);
        packet[at] = bits;
        packet
    };
    let lost = Err(ctl_err("gone"));
    for (packets, left) in [
        (
            vec![
                Ok(report(20, 0x10)),
                Ok(vec![4]),
                Ok(report(21, 0x20)),
                Ok(report(20, 0)),
                Ok(report(20, 8)),
            ],
            1,
        ),
        // another button is no reason to wait, and silent or lost pads neither
        (vec![Ok(report(20, 0xe7)), Ok(report(20, 8))], 1),
        (vec![Ok(report(21, 0x40))], 0),
        (vec![Ok(report(21, 0x40)), lost, Ok(report(20, 8))], 1),
    ] {
        rig.state().packets = packets.into();
        assert!(released(60_000));
        assert_eq!(rig.state().packets.len(), left);
    }
    let path = rig.state().physical.as_ref().unwrap().path.clone();
    for (packet, wanted) in [(report(20, 8), false), (vec![4], true)] {
        rig.state()
            .streams
            .insert(path.clone(), Box::new(Pressed(packet)));
        assert_eq!(released(50), wanted);
    }
    rig.state().shut = Some("/dev/hidraw0");
    assert!(released(60_000));
    rig.state().physical = None;
    assert!(released(60_000));
}

#[test]
fn only_hidraw_nodes_with_a_number_count_and_each_console_has_its_virtual_pad() {
    for (name, node) in [
        ("hidraw0", true),
        ("hidraw12", true),
        ("hidraw", false),
        ("hidraw1a", false),
        ("hiddev0", false),
    ] {
        assert_eq!(super::hw::is_hidraw_name(name), node, "{name}");
    }
    let go2 = Some((0x12FB, "Legion Go 2 Controller"));
    assert_eq!(super::hw::virtual_target(Console::Go2), go2);
    let go1 = Some((0x12FE, "Legion Go Controller"));
    assert_eq!(super::hw::virtual_target(Console::Go1), go1);
    assert_eq!(super::hw::virtual_target(Console::GoS), None);
}

#[test]
fn bad_arguments_are_refused() {
    run(async {
        let rig = Rig::new();
        rig.start().await;
        for bad in [json!("up"), json!(1), Value::Null] {
            let refused = rig.call("controller_set_gyro_source", vec![bad]).await;
            assert_eq!(refused.unwrap_err(), "Unknown motion source.");
        }
        for bad in [json!(7), json!("5"), json!(true), json!(5.0), Value::Null] {
            let refused = rig.call("controller_set_sleep_time", vec![bad]).await;
            assert_eq!(refused.unwrap_err(), "Unsupported controller sleep time.");
        }
        for bad in [json!(700), json!("800"), json!(800.0), Value::Null] {
            let refused = rig.call("controller_set_mouse_dpi", vec![bad]).await;
            assert_eq!(refused.unwrap_err(), "Unsupported mouse sensitivity.");
        }
        assert!(rig.writes().is_empty());
        rig.unload().await;
    });
}

#[test]
fn a_finger_is_on_the_touchpad_only_with_both_axes() {
    for (x, y, touching) in [
        (0, 0, false),
        (0, 512, false),
        (512, 0, false),
        (512, 256, true),
    ] {
        let mut packet = [0; 64];
        packet[..3].copy_from_slice(&[0x04, 0x3c, 0x74]);
        packet[26..28].copy_from_slice(&u16::to_be_bytes(x));
        packet[28..30].copy_from_slice(&u16::to_be_bytes(y));
        let at = |axis: u16| touching.then(|| f64::from(axis) / 1024.0);
        let expected = json!({
            "x": at(x), "y": at(y), "is_touching": touching, "raw_x": x, "raw_y": y,
        });
        let read = parse_physical_report(&packet).unwrap();
        assert_eq!(read["touchpad"], expected);
    }
}

#[test]
fn packets_and_filters_read_as_in_2_5_0() {
    let packets = vectors("controller_packets");
    assert!(packets.iter().any(|p| p["physical"].is_object()));
    assert!(packets.iter().any(|p| p["virtual"].is_object()));
    for case in packets {
        let hex = case["packet"].as_str().unwrap();
        let byte = |at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
        let packet: Vec<u8> = (0..hex.len()).step_by(2).map(byte).collect();
        let read = |parsed: Option<Value>| parsed.unwrap_or(Value::Null);
        assert_eq!(read(parse_physical_report(&packet)), case["physical"]);
        assert_eq!(read(parse_virtual_report(&packet)), case["virtual"]);
    }
    for case in vectors("controller_filters") {
        let source = case["source"].as_str().unwrap();
        assert_eq!(json!(desired_filters(source)), case["desired"]);
        let filters = filter_map(&case["filters"]).unwrap();
        assert_eq!(json!(imu_values(&filters, NODE)), case["imu"]);
    }
}
