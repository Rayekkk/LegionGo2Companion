// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

mod random;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dk::{Error, Value, json};

use super::edid::*;
use super::*;
use crate::core::testing::{Scratch, env, op, run};
use crate::core::work::Kind;
use crate::core::{Console, Device, Name};

fn make_edid(cta_lum_code: Option<u8>, with_displayid: bool) -> Vec<u8> {
    let mut base = [0u8; 128];
    base[..8].copy_from_slice(&EDID_HEADER);
    let ext_count = 1 + usize::from(with_displayid);
    base[0x7E] = ext_count as u8;
    let sum: u32 = base[..0x7F].iter().map(|&b| u32::from(b)).sum();
    base[0x7F] = ((256 - (sum & 0xFF)) & 0xFF) as u8;

    let mut cta = [0u8; 128];
    cta[0] = EXT_TAG_CTA;
    if let Some(code) = cta_lum_code {
        cta[2] = 10;
        cta[4..10].copy_from_slice(&[0xE5, 0x06, 0x04, 0x00, code, 0x00]);
    } else {
        cta[2] = 4;
    }
    let csum: u32 = cta[..0x7F].iter().map(|&b| u32::from(b)).sum();
    cta[0x7F] = ((256 - (csum & 0xFF)) & 0xFF) as u8;

    let mut out = Vec::new();
    out.extend_from_slice(&base);
    out.extend_from_slice(&cta);
    if with_displayid {
        let mut did = [0u8; 128];
        did[0] = EXT_TAG_DISPLAYID;
        out.extend_from_slice(&did);
    }
    out
}

fn decode_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

#[derive(Default)]
struct FakeState {
    edid_path: Option<PathBuf>,
    safe: bool,
    inode: u64,
    /// What reading the EDID fails with.
    read_error: Option<i32>,
    gamescope: bool,
    /// What `xprop -root` says per display; empty: gamescope's one display.
    roots: Vec<(&'static str, &'static str)>,
    xprops: usize,
    /// The next EDID writes: `Some(n)` fails after n bytes.
    breaks: std::collections::VecDeque<Option<usize>>,
    /// The disk is full once the last of `breaks` was used.
    then_full: bool,
    /// The connector publishes a new file just before the next EDID write.
    swapped: bool,
    /// The module is stopped during the next EDID write.
    stop_on_write: Option<crate::core::Stop>,
    script_user: Option<ScriptUser>,
    script_code: i32,
    script_calls: usize,
    /// Done once, when the watcher asks whose display it is.
    on_owner: Option<Box<dyn FnOnce() + Send>>,
}

struct FakeHw {
    state: Arc<Mutex<FakeState>>,
}

impl FakeHw {
    fn new(edid_path: Option<PathBuf>) -> (Arc<Self>, Arc<Mutex<FakeState>>) {
        let st = Arc::new(Mutex::new(FakeState {
            edid_path,
            safe: true,
            inode: 100,
            gamescope: true,
            ..FakeState::default()
        }));
        (Arc::new(Self { state: st.clone() }), st)
    }
}

impl DisplayHw for FakeHw {
    fn gamescope_running(&self, _root: &Root) -> bool {
        self.state.lock().unwrap().gamescope
    }

    fn display_candidates(&self, _root: &Root) -> Vec<String> {
        let st = self.state.lock().unwrap();
        match st.roots.is_empty() {
            true => vec![":0".into()],
            false => st.roots.iter().map(|(d, _)| (*d).to_owned()).collect(),
        }
    }

    fn run_xprop(
        &self,
        _root: &Root,
        display: &str,
        args: &[&str],
        _timeout: Duration,
    ) -> Option<String> {
        let mut st = self.state.lock().unwrap();
        st.xprops += 1;
        if !st.roots.is_empty() {
            let root = st.roots.iter().find(|(d, _)| *d == display);
            return root.map(|(_, text)| (*text).to_owned());
        }
        let path = st.edid_path.clone()?;
        let p = path.to_string_lossy();
        if args == ["-root"] {
            Some(format!(
                "GAMESCOPE_DISPLAY_IS_EXTERNAL(CARDINAL) = 0\nGAMESCOPE_DISPLAY_EDID_PATH(UTF8_STRING) = \"{p}\"\n"
            ))
        } else {
            Some(format!(
                "GAMESCOPE_DISPLAY_EDID_PATH(UTF8_STRING) = \"{p}\"\n"
            ))
        }
    }

    fn display_owner(&self, _root: &Root, _display: &str) -> Option<u32> {
        let then = self.state.lock().unwrap().on_owner.take();
        if let Some(then) = then {
            then();
        }
        Some(1000)
    }

    fn is_safe_edid(&self, _root: &Root, _display: &str, _path: &Path) -> bool {
        self.state.lock().unwrap().safe
    }

    fn file_identity(&self, _path: &Path) -> Result<FileIdentity, Error> {
        Ok(FileIdentity {
            device: 1,
            inode: self.state.lock().unwrap().inode,
        })
    }

    fn read_edid_file(&self, path: &Path) -> Result<(Vec<u8>, FileIdentity), Error> {
        let st = self.state.lock().unwrap();
        if let Some(errno) = st.read_error {
            return Err(Error::os(Some(errno), "refused"));
        }
        let data = std::fs::read(path)?;
        Ok((
            data,
            FileIdentity {
                device: 1,
                inode: st.inode,
            },
        ))
    }

    fn overwrite_in_place(
        &self,
        path: &Path,
        expected: &[u8],
        replacement: &[u8],
        expected_id: Option<FileIdentity>,
    ) -> Result<RewriteStatus, Error> {
        let broken = {
            let mut st = self.state.lock().unwrap();
            if std::mem::take(&mut st.swapped) {
                st.inode += 1;
            }
            if let Some(stop) = st.stop_on_write.take() {
                stop.request();
            }
            let broken = st.breaks.pop_front().flatten();
            if st.then_full && st.breaks.is_empty() {
                dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
            }
            broken
        };
        let id = self.file_identity(path)?;
        if expected_id.is_some_and(|e| e != id) {
            return Ok(RewriteStatus::Changed);
        }
        if std::fs::read(path)? != expected {
            return Ok(RewriteStatus::Changed);
        }
        if let Some(n) = broken {
            let mut partial = expected.to_vec();
            partial[..n].copy_from_slice(&replacement[..n]);
            std::fs::write(path, partial)?;
            return Err(Error::os(Some(28), "No space left on device"));
        }
        std::fs::write(path, replacement)?;
        Ok(RewriteStatus::Written)
    }

    fn script_user(&self, _root: &Root, _display: &str) -> Option<ScriptUser> {
        self.state.lock().unwrap().script_user.clone()
    }

    fn script_io(&self, op: &str, user: &ScriptUser, leaf: &str, data: &[u8]) -> i32 {
        let mut st = self.state.lock().unwrap();
        st.script_calls += 1;
        if st.script_code != 0 {
            return st.script_code;
        }
        let path = user.config.join("gamescope/scripts").join(leaf);
        let done = match op {
            "write" => std::fs::write(path, data),
            _ => std::fs::remove_file(path),
        };
        i32::from(done.is_err())
    }
}

struct Rig {
    scratch: Scratch,
    env: Env,
    module: Display,
    fake: Arc<FakeHw>,
    hw: Arc<Mutex<FakeState>>,
    edid_file: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let scratch = Scratch::go2();
        scratch.write(SYSTEM_SCRIPT_REL, "-- native profile\n");
        let edid_file = scratch.0.join("gamescope-edid.bin");
        std::fs::write(&edid_file, make_edid(Some(143), true)).unwrap();
        let env = env(&scratch);
        let (hw, state) = FakeHw::new(Some(edid_file.clone()));
        Self {
            scratch,
            env,
            module: Display::with_hw(hw.clone()),
            fake: hw,
            hw: state,
            edid_file,
        }
    }

    fn op(&self, kind: Kind) -> (Op, crate::core::Stop) {
        op(&self.env, Name::Display, kind)
    }

    async fn call(&self, rpc: &'static str, args: Vec<Value>) -> Value {
        self.module
            .call(self.op(Kind::Work).0, rpc, args)
            .await
            .unwrap()
    }
}

