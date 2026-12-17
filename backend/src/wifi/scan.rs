// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Which access points of the active network are in reach.
//!
//! NetworkManager on iwd may show one access point per network name, often the 2.4 GHz one in use, and an iwd or
//! broad scan can leave out 5 GHz DFS channels and 6 GHz. So the radio is asked for this one name: on every channel,
//! then on the channels of the missing band, then on each DFS channel alone.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::hw::{Net, Seen};
use super::parse::{BssCandidate, iw_scan_bss, nmcli_fields, parse_mhz, parse_signal};

/// How long an access point counts as in reach after a scan showed it: the panel's check is followed by another one
/// when the user applies what it offered.
const SEEN_FOR: Duration = Duration::from_secs(60);

pub(super) const FIVE_GHZ: std::ops::Range<u32> = 4900..5925;
pub(super) const SIX_GHZ: std::ops::Range<u32> = 5925..7125;
pub(super) const HIGH_BANDS: std::ops::Range<u32> = 4900..7125;
const DFS: std::ops::RangeInclusive<u32> = 5260..=5720;

/// How many access points of the network each band has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Bands {
    pub two_ghz: u32,
    pub five_ghz: u32,
    pub six_ghz: u32,
    /// Whether one of the high ones was seen just now, not remembered or listed.
    pub fresh_high: bool,
}

impl Bands {
    fn add(&mut self, found: &[BssCandidate], fresh: bool) {
        for frequency in found.iter().filter_map(|bss| bss.frequency) {
            if (2400..2500).contains(&frequency) {
                self.two_ghz += 1;
            } else if HIGH_BANDS.contains(&frequency) {
                match FIVE_GHZ.contains(&frequency) {
                    true => self.five_ghz += 1,
                    false => self.six_ghz += 1,
                }
                self.fresh_high |= fresh;
            }
        }
    }
}

impl Net {
    /// The 5 GHz and the 6 GHz channels the radio may use here.
    pub(super) fn enabled_high_channels(&self) -> (Vec<u32>, Vec<u32>) {
        let listed = self.run(&["/usr/bin/iw", "list"], 6);
        let channels: BTreeSet<u32> = listed
            .stdout
            .lines()
            .filter(|line| !line.to_ascii_lowercase().contains("disabled"))
            .filter_map(|line| {
                let mut words = line.split_once('*')?.1.split_whitespace();
                let frequency = parse_mhz(words.next()?)?;
                (words.next() == Some("MHz")).then_some(frequency)
            })
            .collect();
        let band = |band: std::ops::Range<u32>| {
            let inside = channels.iter().copied().filter(|f| band.contains(f));
            inside.collect()
        };
        (band(FIVE_GHZ), band(SIX_GHZ))
    }

    /// Ask the radio for the access points of `ssid` on these channels (none: all); `None` when the scan failed.
    pub(super) fn scan(
        &self,
        iface: &str,
        ssid: &str,
        channels: &[u32],
        seconds: u64,
    ) -> Option<Vec<BssCandidate>> {
        let channels: Vec<String> = channels.iter().map(u32::to_string).collect();
        let mut cmd = vec!["/usr/bin/iw", "dev", iface, "scan"];
        if !channels.is_empty() {
            cmd.push("freq");
            cmd.extend(channels.iter().map(String::as_str));
        }
        cmd.extend(["ssid", ssid]);
        let scan = self.run_raw(&cmd, Duration::from_secs(seconds));
        scan.success.then(|| iw_scan_bss(&scan.stdout, ssid))
    }

    /// The access points of `ssid` NetworkManager lists; `None` when it does not answer.
    fn listed(
        &self,
        iface: &str,
        ssid: &str,
        rescan: bool,
        seconds: u64,
    ) -> Option<Vec<BssCandidate>> {
        let listed = self.run(
            &[
                "/usr/bin/nmcli",
                "-t",
                "--escape",
                "yes",
                "-f",
                "BSSID,SSID,FREQ,SIGNAL",
                "dev",
                "wifi",
                "list",
                "ifname",
                iface,
                "--rescan",
                if rescan { "yes" } else { "no" },
            ],
            seconds,
        );
        let row = |line: &str| match nmcli_fields(line).as_slice() {
            [bssid, name, frequency, signal] if name == ssid => Some(BssCandidate {
                bssid: bssid.to_ascii_lowercase(),
                frequency: parse_mhz(frequency),
                signal_dbm: parse_signal(signal),
            }),
            _ => None,
        };
        listed
            .success
            .then(|| listed.stdout.split('\n').filter_map(row).collect())
    }

