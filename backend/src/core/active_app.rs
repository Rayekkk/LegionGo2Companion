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
    for (file, key) in [("cmdline", "AppId="), ("environ", "SteamAppId=")] {
        for process in processes(root) {
            // a process that ended or is another user's is skipped
            let data = std::fs::read(process.join(file)).unwrap_or_default();
            let found = data.split(|b| *b == 0).find_map(|item| {
                let id = item.strip_prefix(key.as_bytes())?;
                let number = !id.is_empty() && id.iter().all(u8::is_ascii_digit) && id != b"0";
                number.then(|| String::from_utf8_lossy(id).into_owned())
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
    use crate::core::testing::{Scratch, vectors};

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
    }
}
