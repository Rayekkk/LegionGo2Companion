// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! One change of the network: written down first, undone when it fails, and undone by the guard, a separate process
//! started by a systemd timer, when this one dies in the middle.
//!
//! The journal has the format of 2.5.0 (schema 1) with more fields: `program_dir` (the installed plugin),
//! `iwd_restarted` (iwd runs with the new setting), [`OWED`], [`ONLY_OWED`] and [`ONLY_CONNECTION`]. What was
//! written is put back only where the value is still ours; a working connection, or a network the user chose meanwhile,
//! is never dropped.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dk::{Error, Map, Value, json};

use super::hw::{CmdResult, Net};
use super::parse::{
    BAND_POLICY_JOURNAL_FILE, BAND_POLICY_OFF, BAND_POLICY_ROLLBACK_SECONDS,
    BAND_POLICY_ROLLBACK_UNIT_PREFIX, BAND_POLICY_STATE_DIR, IwdSnapshot,
    MANUAL_RECONNECT_ROLLBACK_SECONDS, WIFI_GUARD_FILE, normalize_bssid,
};
use super::refusal;
use crate::core::store::{Replace, load_object, write_object};
use crate::diag::{Key, shown};

pub(super) type Object = Map<String, Value>;

/// The step to a better band made by the monitor: it writes no setting, it only drops the connection.
pub(super) const AUTOMATIC: &str = "automatic_high_band_reconnect";
pub(super) const MANUAL: &str = "manual_high_band_reconnect";
/// The longest one attempt of NetworkManager to connect may take.
pub(super) const ACTIVATION: Duration = Duration::from_secs(25);
/// The same for the monitor's step, which nobody asked for.
pub(super) const AUTOMATIC_ACTIVATION: Duration = Duration::from_secs(5);

pub(super) const BAND: &str = "802-11-wireless.band";
pub(super) const BSSID: &str = "802-11-wireless.bssid";
/// The network the user had taken when undoing restarted iwd, until it or another one works.
pub(super) const OWED: &str = "rollback_owed_uuid";
/// All but that network is as it was before the operation.
const ONLY_OWED: &str = "rollback_only_owed";
/// The same for any network: that one, or the one the operation dropped.
const ONLY_CONNECTION: &str = "rollback_only_connection";
/// "applying" is from 2.2.0 and means "pending".
const PHASES: [&str; 7] = [
    "pending",
    "applying",
    "verified",
    "committed",
    "rolling_back",
    "rolled_back",
    "rollback_failed",
];

pub(super) fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

pub(super) fn text<'a>(object: &'a Object, key: &str) -> &'a str {
    object.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub(super) fn object(parent: &Object, key: &str) -> Object {
    let found = parent.get(key).and_then(Value::as_object);
    found.cloned().unwrap_or_default()
}

pub(super) fn flag(object: &Object, key: &str) -> bool {
    object.get(key) == Some(&Value::Bool(true))
}

/// Write several fields.
pub(super) fn set(journal: &mut Object, fields: Value) {
    journal.extend(fields.as_object().cloned().unwrap_or_default());
}

fn planned(mutations: &Object, name: &str) -> Option<Object> {
    Some(object(mutations, name)).filter(|mutation| flag(mutation, "planned"))
}

/// Whether the journal is of an operation that only dropped the connection.
pub(super) fn connection_only(journal: &Object) -> bool {
    let mutations = journal.get("mutations").and_then(Value::as_object);
    text(journal, "operation") == AUTOMATIC && mutations.is_some_and(Map::is_empty)
}

/// Whether a rollback undid everything but could not bring a connection back.
fn connection_left(journal: &Object) -> bool {
    text(journal, "phase") == "rollback_failed"
        && (flag(journal, ONLY_CONNECTION) || connection_only(journal))
}

