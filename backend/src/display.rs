// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The HDR brightness fix for games (the panel's EDID in gamescope).

crate::unwritten_module!(Display, "The display fix");

/// Reads and reloads gamescope's files as its user (`display-io ...`), never as root.
pub fn io(_args: &[String]) -> i32 {
    crate::unwritten_process("display-io")
}
