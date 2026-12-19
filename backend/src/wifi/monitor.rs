// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The watch that makes "Prefer 5/6 GHz" come true. iwd connects with what its first quick scan saw, often only
//! 2.4 GHz, and then stays there. For each new connection this looks again, and reconnects at most twice.

use std::time::Duration;

use dk::{Error, json};

use super::hw::Net;
use super::link::{iwd_property, iwd_station};
use super::parse::{
    BAND_POLICY_HIGH_ONLY, is_valid_iface, is_valid_uuid, iw_link_fields, parse_mhz,
};
use super::scan::{FIVE_GHZ, HIGH_BANDS, SIX_GHZ};
use super::transaction::{
    AUTOMATIC, AUTOMATIC_ACTIVATION, BAND, BSSID, Object, object, recovery_issues,
};
use crate::core::clock::ResumeWatch;
use crate::core::work::{Op, STOPPED};
use crate::diag::{Key, shown};

pub(super) const POLL: Duration = Duration::from_secs(5);
/// Between two attempts on one connection.
pub(super) const RETRY: Duration = Duration::from_secs(30);
/// When there is nothing left to try until the connection changes.
pub(super) const IDLE: Duration = Duration::from_secs(45);
const SCAN: Duration = Duration::from_secs(12);
const MAX_RECONNECTS: u32 = 2;

/// One activation of a profile on one card.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Episode {
    iface: String,
    ifindex: u64,
    uuid: String,
    activation: String,
}

impl Episode {
    /// The same profile on the same card, maybe activated again.
    fn same_profile(&self, other: &Self) -> bool {
        (&self.iface, self.ifindex, &self.uuid) == (&other.iface, other.ifindex, &other.uuid)
    }
}

#[derive(Clone, Debug)]
struct Link {
    episode: Episode,
    frequency: u32,
}

impl Link {
    fn on_six(&self) -> bool {
        self.frequency >= SIX_GHZ.start
    }
}

/// What one look for a better band came to.
struct Found {
    /// Why it was not completed; empty when it was.
    error: &'static str,
    /// The connection was dropped for it.
    reconnected: bool,
    /// Where it is now.
    frequency: u32,
}

impl Found {
    fn failed(error: &'static str) -> Self {
        Self {
            error,
            ..Self::stays(0)
        }
    }

    fn stays(frequency: u32) -> Self {
        Self {
            error: "",
            reconnected: false,
            frequency,
        }
    }
}

/// The monitor's memory between two looks.
pub(super) struct Watch {
    resume: ResumeWatch,
    iface: String,
    episode: Option<Episode>,
    attempts: u32,
    attempt_limit: u32,
    reconnects: u32,
    next_attempt: Duration,
    was_on_six: bool,
    /// The connection an attempt of ours dropped: its next activation is not a new one of the user.
    ours: Option<Episode>,
    /// Until then a card without a carrier is only watched in sysfs.
    quiet_until: Option<Duration>,
}

impl Watch {
    pub(super) fn new(net: &Net) -> Self {
        Self {
            resume: ResumeWatch::new(&net.clock),
            iface: String::new(),
            episode: None,
            attempts: 0,
            attempt_limit: 2,
            reconnects: 0,
            next_attempt: Duration::ZERO,
            was_on_six: false,
            ours: None,
            quiet_until: None,
        }
    }

    fn begin(&mut self, episode: Option<Episode>) {
        self.episode = episode;
        self.attempts = 0;
        self.attempt_limit = 2;
        self.reconnects = 0;
        self.next_attempt = Duration::ZERO;
    }

