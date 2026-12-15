// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The Desktop app's connection (a local HTTP bridge to the same calls), its shortcuts and its launcher.

use std::rc::Rc;

use crate::core::{Core, Env};

/// The bridge and what it installed for the user.
pub struct Desktop;

impl Desktop {
    /// Nothing is opened before [`Desktop::start`].
    pub fn new(_env: &Env) -> Self {
        Self
    }

    /// Serve the app: after the modules had their turn, also while a conflict keeps the plugin closed. Calls go through
    /// [`crate::rpcs::Table::answer`] with [`crate::core::Source::Desktop`]. A failure is logged, nothing more.
    pub async fn start(&self, _core: &Rc<Core>) {}

    /// The plugin stops: end the bridge and remove the session file.
    pub async fn close(&self) {}

    /// The plugin is uninstalled: remove the shortcuts too.
    pub async fn uninstall(&self) {}
}

/// Opens the native app as the desktop user (`desktop-launch [--tray]`).
pub fn launch(_args: &[String]) -> i32 {
    crate::unwritten_process("desktop-launch")
}
