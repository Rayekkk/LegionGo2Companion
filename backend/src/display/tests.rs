// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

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

struct FakeState {
    edid_path: Option<PathBuf>,
    safe: bool,
    inode: u64,
    unreadable: bool,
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
            unreadable: false,
        }));
        (Arc::new(Self { state: st.clone() }), st)
    }
}

impl DisplayHw for FakeHw {
    fn gamescope_running(&self, _root: &Root) -> bool {
        true
    }

    fn display_candidates(&self, _root: &Root) -> Vec<String> {
        vec![":0".into()]
    }

    fn run_xprop(
        &self,
        _root: &Root,
        _display: &str,
        args: &[&str],
        _timeout: Duration,
    ) -> Option<String> {
        let path = self.state.lock().unwrap().edid_path.clone()?;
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
        if st.unreadable {
            return Err(Error::os(Some(13), "Permission denied"));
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
        let id = self.file_identity(path)?;
        if expected_id.is_some_and(|e| e != id) {
            return Ok(RewriteStatus::Changed);
        }
        if std::fs::read(path)? != expected {
            return Ok(RewriteStatus::Changed);
        }
        std::fs::write(path, replacement)?;
        Ok(RewriteStatus::Written)
    }

    fn script_io(
        &self,
        _op: &str,
        _base: &Path,
        _leaf: &str,
        _data: &[u8],
        _uid: u32,
        _gid: u32,
    ) -> i32 {
        0
    }
}

struct Rig {
    scratch: Scratch,
    env: Env,
    module: Display,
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
            module: Display::with_hw(hw),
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

        rig.hw.lock().unwrap().unreadable = true;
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

#[cfg(unix)]
#[test]
fn display_io_writes_and_unlinks_safely() {
    let scratch = Scratch::new();
    let base = scratch.0.join("cfg");
    assert_eq!(
        run_display_io(&[
            "unlink".into(),
            base.to_string_lossy().into_owned(),
            SCRIPT_NAME.into()
        ]),
        2
    );
    let scripts = base.join("gamescope/scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(scripts.join(SCRIPT_NAME), b"test").unwrap();
    assert_eq!(
        run_display_io(&[
            "unlink".into(),
            base.to_string_lossy().into_owned(),
            SCRIPT_NAME.into()
        ]),
        0
    );
    assert!(!scripts.join(SCRIPT_NAME).exists());
}