    /// Look once and do what is needed; the time until the next look, or `None` when the policy is gone.
    pub(super) fn step(&mut self, net: &Net) -> Result<Option<Duration>, Error> {
        if let Some(until) = self.quiet_until {
            if net.clock.now() < until && net.carrier_down(&self.iface) {
                return Ok(Some(POLL));
            }
            self.quiet_until = None;
        }
        let mut settings = net.load_settings()?;
        if !Net::prefers_high_bands(&settings) {
            return Ok(None);
        }
        let backend = net.current_backend();
        net.close_own_journal(backend);
        if backend != Some("iwd") {
            // SteamOS is on wpa_supplicant: the preference waits for iwd
            self.begin(None);
            (self.ours, self.was_on_six) = (None, false);
            return Ok(Some(POLL));
        }
        let iface = net.wifi_interface();
        net.refresh_driver(&mut settings, iface.as_deref());
        let Some(iface) = iface else {
            return Ok(Some(self.without_link(net)));
        };
        if net.live_driver(Some(&iface)) != "mt7921e" {
            return Ok(Some(IDLE));
        }
        self.iface = iface;
        let resumed = self.resume.resumed();
        let Some(link) = net.high_band_link(&self.iface) else {
            return Ok(Some(self.without_link(net)));
        };
        if let Some(ours) = self.ours.take() {
            if link.episode == ours {
                self.ours = Some(ours); // not activated again yet
            } else if link.episode.same_profile(&ours) {
                self.episode = Some(link.episode.clone());
            }
        }
        let dropped = self.was_on_six && !link.on_six();
        if self.episode.as_ref() != Some(&link.episode) || resumed || dropped {
            self.begin(Some(link.episode.clone()));
        }
        self.was_on_six = link.on_six();
        if !self.was_on_six && self.may_try() && net.clock.now() >= self.next_attempt {
            let Some(_lock) = net.lock(Duration::ZERO)? else {
                return Ok(Some(POLL));
            };
            net.memory().discovering = true;
            let found = net.discover(&link);
            net.memory().discovering = false;
            self.attempts += 1;
            self.next_attempt = net.clock.now() + RETRY;
            let found = found?;
            net.note_discovery(&found);
            if found.reconnected {
                self.reconnects += 1;
                self.ours = Some(link.episode.clone());
                let was_low = link.frequency < HIGH_BANDS.start;
                if found.error.is_empty() && was_low && FIVE_GHZ.contains(&found.frequency) {
                    self.attempt_limit = 3; // 6 GHz may be seen only now
                }
            }
        }
        Ok(Some(match self.was_on_six || !self.may_try() {
            true => IDLE,
            false => POLL,
        }))
    }

    fn may_try(&self) -> bool {
        self.attempts < self.attempt_limit && self.reconnects < MAX_RECONNECTS
    }

    fn without_link(&mut self, net: &Net) -> Duration {
        if self.ours.is_none() {
            self.episode = None;
        }
        self.was_on_six = false;
        if net.carrier_down(&self.iface) {
            // no radio, or out of reach: no programs are started for that
            self.quiet_until = Some(net.clock.now() + IDLE);
        }
        POLL
    }
}

/// The monitor itself: one [`Watch::step`] after another, each in a thread.
pub(super) async fn run(op: Op, net: Net) -> Result<(), Error> {
    let mut watch = Watch::new(&net);
    loop {
        let worker = net.clone();
        let (back, result) = op
            .blocking(move |_| {
                let result = watch.step(&worker);
                Ok((watch, result))
            })
            .await?;
        watch = back;
        let wait = match result {
            Ok(None) => return Ok(()),
            Ok(Some(wait)) => wait,
            Err(error) if error.name() == STOPPED => return Err(error),
            Err(error) => {
                let event = net.event("automatic_discovery_failed").warning();
                event.error(&error).repeat().log();
                RETRY
            }
        };
        op.wait_stop(wait).await?;
    }
}

impl Net {
    /// Whether the card surely has no link: a connection in use needs one.
    fn carrier_down(&self, iface: &str) -> bool {
        let state = match is_valid_iface(iface) {
            true => self.operstate(iface).unwrap_or_default(),
            false => String::new(),
        };
        matches!(
            state.as_str(),
            "down" | "dormant" | "lowerlayerdown" | "notpresent"
        )
    }

    fn note_discovery(&self, found: &Found) {
        let ready = found.error.is_empty();
        let mut event = self.event("automatic_discovery");
        if !ready {
            event = event.warning().with(Key::Reason, found.error);
        }
        event
            .with(Key::Stage, "completed")
            .with(Key::Outcome, if ready { "ready" } else { "failed" })
            .log();
    }

    /// An attempt of ours whose undoing failed wrote nothing: with a connection again, nothing is left to undo.
    fn close_own_journal(&self, backend: Option<&str>) {
        if self.only_connection_left()
            && (backend == Some("wpa_supplicant") || self.connected_uuid(None).is_some())
            && let Ok(Some(_lock)) = self.lock(Duration::ZERO)
        {
            let _ = self.recover(); // logged, and tried again at the next look
        }
    }

