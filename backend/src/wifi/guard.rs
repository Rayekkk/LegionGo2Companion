// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The process a systemd timer starts (`wifi-guard`): it undoes a change the plugin began and did not end. It runs
//! from its own copy, since Decky deletes the plugin's folder at every update.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dk::{Value, json};

use super::hw::{Net, System};
use super::parse::{BAND_POLICY_JOURNAL_FILE, BAND_POLICY_OFF};
use super::transaction::{Object, retryable, text};
use crate::core::clock::Clock;
use crate::core::root::Root;
use crate::diag::{Diag, Key};

/// The plugin may hold the lock for one change, and the change may wait for a slow program at every step.
const LOCK_LIMIT: Duration = Duration::from_secs(15 * 60);
/// Nobody else brings the network back when the plugin is gone, and Wi-Fi may be only just starting.
const ATTEMPTS: u32 = 3;
const PAUSE: Duration = Duration::from_secs(20);

/// The exit code of `wifi-guard`: 0 done or nothing to do, 1 the network needs attention, 2 refused.
pub fn guard(args: &[String]) -> i32 {
    let (root, clock) = (Root::system(), Clock::real());
    let diag = Diag::worker(&root, &clock, "wifi");
    diag.note_panics();
    run(&Net::guard(root, clock, diag, Arc::new(System)), args)
}

pub(super) fn run(net: &Net, args: &[String]) -> i32 {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--probe"] => return 0,
        ["--rollback-band-policy", BAND_POLICY_JOURNAL_FILE] => {}
        _ => return 2,
    }
    net.event("watchdog_recovery_started").log();
    let mut code = attempt(net);
    for _ in 1..ATTEMPTS {
        if code != 1 {
            break;
        }
        net.clock.wait(PAUSE);
        code = attempt(net);
    }
    let mut event = net.event("watchdog_recovery_finished");
    if code != 0 {
        event = event.failure();
    }
    event
        .with(Key::Returncode, code)
        .with(Key::Pending, code != 0)
        .log();
    code
}

fn attempt(net: &Net) -> i32 {
    match trusted(&net.root.path(BAND_POLICY_JOURNAL_FILE)) {
        Ok(true) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return 0, // it ended in time
        _ => return 2,
    }
    let Ok(Some(_lock)) = net.lock(LOCK_LIMIT) else {
        return 1;
    };
    let Some(mut journal) = net.load_journal() else {
        return 0;
    };
    let settings = PathBuf::from(text(&journal, "settings_file"));
    let known = journal.get("schema") == Some(&json!(1))
        && settings.is_absolute()
        && settings.ends_with("wifi_settings.json");
    let (true, Some(folder)) = (known, settings.parent()) else {
        return 2;
    };
    match text(&journal, "phase") {
        "pending" | "applying" | "rolling_back" => {}
        "rollback_failed" if retryable(&journal) => {}
        "rollback_failed" => return 1,
        _ => return 0, // the change was verified: it stays
    }
    let mut net = net.clone();
    net.settings = folder.to_owned();
    let gone = plugin_gone(&journal);
    if gone || journal.get("mode_target").and_then(Value::as_str) == Some(BAND_POLICY_OFF) {
        net.aim_for_off(&mut journal);
    }
    if !net
        .restore(&mut journal, "automatic watchdog timeout")
        .is_empty()
    {
        return 1;
    }
    if gone {
        // nobody else will clear these
        let _ = net.remove_journal();
        let _ = net.remove_guard();
    }
    0
}

/// Whether the plugin was deleted since: a journal of 2.5.0 does not say where it was.
fn plugin_gone(journal: &Object) -> bool {
    let folder = text(journal, "program_dir");
    !folder.is_empty() && !Path::new(folder).exists()
}

/// Whether only this user (root) can have written the journal.
fn trusted(path: &Path) -> std::io::Result<bool> {
    let file = fs::symlink_metadata(path)?;
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    let folder = fs::symlink_metadata(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let me = nix::unistd::geteuid().as_raw();
        let mine = |info: &fs::Metadata| info.uid() == me && info.mode() & 0o022 == 0;
        if !mine(&file) || !mine(&folder) {
            return Ok(false);
        }
    }
    Ok(file.is_file() && folder.is_dir())
}