/// Whether a failed rollback can be tried again: the journal still says what to put back.
pub(super) fn retryable(journal: &Object) -> bool {
    let Some(mutations) = journal.get("mutations").and_then(Value::as_object) else {
        return false;
    };
    let writes = mutations
        .keys()
        .any(|name| planned(mutations, name).is_some());
    let uuid = text(journal, "rollback_reconnect_uuid");
    let drops = text(journal, "operation") == AUTOMATIC
        && flag(journal, "rollback_reconnect_required")
        && !uuid.is_empty()
        && uuid == text(&object(journal, "profile_before"), "uuid");
    journal.get("schema") == Some(&json!(1))
        && !object(journal, "settings_before").is_empty()
        && (writes || drops)
}

pub(super) fn conflicts_of(journal: &Object) -> Vec<String> {
    let found = journal.get("rollback_conflicts").and_then(Value::as_array);
    let texts = found.into_iter().flatten().filter_map(Value::as_str);
    texts.map(str::to_owned).collect()
}

/// What keeps the Wi-Fi settings closed; empty when nothing does.
pub(super) fn recovery_issues(journal: Option<&Object>) -> Vec<String> {
    let Some(journal) = journal else {
        return vec![];
    };
    match text(journal, "phase") {
        "rollback_failed" => {
            let conflicts = conflicts_of(journal).join("; ");
            vec![match conflicts.is_empty() {
                true => "band policy rollback failed".to_owned(),
                false => format!("band policy rollback failed: {conflicts}"),
            }]
        }
        phase if PHASES.contains(&phase) => vec![],
        "" => vec!["band policy journal has unknown phase: missing".to_owned()],
        phase => vec![format!("band policy journal has unknown phase: {phase}")],
    }
}

/// The iwd modifier a policy's saved state says it wrote.
pub(super) fn applied_iwd(state: &Object) -> IwdSnapshot {
    let applied = object(state, "applied");
    modifier(&applied, "iwd_modifier_present", "iwd_modifier_value")
}

fn expected_iwd(mutation: &Object) -> IwdSnapshot {
    modifier(mutation, "expected_present", "expected_value")
}

fn modifier(from: &Object, present: &str, value: &str) -> IwdSnapshot {
    IwdSnapshot {
        modifier_present: flag(from, present),
        modifier_value: text(from, value).to_owned(),
        ..IwdSnapshot::default()
    }
}

fn require_reconnect(journal: &mut Object, uuid: &str) {
    set(
        journal,
        json!({
            "rollback_reconnect_required": true,
            "rollback_reconnect_uuid": uuid,
            "rollback_reconnect_completed": false,
        }),
    );
}

/// A field's value as it compares: nmcli writes the colons of an address with backslashes.
fn normal(key: &str, value: &str) -> String {
    match key {
        BSSID => normalize_bssid(value),
        _ => value.to_owned(),
    }
}

/// The guard as systemd starts it. By way of `env`, a program of the system: where SELinux is on (Bazzite) systemd may
/// not start a file of `/var/lib` itself.
const GUARD: [&str; 3] = ["/usr/bin/env", WIFI_GUARD_FILE, "wifi-guard"];

fn unit(what: &str) -> String {
    let (pid, now) = (std::process::id(), unix_now().as_millis());
    format!("{BAND_POLICY_ROLLBACK_UNIT_PREFIX}{what}-{pid}-{now}")
}

impl Net {
    /// The journal on the disk. One that cannot be read has the phase "unreadable", which keeps everything closed.
    pub(super) fn load_journal(&self) -> Option<Object> {
        match load_object(&self.root.path(BAND_POLICY_JOURNAL_FILE)) {
            Ok(journal) => journal,
            Err(error) => {
                self.diag
                    .transition("wifi", "recovery_journal", "unreadable")
                    .failure()
                    .error(&error)
                    .log();
                let mut unreadable = Object::new();
                let reason = [shown(&error)];
                set(
                    &mut unreadable,
                    json!({"schema": 0, "phase": "unreadable", "rollback_conflicts": reason}),
                );
                Some(unreadable)
            }
        }
    }

