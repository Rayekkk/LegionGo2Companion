// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! InputPlumber: its D-Bus interface, and the restart of one that lost the controller.

use std::rc::Rc;

use crate::core::Core;

/// Runs from startup to the plugin's stop on a Legion Go: tells the core when a controller comes or goes
/// ([`Core::controller_event`]) and repairs an InputPlumber that lost it. Never while the controllers are in
/// maintenance ([`Core::controllers_open`]).
pub async fn watch(core: Rc<Core>) {
    core.closing().wait().await; // not written yet
}
