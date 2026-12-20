// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The fan without a fan: nothing here opens /dev/port, /dev/mem or /sys.

#[cfg(target_os = "linux")]
mod bench;
mod module;
#[cfg(target_os = "linux")]
mod process;
mod pure;
mod random;
#[cfg(target_os = "linux")]
mod system;