    pub(super) fn save_journal(&self, journal: &Object) -> Result<(), Error> {
        self.private_folder(BAND_POLICY_STATE_DIR)?;
        let how = Replace {
            strict_sync: true,
            ..Replace::default()
        };
        let path = self.root.path(BAND_POLICY_JOURNAL_FILE);
        write_object(&self.diag, &path, journal, how)?;
        let phase = text(journal, "phase");
        let operation = match text(journal, "operation") {
            known @ (AUTOMATIC | MANUAL) => known,
            _ => "band_policy",
        };
        let state = format!("{operation}:{phase}");
        let mut event = self.diag.transition("wifi", "transaction", &state);
        if phase == "rollback_failed" {
            event = event.warning();
        }
        let open = !matches!(phase, "committed" | "rolled_back");
        event
            .with(Key::Operation, operation)
            .with(Key::Phase, phase)
            .with(Key::Store, "band_policy")
            .with(Key::Pending, open)
            .with(Key::Restored, phase == "rolled_back")
            .log();
        Ok(())
    }

    /// Save it during a rollback or after a commit: when the disk refuses, the network still comes first.
    fn note(&self, journal: &Object) {
        if let Err(error) = self.save_journal(journal) {
            self.event("recovery_journal_not_saved")
                .failure()
                .error(&error)
                .repeat()
                .log();
        }
    }

    /// The journal of something about to begin.
    pub(super) fn new_journal(&self, operation: &str, fields: Value) -> Object {
        let now = unix_now();
        let mut journal = Object::new();
        let id = format!("{}-{}", std::process::id(), now.as_millis());
        set(&mut journal, json!({"schema": 1, "operation_id": id}));
        if !operation.is_empty() {
            let delay = MANUAL_RECONNECT_ROLLBACK_SECONDS;
            set(
                &mut journal,
                json!({"operation": operation, "rollback_delay_seconds": delay}),
            );
        }
        let settings = self.settings.join("wifi_settings.json");
        set(
            &mut journal,
            json!({
                "phase": "pending",
                "created_at": now.as_secs(),
                "settings_file": settings.to_string_lossy(),
                "program_dir": self.plugin.as_deref().map(|plugin| plugin.to_string_lossy()),
                "mutations": {},
            }),
        );
        set(&mut journal, fields);
        journal
    }

    /// Copy the guard out of the plugin's folder and run it once the way the timer will, doing nothing: one that
    /// systemd cannot start would be no guard.
    fn try_guard(&self) -> CmdResult {
        if let Err(error) = self.install_guard() {
            return CmdResult::fail(shown(&error));
        }
        let unit = format!("--unit={}", unit("-probe"));
        let mut cmd = vec!["/usr/bin/systemd-run", "--quiet", "--collect"];
        cmd.extend(["--wait", &unit]);
        cmd.extend(GUARD);
        cmd.push("--probe");
        let mut tried = self.run(&cmd, 8);
        if !tried.success && tried.stderr.is_empty() {
            tried.stderr = "The rollback guard did not start.".into();
        }
        tried
    }

    fn set_timer(&self, journal: &mut Object) -> Result<CmdResult, Error> {
        let unit = unit("");
        set(journal, json!({"rollback_unit": unit}));
        self.save_journal(journal)?;
        let seconds = journal.get("rollback_delay_seconds");
        let seconds = seconds
            .and_then(Value::as_u64)
            .unwrap_or(BAND_POLICY_ROLLBACK_SECONDS)
            .clamp(30, BAND_POLICY_ROLLBACK_SECONDS);
        let (unit, active) = (format!("--unit={unit}"), format!("--on-active={seconds}s"));
        let mut cmd = vec!["/usr/bin/systemd-run", "--quiet", "--collect"];
        cmd.extend([&unit, &active, "--timer-property=AccuracySec=1s"]);
        cmd.extend(GUARD);
        cmd.extend(["--rollback-band-policy", BAND_POLICY_JOURNAL_FILE]);
        Ok(self.run(&cmd, 8))
    }

