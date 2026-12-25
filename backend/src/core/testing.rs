// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! What tests of the core and of every module start from: a folder in the place of `/`, a clock moved by hand, an
//! [`Env`] over both, and a module that records what the core does with it.

pub mod random;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dk::{Error, Map, Value, json};

use super::work::{Kind, Op, Stop};
use super::{Account, Clock, Core, Device, Env, Fut, Module, Name, Root};
use crate::diag::Diag;

/// A folder of its own for each test, removed afterwards.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("companion-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("plugins/LegionGo2Companion")).unwrap();
        Self(path)
    }

    /// With the DMI of the Legion Go 2 (83N0).
    pub fn go2() -> Self {
        let root = Self::new();
        for (name, value) in [
            ("sys_vendor", "LENOVO"),
            ("product_name", "83N0"),
            ("product_version", "Legion Go 8ASP2"),
            ("product_family", "Legion Go 8ASP2"),
            ("board_name", "LNVNB161216"),
        ] {
            root.write(&format!("sys/class/dmi/id/{name}"), &format!("{value}\n"));
        }
        root
    }

    pub fn root(&self) -> Root {
        Root::at(&self.0)
    }

    /// Write a file and the folders above it.
    pub fn write(&self, path: &str, content: &str) {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    pub fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.0.join(path)).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether a program that has `path` in its command line still runs.
#[cfg(target_os = "linux")]
pub fn in_use(path: &std::path::Path) -> bool {
    let path = path.to_str().unwrap();
    std::fs::read_dir("/proc").unwrap().flatten().any(|entry| {
        let line = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        String::from_utf8_lossy(&line).contains(path)
    })
}

/// This test program with only the ignored test `name`: for what reads the environment or ends the process.
#[cfg(unix)]
pub fn alone(name: &str) -> std::process::Command {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", name, "--ignored", "--nocapture"]);
    command
}

/// Who owns the test's home folder: never root, as on a console.
#[cfg(unix)]
fn home_owner(home: &std::path::Path) -> (u32, u32) {
    let me = nix::unistd::geteuid();
    if me.is_root() {
        std::os::unix::fs::chown(home, Some(1000), Some(1000)).unwrap();
        return (1000, 1000);
    }
    (me.as_raw(), nix::unistd::getegid().as_raw())
}

#[cfg(not(unix))]
fn home_owner(_home: &std::path::Path) -> (u32, u32) {
    (1000, 1000)
}

/// An [`Env`] over `root` with a fake clock; [`Diag::records`] has what was logged.
pub fn env(root: &Scratch) -> Env {
    let clock = Clock::fake();
    let home = root.0.join("home/deck");
    std::fs::create_dir_all(&home).unwrap();
    let (uid, gid) = home_owner(&home);
    Env {
        diag: Diag::new(&root.root(), &clock),
        root: root.root(),
        clock,
        settings: root.0.join("settings"),
        plugin: root.0.join("plugins/LegionGo2Companion"),
        version: "3.1.0".into(),
        account: Some(Account {
            name: "deck".into(),
            home,
            uid,
            gid,
        }),
        emit: Arc::new(|_, _| {}),
        power_preset: Arc::default(),
        shared: Arc::default(),
    }
}

/// An [`Op`] of `module` as the core would pass it, and the signal that stops it.
pub fn op(env: &Env, module: Name, kind: Kind) -> (Op, Stop) {
    let stop = Stop::default();
    (Op::new(env, module, kind, &stop), stop)
}

/// Run an async test as the plugin runs: one thread, local tasks. Time is paused: it jumps to the next timer when
/// nothing else is left to do, so a wait of a minute takes none.
pub fn run<T>(test: impl Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, test)
}

/// The cases of `what` in testdata/vectors.json, the answers of LegionGo2Companion 2.5.0 (tests/vectors.py).
pub fn vectors(what: &str) -> Vec<Value> {
    let all: Value = serde_json::from_str(include_str!("../testdata/vectors.json")).unwrap();
    all[what].as_array().expect(what).clone()
}

/// The plugin with these modules; its events of the panel are dropped.
pub fn core(root: &Scratch, modules: fn(&Env) -> Vec<Rc<dyn Module>>) -> Rc<Core> {
    let env = env(root);
    let modules = modules(&env);
    Core::new(env, modules)
}

/// What a fake module does when a method ("start", "unload", "withdraw"... or an RPC's name) is called.
pub type Script = Rc<dyn Fn(Op, Vec<Value>) -> Fut<'static, Value>>;

/// A module that writes down what the core does: "tdp.start", "fan.call fan_get_state [...]".
pub struct Fake {
    name: Name,
    pub applies: Cell<bool>,
    pub log: Rc<RefCell<Vec<String>>>,
    pub scripts: RefCell<HashMap<&'static str, Script>>,
}