#[test]
fn pure_edid_and_restore_action_match_2_5_0_vectors() {
    let all: Value = serde_json::from_str(include_str!("../testdata/vectors.json")).unwrap();
    let suite = &all["display_pure"];

    let full = decode_hex(suite["full_hex"].as_str().unwrap());
    let expected_stripped = decode_hex(suite["stripped_hex"].as_str().unwrap());
    assert!(valid_edid(&full));
    assert!(has_displayid(&full));
    assert_eq!(strip_displayid(&full).unwrap(), expected_stripped);
    assert_eq!(
        round1(cta_max_luminance(&full).unwrap()),
        suite["nits"].as_f64().unwrap()
    );

    for case in suite["props"].as_array().unwrap() {
        let actual = parse_prop_line(case["line"].as_str().unwrap());
        if case["out"].is_null() {
            assert!(actual.is_none());
        } else {
            let (name, val) = actual.unwrap();
            assert_eq!(name, case["out"][0].as_str().unwrap());
            assert_eq!(val.as_deref(), case["out"][1].as_str());
        }
    }

    for case in suite["paths"].as_array().unwrap() {
        assert_eq!(
            as_path(case["raw"].as_str()).as_deref(),
            case["out"].as_str()
        );
    }

    for case in suite["actions"].as_array().unwrap() {
        let cur = decode_hex(case["cur"].as_str().unwrap());
        let id = (
            case["id"][0].as_u64().unwrap(),
            case["id"][1].as_u64().unwrap(),
        );
        let pending = case["pending"].as_object().map(|p| PendingWrite {
            path: p["path"].as_str().unwrap().to_owned(),
            device: p["device"].as_u64().unwrap(),
            inode: p["inode"].as_u64().unwrap(),
            partial_sha256: p["partial_sha256"].as_str().map(ToOwned::to_owned),
            original_sha256: p["original_sha256"].as_str().unwrap().to_owned(),
        });
        let owned = Some((
            case["owned"][0].as_u64().unwrap(),
            case["owned"][1].as_u64().unwrap(),
        ));
        let actual = edid_restore_action(&cur, &full, id, pending.as_ref(), owned);
        assert_eq!(
            actual.as_str(),
            case["out"].as_str().unwrap(),
            "case {}",
            case["name"]
        );
    }
}