    /// Save the journal and set the guard's timer before anything changes. `Some` is the refusal when that does not
    /// work; nothing was changed then.
    pub(super) fn arm(
        &self,
        journal: &mut Object,
        mut extra: Object,
    ) -> Result<Option<Value>, Error> {
        let (mut armed, mut stage) = (self.try_guard(), "probe");
        if armed.success {
            stage = "timer";
            armed = self.set_timer(journal)?;
            if armed.success {
                return Ok(None);
            }
            self.remove_journal()?;
        }
        let event = self.event("rollback_not_armed").failure();
        event.with(Key::Stage, stage).log();
        set(&mut extra, json!({"detail": armed.stderr}));
        Ok(Some(refusal(
            "rollback_watchdog_failed",
            "Automatic rollback could not be armed; no changes were made.",
            extra,
        )))
    }

    pub(super) fn disarm(&self, journal: &Object) {
        let unit = text(journal, "rollback_unit");
        if !unit.starts_with(BAND_POLICY_ROLLBACK_UNIT_PREFIX) {
            return;
        }
        let service = format!("{unit}.service");
        for what in [&format!("{unit}.timer"), &service] {
            self.run(&["/usr/bin/systemctl", "stop", what], 4);
        }
        self.run(&["/usr/bin/systemctl", "reset-failed", &service], 4);
    }

    /// The operation is over and its journal says so; what cannot be cleared now is at the next start.
    fn close_journal(&self, journal: &Object) {
        self.disarm(journal);
        if let Err(error) = self.remove_journal() {
            self.event("recovery_journal_not_removed")
                .warning()
                .error(&error)
                .log();
        }
    }

    /// The change was verified: save that, then the settings it carries, then that all is done.
    pub(super) fn commit(
        &self,
        journal: &mut Object,
        frequency: Option<u32>,
        settings: Option<Object>,
    ) -> Result<(), Error> {
        set(
            journal,
            json!({"phase": "verified", "verified_frequency": frequency}),
        );
        if let Some(settings) = &settings {
            set(journal, json!({"settings_after": settings}));
        }
        self.save_journal(journal)?;
        if let Some(settings) = &settings {
            self.save_settings(settings)?;
        }
        set(journal, json!({"phase": "committed"}));
        self.save_journal(journal)?;
        self.close_journal(journal);
        Ok(())
    }

    /// Write one field of a profile and read it back.
    pub(super) fn set_profile_field(
        &self,
        uuid: &str,
        key: &str,
        value: &str,
        rejected: &str,
        unverified: &str,
    ) -> Result<(), Error> {
        let written = self.nmcli_modify(uuid, key, value);
        if !written.success {
            let silent = written.stderr.is_empty();
            let reason = if silent { rejected } else { &written.stderr };
            return Err(Error::refusal(reason));
        }
        let read = self.nmcli_get(uuid, key);
        match read.is_ok_and(|found| normal(key, &found) == normal(key, value)) {
            true => Ok(()),
            false => Err(Error::refusal(unverified)),
        }
    }

    /// Save what is about to be written, write it, save that it was.
    pub(super) fn mutate(
        &self,
        journal: &mut Object,
        name: &str,
        expected: Value,
        write: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut mutations = object(journal, "mutations");
        let mut mutation = expected;
        mutation["planned"] = json!(true);
        mutation["applied"] = json!(false);
        mutations.insert(name.to_owned(), mutation.clone());
        set(journal, json!({"mutations": mutations}));
        self.save_journal(journal)?;
        write()?;
        mutation["applied"] = json!(true);
        mutations.insert(name.to_owned(), mutation);
        set(journal, json!({"mutations": mutations}));
        self.save_journal(journal)
    }

    /// Undo a failed operation. The journal and the timer stay unless that worked.
    pub(super) fn roll_back(&self, journal: &mut Object, reason: &str) -> Vec<String> {
        let net = self.finishing();
        let conflicts = net.restore(journal, reason);
        if conflicts.is_empty() {
            net.close_journal(journal);
        }
        conflicts
    }

