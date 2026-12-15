// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Controller firmware: Lenovo's releases, checked, and written by fwupd.

use std::rc::Rc;

use dk::{Error, Value};

use crate::core::{Core, Env, not_implemented};

/// The firmware page's state.
pub struct Firmware;

impl Firmware {
    /// Nothing is read before the first call.
    pub fn new(_env: &Env) -> Self {
        Self
    }

    /// `firmware_get_status`, `firmware_check`, `firmware_download` and `firmware_install(token)`. They run beside each
    /// other and beside the modules; an install first takes [`Core::maintenance`]. The status is also asked while the
    /// plugin is closed or still starts, and opens no controller.
    pub async fn call(
        &self,
        _core: &Rc<Core>,
        _rpc: &'static str,
        _args: Vec<Value>,
    ) -> Result<Value, Error> {
        Err(not_implemented("Controller firmware"))
    }

    /// The plugin stops (or is closed by a conflict): cancel downloads. A running write is not interrupted.
    pub async fn close(&self) {}
}