#[test]
fn patching_and_disabling_edid_fix_round_trip() {
    run(async {
        let rig = Rig::new();
        let original = std::fs::read(&rig.edid_file).unwrap();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();

        let st = rig.call("display_get_state", vec![]).await;
        assert_eq!(st["edid_patched"], json!(true));
        assert_eq!(st["edid_game_nits"], json!(1107.1));
        assert_eq!(st["steamos_update_needed"], json!(false));
        assert!(!has_displayid(&std::fs::read(&rig.edid_file).unwrap()));

        let st = rig.call("display_set_edid_fix", vec![json!(false)]).await;
        assert_eq!(st["edid_patched"], json!(false));
        assert_eq!(st["edid_fix"], json!(false));
        assert_eq!(std::fs::read(&rig.edid_file).unwrap(), original);

        // The answer already holds the result: the page never calls the console's own screen one without need.
        let st = rig.call("display_set_edid_fix", vec![json!(true)]).await;
        assert_eq!(st["edid_patched"], json!(true));

        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn swapping_to_sdr_monitor_with_displayid_resets_patched_and_nits() {
    run(async {
        let rig = Rig::new();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        let st = rig.call("display_get_state", vec![]).await;
        assert_eq!(st["edid_patched"], json!(true));
        assert_eq!(st["edid_game_nits"], json!(1107.1));

        // External SDR monitor: has DisplayID block, CTA carries NO luminance.
        let sdr_edid = make_edid(None, true);
        std::fs::write(&rig.edid_file, &sdr_edid).unwrap();
        rig.hw.lock().unwrap().inode = 200;

        rig.module.worker().edid_pass(&rig.op(Kind::Work).0);
        let st = rig.call("display_get_state", vec![]).await;
        assert_eq!(st["edid_patched"], json!(false));
        assert_eq!(st["edid_game_nits"], json!(0.0));
        assert!(st["edid_reason"].as_str().unwrap().contains("no luminance"));
        assert_eq!(std::fs::read(&rig.edid_file).unwrap(), sdr_edid);

        // Also test unreadable EDID after being patched.
        std::fs::write(&rig.edid_file, make_edid(Some(143), true)).unwrap();
        rig.hw.lock().unwrap().inode = 201;
        rig.module.worker().edid_pass(&rig.op(Kind::Work).0);
        assert_eq!(
            rig.call("display_get_state", vec![]).await["edid_patched"],
            json!(true)
        );

        rig.hw.lock().unwrap().read_error = Some(13);
        rig.module.worker().edid_pass(&rig.op(Kind::Work).0);
        let st = rig.call("display_get_state", vec![]).await;
        assert_eq!(st["edid_patched"], json!(false));
        assert_eq!(st["edid_game_nits"], json!(0.0));

        rig.module.unload(rig.op(Kind::Cleanup).0).await.unwrap();
    });
}

#[test]
fn withdraw_on_fresh_process_loads_backup_and_path_and_restores_edid() {
    run(async {
        let rig = Rig::new();
        let original = std::fs::read(&rig.edid_file).unwrap();
        rig.module.start(rig.op(Kind::Start).0).await.unwrap();
        assert!(!has_displayid(&std::fs::read(&rig.edid_file).unwrap()));
        // Simulate crash (no unload): patched EDID + backup stay on disk.
        drop(rig.module);

        // Fresh Display instance (never started): if gamescope has no EDID path,
        // withdraw must NOT falsely succeed while backup exists.
        let (hw_no_path, _) = FakeHw::new(None);
        let fresh_no_path = Display::with_hw(hw_no_path);
        assert!(
            fresh_no_path
                .withdraw(op(&rig.env, Name::Display, Kind::Cleanup).0)
                .await
                .is_err(),
            "withdraw must fail when backup exists but EDID path is unknown"
        );

        // With gamescope publishing the path, withdraw on the fresh instance loads
        // the backup and restores the original EDID bytes.
        let (hw_with_path, _) = FakeHw::new(Some(rig.edid_file.clone()));
        let fresh = Display::with_hw(hw_with_path);
        fresh
            .withdraw(op(&rig.env, Name::Display, Kind::Cleanup).0)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&rig.edid_file).unwrap(), original);
    });
}

#[test]
fn applicable_is_go2_only_and_steamos_update_needed_tracks_native_profile() {
    run(async {
        let rig = Rig::new();
        let go2 = Device {
            console: Some(Console::Go2),
            ..Device::default()
        };
        let gos = Device {
            console: Some(Console::GoS),
            ..Device::default()
        };
        assert!(rig.module.applicable(&rig.env, &go2).await.unwrap());
        assert!(!rig.module.applicable(&rig.env, &gos).await.unwrap());

        std::fs::remove_file(rig.scratch.0.join(SYSTEM_SCRIPT_REL)).unwrap();
        let st = rig.call("display_get_state", vec![]).await;
        assert_eq!(st["steamos_update_needed"], json!(true));
    });
}

impl Rig {
    fn hw(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.hw.lock().unwrap()
    }

    fn pass(&self) {
        self.module.worker().edid_pass(&self.op(Kind::Work).0);
    }

    fn restore(&self) -> bool {
        self.module.worker().edid_restore(&self.op(Kind::Cleanup).0)
    }

    /// The plugin starts again over the same files.
    fn reload(&mut self) {
        self.module = Display::with_hw(self.fake.clone());
        let worker = self.module.worker();
        worker.lock().edid_original = worker.load_edid_backup(&self.env);
    }

    fn saved(&self, key: &str) -> Value {
        let path = self.env.settings.join("display_settings.json");
        let text = std::fs::read_to_string(path).unwrap_or_else(|_| "{}".into());
        serde_json::from_str::<Value>(&text).unwrap()[key].clone()
    }

    fn save(&self, key: &str, value: Value) {
        let map = Map::from_iter([(key.to_owned(), value)]);
        let worker = self.module.worker();
        worker.store_settings(&self.env, map, true).unwrap();
    }

    fn published(&self) -> Vec<u8> {
        std::fs::read(&self.edid_file).unwrap()
    }

    fn backup(&self) -> PathBuf {
        self.scratch.0.join(EDID_BACKUP_REL)
    }

    /// gamescope publishes another file.
    fn publish(&mut self, name: &str, data: &[u8]) {
        self.edid_file = self.scratch.0.join(name);
        std::fs::write(&self.edid_file, data).unwrap();
        let mut hw = self.hw.lock().unwrap();
        hw.inode += 1;
        hw.edid_path = Some(self.edid_file.clone());
    }

    /// A patch that stops after a prefix, and so does its rollback: what the file holds then.
    fn interrupt(&self) -> Vec<u8> {
        self.hw().breaks = [Some(128), Some(0)].into();
        self.pass();
        self.published()
    }

    fn boot(&self, id: &str) {
        self.scratch
            .write("proc/sys/kernel/random/boot_id", &format!("{id}\n"));
    }
}

fn original() -> Vec<u8> {
    make_edid(Some(143), true)
}

fn trimmed() -> Vec<u8> {
    strip_displayid(&original()).unwrap()
}

#[test]
fn a_write_that_failed_half_way_is_undone_after_a_reload() {
    let mut rig = Rig::new();
    let partial = rig.interrupt();
    assert!(partial != original() && partial != trimmed());
    let pending = rig.saved("edid_write_pending");
    let digest = dk::fs::sha256(&partial);
    assert_eq!(pending["partial_sha256"], json!(digest));

    // The recovery fails too, but puts back what it found: the proof stays good.
    rig.reload();
    rig.hw().breaks = [Some(128), None].into();
    assert!(!rig.restore());
    assert_eq!(rig.published(), partial);
    assert_eq!(rig.saved("edid_write_pending"), pending);

    rig.reload();
    assert!(rig.restore());
    assert_eq!(rig.published(), original());
    assert!(!rig.backup().exists());
    assert!(rig.saved("edid_write_pending").is_null());
}

#[test]
fn a_rollback_that_stopped_half_way_is_recorded_as_it_left_the_file() {
    let mut rig = Rig::new();
    // The patch got through the shortened table of contents, its undo only put back half of that.
    rig.hw().breaks = [Some(256), Some(127)].into();
    rig.pass();
    let left = rig.published();
    assert!(left != original() && left[..256] != trimmed());
    let digest = dk::fs::sha256(&left);
    let pending = rig.saved("edid_write_pending");
    assert_eq!(pending["partial_sha256"], json!(digest));
    rig.reload();
    assert!(rig.restore());
    assert_eq!(rig.published(), original());
}

#[test]
fn a_rollback_that_worked_leaves_nothing_to_recover() {
    let rig = Rig::new();
    rig.hw().breaks = [Some(128), None].into();
    rig.pass();
    assert_eq!(rig.published(), original());
    assert!(rig.saved("edid_write_pending").is_null());
    assert!(rig.restore());
    assert_eq!(rig.published(), original());
}

#[test]
fn unproven_bytes_are_kept_and_so_is_the_original() {
    let mut rig = Rig::new();
    rig.interrupt();
    std::fs::write(&rig.edid_file, make_edid(Some(12), true)).unwrap();
    let found = rig.published();
    rig.reload();
    assert!(!rig.restore());
    rig.pass();
    assert_eq!(rig.published(), found);
    assert_eq!(std::fs::read(rig.backup()).unwrap(), original());
    assert!(!rig.saved("edid_write_pending").is_null());
}

/// A disk that fails, or a process that dies, at any step of any settings or backup write.
#[test]
fn whatever_write_fails_the_original_can_be_put_back() {
    use dk::fs::fault;
    let steps = {
        let rig = Rig::new();
        fault::record();
        rig.pass();
        let steps = fault::steps().len();
        fault::clear();
        steps
    };
    assert!(steps > 12, "{steps}");
    for dies in [false, true] {
        for step in 0..steps {
            let case = format!("step {step}, dies: {dies}");
            let mut rig = Rig::new();
            match dies {
                true => fault::kill_at_step(step),
                false => fault::fail_at_step(step, fault::ENOSPC),
            }
            rig.pass();
            fault::clear();
            let now = rig.published();
            assert!(now == original() || now == trimmed(), "{case}");
            if now == trimmed() {
                assert_eq!(std::fs::read(rig.backup()).unwrap(), original(), "{case}");
                assert!(!rig.saved("edid_patched_identity").is_null(), "{case}");
            }
            if dies {
                rig.reload();
            }
            assert!(rig.restore(), "{case}");
            assert_eq!(rig.published(), original(), "{case}");
            // And nothing is left that would stop the next patch.
            rig.pass();
            assert_eq!(rig.published(), trimmed(), "{case}");
        }
    }
}

#[test]
fn no_edid_is_written_before_the_intent_is_saved() {
    use dk::fs::fault;
    let rig = Rig::new();
    let worker = rig.module.worker();
    let id = rig.fake.file_identity(&rig.edid_file).unwrap();
    let op = rig.op(Kind::Work).0;
    fault::fail_after_bytes(0, fault::ENOSPC);
    let answer =
        worker.rewrite_with_journal(&op, &rig.edid_file, &original(), &trimmed(), Some(id));
    fault::clear();
    assert_eq!(answer, RewriteStatusOrFail::Failed);
    assert_eq!(rig.published(), original());
}

/// Every write of the EDID or of what puts it back leaves a trace when it fails, with its cause.
#[test]
fn a_failed_edid_write_and_a_failed_recovery_save_are_logged() {
    use dk::fs::fault;
    let logged = |rig: &Rig, event: &str, stage: &str| {
        let all = rig.env.diag.records();
        let found = all
            .iter()
            .find(|r| r["event"] == event && r["context"]["stage"] == stage);
        found.unwrap_or_else(|| panic!("no {event} {stage} in {all:?}"))["error"].clone()
    };
    let rewrite = |rig: &Rig| {
        let id = rig.fake.file_identity(&rig.edid_file).unwrap();
        let op = rig.op(Kind::Work).0;
        rig.module.worker().rewrite_with_journal(
            &op,
            &rig.edid_file,
            &original(),
            &trimmed(),
            Some(id),
        )
    };
    // The EDID writes in `breaks` fail, and so does the save after them.
    let save_after = |rig: &Rig, breaks: &[Option<usize>]| {
        rig.hw().breaks = breaks.iter().copied().collect();
        rig.hw().then_full = true;
        assert_eq!(rewrite(rig), RewriteStatusOrFail::Failed);
        fault::clear();
    };

    let rig = Rig::new();
    fault::fail_after_bytes(0, fault::ENOSPC);
    assert_eq!(rewrite(&rig), RewriteStatusOrFail::Failed);
    fault::clear();
    logged(&rig, "edid_recovery_store", "intent");
    assert!(rig.env.diag.find("edid_write_failed").is_none());

    let rig = Rig::new();
    save_after(&rig, &[Some(128), Some(0)]);
    assert_eq!(logged(&rig, "edid_write_failed", "write")["errno"], 28);
    assert_eq!(logged(&rig, "edid_write_failed", "rollback")["errno"], 28);
    logged(&rig, "edid_recovery_store", "partial");

    let rig = Rig::new();
    rig.save("edid_write_pending", json!({"schema": 1}));
    save_after(&rig, &[Some(128)]);
    assert_eq!(rig.published(), original());
    logged(&rig, "edid_write_failed", "write");
    logged(&rig, "edid_recovery_store", "previous");
}

/// The same bytes as ours in another file: at the same path or a new one, before or after a reload, after a patch that
/// went well or one that was interrupted.
#[test]
fn a_new_file_is_never_given_the_old_original() {
    for case in 0..8 {
        let [interrupted, moved, reload] = [case & 1, case & 2, case & 4].map(|bit| bit != 0);
        let case = format!("interrupted {interrupted}, moved {moved}, reload {reload}");
        let mut rig = Rig::new();
        match interrupted {
            true => drop(rig.interrupt()),
            false => rig.pass(),
        }
        std::fs::remove_file(&rig.edid_file).unwrap();
        let name = if moved {
            "elsewhere"
        } else {
            "gamescope-edid.bin"
        };
        rig.publish(name, &trimmed());
        if reload {
            rig.reload();
        }
        rig.pass();
        rig.pass();
        assert!(!rig.module.worker().lock().state.edid_patched, "{case}");
        assert!(rig.saved("edid_write_pending").is_null(), "{case}");
        assert!(!rig.backup().exists(), "{case}");
        assert!(rig.restore(), "{case}");
        assert_eq!(rig.published(), trimmed(), "{case}");
    }
}

#[test]
fn giving_the_display_back_leaves_a_new_file_alone() {
    let mut rig = Rig::new();
    rig.pass();
    std::fs::remove_file(&rig.edid_file).unwrap();
    rig.publish("gamescope-edid.bin", &trimmed());
    assert!(rig.restore());
    assert_eq!(rig.published(), trimmed());
    assert!(!rig.backup().exists());
}

#[test]
fn a_file_replaced_while_it_is_restored_is_left_alone() {
    let rig = Rig::new();
    let partial = rig.interrupt();
    rig.hw().swapped = true;
    assert!(rig.restore());
    assert_eq!(rig.published(), partial);
    assert!(rig.saved("edid_write_pending").is_null());
}

#[test]
fn recovery_waits_while_the_old_file_exists_and_ends_when_it_is_gone() {
    let mut rig = Rig::new();
    let (old, partial) = (rig.edid_file.clone(), rig.interrupt());
    let pending = rig.saved("edid_write_pending");
    rig.publish("elsewhere", &original());
    rig.pass();
    rig.pass();
    assert_eq!(rig.saved("edid_write_pending"), pending);
    assert_eq!(std::fs::read(&old).unwrap(), partial);
    assert_eq!(rig.published(), original());

    std::fs::remove_file(old).unwrap();
    rig.pass();
    rig.pass();
    assert!(rig.saved("edid_write_pending").is_null());
    assert_eq!(rig.published(), trimmed());
}

/// Only a file that is surely gone needs no recovery.
#[cfg(unix)]
#[test]
fn recovery_waits_while_the_old_file_cannot_be_looked_at() {
    let mut rig = Rig::new();
    let folder = rig.scratch.0.join("session");
    std::fs::create_dir(&folder).unwrap();
    rig.publish("session/edid", &original());
    rig.interrupt();
    let pending = rig.saved("edid_write_pending");
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::write(&folder, "a file in place of the folder").unwrap();
    rig.publish("elsewhere", &original());
    rig.reload();
    rig.module.worker().session_props(&rig.env);
    assert!(!rig.restore());
    assert_eq!(rig.saved("edid_write_pending"), pending);
    assert_eq!(std::fs::read(rig.backup()).unwrap(), original());
}

#[test]
fn an_interrupted_write_whose_file_is_gone_does_not_hold_the_module_in_desktop_mode() {
    let mut rig = Rig::new();
    rig.interrupt();
    // The session ended: no path is published and the recorded file is no more. Even the backup is lost.
    std::fs::remove_file(&rig.edid_file).unwrap();
    std::fs::remove_file(rig.backup()).unwrap();
    rig.hw().edid_path = None;
    rig.reload();
    assert!(rig.restore());
    assert!(rig.saved("edid_write_pending").is_null());
}

#[test]
fn a_dock_and_an_undock_are_followed() {
    run(async {
        let mut rig = Rig::new();
        rig.pass();
        let first = rig.edid_file.clone();
        let external = make_edid(Some(128), true);
        rig.publish("external", &external);
        rig.pass();
        let docked = rig.edid_file.clone();
        assert_eq!(rig.published(), strip_displayid(&external).unwrap());
        assert_eq!(rig.module.worker().lock().state.edid_game_nits, 800.0);
        assert_eq!(std::fs::read(first).unwrap(), trimmed());

        rig.publish("internal", &original());
        rig.pass();
        assert_eq!(rig.published(), trimmed());
        rig.call("display_set_edid_fix", vec![json!(false)]).await;
        assert_eq!(rig.published(), original());
        let left = std::fs::read(docked).unwrap();
        assert_eq!(left, strip_displayid(&external).unwrap());
        assert!(!rig.backup().exists());
    });
}

#[test]
fn a_patched_display_is_polled_without_a_write() {
    let rig = Rig::new();
    rig.pass();
    dk::fs::fault::record();
    for _ in 0..4 {
        rig.pass();
    }
    let steps = dk::fs::fault::steps();
    dk::fs::fault::clear();
    assert!(steps.is_empty(), "{steps:?}");
    assert_eq!(rig.published(), trimmed());
}

#[test]
fn after_a_restart_of_the_console_the_module_lets_go_in_desktop_mode() {
    run(async {
        let withdraw = async |rig: &Rig| rig.module.withdraw(rig.op(Kind::Cleanup).0).await;
        let mut rig = Rig::new();
        rig.boot("one");
        rig.pass();
        assert_eq!(rig.saved("edid_patched_identity")["boot_id"], json!("one"));

        // Desktop Mode in the same start: the patched file may still be there, so the switch waits.
        rig.hw().edid_path = None;
        rig.reload();
        assert!(withdraw(&rig).await.is_err());
        let reason = rig.module.worker().lock().state.edid_reason.clone();
        assert!(reason.contains("restoration will retry"), "{reason}");
        // The same while the start cannot be told.
        rig.boot("");
        assert!(withdraw(&rig).await.is_err());
        assert!(rig.backup().exists());

        rig.boot("two");
        withdraw(&rig).await.unwrap();
        assert!(!rig.backup().exists());
        assert!(rig.saved("edid_patched_identity").is_null());
        assert_eq!(rig.module.worker().lock().state.edid_reason, "turned off");
    });
}

#[test]
fn a_patch_of_2_5_0_lets_go_without_losing_the_original_and_is_dated_when_seen() {
    let mut rig = Rig::new();
    rig.boot("one");
    rig.pass();
    let undated = json!({"device": 1, "inode": 100});
    rig.save("edid_patched_identity", undated.clone());
    rig.hw().edid_path = None;
    rig.reload();
    assert!(rig.restore());
    assert!(rig.backup().exists());
    // Back in Gaming Mode the original is still there to put back.
    rig.hw().edid_path = Some(rig.edid_file.clone());
    assert!(rig.restore());
    assert_eq!(rig.published(), original());

    rig.pass();
    rig.save("edid_patched_identity", undated);
    rig.pass();
    assert_eq!(
        rig.saved("edid_patched_identity"),
        json!({"device": 1, "inode": 100, "boot_id": "one"})
    );
    // 2.1.0 recorded no file at all: its patch is still undone.
    rig.save("edid_patched_identity", Value::Null);
    assert!(rig.restore());
    assert_eq!(rig.published(), original());
}

#[test]
fn the_copy_of_2_3_0_moves_out_of_the_settings_folder() {
    let rig = Rig::new();
    let worker = rig.module.worker();
    let old = Worker::old_backup_path(&rig.env);
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    let longer = [original(), vec![0]].concat();
    for junk in [&[][..], &original()[..100], &longer] {
        std::fs::write(&old, junk).unwrap();
        assert_eq!(worker.load_edid_backup(&rig.env), None);
        assert!(old.exists() && !rig.backup().exists());
    }

    // It stays until the move has succeeded.
    std::fs::write(&old, original()).unwrap();
    dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
    let copy = worker.load_edid_backup(&rig.env);
    dk::fs::fault::clear();
    assert_eq!(copy, Some(original()));
    assert!(old.exists() && !rig.backup().exists());
    assert_eq!(worker.load_edid_backup(&rig.env), Some(original()));
    assert!(!old.exists());
    assert_eq!(std::fs::read(rig.backup()).unwrap(), original());

    // The private copy is the newer one.
    std::fs::write(&old, make_edid(Some(12), true)).unwrap();
    assert_eq!(worker.load_edid_backup(&rig.env), Some(original()));
    assert!(!old.exists());
}

/// Otherwise the watcher would forget the path of a patched EDID.
#[test]
fn only_xprops_not_found_says_that_the_path_is_gone() {
    let read = |rest: &str| parse_prop_line(&format!("{ATOM_EDID_PATH}{rest}"));
    assert_eq!(read(":  not found."), Some((ATOM_EDID_PATH, None)));
    for other in [":  no such atom on any window.", "_OLD:  not found.", ""] {
        assert_eq!(read(other), None, "{other:?}");
    }
}

#[test]
fn the_display_with_gamescopes_control_atom_wins() {
    let rig = Rig::new();
    let many = "GAMESCOPE_A(CARDINAL) = 1\nGAMESCOPE_B(CARDINAL) = 1\n";
    let control = "GAMESCOPE_DISPLAY_IS_EXTERNAL(CARDINAL) = 0\n";
    let none = "_NET_SUPPORTED(ATOM) = x\n";
    let worker = rig.module.worker();
    rig.hw().roots = vec![(":0", many), (":1", control), (":2", none)];
    assert!(worker.pick_display(&rig.env));
    assert_eq!(worker.lock().display, ":1");
    rig.hw().roots = vec![(":0", "GAMESCOPE_A(CARDINAL) = 1\n"), (":2", many)];
    assert!(worker.pick_display(&rig.env));
    assert_eq!(worker.lock().display, ":2");
    // of two alike the first one, so that it does not change from look to look
    rig.hw().roots = vec![(":0", control), (":1", control)];
    assert!(worker.pick_display(&rig.env));
    assert_eq!(worker.lock().display, ":0");
    rig.hw().roots = vec![(":0", none)];
    assert!(!worker.pick_display(&rig.env));
    assert_eq!(worker.lock().display, ":0");
}

#[test]
fn desktop_mode_asks_xprop_rarely_and_gaming_mode_at_once() {
    let rig = Rig::new();
    let worker = rig.module.worker();
    rig.hw().gamescope = false;
    rig.hw().roots = vec![(":0", "_NET_SUPPORTED(ATOM) = x\n")];
    for _ in 0..300 {
        assert!(worker.session_props(&rig.env).is_empty());
        rig.env.clock.advance(GATE_INTERVAL);
    }
    let asked = rig.hw().xprops;
    assert!(asked < 100, "{asked} in ten minutes");
    worker.lock().session_retry_after = rig.env.clock.now() + ABSENT_PROBE_MAX;
    worker.session_props(&rig.env);
    assert_eq!(rig.hw().xprops, asked);
    rig.hw().gamescope = true;
    worker.session_props(&rig.env);
    assert!(rig.hw().xprops > asked);
}

#[test]
fn desktop_mode_asks_again_as_soon_as_the_wait_is_over() {
    let rig = Rig::new();
    let worker = rig.module.worker();
    rig.hw().gamescope = false;
    rig.hw().roots = vec![(":0", "_NET_SUPPORTED(ATOM) = x\n")];
    worker.session_props(&rig.env);
    let asked = rig.hw().xprops;
    let wait = worker.lock().session_retry_after - rig.env.clock.now();
    rig.env.clock.advance(wait);
    worker.session_props(&rig.env);
    assert!(rig.hw().xprops > asked);
}

#[test]
fn settings_of_2_3_0_keep_only_the_fix_and_its_recovery() {
    let rig = Rig::new();
    let kept = json!({
        "edid_fix": false,
        "edid_write_pending": {"schema": 1, "path": "/tmp/edid", "device": 1, "inode": 2,
            "partial_sha256": null, "original_sha256": "x"},
        "edid_patched_identity": {"device": 1, "inode": 2},
    });
    let mut old = kept.clone();
    for key in [
        "enabled",
        "native_retired",
        "script_reinstall",
        "panel_mode",
    ] {
        old[key] = json!("old");
    }
    let file = "settings/display_settings.json";
    rig.scratch.write(file, &old.to_string());
    let worker = rig.module.worker();
    worker.drop_retired_settings(&rig.env).unwrap();
    let saved: Value = serde_json::from_str(&rig.scratch.read(file)).unwrap();
    assert_eq!(saved, kept);
}

#[test]
fn lost_settings_stop_the_start_and_every_change() {
    run(async {
        let rig = Rig::new();
        let files = ["", ".last-good"].map(|end| format!("settings/display_settings.json{end}"));
        for file in &files {
            rig.scratch.write(file, "{broken");
        }
        assert!(rig.module.start(rig.op(Kind::Start).0).await.is_err());
        let op = rig.op(Kind::Work).0;
        let args = vec![json!(true)];
        let change = rig.module.call(op, "display_set_edid_fix", args).await;
        assert!(change.is_err());
        let state = rig.call("display_get_state", vec![]).await;
        let error = state["settings_error"].as_str().unwrap();
        assert!(error.contains("could not be recovered"), "{error}");
        // Also where a failed save is only logged.
        let worker = rig.module.worker();
        let saved = worker.store_settings(&rig.env, Map::new(), false);
        assert_eq!(saved.unwrap_err().name(), "CorruptSettings");
        assert_eq!(rig.published(), original());
        assert_eq!(rig.hw().xprops, 0);
        for file in &files {
            assert_eq!(rig.scratch.read(file), "{broken");
        }
    });
}

/// The display script as 2.3.0 installed it, and a user's own.
const OURS: &str = include_str!("../testdata/lenovo.legiongo2.oled.pq.lua");
const THEIRS: &str = "-- hand tuned\n";

/// With the scripts folder of gamescope's user.
fn script_rig() -> (Rig, PathBuf) {
    let rig = Rig::new();
    let config = rig.scratch.0.join("config");
    let scripts = config.join("gamescope/scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    #[cfg(unix)]
    let uid = nix::unistd::geteuid().as_raw();
    #[cfg(not(unix))]
    let uid = 1000;
    rig.hw().script_user = Some(ScriptUser {
        config,
        uid,
        gid: uid,
    });
    (rig, scripts)
}

/// The script and its backup.
fn scripts_in(dir: &Path) -> [Option<String>; 2] {
    ["", ".backup"].map(|end| std::fs::read_to_string(dir.join(format!("{SCRIPT_NAME}{end}"))).ok())
}

#[test]
fn every_start_leaves_steamos_or_the_users_own_script_in_charge() {
    let crlf = OURS.replace('\n', "\r\n");
    let (ours, crlf, theirs) = (Some(OURS), Some(crlf.as_str()), Some(THEIRS));
    let older = Some("-- hand tuned, older\n");
    // (script, backup) before; after without a native profile (SteamOS 3.8); after with one (3.9).
    let cases = [
        ([ours, None], [None, None], [None, None]),
        ([crlf, ours], [None, None], [None, None]),
        ([ours, theirs], [theirs, None], [None, theirs]),
        ([None, theirs], [theirs, None], [None, theirs]),
        ([theirs, None], [theirs, None], [theirs, None]),
        ([theirs, older], [theirs, older], [theirs, older]),
        ([None, None], [None, None], [None, None]),
    ];
    for (before, on_38, on_39) in cases {
        for (restore, after) in [(true, on_38), (false, on_39)] {
            let (rig, dir) = script_rig();
            for (end, text) in ["", ".backup"].iter().zip(before) {
                if let Some(text) = text {
                    std::fs::write(dir.join(format!("{SCRIPT_NAME}{end}")), text).unwrap();
                }
            }
            let worker = rig.module.worker();
            let op = rig.op(Kind::Work).0;
            assert!(worker.remove_old_scripts(&op, restore).unwrap().is_some());
            let after = after.map(|text| text.map(ToOwned::to_owned));
            assert_eq!(scripts_in(&dir), after, "restore: {restore}");

            let calls = rig.hw().script_calls;
            let again = worker.remove_old_scripts(&op, restore).unwrap();
            let expected = match after[0] {
                Some(_) => "kept a third-party display script",
                None => "nothing to remove",
            };
            assert_eq!(again, Some(expected));
            assert_eq!(rig.hw().script_calls, calls);
        }
    }
}

#[test]
fn the_users_own_script_comes_back_only_without_a_native_profile() {
    for (native, after) in [(true, [None, Some(THEIRS)]), (false, [Some(THEIRS), None])] {
        let (rig, dir) = script_rig();
        if !native {
            std::fs::remove_file(rig.scratch.0.join(SYSTEM_SCRIPT_REL)).unwrap();
        }
        std::fs::write(dir.join(SCRIPT_NAME), OURS).unwrap();
        std::fs::write(dir.join(format!("{SCRIPT_NAME}.backup")), THEIRS).unwrap();
        let worker = rig.module.worker();
        assert!(worker.cleanup_old_display_fix(&rig.op(Kind::Work).0));
        let after = after.map(|text| text.map(ToOwned::to_owned));
        assert_eq!(scripts_in(&dir), after, "native: {native}");
    }
}

#[test]
fn only_our_copies_leave_the_folder_of_root() {
    let (rig, _) = script_rig();
    let path = |name: &str| format!("{LEGACY_SCRIPTS_REL}/{name}");
    let (script, other) = (path(SCRIPT_NAME), path("other.lua"));
    let backup = format!("{script}.backup");
    rig.scratch.write(&script, OURS);
    rig.scratch.write(&backup, THEIRS);
    rig.scratch.write(&other, OURS);
    let worker = rig.module.worker();
    let done = worker.remove_old_scripts(&rig.op(Kind::Work).0, false);
    assert_eq!(done.unwrap(), Some("nothing to remove"));
    assert!(!rig.scratch.0.join(script).exists());
    assert_eq!(rig.scratch.read(&backup), THEIRS);
    assert_eq!(rig.scratch.read(&other), OURS);
}

#[test]
fn the_cleanup_waits_for_gamescopes_user_and_retries_a_failure_ever_more_rarely() {
    let (rig, dir) = script_rig();
    std::fs::write(dir.join(SCRIPT_NAME), OURS).unwrap();
    let worker = rig.module.worker();
    let op = rig.op(Kind::Work).0;
    let user = rig.hw().script_user.take();
    assert!(!worker.cleanup_old_display_fix(&op));
    assert_eq!(worker.lock().cleanup_retry_after, Duration::ZERO);

    rig.hw().script_user = user;
    rig.hw().script_code = 1;
    assert!(!worker.cleanup_old_display_fix(&op));
    let first = rig.hw().script_calls;
    assert!(!worker.cleanup_old_display_fix(&op));
    assert_eq!(rig.hw().script_calls, first);
    rig.env.clock.advance(GATE_INTERVAL);
    assert!(!worker.cleanup_old_display_fix(&op));
    assert_eq!(
        rig.hw().script_calls,
        2 * first,
        "the next pass tries again"
    );
    for _ in 0..1800 {
        assert!(!worker.cleanup_old_display_fix(&op));
        rig.env.clock.advance(GATE_INTERVAL);
    }
    let calls = rig.hw().script_calls;
    assert!(calls < 25, "{calls} in an hour");
    assert_eq!(scripts_in(&dir), [Some(OURS.to_owned()), None]);
    for event in ["old_script_cleanup_failed", "script_io_failed"] {
        assert!(rig.env.diag.find(event).is_some(), "{event}");
    }

    rig.hw().script_code = 0;
    rig.env.clock.advance(CLEANUP_RETRY_MAX);
    assert!(worker.cleanup_old_display_fix(&op));
    assert_eq!(scripts_in(&dir), [None, None]);
    let event = rig.env.diag.find("old_script_cleanup").unwrap();
    assert_eq!(
        event["context"]["outcome"],
        json!("removed the old display script")
    );
}

#[test]
fn the_luminance_is_found_only_among_the_cta_blocks() {
    const HDR: [u8; 6] = [0xE5, 0x06, 0x04, 0x00, 143, 0x00];
    let nits = |dtd_start: u8, blocks: &[(usize, &[u8])]| {
        let mut edid = make_edid(None, false);
        let cta = &mut edid[EDID_BLOCK..];
        cta[2] = dtd_start;
        for (at, block) in blocks {
            cta[*at..][..block.len()].copy_from_slice(block);
        }
        cta_max_luminance(&edid).map(round1)
    };
    // After a block of 31 bytes, and in the timings behind the blocks.
    assert_eq!(nits(42, &[(4, &[0x3F]), (36, &HDR)]), Some(1107.1));
    assert_eq!(nits(4, &[(4, &HDR)]), None);
    // After an extended block of another kind, and after one that is not extended but begins the same.
    let colorimetry = [0xE3, 0x05, 0x80, 0x00];
    assert_eq!(nits(14, &[(4, &colorimetry), (8, &HDR)]), Some(1107.1));
    let audio = [0x25, 0x06, 0x04, 0x00, 12, 0x00];
    assert_eq!(nits(16, &[(4, &audio), (10, &HDR)]), Some(1107.1));
    // A last block that runs over the end.
    let full: [(usize, &[u8]); 5] = [
        (4, &[0x3F]),
        (36, &[0x3F]),
        (68, &[0x3F]),
        (100, &[0x37]),
        (124, &[0xE4, 0x06, 0x04, 0x00]),
    ];
    assert_eq!(nits(128, &full), None);
}

#[test]
fn a_script_with_one_line_end_changed_is_not_ours() {
    let crlf = OURS.replace('\n', "\r\n");
    assert!(is_our_script(Some(crlf.as_bytes())));
    assert!(!is_our_script(Some(crlf.replacen('\r', " ", 1).as_bytes())));
}

#[test]
fn a_file_is_read_up_to_the_limit_and_refused_beyond_it() {
    let scratch = Scratch::new();
    let read = |size| {
        let path = scratch.0.join("file");
        std::fs::write(&path, vec![7; size]).unwrap();
        RealHw::read_capped(&mut std::fs::File::open(path).unwrap())
    };
    assert_eq!(read(MAX_FILE_BYTES).unwrap().len(), MAX_FILE_BYTES);
    // It may have grown since its size was checked.
    assert!(read(MAX_FILE_BYTES + 1).is_err());
    assert!(read(MAX_FILE_BYTES + 2).is_err());
}

#[test]
fn gamescope_and_the_displays_are_found() {
    let scratch = Scratch::new();
    let displays = || RealHw.display_candidates(&scratch.root());
    assert_eq!(displays(), [":0", ":1"]);
    for name in ["X2", "X0", "X", "X1-lock", "Y3"] {
        scratch.write(&format!("tmp/.X11-unix/{name}"), "");
    }
    assert_eq!(displays(), [":0", ":2"]);

    scratch.write("proc/7/comm", "gamescope\n");
    assert!(!RealHw.gamescope_running(&scratch.root()));
    scratch.write("proc/77/comm", "gamescope-wl\n");
    assert!(RealHw.gamescope_running(&scratch.root()));
}

#[test]
fn a_setting_that_must_be_saved_says_so_and_another_is_only_logged() {
    use dk::fs::fault;
    let rig = Rig::new();
    let worker = rig.module.worker();
    let save = |required| {
        let map = Map::from_iter([("edid_fix".to_owned(), json!(false))]);
        fault::fail_after_bytes(0, fault::ENOSPC);
        let saved = worker.store_settings(&rig.env, map, required);
        fault::clear();
        saved
    };
    let error = save(true).unwrap_err().to_string();
    assert!(
        error.contains("Could not save display recovery state"),
        "{error}"
    );
    assert!(rig.env.diag.find("store_settings_failed").is_none());
    assert!(save(false).is_ok());
    assert!(rig.env.diag.find("store_settings_failed").is_some());
}

#[test]
fn an_edid_that_went_away_needs_no_restoring() {
    let rig = Rig::new();
    rig.pass();
    // Between the look at it and the read; any other failure is tried again.
    rig.hw().read_error = Some(5);
    assert!(!rig.restore());
    rig.hw().read_error = Some(2);
    assert!(rig.restore());
    // Before: what is not there is not safe to write either.
    rig.hw().read_error = None;
    rig.hw().safe = false;
    assert!(!rig.restore());
    std::fs::remove_file(&rig.edid_file).unwrap();
    assert!(rig.restore());
    assert!(!rig.module.worker().lock().state.edid_patched);
}

#[test]
fn a_recovered_edid_is_patched_in_the_same_pass_unless_the_module_stops() {
    for stops in [false, true] {
        let mut rig = Rig::new();
        rig.interrupt();
        rig.reload();
        let (op, stop) = rig.op(Kind::Work);
        rig.hw().stop_on_write = stops.then_some(stop);
        rig.module.worker().edid_pass(&op);
        let expected = if stops { original() } else { trimmed() };
        assert_eq!(rig.published(), expected, "stops: {stops}");
        assert!(rig.saved("edid_write_pending").is_null());
    }
}

#[test]
fn a_known_path_is_not_asked_for_again_on_the_same_display() {
    let rig = Rig::new();
    let worker = rig.module.worker();
    {
        let mut inner = worker.lock();
        let path = "\"/tmp/known\"".to_owned();
        inner.prop_cache = HashMap::from([(ATOM_EDID_PATH.to_owned(), path)]);
        inner.prop_cache_display = Some(":0".into());
        inner.prop_cache_ready = true;
    }
    worker.session_props(&rig.env);
    assert_eq!(rig.hw().xprops, 0);
    let path = |worker: &Worker| worker.lock().edid_path.clone().unwrap();
    assert_eq!(path(&worker), Path::new("/tmp/known"));
    worker.lock().display = ":1".into();
    worker.session_props(&rig.env);
    assert_eq!(rig.hw().xprops, 1);
    assert_eq!(path(&worker), rig.edid_file);
}

#[test]
fn the_displays_are_searched_at_most_once_per_pass() {
    let rig = Rig::new();
    let worker = rig.module.worker();
    let none = "_NET_SUPPORTED(ATOM) = x\n";
    rig.hw().roots = vec![(":0", none), (":1", none)];
    let asked = || {
        let before = rig.hw().xprops;
        assert!(worker.session_props(&rig.env).is_empty());
        rig.hw().xprops - before
    };
    // The known display, then both; until the next pass only the known one.
    assert_eq!((asked(), asked()), (3, 1));
    rig.env.clock.advance(GATE_INTERVAL);
    assert_eq!(asked(), 3);
}

#[test]
fn the_old_script_is_removed_once_gamescopes_user_is_known_and_then_never_again() {
    run(async {
        let (rig, dir) = script_rig();
        let script = dir.join(SCRIPT_NAME);
        std::fs::write(&script, OURS).unwrap();
        let user = rig.hw().script_user.take();
        let worker = rig.module.worker();
        let gate = rig.op(Kind::Work).0.monitor(|op| gate_loop(op, worker));
        tokio::time::sleep(3 * GATE_INTERVAL).await;
        assert!(script.exists());
        rig.hw().script_user = user;
        tokio::time::sleep(3 * GATE_INTERVAL).await;
        assert!(!script.exists());
        // Put there by hand while the plugin runs.
        std::fs::write(&script, OURS).unwrap();
        tokio::time::sleep(3 * GATE_INTERVAL).await;
        assert!(script.exists());
        gate.stop().await;
    });
}

#[cfg(target_os = "linux")]
#[test]
fn the_watcher_asks_rarely_in_desktop_mode_and_soon_after_gamescope_starts() {
    run(async {
        let rig = Rig::new();
        rig.hw().gamescope = false;
        rig.hw().roots = vec![(":4242", "_NET_SUPPORTED(ATOM) = x\n")];
        let worker = rig.module.worker();
        let watch = rig
            .op(Kind::Work)
            .0
            .monitor(|op| watch_properties(op, worker));
        tokio::time::sleep(Duration::from_secs(600)).await;
        let asked = rig.hw().xprops;
        assert!((5..40).contains(&asked), "{asked} in ten minutes");
        rig.hw().gamescope = true;
        tokio::time::sleep(2 * GATE_INTERVAL).await;
        assert!(rig.hw().xprops > asked);
        watch.stop().await;
    });
}

#[cfg(target_os = "linux")]
#[test]
fn the_watcher_looks_for_the_display_at_once() {
    run(async {
        let rig = Rig::new();
        rig.hw().gamescope = false;
        rig.hw().roots = vec![(":4242", "_NET_SUPPORTED(ATOM) = x\n")];
        let worker = rig.module.worker();
        let watch = rig
            .op(Kind::Work)
            .0
            .monitor(|op| watch_properties(op, worker));
        tokio::time::sleep(GATE_INTERVAL / 2).await;
        assert!(rig.hw().xprops > 0);
        watch.stop().await;
    });
}

/// Nothing is known of a display that did not answer the second question.
#[cfg(target_os = "linux")]
#[test]
fn only_an_answer_fills_the_watchers_cache() {
    run(async {
        for (line, expected) in [("", false), ("(UTF8_STRING) = \"/tmp/edid\"", true)] {
            let rig = Rig::new();
            let root = format!("{ATOM_IS_EXTERNAL}(CARDINAL) = 0\n{ATOM_EDID_PATH}{line}\n");
            rig.hw().roots = vec![(":4242", &*root.leak())];
            let (worker, seen) = (rig.module.worker(), Arc::new(Mutex::new(None)));
            let ready = seen.clone();
            rig.hw().on_owner = Some(Box::new(move || {
                *ready.lock().unwrap() = Some(worker.lock().prop_cache_ready);
                panic!("ends the watcher before it starts xprop");
            }));
            let worker = rig.module.worker();
            let watch = rig
                .op(Kind::Work)
                .0
                .monitor(|op| watch_properties(op, worker));
            tokio::time::sleep(GATE_INTERVAL).await;
            assert_eq!(*seen.lock().unwrap(), Some(expected));
            watch.stop().await;
        }
    });
}

#[cfg(target_os = "linux")]
#[test]
fn what_a_lost_watcher_knew_is_not_used() {
    run(async {
        let rig = Rig::new();
        let root = |path: &str| {
            let text = format!(
                "{ATOM_IS_EXTERNAL}(CARDINAL) = 0\n{ATOM_EDID_PATH}(UTF8_STRING) = \"{path}\"\n"
            );
            vec![(":4242", &*text.leak())]
        };
        rig.hw().roots = root("/tmp/old");
        let worker = rig.module.worker();
        // No display answers there: its `xprop -spy` ends at once and is started again after a pause.
        let watch = rig
            .op(Kind::Work)
            .0
            .monitor(|op| watch_properties(op, worker));
        tokio::time::sleep(Duration::from_millis(1200)).await;
        rig.hw().roots = root("/tmp/new");
        let worker = rig.module.worker();
        worker.session_props(&rig.env);
        let path = worker.lock().edid_path.clone().unwrap();
        assert_eq!(path, Path::new("/tmp/new"));
        watch.stop().await;
    });
}

#[cfg(unix)]
mod real_files {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    /// gamescope's file; a test run as root gives it to a user, for root's own file is refused.
    fn publish(scratch: &Scratch, name: &str, data: &[u8]) -> PathBuf {
        let path = scratch.0.join(name);
        std::fs::write(&path, data).unwrap();
        if nix::unistd::geteuid().is_root() {
            std::os::unix::fs::chown(&path, Some(1000), Some(1000)).unwrap();
        }
        path
    }

    #[test]
    fn an_edid_is_rewritten_in_the_same_file() {
        let scratch = Scratch::go2();
        let path = publish(&scratch, "edid", &original());
        assert!(RealHw.is_safe_edid(&scratch.root(), ":0", &path));
        let (data, id) = RealHw.read_edid_file(&path).unwrap();
        assert_eq!(data, original());
        assert_eq!(RealHw.file_identity(&path).unwrap(), id);
        let write = |from: &[u8], to: &[u8]| {
            RealHw
                .overwrite_in_place(&path, from, to, Some(id))
                .unwrap()
        };
        // The new bytes are fewer: nothing of the old end may stay.
        assert_eq!(write(&original(), &trimmed()), RewriteStatus::Written);
        assert_eq!(RealHw.read_edid_file(&path).unwrap(), (trimmed(), id));

        // Other bytes than expected, then another file with the expected ones.
        assert_eq!(write(&original(), &trimmed()), RewriteStatus::Changed);
        let staged = publish(&scratch, "staged", &trimmed());
        std::fs::rename(staged, &path).unwrap();
        assert_eq!(write(&trimmed(), &original()), RewriteStatus::Changed);
        assert_eq!(std::fs::read(&path).unwrap(), trimmed());
    }

    #[test]
    fn links_fifos_and_big_files_are_refused_without_waiting() {
        let scratch = Scratch::go2();
        let victim = publish(&scratch, "victim", &original());
        let link = scratch.0.join("link");
        symlink(&victim, &link).unwrap();
        let fifo = scratch.0.join("fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let big = publish(&scratch, "big", &[0; MAX_FILE_BYTES + 1]);
        for path in [&link, &fifo, &big] {
            assert!(RealHw.read_edid_file(path).is_err(), "{path:?}");
            let write = RealHw.overwrite_in_place(path, &original(), &trimmed(), None);
            assert!(write.is_err(), "{path:?}");
        }
        for path in [&link, &fifo, &PathBuf::from("edid")] {
            assert!(!RealHw.is_safe_edid(&scratch.root(), ":0", path));
        }
        assert_eq!(std::fs::read(victim).unwrap(), original());
        let largest = publish(&scratch, "largest", &[0; MAX_FILE_BYTES]);
        assert!(RealHw.read_edid_file(&largest).is_ok());
    }

    #[test]
    fn a_private_folder_others_can_open_is_not_trusted() {
        let rig = Rig::new();
        let worker = rig.module.worker();
        assert!(worker.save_edid_backup(&rig.env, &original()));
        let folder = rig.backup().parent().unwrap().to_owned();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o777;
        assert_eq!((mode(&folder), mode(&rig.backup())), (0o700, 0o600));
        assert!(worker.load_edid_backup(&rig.env).is_some());
        let open = std::fs::Permissions::from_mode(0o777);
        std::fs::set_permissions(&folder, open).unwrap();
        assert!(worker.load_edid_backup(&rig.env).is_none());
    }

    #[test]
    fn a_link_in_place_of_the_private_folder_is_not_followed() {
        let rig = Rig::new();
        let folder = rig.backup().parent().unwrap().to_owned();
        let elsewhere = rig.scratch.0.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let open = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&elsewhere, open).unwrap();
        std::fs::create_dir_all(folder.parent().unwrap()).unwrap();
        symlink(&elsewhere, &folder).unwrap();
        let worker = rig.module.worker();
        assert!(!worker.save_edid_backup(&rig.env, &original()));
        let mode = std::fs::metadata(&elsewhere).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o755);
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    #[ignore = "needs root, to give a file away"]
    fn owners_the_old_copy_may_be_the_users_but_not_the_private_one() {
        let rig = Rig::new();
        std::fs::create_dir_all(&rig.env.settings).unwrap();
        publish(&rig.scratch, "settings/edid-original.bin", &original());
        let worker = rig.module.worker();
        assert_eq!(worker.load_edid_backup(&rig.env), Some(original()));
        assert!(rig.backup().exists());
        // In the private folder only root's is taken.
        std::os::unix::fs::chown(rig.backup(), Some(1000), Some(1000)).unwrap();
        assert_eq!(worker.load_edid_backup(&rig.env), None);
        std::os::unix::fs::chown(rig.backup(), Some(0), Some(0)).unwrap();
        assert!(worker.load_edid_backup(&rig.env).is_some());
        let folder = rig.backup().parent().unwrap().to_owned();
        std::os::unix::fs::chown(folder, Some(1000), Some(1000)).unwrap();
        assert_eq!(worker.load_edid_backup(&rig.env), None);
    }

    #[test]
    fn a_settings_folder_that_links_to_the_private_one_does_not_lose_the_copy() {
        let rig = Rig::new();
        let worker = rig.module.worker();
        assert!(worker.save_edid_backup(&rig.env, &original()));
        symlink(rig.backup().parent().unwrap(), &rig.env.settings).unwrap();
        assert_eq!(worker.load_edid_backup(&rig.env), Some(original()));
        assert!(rig.backup().exists());
    }

    #[test]
    fn a_linked_or_foreign_script_is_left_alone() {
        let (rig, dir) = script_rig();
        let (script, victim) = (dir.join(SCRIPT_NAME), rig.scratch.0.join("victim"));
        std::fs::write(&victim, OURS).unwrap();
        symlink(&victim, &script).unwrap();
        let worker = rig.module.worker();
        let clean = || {
            worker
                .remove_old_scripts(&rig.op(Kind::Work).0, true)
                .unwrap()
        };
        assert_eq!(clean(), Some("kept an unreadable display script"));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), OURS);

        std::fs::remove_file(&script).unwrap();
        std::fs::write(&script, OURS).unwrap();
        rig.hw().script_user.as_mut().unwrap().uid += 1;
        assert_eq!(clean(), Some("kept an unreadable display script"));
        assert_eq!(rig.hw().script_calls, 0);
    }

    #[test]
    fn the_scripts_are_those_of_gamescopes_user() {
        let scratch = Scratch::go2();
        let find = || RealHw.script_user(&scratch.root(), ":0");
        let me = nix::unistd::User::from_uid(nix::unistd::geteuid())
            .unwrap()
            .unwrap();
        let user = |config: &Path| {
            Some(ScriptUser {
                config: config.to_owned(),
                uid: me.uid.as_raw(),
                gid: me.gid.as_raw(),
            })
        };
        assert_eq!(find(), None);
        // Desktop Mode: the display's owner.
        scratch.write("tmp/.X11-unix/X0", "");
        let home = user(&me.dir.join(".config"));
        assert_eq!(find(), home);

        scratch.write("proc/77/comm", "gamescope-wl\n");
        assert_eq!(find(), None, "its environment cannot be read");
        let own = user(Path::new("/data/config"));
        let far = format!("A={}\0XDG_CONFIG_HOME=/data/config\0", "x".repeat(100_000));
        for (environ, expected) in [
            ("HOME=/x\0XDG_CONFIG_HOME=/data/config\0A=b\0", &own),
            (&far, &own),
            ("XDG_CONFIG_HOME=relative\0", &home),
            ("HOME=/x\0", &home),
        ] {
            scratch.write("proc/77/environ", environ);
            assert_eq!(&find(), expected);
        }
    }

    fn helper(args: &[&str], data: &[u8]) -> i32 {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        run_display_io(&args, data)
    }

    #[test]
    fn the_helper_writes_a_script_gamescope_can_read_and_removes_it() {
        let scratch = Scratch::new();
        let base = scratch.0.join("cfg");
        let cfg = base.to_str().unwrap();
        let dir = base.join("gamescope/scripts");
        let script = dir.join(SCRIPT_NAME);
        let write = |data: &[u8]| helper(&["write", cfg, SCRIPT_NAME], data);
        let unlink = || helper(&["unlink", cfg, SCRIPT_NAME], b"");
        assert_eq!(unlink(), 2);
        assert_eq!((write(b"one"), write(b"two")), (0, 0));
        assert_eq!(std::fs::read(&script).unwrap(), b"two");
        assert_eq!(std::fs::metadata(&script).unwrap().mode() & 0o777, 0o644);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        assert_eq!(write(&[0; MAX_FILE_BYTES + 1]), 1);
        assert_eq!(write(&[0; MAX_FILE_BYTES]), 0);
        assert_eq!(unlink(), 0);
        assert!(!script.exists());
        // There is something, but it cannot be removed.
        std::fs::create_dir(&script).unwrap();
        assert_eq!(unlink(), 1);
        std::fs::remove_dir(&script).unwrap();
        for args in [
            &["write", cfg][..],
            &["read", cfg, SCRIPT_NAME],
            &["write", "cfg", SCRIPT_NAME],
            &["write", cfg, "../x"],
            &["write", cfg, ".."],
            &["write", cfg, ""],
        ] {
            assert_eq!(helper(args, b"x"), 1, "{args:?}");
        }

        // Nothing outside the folder is removed, and a name no file can have makes no folders.
        let outside = base.join("gamescope/outside");
        std::fs::write(&outside, b"keep").unwrap();
        assert_eq!(helper(&["unlink", cfg, "../outside"], b""), 1);
        assert!(outside.exists());
        let fresh = scratch.0.join("fresh");
        assert_eq!(helper(&["write", fresh.to_str().unwrap(), "a\0b"], b"x"), 1);
        assert!(!fresh.exists());
    }

    #[test]
    fn the_helper_follows_no_link() {
        let scratch = Scratch::new();
        let base = scratch.0.join("cfg");
        let write = || helper(&["write", base.to_str().unwrap(), SCRIPT_NAME], b"lua");
        let elsewhere = scratch.0.join("elsewhere");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        symlink(&elsewhere, base.join("gamescope")).unwrap();
        assert_eq!(write(), 1);
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);

        std::fs::remove_file(base.join("gamescope")).unwrap();
        let dir = base.join("gamescope/scripts");
        std::fs::create_dir_all(&dir).unwrap();
        let victim = scratch.0.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        symlink(&victim, dir.join(SCRIPT_NAME)).unwrap();
        assert_eq!(write(), 1);
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");

        // Nor one in place of its temporary file.
        std::fs::remove_file(dir.join(SCRIPT_NAME)).unwrap();
        let temp = format!(".{SCRIPT_NAME}.{}.tmp", std::process::id());
        symlink(&victim, dir.join(temp)).unwrap();
        assert_eq!(write(), 1);
        assert_eq!(std::fs::read(victim).unwrap(), b"keep");
    }

    #[test]
    fn the_helper_waits_for_no_pipe_in_place_of_a_folder() {
        let scratch = Scratch::new();
        let base = scratch.0.join("cfg");
        let pipe = |path: &Path| {
            nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap();
            let (done, answer) = std::sync::mpsc::channel();
            let base = base.clone();
            // In a thread: opened as a file it would wait for a writer for ever.
            std::thread::spawn(move || {
                done.send(helper(
                    &["unlink", base.to_str().unwrap(), SCRIPT_NAME],
                    b"",
                ))
            });
            assert_eq!(answer.recv_timeout(Duration::from_secs(20)), Ok(1));
        };
        pipe(&base);
        std::fs::remove_file(&base).unwrap();
        std::fs::create_dir(&base).unwrap();
        pipe(&base.join("gamescope"));
    }

    /// Not a test of its own: what [`RealHw::script_io`] starts in the tests below, for it starts its own program.
    #[test]
    fn the_helper_process() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.first().is_none_or(|arg| arg != "display-io") {
            return;
        }
        if args[2].ends_with("hangs") {
            std::thread::sleep(Duration::from_secs(13));
            std::process::exit(0);
        }
        let args = ["write", &args[2], SCRIPT_NAME].map(str::to_owned);
        std::process::exit(super::super::io(&args));
    }

    /// With the helper above; without root it runs as this user, whoever was asked for.
    fn started_helper(config: PathBuf) -> i32 {
        let me = nix::unistd::geteuid();
        let user = ScriptUser {
            config,
            uid: me.as_raw() + u32::from(!me.is_root()),
            gid: nix::unistd::getegid().as_raw(),
        };
        let test = "display::tests::real_files::the_helper_process";
        RealHw.script_io(test, &user, "--exact", b"lua")
    }

    #[test]
    fn the_started_helper_gets_the_script_and_its_answer_comes_back() {
        let scratch = Scratch::new();
        let config = scratch.0.join("cfg");
        assert_eq!(started_helper(config.clone()), 0);
        let script = config.join("gamescope/scripts").join(SCRIPT_NAME);
        assert_eq!(std::fs::read(script).unwrap(), b"lua");
        // A file where the folder should be.
        scratch.write("file", "");
        assert_eq!(started_helper(scratch.0.join("file")), 1);
    }

    /// Takes the ten seconds it has.
    #[test]
    fn a_helper_that_hangs_is_given_up() {
        assert_eq!(started_helper(PathBuf::from("/hangs")), 1);
    }

    #[test]
    fn only_a_file_of_the_displays_owner_is_safe() {
        let scratch = Scratch::go2();
        let edid = publish(&scratch, "edid", &original());
        let owner = std::fs::metadata(&edid).unwrap().uid();
        scratch.write("tmp/.X11-unix/X0", "");
        let socket = scratch.0.join("tmp/.X11-unix/X0");
        std::os::unix::fs::chown(socket, Some(owner), None).unwrap();
        // Root's display.
        symlink("/", scratch.0.join("tmp/.X11-unix/X1")).unwrap();
        let safe = |display| RealHw.is_safe_edid(&scratch.root(), display, &edid);
        assert!(safe(":0"));
        assert!(!safe(":1"));
    }

    #[test]
    fn a_display_without_a_number_has_no_owner() {
        let scratch = Scratch::new();
        for name in ["X", "Xa", "X0"] {
            scratch.write(&format!("tmp/.X11-unix/{name}"), "");
        }
        let owner = |display| RealHw.display_owner(&scratch.root(), display);
        for display in [":", ":a", "0"] {
            assert_eq!(owner(display), None, "{display}");
        }
        assert_eq!(owner("host:0.1"), owner(":0"));
        assert!(owner(":0").is_some());
    }

    #[test]
    #[ignore = "needs root, to give a file away"]
    fn owners_root_rewrites_a_users_edid_but_never_its_own() {
        let scratch = Scratch::go2();
        let path = publish(&scratch, "edid", &original());
        let safe = || RealHw.is_safe_edid(&scratch.root(), ":0", &path);
        let write = || {
            RealHw
                .overwrite_in_place(&path, &original(), &trimmed(), None)
                .unwrap()
        };
        std::os::unix::fs::chown(&path, Some(0), Some(0)).unwrap();
        assert!(!safe());
        assert_eq!(write(), RewriteStatus::Changed);
        assert_eq!(std::fs::read(&path).unwrap(), original());
        std::os::unix::fs::chown(&path, Some(1000), Some(1000)).unwrap();
        assert!(safe());
        assert_eq!(write(), RewriteStatus::Written);
        assert_eq!(std::fs::read(&path).unwrap(), trimmed());
    }

    #[test]
    fn a_native_profile_that_cannot_be_looked_at_is_neither_there_nor_missing() {
        let scratch = Scratch::new();
        let status = || detect_native_display_support(&scratch.root()).status;
        assert_eq!(status(), "absent");
        scratch.write("usr/share/gamescope", "a file in place of the folder");
        assert_eq!(status(), "inconclusive");
        std::fs::remove_file(scratch.0.join("usr/share/gamescope")).unwrap();
        std::fs::create_dir_all(scratch.0.join(SYSTEM_SCRIPT_REL)).unwrap();
        assert_eq!(status(), "inconclusive");
    }

    #[test]
    fn a_display_that_does_not_answer_has_no_properties() {
        let scratch = Scratch::new();
        let timeout = Duration::from_secs(5);
        let answer = RealHw.run_xprop(&scratch.root(), ":4242", &["-root"], timeout);
        assert_eq!(answer, None);
    }
}
