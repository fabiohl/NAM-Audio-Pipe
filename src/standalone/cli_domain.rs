// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! CLI domain contracts, input validators, path expansion, and help rendering.

mod gate;
mod help;
mod output;
mod paths;
mod policies;
mod validators;

pub use gate::{GateConfig, GateMode};
pub(crate) use gate::{parse_gate_mode, parse_gate_selector};
pub use help::print_help;
#[cfg(test)]
pub use help::render_help;
pub use output::{exit_with_error, write_stdout};
pub use paths::{expand_user_path, resolve_record_dir, validate_readable_file};
pub use policies::{IrLevelPolicy, OutputLimitPolicy, parse_ir_level_policy, parse_output_limit};
pub use validators::{
    BUFFER_SIZE_AUTO, BUFFER_SIZE_MAX, BUFFER_SIZE_MIN, BufferSizeError, CABSIM_PARTITION_ALLOWED,
    CABSIM_PARTITION_DEFAULT, CabSimPartitionError, validate_buffer_size,
    validate_cabsim_partition,
};
