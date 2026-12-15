// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The device report: what a bug report needs, saved on the user's Desktop, without names or serial numbers.

use std::rc::Rc;

use dk::{Error, Value};

use crate::core::{Core, Env, not_implemented};

/// The running report.
pub struct Report;

impl Report {
    /// Nothing is read before the first call.
    pub fn new(_env: &Env) -> Self {
        Self
    }

    /// `save_device_report`: reads only, ends early when [`Core::closing`] says so; calls at once share one report.
    pub async fn save(&self, _core: &Rc<Core>) -> Result<Value, Error> {
        Err(not_implemented("The device report"))
    }
}
