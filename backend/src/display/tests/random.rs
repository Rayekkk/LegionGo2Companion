// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! EDIDs, what `xprop` says and the saved recovery state, with random data.

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::*;
use crate::core::testing::random::{any_json, cases, damage, with_other};

/// A base block and extensions: some DisplayID, some CTA-861, some of other kinds, all with random content.
fn edid() -> impl Strategy<Value = Vec<u8>> {
    let block = prop::collection::vec(any::<u8>(), EDID_BLOCK);
    let kind = select(vec![EXT_TAG_CTA, EXT_TAG_DISPLAYID, 0x10, 0x40]);
    (block.clone(), prop::collection::vec((kind, block), 0..5)).prop_map(
        |(mut base, extensions)| {
            base[..8].copy_from_slice(&EDID_HEADER);
            base[0x7E] = extensions.len() as u8;
            for (kind, mut block) in extensions {
                block[0] = kind;
                base.extend(block);
            }
            base
        },
    )
}

fn pending() -> impl Strategy<Value = PendingWrite> {
    let digest = "[0-9a-f]{64}";
    let numbers = any::<(u64, u64)>();
    ("/[ -~]{1,20}", numbers, prop::option::of(digest), digest).prop_map(
        |(path, (device, inode), partial_sha256, original_sha256)| PendingWrite {
            path,
            device,
            inode,
            partial_sha256,
            original_sha256,
        },
    )
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn only_displayid_is_taken_out_and_the_base_block_stays_valid(edid in edid()) {
        prop_assert!(valid_edid(&edid));
        let Some(stripped) = strip_displayid(&edid) else {
            prop_assert!(!has_displayid(&edid));
            return Ok(());
        };
        prop_assert!(has_displayid(&edid) && !has_displayid(&stripped) && valid_edid(&stripped));
        let old = Vec::from_iter(edid.chunks(EDID_BLOCK));
        let new = Vec::from_iter(stripped.chunks(EDID_BLOCK));
        let kept = old[1..].iter().filter(|block| block[0] != EXT_TAG_DISPLAYID);
        prop_assert!(new[1..].iter().eq(kept));
        prop_assert_eq!(&new[0][..0x7E], &old[0][..0x7E]);
        prop_assert_eq!(usize::from(new[0][0x7E]), new.len() - 1);
        prop_assert_eq!(new[0].iter().map(|byte| u32::from(*byte)).sum::<u32>() % 256, 0);
        prop_assert_eq!(strip_displayid(&stripped), None, "twice is once");
        prop_assert_eq!(cta_max_luminance(&stripped), cta_max_luminance(&edid));
        // our own bytes are known again, and only where we wrote them
        let action = |owned| edid_restore_action(&stripped, &edid, (1, 2), None, owned);
        prop_assert_eq!(action(Some((1, 2))), RestoreAction::Rewrite);
        prop_assert_eq!(action(Some((1, 3))), RestoreAction::NotOurs);
    }

    #[test]
    fn the_peak_luminance_is_the_coded_one(code in 1u8.., displayid in any::<bool>()) {
        let nits = cta_max_luminance(&make_edid(Some(code), displayid)).unwrap();
        prop_assert!((nits - 50.0 * 2f64.powf(f64::from(code) / 32.0)).abs() < 1e-6);
    }

    #[test]
    fn a_damaged_edid_is_refused_or_read_within_its_limits(
        edid in edid(), damage in damage(), junk in prop::collection::vec(any::<u8>(), 0..300)
    ) {
        for data in [damage.of(&edid), junk, damage.of(&make_edid(Some(143), true))] {
            let whole = !data.is_empty() && data.len() % EDID_BLOCK == 0;
            prop_assert_eq!(valid_edid(&data), whole && data.starts_with(&EDID_HEADER));
            prop_assert!(cta_max_luminance(&data).is_none_or(|nits| nits > 50.0 && nits < 12_600.0));
            if let Some(stripped) = strip_displayid(&data) {
                prop_assert!(whole && stripped.len() < data.len());
            }
        }
    }

    /// Nothing but our own or the original bytes is ever overwritten.
    #[test]
    fn foreign_bytes_are_left_alone(edid in edid(), damage in damage(), other in edid()) {
        for current in [damage.of(&edid), other] {
            let action = edid_restore_action(&current, &edid, (1, 2), None, None);
            let ours = strip_displayid(&edid).as_ref() == Some(&current);
            prop_assert_eq!(action == RestoreAction::Written, current == edid);
            prop_assert_eq!(action == RestoreAction::Rewrite, ours);
        }
    }

    #[test]
    fn the_path_of_the_edid_is_read_as_it_was_set(
        path in "/[ !#-~]{0,40}", damage in damage(), other in ".{0,30}"
    ) {
        let line = format!("{ATOM_EDID_PATH}(UTF8_STRING) = \"{path}\"");
        let (atom, raw) = parse_prop_line(&line).unwrap();
        prop_assert_eq!((atom, as_path(raw.as_deref())), (ATOM_EDID_PATH, Some(path)));
        let missing = format!("{ATOM_EDID_PATH}:  not found.");
        prop_assert_eq!(parse_prop_line(&missing), Some((ATOM_EDID_PATH, None)));
        prop_assert_eq!(parse_prop_line(&format!("X{line}")), None);
        for line in [damage.text(&line), other] {
            if let Some((_, raw)) = parse_prop_line(&line) {
                prop_assert!(line.starts_with(ATOM_EDID_PATH));
                if let Some(path) = as_path(raw.as_deref()) {
                    let quoted = format!("\"{path}");
                    prop_assert!(line.contains(&quoted));
                }
            }
        }
    }

    #[test]
    fn one_changed_byte_makes_a_script_foreign(
        at in any::<Index>(), byte in any::<u8>(), crlf in any::<bool>()
    ) {
        let lf = OURS.replace("\r\n", "\n");
        let text = if crlf { lf.replace('\n', "\r\n") } else { lf };
        prop_assert!(is_our_script(Some(text.as_bytes())));
        let mut changed = text.clone().into_bytes();
        let at = at.index(changed.len());
        changed[at] = byte;
        prop_assert_eq!(is_our_script(Some(&changed)), changed == text.as_bytes());
    }
}