impl Fake {
    /// What to do instead of nothing.
    pub fn on<F: Future<Output = Result<Value, Error>> + 'static>(
        &self,
        method: &'static str,
        script: impl Fn(Op, Vec<Value>) -> F + 'static,
    ) {
        let script: Script = Rc::new(move |op, args| Box::pin(script(op, args)));
        self.scripts.borrow_mut().insert(method, script);
    }

    /// Fail with this text (a refusal) until [`Fake::works`].
    pub fn fails(&self, method: &'static str, text: &'static str) {
        self.on(method, move |_, _| async move { Err(Error::refusal(text)) });
    }

    pub fn works(&self, method: &'static str) {
        self.scripts.borrow_mut().remove(method);
    }

    async fn run(&self, what: &str, op: Op, args: Vec<Value>) -> Result<Value, Error> {
        let script = self.scripts.borrow().get(what).cloned();
        let name = self.name.as_str();
        self.log.borrow_mut().push(format!("{name}.{what}"));
        match script {
            Some(script) => script(op, args).await,
            None => Ok(Value::Null),
        }
    }
}

impl Module for Fake {
    fn applicable<'a>(&'a self, _env: &'a Env, _device: &'a Device) -> Fut<'a, bool> {
        Box::pin(async { Ok(self.applies.get()) })
    }
    fn start(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async { self.run("start", op, vec![]).await.map(drop) })
    }
    fn call(&self, op: Op, rpc: &'static str, args: Vec<Value>) -> Fut<'_, Value> {
        Box::pin(self.run(rpc, op, args))
    }
    fn closing(&self) {
        let name = self.name.as_str();
        self.log.borrow_mut().push(format!("{name}.closing"));
    }
    fn unload(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async { self.run("unload", op, vec![]).await.map(drop) })
    }
    fn uninstall(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async { self.run("uninstall", op, vec![]).await.map(drop) })
    }
    fn withdraw(&self, op: Op) -> Fut<'_, ()> {
        Box::pin(async { self.run("withdraw", op, vec![]).await.map(drop) })
    }
    fn resume(&self, op: Op) -> Fut<'_, Map<String, Value>> {
        Box::pin(async {
            let resume = self.run("resume", op, vec![]).await?;
            Ok(resume.as_object().cloned().unwrap_or_default())
        })
    }
    fn restore(&self, op: Op, resume: Map<String, Value>) -> Fut<'_, ()> {
        let args = vec![Value::Object(resume)];
        Box::pin(async { self.run("restore", op, args).await.map(drop) })
    }
}

/// The plugin with nine [`Fake`]s on a Legion Go 2.
pub struct Fakes {
    pub root: Scratch,
    pub core: Rc<Core>,
    pub log: Rc<RefCell<Vec<String>>>,
    pub modules: Vec<Rc<Fake>>,
    /// The events sent to the panel.
    pub sent: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Fakes {
    pub fn new() -> Self {
        Self::over(Scratch::go2())
    }

    /// Over the files of an earlier run.
    pub fn over(root: Scratch) -> Self {
        let log: Rc<RefCell<Vec<String>>> = Rc::default();
        let sent: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let mut env = env(&root);
        let events = sent.clone();
        env.emit = Arc::new(move |event, payload| {
            events.lock().unwrap().push((event.to_owned(), payload))
        });
        let modules: Vec<Rc<Fake>> = Name::ALL
            .map(|name| {
                Rc::new(Fake {
                    name,
                    applies: Cell::new(true),
                    log: log.clone(),
                    scripts: RefCell::default(),
                })
            })
            .to_vec();
        let dynamic = modules.iter().map(|m| m.clone() as Rc<dyn Module>);
        Self {
            core: Core::new(env, dynamic.collect()),
            root,
            log,
            modules,
            sent,
        }
    }

    /// Stop nothing, forget the process: what a restart after a crash finds.
    pub fn restart(self) -> Self {
        Self::over(self.root)
    }

    /// The saved choices before the start.
    pub fn save_choices(&self, choices: Value) {
        self.root.write(
            "settings/module_settings.json",
            &json!({"modules": choices}).to_string(),
        );
    }

    /// The saved choice of a module.
    pub fn saved(&self, name: &str) -> Value {
        let text = self.root.read("settings/module_settings.json");
        serde_json::from_str::<Value>(&text).unwrap()["modules"][name].clone()
    }

    pub fn module(&self, name: Name) -> &Fake {
        &self.modules[name as usize]
    }

    /// What the core did since the last call.
    pub fn did(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.borrow_mut())
    }

    /// Call as the panel; the state, or the error's text.
    pub async fn call(&self, rpc: &'static str, args: Vec<Value>) -> Result<Value, String> {
        let answer = self.core.call(super::Source::Decky, rpc, args).await;
        match answer {
            Ok(answer) if answer["ok"] == json!(true) => Ok(answer["state"].clone()),
            Ok(answer) => Err(answer["error"].as_str().unwrap_or_default().to_owned()),
            Err(error) => Err(error.message().to_owned()),
        }
    }

    pub async fn switch(&self, name: &str, enabled: bool) -> Result<Value, String> {
        self.call("modules_set_enabled", vec![json!(name), json!(enabled)])
            .await
    }

    /// The module's entry of the status.
    pub fn status(&self, name: &str) -> Value {
        self.core.modules()[name].clone()
    }
}