    /// Put back what the operation wrote, where it is still as it was written, and the connection it dropped. What
    /// stood in the way is returned and saved; the connection is brought back also then.
    pub(super) fn restore(&self, journal: &mut Object, reason: &str) -> Vec<String> {
        set(
            journal,
            json!({"phase": "rolling_back", "rollback_reason": reason}),
        );
        self.note(journal);
        let mut conflicts = vec![];
        let mutations = object(journal, "mutations");
        let automatic = connection_only(journal);
        let iwd_only = mutations.keys().all(|name| name == "iwd") && !mutations.is_empty();
        let mut active_at_first = self.active_uuid(None);

        if let Some(mutation) = planned(&mutations, "iwd") {
            self.restore_iwd(journal, &mutation, &mut conflicts);
        }
        let profile = object(journal, "profile_before");
        let uuid = text(&profile, "uuid").to_owned();
        let fields = [("nm_band", BAND, "band"), ("nm_bssid", BSSID, "bssid")];
        for (name, key, field) in fields {
            if let Some(mutation) = planned(&mutations, name)
                && !uuid.is_empty()
            {
                let expected = normal(key, text(&mutation, "expected"));
                let before = normal(key, text(&profile, field));
                let reconnect = name == "nm_band" && flag(&profile, "was_active");
                let put_back =
                    self.restore_field(journal, &uuid, key, &expected, &before, reconnect);
                conflicts.extend(put_back.err());
            }
        }

        // SteamOS went to wpa_supplicant meanwhile: the running manager and its connection are its own. The file of
        // the resting iwd must not start iwd beside it, nor bring back a profile the user may have forgotten.
        let backend = self.current_backend();
        if backend == Some("wpa_supplicant") {
            set(
                journal,
                json!({
                    "rollback_iwd_restart_required": false,
                    "rollback_iwd_runtime_skipped_backend": backend,
                }),
            );
            if iwd_only || automatic {
                set(
                    journal,
                    json!({
                        "rollback_reconnect_required": false,
                        "rollback_reconnect_skipped_backend": backend,
                    }),
                );
            }
            set(journal, json!({OWED: ""}));
            self.note(journal);
        }
        let restart_due = |journal: &Object| {
            flag(journal, "rollback_iwd_restart_required")
                && !flag(journal, "rollback_iwd_restart_completed")
        };
        let mut just_restarted = false;
        if restart_due(journal) {
            self.note_owed(journal, active_at_first.as_deref());
            match self.restart_iwd() {
                Err(error) => conflicts.push(format!("iwd restart failed: {}", shown(&error))),
                Ok(()) => {
                    set(journal, json!({"rollback_iwd_restart_completed": true}));
                    self.note(journal);
                    active_at_first = None;
                    just_restarted = true;
                }
            }
        }
        let mut undone = conflicts.is_empty();
        let mut still_owed = None;
        if !text(journal, OWED).is_empty() && !restart_due(journal) {
            still_owed = self.rejoin(journal, backend, just_restarted).err();
        }
        if flag(journal, "rollback_reconnect_required")
            && !flag(journal, "rollback_reconnect_completed")
        {
            still_owed = None; // the operation's own network will do, and its error says enough
            let joined = self.reconnect_again(journal, backend, active_at_first);
            conflicts.extend(joined.err());
        }

        if undone && let Err(error) = self.put_settings_back(&object(journal, "settings_before")) {
            undone = false;
            conflicts.push(format!("WiFi settings restore failed: {}", shown(&error)));
        }
        set(
            journal,
            json!({ONLY_OWED: conflicts.is_empty() && still_owed.is_some()}),
        );
        conflicts.extend(still_owed);
        set(
            journal,
            json!({ONLY_CONNECTION: undone && !conflicts.is_empty()}),
        );
        set(
            journal,
            match conflicts.is_empty() {
                true => json!({"phase": "rolled_back"}),
                false => json!({"phase": "rollback_failed", "rollback_conflicts": conflicts}),
            },
        );
        set(journal, json!({"rolled_back_at": unix_now().as_secs()}));
        self.note(journal);
        conflicts
    }

    /// The settings change only with a commit: mostly they are still the earlier ones, also on a full disk.
    fn put_settings_back(&self, before: &Object) -> Result<(), Error> {
        let now = self.load_settings()?;
        match before
            .iter()
            .all(|(key, value)| now.get(key) == Some(value))
        {
            true => Ok(()),
            false => self.save_settings(before),
        }
    }

