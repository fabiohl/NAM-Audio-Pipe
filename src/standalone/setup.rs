// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Setup and initialization helpers for off-RT resources and SPSC channels.

use neural_amp_modeler_rs::common::spsc::{self, SpscChannels};

#[cfg(test)]
use neural_amp_modeler_rs::SystemSnapshot;
#[cfg(all(test, feature = "testing"))]
use neural_amp_modeler_rs::common::diagnostics::{ACTIVE_MODEL_MEMORY_BYTES, ACTIVE_MODEL_NAME};
#[cfg(test)]
use neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF;
#[cfg(all(test, feature = "testing"))]
use std::sync::atomic::Ordering;

mod cabsim;
mod model;

#[cfg(test)]
pub(crate) use cabsim::initial_cabsim_partition_size;
pub use cabsim::{InitialCabSimIr, load_initial_cabinet, load_initial_cabsim};
#[cfg(test)]
pub(crate) use model::model_load_hint;
pub use model::{InitialModelSetup, load_initial_model, try_load_initial_model};

/// Isolate the setup of SPSC lock-free communication channels between host and audio thread.
///
/// # Errors
///
/// Propagates [`spsc::SpscSetupError`] when [`spsc::SPSC_CAPACITY`] is invalid
/// (zero, or its ring capacity computation overflows).
pub fn setup_communication_channels() -> Result<SpscChannels, spsc::SpscSetupError> {
    spsc::setup_spsc(spsc::SPSC_CAPACITY)
}

#[cfg(test)]
#[path = "setup_test.rs"]
mod setup_test;
