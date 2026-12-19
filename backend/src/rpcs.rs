// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Every call of the panel and the Desktop app: its name and arguments. The core decides whether it runs and hands it
//! to the module its name belongs to, with the defaults filled in. tests/ compares this list with the panel's calls and
//! with desktop/native/rpc-methods.json.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use dk::plugin::Plugin;
use dk::rpc::Boundary;
use dk::{Value, json};

use crate::core::{Core, Source};

type Answer = Pin<Box<dyn Future<Output = Result<Value, String>>>>;
type Handler = Rc<dyn Fn(Vec<Value>) -> Answer>;

/// The calls by name, each for both frontends.
pub struct Table {
    core: Rc<Core>,
    calls: BTreeMap<&'static str, [Handler; 2]>,
}

/// All of them.
pub fn table(core: &Rc<Core>) -> Table {
    let rpc = Boundary::new(None); // the core waits for startup itself, as long as it takes
    let table = Table {
        core: core.clone(),
        calls: BTreeMap::new(),
    };
    table
        .rpc(&rpc, "modules_set_enabled", &["name", "enabled"], &[])
        .rpc(&rpc, "updates_check", &[], &[])
        .rpc(&rpc, "updates_download", &["expected_version"], &[])
        .rpc(&rpc, "save_device_report", &[], &[])
        .rpc(&rpc, "firmware_get_status", &[], &[])
        .rpc(&rpc, "firmware_check", &[], &[])
        .rpc(&rpc, "firmware_download", &[], &[])
        .rpc(&rpc, "firmware_install", &["token"], &[])
        .rpc(&rpc, "is_ready", &[], &[])
        .rpc(&rpc, "get_version", &[], &[])
        .rpc(&rpc, "get_settings", &[], &[])
        .rpc(
            &rpc,
            "get_cpu_power_controls",
            &[],
            &[("app_id", json!("")), ("ac_profile", json!(false))],
        )
        .rpc(
            &rpc,
            "set_cpu_boost",
            &["enabled"],
            &[
                ("app_id", json!("")),
                ("ac_profile", json!(false)),
                ("expected_app_id", json!(null)),
                ("stored", json!(false)),
            ],
        )
        .rpc(
            &rpc,
            "set_epp",
            &["value"],
            &[
                ("app_id", json!("")),
                ("ac_profile", json!(false)),
                ("expected_app_id", json!(null)),
                ("stored", json!(false)),
            ],
        )
        .rpc(&rpc, "get_power_source", &[], &[])
        .rpc(&rpc, "retry_extras", &[], &[])
        .rpc(&rpc, "get_extras_unlocked", &[], &[])
        .rpc(&rpc, "set_extras_unlocked", &["enabled"], &[])
        .rpc(&rpc, "set_advanced_tdp_control", &["enabled"], &[])
        .rpc(&rpc, "set_separate_battery_presets", &["enabled"], &[])
        .rpc(&rpc, "get_game_profile", &["app_id"], &[])
        .rpc(&rpc, "list_game_profiles", &[], &[])
        .rpc(
            &rpc,
            "set_game_ac_profile",
            &["app_id", "spl", "sppt", "fppt", "ac_separate"],
            &[("preset_name", json!("")), ("stored", json!(false))],
        )
        .rpc(&rpc, "delete_game_profile", &["app_id"], &[])
        .rpc(&rpc, "set_game_profile_active", &["app_id", "active"], &[])
        .rpc(&rpc, "set_plugin_enabled", &["enabled"], &[])
        .rpc(&rpc, "get_caps", &[], &[])
        .rpc(&rpc, "set_panel_active", &["active"], &[])
        .rpc(&rpc, "reapply", &[], &[])
        .rpc(&rpc, "set_active_app", &["app_id"], &[])
        .rpc(&rpc, "get_tdp_info", &[], &[])
        .rpc(&rpc, "fan_get_state", &[], &[])
        .rpc(
            &rpc,
            "fan_set_enabled",
            &["enabled"],
            &[("take_over", json!(false))],
        )
        .rpc(
            &rpc,
            "fan_save_curve",
            &["scope", "curve", "expected_revision"],
            &[],
        )
        .rpc(&rpc, "fan_save_unit", &["unit", "expected_revision"], &[])
        .rpc(
            &rpc,
            "fan_save_assignment_mode",
            &["enabled", "expected_revision"],
            &[],
        )
        .rpc(
            &rpc,
            "apply_tdp",
            &["spl", "sppt", "fppt"],
            &[
                ("app_id", json!("")),
                ("preset_name", json!("")),
                ("expected_app_id", json!(null)),
                ("stored", json!(false)),
            ],
        )
        .rpc(&rpc, "vibe_is_ready", &[], &[])
        .rpc(&rpc, "vibe_get_capabilities", &[], &[])
        .rpc(&rpc, "vibe_get_settings", &[], &[])
        .rpc(&rpc, "vibe_set_active_app", &["app_id"], &[])
        .rpc(
            &rpc,
            "vibe_set_intensity",
            &["level"],
            &[
                ("expected_app_id", json!(null)),
                ("expected_profile_id", json!(null)),
            ],
        )
        .rpc(
            &rpc,
            "vibe_set_rumble_mode",
            &["mode_idx"],
            &[
                ("expected_app_id", json!(null)),
                ("expected_profile_id", json!(null)),
            ],
        )
        .rpc(
            &rpc,
            "vibe_set_touchpad_intensity",
            &["level"],
            &[
                ("expected_app_id", json!(null)),
                ("expected_profile_id", json!(null)),
            ],
        )
        .rpc(
            &rpc,
            "vibe_set_touchpad_enabled",
            &["enabled"],
            &[
                ("expected_app_id", json!(null)),
                ("expected_profile_id", json!(null)),
            ],
        )
        .rpc(
            &rpc,
            "vibe_reset_to_default",
            &[],
            &[
                ("expected_app_id", json!(null)),
                ("expected_profile_id", json!(null)),
            ],
        )
        .rpc(&rpc, "vibe_reapply", &[], &[])
        .rpc(
            &rpc,
            "vibe_set_profile_overwrite",
            &["app_id", "enabled"],
            &[("name", json!(""))],
        )
        .rpc(&rpc, "vibe_get_driver_status", &[], &[])
        .rpc(
            &rpc,
            "vibe_test_vibration",
            &[],
            &[("duration_ms", json!(500))],
        )
        .rpc(&rpc, "display_get_state", &[], &[])
        .rpc(&rpc, "display_set_edid_fix", &["enabled"], &[])
        .rpc(&rpc, "wifi_get_status", &[], &[])
        .rpc(
            &rpc,
            "wifi_set_band_policy",
            &["mode"],
            &[("allow_unverified_scan", json!(false))],
        )
        .rpc(
            &rpc,
            "wifi_rescan_and_reconnect",
            &[],
            &[("target_band", json!("high"))],
        )
        .rpc(&rpc, "rgb_get_status", &[], &[])
        .rpc(&rpc, "rgb_set_control_enabled", &["enabled"], &[])
        .rpc(&rpc, "rgb_set_rings_enabled", &["enabled"], &[])
        .rpc(&rpc, "rgb_set_effect", &["effect"], &[])
        .rpc(&rpc, "rgb_set_color", &["hue", "saturation"], &[])
        .rpc(&rpc, "rgb_set_brightness", &["brightness"], &[])
        .rpc(&rpc, "rgb_set_speed", &["speed"], &[])
        .rpc(&rpc, "rgb_set_power_led", &["enabled"], &[])
        .rpc(&rpc, "rgb_restore_original", &[], &[])
        .rpc(&rpc, "remap_get_status", &[], &[])
        .rpc(&rpc, "remap_set_enabled", &["enabled"], &[])
        .rpc(&rpc, "remap_set_action", &["button", "action"], &[])
        .rpc(&rpc, "remap_restore_defaults", &[], &[])
        .rpc(&rpc, "battery_get_status", &[], &[])
        .rpc(&rpc, "battery_get_controller_levels", &[], &[])
        .rpc(&rpc, "battery_set_enabled", &["enabled"], &[])
        .rpc(&rpc, "battery_release_control", &[], &[])
        .rpc(&rpc, "battery_reset_charging_mode", &[], &[])
        .rpc(&rpc, "controller_get_status", &[], &[])
        .rpc(&rpc, "controller_set_gyro_source", &["source"], &[])
        .rpc(&rpc, "controller_release_control", &[], &[])
        .rpc(&rpc, "controller_set_sleep_time", &["minutes"], &[])
        .rpc(&rpc, "controller_start_diagnostics", &[], &[])
        .rpc(&rpc, "controller_get_diagnostics", &["token"], &[])
        .rpc(&rpc, "controller_stop_diagnostics", &["token"], &[])
}