    fn restore_iwd(&self, journal: &mut Object, mutation: &Object, conflicts: &mut Vec<String>) {
        let now = self.iwd_snapshot();
        let before = IwdSnapshot::from_json(journal.get("iwd_before").unwrap_or(&Value::Null));
        if !now.matches(&expected_iwd(mutation)) {
            if !now.matches(&before) {
                conflicts.push("iwd setting changed outside Legion Go 2 Companion".into());
            }
            return;
        }
        if now.matches(&before) && flag(journal, "iwd_restarted") {
            return; // the operation had got that far, and iwd runs with it
        }
        // Saved before the file changes: after a power cut in between, the file alone would look finished while iwd
        // still ran with the old setting.
        let iwd = self.current_backend() != Some("wpa_supplicant");
        set(
            journal,
            json!({"rollback_iwd_restart_required": iwd, "rollback_iwd_restart_completed": false}),
        );
        let active = text(journal, "active_uuid_before").to_owned();
        if iwd && !active.is_empty() {
            require_reconnect(journal, &active);
        }
        self.note(journal);
        match self.restore_iwd_modifier(&before) {
            Err(error) => conflicts.push(format!("iwd restore failed: {}", shown(&error))),
            Ok(()) if !self.iwd_snapshot().matches(&before) => {
                conflicts.push("iwd restore could not be verified".into());
            }
            Ok(()) => {
                set(journal, json!({"rollback_iwd_file_restored": true}));
                self.note(journal);
            }
        }
    }

    fn restore_field(
        &self,
        journal: &mut Object,
        uuid: &str,
        key: &str,
        expected: &str,
        before: &str,
        reconnect: bool,
    ) -> Result<(), String> {
        let label = if key == BAND { "band" } else { "BSSID" };
        let read = || Some(normal(key, &self.nmcli_get(uuid, key).ok()?));
        let Some(now) = read() else {
            return Err(format!("could not read the saved WiFi profile {label}"));
        };
        if reconnect {
            // also with a value that is not ours any more: the connection was dropped all the same
            require_reconnect(journal, uuid);
            self.note(journal);
        }
        if now != expected {
            return match now == before {
                true => Ok(()),
                false => Err(format!(
                    "profile {label} changed outside Legion Go 2 Companion"
                )),
            };
        }
        let written = self.nmcli_modify(uuid, key, before);
        if !written.success {
            let reason = written.stderr;
            return Err(format!("NetworkManager {label} restore failed: {reason}"));
        }
        match read().as_deref() == Some(before) {
            true => Ok(()),
            false => Err(format!(
                "NetworkManager {label} restore could not be verified"
            )),
        }
    }

    /// Save which network the restart of iwd is about to drop: this process may die before that one is back.
    fn note_owed(&self, journal: &mut Object, active: Option<&str>) {
        if let Some(active) = active
            && (text(journal, OWED).is_empty() || self.connected_uuid(None).is_some())
        {
            let own = flag(journal, "rollback_reconnect_required")
                && !flag(journal, "rollback_reconnect_completed")
                && text(journal, "rollback_reconnect_uuid") == active;
            // the operation's own is brought back anyway
            set(journal, json!({OWED: if own { "" } else { active }}));
            self.note(journal);
        }
    }

    /// Bring back the network undoing has dropped: the user chose it, so it comes before the operation's. Only right
    /// after the restart does it also replace one that connected by itself.
    fn rejoin(
        &self,
        journal: &mut Object,
        backend: Option<&str>,
        just_restarted: bool,
    ) -> Result<(), String> {
        if backend.is_none() && !just_restarted {
            return Err("The active WiFi backend could not be verified for recovery".into());
        }
        let uuid = text(journal, OWED).to_owned();
        match self.reconnect(&uuid, false, ACTIVATION, None, !just_restarted) {
            Ok(()) => set(journal, json!({"rollback_reconnect_completed": true})),
            Err(_) if self.nm_profile_gone(&uuid) => {}
            Err(error) => return Err(format!("WiFi reconnect failed: {}", shown(&error))),
        }
        set(journal, json!({OWED: ""}));
        self.note(journal);
        Ok(())
    }

