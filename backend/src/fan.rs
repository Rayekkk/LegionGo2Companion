// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Fan curves through the embedded controller, guarded by two processes that outlive the plugin.

crate::unwritten_module!(Fan, "Fan control");

/// The process that drives the fan (`fan-guardian <fd>`): its own session, so it survives the plugin and gives the fan
/// back to the firmware when the plugin is gone.
pub fn guardian(_args: &[String]) -> i32 {
    crate::unwritten_process("fan-guardian")
}

/// The process that watches the guardian (`fan-backup <fd...>`).
pub fn backup(_args: &[String]) -> i32 {
    crate::unwritten_process("fan-backup")
}
