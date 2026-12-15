// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Wi-Fi band policy.

crate::unwritten_module!(Wifi, "Wi-Fi band policy");

/// The process that undoes a band change when the plugin dies during it (`wifi-guard ...`).
pub fn guard(_args: &[String]) -> i32 {
    crate::unwritten_process("wifi-guard")
}