proptest! {
    #![proptest_config(cases(48))]

    #[test]
    fn a_pending_write_is_known_only_whole(
        pending in pending(), which in any::<Index>(), other in prop::option::of(any_json())
    ) {
        let saved = json!({
            "schema": 1, "path": pending.path, "device": pending.device, "inode": pending.inode,
            "partial_sha256": pending.partial_sha256, "original_sha256": pending.original_sha256,
        });
        let read = |saved: &Value| {
            let rig = Rig::new();
            let file = json!({ "edid_write_pending": saved }).to_string();
            std::fs::create_dir_all(&rig.env.settings).unwrap();
            std::fs::write(rig.env.settings.join("display_settings.json"), file).unwrap();
            rig.module.worker().read_pending(&rig.env)
        };
        prop_assert_eq!(read(&saved), Some(pending.clone()));
        let (key, changed) = with_other(saved, &which, other.clone());
        match read(&changed) {
            // without the digest of a half-written file only the two whole ones are known
            Some(read) if key == "partial_sha256" => {
                let partial = other.as_ref().and_then(Value::as_str).map(str::to_owned);
                prop_assert_eq!(read, PendingWrite { partial_sha256: partial, ..pending });
            }
            Some(_) => prop_assert!(other.is_some()),
            None => prop_assert!(key != "partial_sha256"),
        }
    }

    #[test]
    fn a_damaged_backup_is_never_put_back(edid in edid(), damage in damage()) {
        let rig = Rig::new();
        let worker = rig.module.worker();
        prop_assert!(worker.save_edid_backup(&rig.env, &edid));
        prop_assert_eq!(worker.load_edid_backup(&rig.env), Some(edid.clone()));
        let damaged = damage.of(&edid);
        std::fs::write(rig.env.root.path(EDID_BACKUP_REL), &damaged).unwrap();
        let kept = valid_edid(&damaged).then_some(damaged);
        prop_assert_eq!(worker.load_edid_backup(&rig.env), kept);
    }
}
