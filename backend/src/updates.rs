// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The plugin's own updates, only when the user asks; they work with every module off.

use std::path::Path;

use dk::args::Args;
use dk::rpc::{fail, ok};
use dk::update::{Channel, Config};
use dk::{Error, Map, Value};

use crate::core::{Env, not_implemented};
use crate::diag::{Diag, Key};

/// Checks and downloads of new versions.
pub struct Updates {
    updater: dk::update::Updates,
    /// Where a download goes is known.
    home: bool,
}

impl Updates {
    /// Nothing is asked of the network before the first call.
    pub fn new(env: &Env) -> Self {
        let home = env.account.as_ref().map(|a| a.home.as_path());
        let mut config = Config::new(
            "Rayekkk/LegionGo2Companion",
            "LegionGo2Companion",
            "Legion Go 2 Companion",
            &env.version,
            home.unwrap_or(Path::new("")),
        );
        config.package_name = Some("legiongo2companion".into());
        config.flags = Some(vec!["root".into()]);
        config.uid = env.account.as_ref().map(|a| a.uid);
        let diag = env.diag.clone();
        Self {
            updater: dk::update::Updates::new(config)
                .on_event(move |name, fields| log(&diag, name, &fields)),
            home: home.is_some(),
        }
    }

    /// `updates_check(channel)` and `updates_download(expected_version, channel)`.
    pub async fn call(&self, rpc: &str, args: &[Value]) -> Result<Value, Error> {
        match rpc {
            "updates_check" => {
                let (channel,): (Channel,) = Args::read(args.to_vec())?;
                Ok(answer(self.updater.check_in(channel, true).await))
            }
            "updates_download" if !self.home => Ok(fail(
                "The desktop user is unavailable; the file cannot be saved safely.",
                None,
            )),
            "updates_download" => {
                let (version, channel): (String, Channel) = Args::read(args.to_vec())?;
                Ok(answer(self.updater.download_from(channel, &version).await))
            }
            _ => Err(not_implemented(rpc)),
        }
    }

    /// The plugin stops: running requests end and nothing is saved afterwards.
    pub async fn close(&self) {
        self.updater.close();
    }
}

/// The updater's fields are the state; a failure is only its error (the panel keeps its last good check beside it).
fn answer(view: Value) -> Value {
    let Value::Object(mut fields) = view else {
        return view;
    };
    match fields.shift_remove("ok") {
        Some(Value::Bool(true)) => ok(Some(Value::Object(fields))),
        _ => fail(
            fields
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            None,
        ),
    }
}

/// No path and no error text.
fn log(diag: &Diag, name: &str, fields: &Map<String, Value>) {
    let text = |key: &str| fields.get(key).and_then(Value::as_str);
    let outcome = text("outcome").unwrap_or_default();
    let failed = outcome == "failed";
    let action = match (name, failed) {
        ("check", false) => "release_check_finished",
        ("check", true) => "release_check_failed",
        (_, false) => "download_finished",
        (_, true) => "download_failed",
    };
    let event = diag
        .event("updates", action)
        .with(Key::Outcome, outcome)
        .with(
            Key::DurationMs,
            fields.get("duration_ms").and_then(Value::as_f64),
        )
        .with(Key::Version, text("latest").or_else(|| text("version")))
        .with(Key::Stage, text("stage"))
        .repeat();
    if failed { event.warning() } else { event }.log();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testing::{Scratch, env, run};
    use dk::json;

    #[test]
    fn the_updaters_fields_are_the_state_and_a_failure_only_its_error() {
        assert_eq!(
            answer(json!({"ok": true, "latest_version": "3.0.1", "size": 5})),
            json!({"ok": true, "state": {"latest_version": "3.0.1", "size": 5}})
        );
        assert_eq!(
            answer(
                json!({"ok": false, "error": "GitHub is unavailable.", "current_version": "3.1.0"})
            ),
            json!({"ok": false, "error": "GitHub is unavailable."})
        );
    }

    #[test]
    fn a_download_needs_the_desktop_user() {
        run(async {
            let mut env = env(&Scratch::new());
            env.account = None;
            let updates = Updates::new(&env);
            let args = [json!("3.0.1"), json!("stable")];
            let answer = updates.call("updates_download", &args).await;
            assert_eq!(
                answer.unwrap()["error"],
                "The desktop user is unavailable; the file cannot be saved safely."
            );
        });
    }

    /// Nothing is asked of the network any more.
    #[test]
    fn after_a_stop_every_call_says_so() {
        run(async {
            let updates = Updates::new(&env(&Scratch::new()));
            updates.close().await;
            let stopping = json!({"ok": false, "error": dk::update::CANCELLED});
            for channel in ["stable", "beta"] {
                let check = updates.call("updates_check", &[json!(channel)]).await;
                assert_eq!(check.unwrap(), stopping);
                let args = [json!("3.0.1"), json!(channel)];
                let download = updates.call("updates_download", &args).await;
                assert_eq!(download.unwrap(), stopping);
            }
            let unknown = updates.call("updates_check", &[json!("nightly")]).await;
            assert_eq!(unknown.unwrap_err().name(), dk::args::BAD_ARGUMENTS);
        });
    }

    #[test]
    fn a_failed_check_is_a_warning_with_its_stage() {
        let env = env(&Scratch::new());
        let fields = json!({"duration_ms": 12.5, "outcome": "failed", "stage": "network"});
        log(&env.diag, "check", fields.as_object().unwrap());
        let record = env.diag.find("release_check_failed").unwrap();
        assert_eq!(record["level"], "warning");
        assert_eq!(record["context"]["stage"], "network");
        assert_eq!(record["context"]["duration_ms"], 12.5);
        let fields = json!({"duration_ms": 1.0, "outcome": "ok", "latest": "3.0.1"});
        log(&env.diag, "check", fields.as_object().unwrap());
        let record = env.diag.find("release_check_finished").unwrap();
        assert_eq!(record["context"]["version"], "3.0.1");
    }
}
