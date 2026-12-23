// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Update check and device report texts, shared by the Desktop app and the Decky panel (src/report.tsx takes the report texts).

export const DEVICE_REPORT_TITLE = "Save device report";
export const DEVICE_REPORT_DESCRIPTION = "Saves a text file to your Desktop with this console's hardware and firmware details and read-only firmware tables (DSDT) and EC readings, for a bug report. No serial numbers, network names or user names.";
/** The outcome of save_device_report: where the file is, or why it is not. */
export const deviceReportResult = result => result?.path ? `Saved to ${result.path}`
  : result?.error || "The device report could not be saved. Try again.";

/** The panel downloads, checks and installs an update by itself; a file from here needs Decky's Developer mode. */
export const INSTALL_NOTE = "The easiest way to install: in Gaming Mode open Companion → About and choose Update. To use this file instead, turn on Developer mode in Decky settings, then choose Developer → Install Plugin from ZIP.";
// The Desktop app has no update channel; the panel's choice stays in the panel.
const CHANNEL_NOTE = "Finished releases only; Beta versions are offered in Decky.";

/** [headline, detail] for the last successful updates_check; before one, how to check. */
export function updateStatus(check, currentVersion) {
  if (typeof check?.update_available !== "boolean") return ["GitHub releases", `Installed version: ${currentVersion}. Check for updates when you need them.`];
  if (check.no_release) return ["No public release yet", `Installed version: ${currentVersion}. A download will appear after a release is published on GitHub.`];
  if (check.update_available) {
    if (!check.download_available) return ["New release found", `Version ${check.latest_version} has no downloadable plugin ZIP yet. Check again later.`];
    const size = check.size && check.size > 0 ? ` (${(check.size / 1048576).toFixed(1)} MB)` : "";
    return ["Update available", `Version ${check.latest_version}${size}. To install it, open Companion → About in Gaming Mode, or download the ZIP here.`];
  }
  if (check.latest_version && check.latest_version !== currentVersion) {
    return ["No newer release", `Installed: ${currentVersion}. Latest public release: ${check.latest_version}. ${CHANNEL_NOTE}`];
  }
  return ["Up to date", `Version ${currentVersion} is the latest public release. ${CHANNEL_NOTE}`];
}
