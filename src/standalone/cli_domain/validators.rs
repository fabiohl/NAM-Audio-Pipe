// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

// Domain contract for `--buffer-size`.
//
// The accepted set is `{0} ∪ {2^k | 4 <= k <= 13}`:
// - `BUFFER_SIZE_AUTO` (`0`) delegates the quantum choice to the PipeWire
//   audio graph (auto-negotiation; no `node.latency` property is set).
// - Explicit sizes must be exact powers of two in `[16, 8192]`. The ceiling
//   matches the engine's static DSP buffers (`MAX_RESAMP_BUF` /
//   `MAX_BRIDGE_BUF`, both 8192 in `neural_amp_modeler_rs::dsp::pipeline`),
//   so no `--buffer-size` value can drive an out-of-bounds access or an
//   over-allocation panic downstream (latency, CabSim partition, FFT).
/// Auto-negotiation sentinel for `--buffer-size` (`0` omits `node.latency` so PipeWire picks the quantum).
pub const BUFFER_SIZE_AUTO: u32 = 0;
/// Minimum explicit PipeWire buffer size in samples (`--buffer-size`).
pub const BUFFER_SIZE_MIN: u32 = 16;
/// Maximum explicit PipeWire buffer size in samples (`--buffer-size`), matching engine bridge capacity.
pub const BUFFER_SIZE_MAX: u32 = 8192;

// Domain contract for `--cabsim-partition`.
//
// The UPOLS partition is an installation-time policy that fixes the cab-sim
// algorithmic latency (exactly `partition_size` samples) and the RFFT event
// rate (`sample_rate / partition_size` events per second). The accepted set
// is `{32, 64, 128, 256}`:
// - `32`/`64`: live monitoring (lowest IR latency, highest steady-state CPU);
// - `128`: the safe default (live/session balance, the CPU-safe fallback of
//   the risk matrix);
// - `256`: headroom for CPU-constrained machines (offline/mastering bias).
//
// The policy is decoupled from the host quantum (`--buffer-size`): the
// block-agnostic `process_block` driver chunks any quantum against the fixed
// partition, so the latency no longer tracks the PipeWire buffer size.
/// Default UPOLS cabinet partition size in samples (`--cabsim-partition`).
pub const CABSIM_PARTITION_DEFAULT: u32 = 128;
/// Allowed UPOLS cabinet partition sizes in samples (`--cabsim-partition`).
pub const CABSIM_PARTITION_ALLOWED: [u32; 4] = [32, 64, 128, 256];

/// Structured rejection reason for an out-of-domain `--cabsim-partition`
/// value (the accepted set is the exact [`CABSIM_PARTITION_ALLOWED`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CabSimPartitionError {
    /// The rejected value.
    pub value: u32,
}

impl std::fmt::Display for CabSimPartitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Cab-sim partition must be one of {:?} samples (latency = partition size), got {}",
            CABSIM_PARTITION_ALLOWED, self.value
        )
    }
}

impl std::error::Error for CabSimPartitionError {}

/// Validates a parsed `--cabsim-partition` value against the documented
/// domain (exact membership in [`CABSIM_PARTITION_ALLOWED`]).
///
/// The check is pure and runs before any PipeWire connection or allocation,
/// so malformed input fails fast with a typed, explainable error.
pub fn validate_cabsim_partition(partition: u32) -> Result<u32, CabSimPartitionError> {
    if CABSIM_PARTITION_ALLOWED.contains(&partition) {
        Ok(partition)
    } else {
        Err(CabSimPartitionError { value: partition })
    }
}

/// Structured rejection reason for an out-of-domain `--buffer-size` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferSizeError {
    /// Non-zero `size` below [`BUFFER_SIZE_MIN`].
    BelowMinimum {
        /// Rejected `--buffer-size` value in samples.
        size: u32,
    },
    /// `size` above [`BUFFER_SIZE_MAX`] (max bridge capacity).
    AboveMaximum {
        /// Rejected `--buffer-size` value in samples.
        size: u32,
    },
    /// `size` inside the inclusive range but not an exact power of two.
    NotPowerOfTwo {
        /// Rejected `--buffer-size` value in samples.
        size: u32,
    },
}

impl std::fmt::Display for BufferSizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            BufferSizeError::BelowMinimum { size } => write!(
                f,
                "Buffer size must be at least {BUFFER_SIZE_MIN} (or {BUFFER_SIZE_AUTO} for auto), got {size}"
            ),
            BufferSizeError::AboveMaximum { size } => write!(
                f,
                "Buffer size cannot exceed {BUFFER_SIZE_MAX} (max bridge capacity), got {size}"
            ),
            BufferSizeError::NotPowerOfTwo { size } => write!(
                f,
                "Buffer size must be a power of two (e.g. 64, 128, 256, 512, 1024, 2048, 4096, 8192), got {size}"
            ),
        }
    }
}

impl std::error::Error for BufferSizeError {}

/// Validates a parsed `--buffer-size` value against the documented domain.
///
/// `0` is the auto-negotiation mode (valid). Any non-zero value must satisfy,
/// cumulatively: `>= BUFFER_SIZE_MIN`, `<= BUFFER_SIZE_MAX`, and be an exact
/// power of two. The check is pure and runs before any PipeWire connection or
/// allocation, so malformed input fails fast with a typed, explainable error.
pub fn validate_buffer_size(size: u32) -> Result<u32, BufferSizeError> {
    match size {
        BUFFER_SIZE_AUTO => Ok(size),
        s if s < BUFFER_SIZE_MIN => Err(BufferSizeError::BelowMinimum { size: s }),
        s if s > BUFFER_SIZE_MAX => Err(BufferSizeError::AboveMaximum { size: s }),
        s if !s.is_power_of_two() => Err(BufferSizeError::NotPowerOfTwo { size: s }),
        s => Ok(s),
    }
}