impl Table {
    fn rpc(
        mut self,
        boundary: &Boundary,
        name: &'static str,
        required: &[&str],
        optional: &[(&str, Value)],
    ) -> Self {
        let handlers = [Source::Decky, Source::Desktop].map(|source| {
            let core = self.core.clone();
            handler(boundary, name, required, optional, move |args| {
                let core = core.clone();
                Box::pin(async move { core.call(source, name, args).await })
            })
        });
        self.calls.insert(name, handlers);
        self
    }

    /// Answer a call as the panel gets it, in D2; `None`: there is no such call.
    pub fn answer(&self, source: Source, name: &str, args: Vec<Value>) -> Option<Answer> {
        let handlers = self.calls.get(name)?;
        Some(handlers[source as usize](args))
    }

    /// The plugin with every call of the panel.
    pub fn register(&self, plugin: Plugin) -> Plugin {
        self.calls.iter().fold(plugin, |plugin, (name, handlers)| {
            let handler = handlers[Source::Decky as usize].clone();
            plugin.method(name, move |args| handler(args))
        })
    }

    /// The names.
    #[cfg(test)]
    pub fn names(&self) -> impl Iterator<Item = &'static str> {
        self.calls.keys().copied()
    }
}

/// dk binds a fixed number of arguments at compile time; here it is only known from the lists.
fn handler(
    boundary: &Boundary,
    name: &str,
    required: &[&str],
    optional: &[(&str, Value)],
    call: impl Fn(Vec<Value>) -> Pin<Box<dyn Future<Output = Result<Value, dk::Error>>>> + 'static,
) -> Handler {
    macro_rules! bound {
        ($($count:literal)*) => {
            match required.len() + optional.len() {
                $($count => Rc::new(boundary.wrap::<$count, _, _>(
                    name, required, optional, move |args| call(args.to_vec()),
                )),)*
                more => unreachable!("{name}: {more} arguments"),
            }
        };
    }
    bound!(0 1 2 3 4 5 6 7)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testing::{Scratch, core, run};

    #[test]
    fn unfinished_modules_say_so_and_unknown_calls_do_not_exist() {
        run(async {
            let root = Scratch::go2();
            let core = core(&root, crate::modules);
            let table = table(&core);
            assert_eq!(table.names().count(), 80);
            core.start().await;
            let answer = table.answer(Source::Decky, "save_device_report", vec![]);
            assert_eq!(answer.unwrap().await.unwrap()["ok"], json!(true));
            assert!(table.answer(Source::Desktop, "nothing", vec![]).is_none());
            let answer = table.answer(Source::Desktop, "rgb_set_color", vec![json!(1)]);
            let answer = answer.unwrap().await.unwrap();
            assert_eq!(
                answer["error"],
                "Unexpected error (TypeError). Details are in the Decky log."
            );
        });
    }

    /// With more arguments than any call takes, each is refused before the core is asked.
    #[test]
    fn the_plugin_answers_every_call_of_the_table() {
        let root = Scratch::go2();
        let table = table(&core(&root, crate::modules));
        let plugin = table.register(Plugin::new());
        for name in table.names() {
            let answer = plugin.call(name, vec![json!(null); 9]).unwrap();
            assert_eq!(answer["ok"], json!(false), "{name}: {answer}");
        }
        assert!(plugin.call("nothing", vec![]).is_err());
    }
}