    /// The card's connection, bound to one activation.
    fn high_band_link(&self, iface: &str) -> Option<Link> {
        let fields = "GENERAL.STATE,GENERAL.CON-UUID,GENERAL.CON-PATH";
        let cmd = ["/usr/bin/nmcli", "-g", fields, "device", "show", iface];
        let shown = self.run_raw(&cmd, Duration::from_secs(1));
        let lines: Vec<&str> = shown.stdout.lines().map(str::trim).collect();
        let (true, ["100" | "100 (connected)", uuid, activation]) =
            (shown.success, lines.as_slice())
        else {
            return None;
        };
        let number = activation.strip_prefix("/org/freedesktop/NetworkManager/ActiveConnection/");
        if !is_valid_uuid(uuid) || number?.parse::<u64>().is_err() {
            return None;
        }
        let radio = self.run(&["/usr/bin/iw", "dev", iface, "link"], 1);
        let fields = iw_link_fields(&radio.stdout);
        let frequency = fields.get("frequency").and_then(|f| parse_mhz(f));
        Some(Link {
            episode: Episode {
                iface: iface.to_owned(),
                ifindex: self.ifindex(iface)?,
                uuid: (*uuid).to_owned(),
                activation: (*activation).to_owned(),
            },
            frequency: frequency.filter(|_| radio.success)?,
        })
    }

    /// The same activation as it is now.
    fn same_link(&self, link: &Link) -> Option<Link> {
        let now = self.high_band_link(&link.episode.iface)?;
        (now.episode == link.episode).then_some(now)
    }

    /// Asked before looking and again just before dropping the connection.
    fn discovery_allowed(&self) -> Result<bool, Error> {
        let settings = self.load_settings()?;
        Ok(Self::prefers_high_bands(&settings)
            && self.current_backend() == Some("iwd")
            && self.ownership_error(&settings, false).is_empty()
            && recovery_issues(self.load_journal().as_ref()).is_empty())
    }

    /// Have iwd scan, so that it knows every access point it may choose from, then see whether one is better.
    fn discover(&self, link: &Link) -> Result<Found, Error> {
        const CHANGED: &str = "connection_changed";
        const IWD: &str = "net.connman.iwd";
        const STATION: &str = "net.connman.iwd.Station";
        const BUSCTL: &str = "/usr/bin/busctl";
        if !self.discovery_allowed()? {
            return Ok(Found::failed("discovery_unavailable"));
        }
        let Some(now) = self.same_link(link) else {
            return Ok(Found::failed(CHANGED));
        };
        if now.on_six() {
            return Ok(Found::stays(now.frequency));
        }
        let objects = self.iwd_objects(1).unwrap_or_default();
        let Some(station) = iwd_station(&objects, &link.episode.iface) else {
            return Ok(Found::failed("station_unavailable"));
        };
        let network = iwd_property(&objects[station], STATION, "ConnectedNetwork").as_str();
        let network = network.and_then(|path| objects.get(path));
        let ssid =
            network.and_then(|n| iwd_property(n, "net.connman.iwd.Network", "Name").as_str());
        if self.same_link(link).is_none() {
            return Ok(Found::failed(CHANGED));
        }

        let scanning = || {
            let property = [BUSCTL, "get-property", IWD, station, STATION, "Scanning"];
            let read = self.run(&property, 1);
            match (read.success, read.stdout.as_str()) {
                (true, "b true") => Some(true),
                (true, "b false") => Some(false),
                _ => None,
            }
        };
        let started = self.clock.now();
        let asked = self.run(&[BUSCTL, "call", IWD, station, STATION, "Scan"], 2);
        // refused: maybe because iwd is scanning already, which does as well
        let mut seen = !asked.success && scanning() == Some(true);
        if !asked.success && !seen {
            return Ok(Found::failed("scan_failed"));
        }
        loop {
            self.check()?;
            let passed = self.clock.now().saturating_sub(started);
            if passed >= SCAN {
                return Ok(Found::failed("scan_timeout"));
            }
            match scanning() {
                None => return Ok(Found::failed("scan_state_unavailable")),
                Some(true) => seen = true,
                Some(false) if seen || passed >= Duration::from_secs(1) => break,
                Some(false) => {}
            }
            self.wait(Duration::from_millis(250))?;
        }
        match self.same_link(link) {
            None => Ok(Found::failed(CHANGED)),
            Some(now) => self.move_up(&now, ssid.unwrap_or_default()),
        }
    }

