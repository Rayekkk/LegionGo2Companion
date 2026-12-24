// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The running game: what the panel reports, for as long as it keeps reporting, else what the processes say.

use std::time::Duration;

use dk::Value;

use super::Root;
use super::device::processes;

/// How long a report of the panel holds.
pub const LEASE: Duration = Duration::from_secs(12);
/// "No game" and the profile for it.
pub const DEFAULT_APP: &str = "0";

/// A Steam app id, or a short name of a game Steam does not know, as text; `None`: not one.
pub fn app_id(value: &Value) -> Option<String> {
    let text = match value {
        Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        Value::String(text) => text.clone(),
        _ => return None,
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    ((1..=64).contains(&text.len()) && text.bytes().all(plain)).then_some(text)
}

/// [`app_id`], where nothing (`null` or "") is also an answer: "".
pub fn app_id_or_none(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some(String::new()),
        Value::String(text) if text.is_empty() => Some(String::new()),
        _ => app_id(value),
    }
}

/// The game the panel reported at `at`, "" for none, or `None` when that is too old to trust: ask [`scan`].
pub fn reported(app: &str, at: Option<Duration>, now: Duration) -> Option<String> {
    let age = now.checked_sub(at?)?;
    (age < LEASE).then(|| if app == DEFAULT_APP { "" } else { app }.to_owned())
}

/// The game Steam started, "" for none (blocking). Steam's reaper is visible outside the game's container, and its
/// launch id is more exact than the environment other processes inherit.
pub fn scan(root: &Root) -> String {
    find(root, |_| true)
}

/// [`scan`], where the game reported last stays the one while it runs, also beside others (blocking).
pub fn scan_after(root: &Root, last: &str) -> String {
    let same = find(root, |id| id == last);
    if same.is_empty() { scan(root) } else { same }
}

fn find(root: &Root, wanted: impl Fn(&str) -> bool) -> String {
    for (file, key) in [("cmdline", "AppId="), ("environ", "SteamAppId=")] {
        for process in processes(root) {
            // a process that ended or is another user's is skipped
            let data = std::fs::read(process.join(file)).unwrap_or_default();
            let found = data.split(|b| *b == 0).find_map(|item| {
                let id = item.strip_prefix(key.as_bytes())?;
                let number = !id.is_empty() && id.iter().all(u8::is_ascii_digit) && id != b"0";
                let id = String::from_utf8_lossy(id);
                (number && wanted(&id)).then(|| id.into_owned())
            });
            if let Some(id) = found {
                return id;
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testing::random::{any_json, cases};
    use crate::core::testing::{Scratch, vectors};
    use proptest::prelude::*;

    #[test]
    fn app_ids_are_accepted_as_in_2_5_0() {
        for case in vectors("app_ids") {
            let value = &case["value"];
            assert_eq!(app_id(value).as_deref(), case["id"].as_str(), "{value}");
            assert_eq!(
                app_id_or_none(value).as_deref(),
                case["or_none"].as_str(),
                "{value}"
            );
        }
    }

    #[test]
    fn a_report_holds_for_its_lease() {
        let at = Some(Duration::from_secs(100));
        let now = |s| Duration::from_secs(s);
        assert_eq!(reported("250900", at, now(111)).as_deref(), Some("250900"));
        assert_eq!(reported("0", at, now(100)).as_deref(), Some(""));
        assert_eq!(reported("250900", at, now(112)), None);
        assert_eq!(reported("250900", at, now(99)), None);
        assert_eq!(reported("250900", None, now(100)), None);
    }

    #[test]
    fn the_launch_id_wins_over_the_inherited_environment() {
        let root = Scratch::new();
        assert_eq!(scan(&root.root()), "");
        root.write("proc/7/environ", "HOME=/x\0SteamAppId=111\0");
        root.write("proc/8/environ", "SteamAppId=0\0");
        root.write("proc/self/cmdline", "AppId=999\0");
        assert_eq!(scan(&root.root()), "111");
        root.write("proc/9/cmdline", "reaper\0SteamLaunch\0AppId=222\0--\0");
        root.write("proc/10/cmdline", "reaper\0AppId=x1\0AppId=0\0");
        assert_eq!(scan(&root.root()), "222");
        // alone, so that no other process answers first
        for id in ["", "0", "x1", "1x"] {
            let root = Scratch::new();
            root.write("proc/7/cmdline", &format!("AppId={id}\0"));
            assert_eq!(scan(&root.root()), "", "{id}");
        }
    }

    #[test]
    fn the_game_reported_last_stays_beside_others() {
        let root = Scratch::new();
        root.write("proc/7/cmdline", "reaper\0AppId=111\0");
        root.write("proc/8/cmdline", "reaper\0AppId=222\0");
        root.write("proc/9/environ", "SteamAppId=333\0");
        let root = root.root();
        for running in ["111", "222", "333"] {
            assert_eq!(scan_after(&root, running), running);
        }
        for ended in ["444", "", "22"] {
            assert_eq!(scan_after(&root, ended), scan(&root));
        }
    }

    proptest! {
        #![proptest_config(cases(64))]

        #[test]
        fn an_id_is_a_number_or_a_short_plain_name(number in any::<u64>(), name in "[A-Za-z0-9_.-]{1,64}", bad in "[^A-Za-z0-9_.-]", any in any_json()) {
            prop_assert_eq!(app_id(&number.into()), Some(number.to_string()));
            prop_assert_eq!(app_id(&name.clone().into()), Some(name.clone()));
            for wrong in [format!("{name}{bad}"), format!("{bad}{name}"), format!("{name:x<65}"), String::new()] {
                prop_assert_eq!(app_id(&wrong.into()), None);
            }
            let text = any.is_i64() || any.is_u64() || any.is_string();
            prop_assert!(text || app_id(&any).is_none());
            let nothing = any.is_null() || any == "";
            prop_assert_eq!(app_id_or_none(&any), if nothing { Some(String::new()) } else { app_id(&any) });
        }

        /// Any program may have anything in its arguments and environment.
        #[test]
        fn the_game_is_a_number_wherever_it_stands(id in 1..u32::MAX, junk in prop::collection::vec(any::<u8>(), 0..40)) {
            let root = Scratch::new();
            for (pid, file) in [("7", "environ"), ("8", "cmdline")] {
                root.write(&format!("proc/{pid}/{file}"), "");
                let path = root.0.join(format!("proc/{pid}/{file}"));
                std::fs::write(&path, &junk).unwrap();
                prop_assert_eq!(scan(&root.root()), "");
            }
            for (pid, file, item) in [("7", "environ", "SteamAppId="), ("8", "cmdline", "AppId=")] {
                let id = format!("{id}{pid}");
                let data = [&junk[..], b"\0", item.as_bytes(), id.as_bytes(), b"\0", &junk[..]].concat();
                std::fs::write(root.0.join(format!("proc/{pid}/{file}")), data).unwrap();
                prop_assert_eq!(scan(&root.root()), id);
            }
        }
    }
}