    /// Bring back the connection the operation dropped, unless it or another network works.
    fn reconnect_again(
        &self,
        journal: &mut Object,
        backend: Option<&str>,
        active_at_first: Option<String>,
    ) -> Result<(), String> {
        if backend.is_none() {
            return Err("The active WiFi backend could not be verified for recovery".into());
        }
        let uuid = text(journal, "rollback_reconnect_uuid").to_owned();
        if uuid.is_empty() {
            return Ok(());
        }
        let owed = !text(journal, OWED).is_empty();
        let automatic = connection_only(journal);
        let iface = match automatic {
            true => text(journal, "automatic_iface").to_owned(),
            false => String::new(),
        };
        let bound = Some(iface.as_str()).filter(|iface| !iface.is_empty());
        let other = |found: Option<String>| found.is_some_and(|found| found != uuid);
        let active = self.profile_is_active(&uuid, bound);
        let works = active && self.link_frequency(bound).is_some();
        // a connection that works, or another network the user chose, stays as it is
        if !works && !other(active_at_first) && !other(self.active_uuid(bound)) {
            if let Some(iface) = bound
                && !active
                && self.card_changed(journal, iface)
            {
                return Err("The WiFi device changed during automatic reconnection".into());
            }
            let (cycle, activation) = match automatic {
                true => (active, AUTOMATIC_ACTIVATION),
                false => (!flag(journal, "rollback_iwd_restart_required"), ACTIVATION),
            };
            self.reconnect(&uuid, cycle, activation, bound, owed)
                .map_err(|error| format!("WiFi reconnect failed: {}", shown(&error)))?;
        }
        if owed && !self.online() {
            return Err("WiFi reconnect failed: another network is still connecting".into());
        }
        set(
            journal,
            json!({"rollback_reconnect_completed": true, OWED: ""}),
        );
        self.note(journal);
        Ok(())
    }

    fn card_changed(&self, journal: &Object, iface: &str) -> bool {
        let Some(ifindex) = self.ifindex(iface) else {
            return true;
        };
        let same_boot = self.boot_id() == text(journal, "automatic_boot_id");
        (same_boot && journal.get("automatic_ifindex") != Some(&json!(ifindex)))
            || self.live_driver(Some(iface)) != "mt7921e"
    }

    /// Finish or undo what an earlier run left. `Err` holds what still stands in the way.
    pub(super) fn recover(&self) -> Result<(), Vec<String>> {
        let Some(mut journal) = self.load_journal() else {
            return Ok(());
        };
        let net = self.finishing();
        let phase = text(&journal, "phase").to_owned();
        let done = match phase.as_str() {
            "pending" | "applying" | "rolling_back" => {
                net.recovered(&mut journal, "interrupted operation")
            }
            "rollback_failed" if retryable(&journal) => {
                net.recovered(&mut journal, "retrying incomplete rollback")
            }
            "rollback_failed" => Err(conflicts_of(&journal)),
            "verified" => net
                .save_settings(&object(&journal, "settings_after"))
                .map_err(|error| vec![shown(&error)]),
            "committed" | "rolled_back" => Ok(()),
            _ => Err(vec![format!("unknown journal phase: {phase}")]),
        };
        let done = done.and_then(|()| {
            net.disarm(&journal);
            let removed = net.remove_journal();
            removed.map_err(|error| vec![shown(&error)])
        });
        let state = if done.is_ok() { "ready" } else { "deferred" };
        let mut event = self.diag.transition("wifi", "band_recovery", state);
        if let Err(conflicts) = &done {
            event = event.failure().with(Key::Count, conflicts.len() as u64);
        }
        event
            .with(Key::Phase, phase.as_str())
            .with(Key::Pending, done.is_err())
            .log();
        done
    }

    /// Whether all that is left is a dropped connection that could not be brought back: nothing was written, or it is
    /// undone, so it does not keep the module from starting. The monitor ends it once there is a connection.
    pub(super) fn only_connection_left(&self) -> bool {
        self.load_journal().as_ref().is_some_and(connection_left)
    }

