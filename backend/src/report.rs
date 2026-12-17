// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The device report: what a bug report needs, saved on the user's Desktop, without names or serial numbers.
//! [`collect`] writes its text, [`save`] the file.

mod collect;
mod ec;
pub(crate) mod logs;
mod program;
mod save;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use dk::rpc::ok;
use dk::{Error, Value, json};
use tokio::sync::watch;
use tokio::time::timeout;

use crate::core::{Account, Core, Env, Name, Source};
use collect::{Context, Facts, System, Tools};

/// After this no further section starts.
const COLLECT_LIMIT: Duration = Duration::from_secs(15);
/// How long a call waits for the text. What still runs then goes on, and the next call waits for the same one.
const CALL_LIMIT: Duration = Duration::from_secs(20);
/// How long a module may take to say how it is.
const ASK_LIMIT: Duration = Duration::from_secs(5);

/// Work that all who ask for it while it goes on share. It ends also when nobody waits any more.
pub(crate) struct Once<T>(RefCell<Option<watch::Receiver<Option<T>>>>);

impl<T> Default for Once<T> {
    fn default() -> Self {
        Self(RefCell::default())
    }
}

impl<T: Clone + 'static> Once<Result<T, Error>> {
    /// What the running work gives, else what `work` does.
    pub async fn run(
        &self,
        work: impl Future<Output = Result<T, Error>> + 'static,
    ) -> Result<T, Error> {
        let running = self.0.borrow().clone();
        let running = running.filter(|rx| rx.has_changed().is_ok() && rx.borrow().is_none());
        let mut done = running.unwrap_or_else(|| {
            let (tx, rx) = watch::channel(None);
            *self.0.borrow_mut() = Some(rx.clone());
            tokio::task::spawn_local(async move {
                let _ = tx.send(Some(work.await));
            });
            rx
        });
        let done = done.wait_for(Option::is_some).await;
        let done = done.ok().and_then(|done| done.clone());
        done.unwrap_or_else(|| Err(Error::new("PanicException", "")))
    }
}

/// The running report.
pub struct Report {
    saving: Once<Result<Value, Error>>,
    collecting: Rc<Once<Result<String, Error>>>,
    tools: Arc<dyn Tools>,
}

impl Report {
    /// Nothing is read before the first call.
    pub fn new(_env: &Env) -> Self {
        Self {
            saving: Once::default(),
            collecting: Rc::default(),
            tools: Arc::new(System),
        }
    }

    /// `save_device_report`: reads only, ends early when [`Core::closing`] says so; calls at once share one report.
    pub async fn save(&self, core: &Rc<Core>) -> Result<Value, Error> {
        let Some(account) = core.env.account.clone() else {
            return Err(Error::refusal(
                "The console user is unknown, so the report cannot be saved.",
            ));
        };
        let (me, tools) = (core.clone(), self.tools.clone());
        let collecting = self.collecting.clone();
        let diag = core.env.diag.clone();
        self.saving
            .run(async move {
                let text = collecting.run(collected(me, tools, account.name.clone()));
                let Ok(text) = timeout(CALL_LIMIT, text).await else {
                    return Err(Error::refusal(
                        "Collecting the report took too long. Try again.",
                    ));
                };
                let text = text?;
                match dk::blocking(move || save::save(&text, &account)).await {
                    Ok(path) => Ok(ok(Some(json!({"path": path})))),
                    Err(e) => {
                        let failed = diag.event("plugin", "device_report_failed");
                        failed.warning().error(&e).log();
                        Err(match e.is_refusal() {
                            true => e,
                            false => Error::refusal(
                                "The report could not be saved in the Desktop folder.",
                            ),
                        })
                    }
                }
            })
            .await
    }
}

/// The text, from what the plugin knows and what the console says.
async fn collected(core: Rc<Core>, tools: Arc<dyn Tools>, user: String) -> Result<String, Error> {
    let deadline = Instant::now() + COLLECT_LIMIT;
    let modules = core.modules();
    let (caps, fan) = tokio::join!(
        ask(&core, &modules, Name::Tdp, "get_caps"),
        ask(&core, &modules, Name::Fan, "fan_get_state")
    );
    let device = core.device();
    let known = device.as_ref().is_some_and(|d| d.console.is_some());
    let env = &core.env;
    let context = Context {
        root: env.root.clone(),
        shared: env.shared.clone(),
        log_dir: env.root.path(crate::diag::LOG_DIR),
        facts: Facts {
            version: env.version.clone(),
            device: device.map_or(Value::Null, |device| device.status()),
            modules,
            restarts: known.then(crate::inputplumber::restart_count),
            caps,
            fan,
            user,
            decky_home: env.plugin.ancestors().nth(2).map(Into::into),
        },
        deadline,
        stop: core.closing().clone(),
        tools,
        dsdt: OnceLock::new(),
    };
    dk::blocking(move || Ok(collect::collect(&context))).await
}

/// The state a module answers `rpc` with, or why there is none. One that is off is not asked: it would only refuse.
async fn ask(
    core: &Rc<Core>,
    modules: &Value,
    name: Name,
    rpc: &'static str,
) -> Result<Value, String> {
    let module = &modules[name.as_str()];
    for (key, why) in [
        ("applicable", "the module does not apply to this console"),
        ("enabled", "the module is off"),
        ("ready", "the module is not ready"),
    ] {
        if module[key] != true {
            return Err(why.into());
        }
    }
    // boxed: the call that saves the report makes this one
    let call = Box::pin(core.call(Source::Decky, rpc, vec![]));
    let answer = timeout(ASK_LIMIT, call).await;
    match answer.map_err(|_| "timed out")? {
        Ok(mut answer) if answer["ok"] == true => Ok(answer["state"].take()),
        Ok(answer) => Err(answer["error"].as_str().unwrap_or("refused").into()),
        Err(e) => Err(collect::reason(&e)),
    }
}