    /// The bands of the active network. With `need_five` false only 6 GHz matters, and 5 GHz is not searched for.
    pub(super) fn visible_bands(
        &self,
        link: Option<(&str, &str)>,
        rescan: bool,
        channels: (&[u32], &[u32]),
        need_five: bool,
    ) -> Bands {
        let mut bands = Bands::default();
        let Some((iface, uuid)) = link else {
            return bands;
        };
        let Some(ssid) = self.profile_ssid(uuid) else {
            return bands;
        };
        let now = self.clock.now();
        let (five, six) = channels;
        let mut scanned = false;
        let mut scan = |bands: &mut Bands, channels: &[u32]| {
            if let Some(found) = self.scan(iface, &ssid, channels, 15) {
                bands.add(&found, true);
                scanned = true;
            }
        };
        if rescan {
            scan(&mut bands, &[]);
            if need_five && bands.five_ghz == 0 && !five.is_empty() {
                scan(&mut bands, five);
            }
            if bands.six_ghz == 0 && !six.is_empty() {
                scan(&mut bands, six);
            }
            for channel in five.iter().filter(|channel| DFS.contains(channel)) {
                if !need_five || bands.five_ghz > 0 || self.stopped() {
                    break;
                }
                scan(&mut bands, &[*channel]);
            }
        }
        let again = rescan && !scanned;
        let listed = self.listed(iface, &ssid, again, if again { 12 } else { 4 });
        scanned |= listed.is_some();
        bands.add(&listed.unwrap_or_default(), again);

        let link = [iface.to_owned(), uuid.to_owned(), ssid];
        let mut memory = self.memory();
        if scanned && bands.five_ghz + bands.six_ghz > 0 {
            let seen = [bands.two_ghz, bands.five_ghz, bands.six_ghz];
            memory.seen = Some(Seen {
                link,
                at: now,
                bands: seen,
            });
        } else if let Some(seen) = &memory.seen
            && seen.link == link
            && now.saturating_sub(seen.at) <= SEEN_FOR
        {
            let [two, five, six] = seen.bands;
            bands.two_ghz = bands.two_ghz.max(two);
            bands.five_ghz = bands.five_ghz.max(five);
            bands.six_ghz = bands.six_ghz.max(six);
        }
        bands
    }

    /// The access points of the active network from `lowest` MHz up, the strongest first (6 GHz wins a tie); `None`
    /// when no scan worked.
    pub(super) fn high_band_candidates(
        &self,
        iface: &str,
        uuid: &str,
        lowest: u32,
    ) -> Option<Vec<BssCandidate>> {
        let ssid = self.profile_ssid(uuid)?;
        let wanted = lowest..HIGH_BANDS.end;
        let mut best: BTreeMap<String, BssCandidate> = BTreeMap::new();
        let mut add = |found: Vec<BssCandidate>| {
            for bss in found {
                let known = best.get(&bss.bssid).map(|known| known.signal_dbm);
                if super::parse::is_valid_bssid(&bss.bssid)
                    && bss.frequency.is_some_and(|f| wanted.contains(&f))
                    && known.is_none_or(|signal| bss.signal_dbm > signal)
                {
                    best.insert(bss.bssid.clone(), bss);
                }
            }
            !best.is_empty()
        };
        let broad = self.scan(iface, &ssid, &[], 10);
        let broad_worked = broad.is_some();
        let mut worked = broad_worked;
        let mut found = broad.is_some_and(&mut add);
        if !found {
            let (five, six) = self.enabled_high_channels();
            let channels: Vec<u32> = five.into_iter().chain(six).collect();
            let channels: Vec<u32> = channels.into_iter().filter(|f| *f >= lowest).collect();
            if !channels.is_empty() {
                let scan = self.scan(iface, &ssid, &channels, 10);
                worked |= scan.is_some();
                found = scan.is_some_and(&mut add);
            }
        }
        if !found {
            let seconds = if broad_worked { 5 } else { 10 };
            let listed = self.listed(iface, &ssid, !broad_worked, seconds);
            worked |= listed.is_some();
            listed.map(&mut add);
        }
        let mut candidates: Vec<BssCandidate> = best.into_values().collect();
        candidates.sort_by(|a, b| {
            let six = |bss: &BssCandidate| bss.frequency.is_some_and(|f| SIX_GHZ.contains(&f));
            let by_signal = b.signal_dbm.total_cmp(&a.signal_dbm);
            by_signal.then(six(b).cmp(&six(a)))
        });
        worked.then_some(candidates)
    }
}