    /// Whether a journal is there whose operation is not over: the guard may still be at it.
    pub(super) fn unfinished(&self) -> bool {
        self.load_journal()
            .is_some_and(|journal| !matches!(text(&journal, "phase"), "committed" | "rolled_back"))
    }

    /// End a journal that only waits for a connection once a network works. Nothing is written to the network and no
    /// connection is made or dropped for it, so it is safe beside whatever the user does meanwhile.
    pub(super) fn close_when_connected(&self, backend: Option<&str>) {
        if !self.only_connection_left() {
            return;
        }
        let Ok(Some(_lock)) = self.lock(Duration::ZERO) else {
            return; // the guard or a change is at it
        };
        let Some(mut journal) = self.load_journal().filter(connection_left) else {
            return;
        };
        // on wpa_supplicant a connection that iwd lost is NetworkManager's own matter
        let mutations = object(&journal, "mutations");
        let iwds = backend == Some("wpa_supplicant") && mutations.keys().all(|name| name == "iwd");
        if iwds || self.online() {
            set(&mut journal, json!({"phase": "rolled_back"}));
            self.note(&journal);
            self.close_journal(&journal);
        }
    }

    /// Whether a change is undone but for the network that dropped.
    pub(super) fn only_owed(&self) -> bool {
        self.load_journal().is_some_and(|journal| {
            text(&journal, "phase") == "rollback_failed" && flag(&journal, ONLY_OWED)
        })
    }

    fn recovered(&self, journal: &mut Object, reason: &str) -> Result<(), Vec<String>> {
        let conflicts = self.restore(journal, reason);
        match conflicts.is_empty() {
            true => Ok(()),
            false => Err(conflicts),
        }
    }

    /// Give an interrupted operation the system's own settings as its end: the user was turning the policy off, or the
    /// plugin is gone and nobody could turn it off any more. Only the guard does this; a next start undoes the
    /// operation and knows itself what the user wants.
    pub(super) fn aim_for_off(&self, journal: &mut Object) {
        let before = object(journal, "settings_before");
        if matches!(text(&before, "band_policy"), "" | BAND_POLICY_OFF) {
            return; // undoing the operation is that already
        }
        let state = object(&before, "band_policy_state");
        let original = object(&state, "original");
        let mut mutations = object(journal, "mutations");
        if flag(&state, "owns_iwd") {
            // the file holds what the policy wrote, or already what the operation did
            let written = planned(&mutations, "iwd")
                .map(|mutation| expected_iwd(&mutation))
                .filter(|written| self.iwd_snapshot().matches(written))
                .unwrap_or_else(|| applied_iwd(&state));
            mutations.insert(
                "iwd".into(),
                json!({
                    "planned": true,
                    "expected_present": written.modifier_present,
                    "expected_value": written.modifier_value,
                }),
            );
            let goal = original.get("iwd").cloned().unwrap_or_default();
            set(journal, json!({"iwd_before": goal}));
            let active = text(journal, "active_uuid_before").to_owned();
            if !active.is_empty() && !flag(journal, "rollback_reconnect_required") {
                require_reconnect(journal, &active);
            }
        }
        if flag(&state, "owns_nm_band") {
            let uuid = text(&state, "connection_uuid");
            mutations.remove("nm_band");
            if !self.nm_profile_gone(uuid) {
                let applied = object(&state, "applied");
                let expected = text(&applied, "nm_band");
                mutations.insert(
                    "nm_band".into(),
                    json!({"planned": true, "expected": expected}),
                );
                let active = text(journal, "active_uuid_before") == uuid;
                let band = text(&original, "nm_band");
                set(
                    journal,
                    json!({"profile_before": {"uuid": uuid, "band": band, "was_active": active}}),
                );
            }
        }
        set(
            journal,
            json!({
                "mutations": mutations,
                "settings_before": {"band_policy": BAND_POLICY_OFF, "band_policy_state": {}},
            }),
        );
    }
}