    /// Reconnect when a better band than the link's is in reach: iwd, which prefers it, then chooses.
    fn move_up(&self, link: &Link, ssid: &str) -> Result<Found, Error> {
        let stays = Ok(Found::stays(link.frequency));
        if link.on_six() || !(1..=32).contains(&ssid.len()) {
            return stays;
        }
        // asked for by name: iwd's own scan can leave out 6 GHz
        let Some(found) = self.scan(&link.episode.iface, ssid, &[], 8) else {
            self.check()?;
            return stays;
        };
        let in_reach = |band: std::ops::Range<u32>| {
            let mut frequencies = found.iter().filter_map(|bss| bss.frequency);
            frequencies.any(|frequency| band.contains(&frequency))
        };
        let (five, six) = (in_reach(FIVE_GHZ), in_reach(SIX_GHZ));
        let better = |now: u32| six && now < SIX_GHZ.start || five && now < FIVE_GHZ.start;
        if !better(link.frequency) {
            return stays;
        }
        let uuid = link.episode.uuid.as_str();
        // iwd may have moved up by itself meanwhile
        let Some(now) = self.same_link(link) else {
            return stays;
        };
        if !better(now.frequency)
            || !self.discovery_allowed()?
            || !self.iwd_profile_conflict(uuid, false).is_empty()
        {
            return Ok(Found::stays(now.frequency));
        }
        // a band or an access point the user chose for this network stays
        let free = |field| self.nmcli_get(uuid, field).is_ok_and(|v| v.is_empty());
        if !free(BAND) || !free(BSSID) {
            return stays;
        }
        self.check()?;
        self.cycle(link)
    }

    fn cycle(&self, link: &Link) -> Result<Found, Error> {
        let Episode {
            iface,
            ifindex,
            uuid,
            ..
        } = &link.episode;
        let settings = self.load_settings()?;
        let mut journal = self.new_journal(
            AUTOMATIC,
            json!({
                "settings_before": {
                    "band_policy": BAND_POLICY_HIGH_ONLY,
                    "band_policy_state": object(&settings, "band_policy_state"),
                },
                "mode_before": BAND_POLICY_HIGH_ONLY,
                "mode_target": BAND_POLICY_HIGH_ONLY,
                "profile_before": {"uuid": uuid, "band": "", "bssid": "", "was_active": true},
                "active_uuid_before": uuid,
                "iwd_before": self.iwd_snapshot().to_json(),
                "automatic_iface": iface,
                "automatic_ifindex": ifindex,
                "automatic_boot_id": self.boot_id(),
                "rollback_reconnect_required": true,
                "rollback_reconnect_uuid": uuid,
            }),
        );
        let refused = self.changing().arm(&mut journal, Object::new())?;
        if refused.is_some() {
            return Ok(Found::failed("rollback_watchdog_failed"));
        }
        // once the connection is dropped it is brought back, also when the plugin stops
        let net = self.finishing();
        let cycled = net.cycled(&mut journal, link);
        if let Err(error) = &cycled {
            net.roll_back(&mut journal, &shown(error));
        }
        Ok(Found {
            reconnected: true,
            ..match cycled {
                Ok(frequency) => Found::stays(frequency),
                Err(_) => Found::failed("automatic_reselection_failed"),
            }
        })
    }

    fn cycled(&self, journal: &mut Object, link: &Link) -> Result<u32, Error> {
        let Episode { iface, uuid, .. } = &link.episode;
        if self.current_backend() != Some("iwd") {
            return Err(Error::refusal(
                "The native WiFi backend changed before automatic reconnection",
            ));
        }
        self.reconnect(uuid, true, AUTOMATIC_ACTIVATION, Some(iface), false)?;
        let after = self.high_band_link(iface);
        match after.filter(|after| after.episode.same_profile(&link.episode)) {
            Some(after) => {
                self.commit(journal, Some(after.frequency), None)?;
                Ok(after.frequency)
            }
            None => Err(Error::refusal(
                "The saved WiFi connection did not obtain a verified link",
            )),
        }
    }
}
