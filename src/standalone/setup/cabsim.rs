// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use crate::standalone::colors::Colorize;
use neural_amp_modeler_rs::SystemSnapshot;
use neural_amp_modeler_rs::dsp::cabsim::adapter::{CabSimAdapter, CabSimPair};
use neural_amp_modeler_rs::dsp::cabsim::conv::ConvEngine;
use neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF;
use rtrb::Producer;
use std::io::Read as _;
use std::path::Path;

/// Maximum WAV IR file size allowed before parsing (matches engine `MAX_IR_FILE_SIZE`).
pub(crate) const MAX_CAB_WAV_BYTES: u64 = 1_073_741_824;

/// Maximum neural cabinet model file size (`.nam` / `.namb`, matches engine `MAX_MODEL_BYTES`).
pub(crate) const MAX_CAB_MODEL_BYTES: u64 = 256 * 1024 * 1024;

/// Opens `path` without blocking on FIFOs/devices and requires a regular file descriptor.
fn open_regular_file_nonblocking(path: &Path) -> anyhow::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts
        .open(path)
        .map_err(|e| anyhow::anyhow!("Failed to open '{}': {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| anyhow::anyhow!("Failed to stat '{}': {e}", path.display()))?;
    if !meta.file_type().is_file() {
        anyhow::bail!(
            "Cabinet path '{}' is not a regular file (FIFOs, devices, sockets, and directories are rejected).",
            path.display()
        );
    }
    Ok(file)
}

/// Reads a regular file up to `max_bytes` from an already-opened descriptor,
/// rejecting oversized sparse or concurrently growing files without unbounded allocation.
fn read_bounded_from_file(
    file: std::fs::File,
    path: &Path,
    mut prefix: Vec<u8>,
    max_bytes: u64,
) -> anyhow::Result<Vec<u8>> {
    let meta_len = file
        .metadata()
        .map_err(|e| anyhow::anyhow!("Failed to stat '{}': {e}", path.display()))?
        .len();
    if meta_len > max_bytes {
        anyhow::bail!(
            "Cabinet file '{}' exceeds the maximum allowed size ({meta_len} > {max_bytes} bytes).",
            path.display()
        );
    }
    let remaining_cap = max_bytes.saturating_sub(prefix.len() as u64);
    let mut tail = Vec::new();
    file.take(remaining_cap.saturating_add(1))
        .read_to_end(&mut tail)
        .map_err(|e| anyhow::anyhow!("Failed to read '{}': {e}", path.display()))?;
    if tail.len() as u64 > remaining_cap {
        anyhow::bail!(
            "Cabinet file '{}' grew beyond the maximum allowed size ({max_bytes} bytes) while reading.",
            path.display()
        );
    }
    prefix.extend_from_slice(&tail);
    Ok(prefix)
}

/// Reads a regular file safely without blocking on FIFOs and enforcing `max_bytes`.
pub(crate) fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> anyhow::Result<Vec<u8>> {
    let file = open_regular_file_nonblocking(path)?;
    read_bounded_from_file(file, path, Vec::new(), max_bytes)
}

/// Assembles and enqueues a [`CabSimPair`] from already-parsed WAV IR samples.
fn build_and_enqueue_cabsim(
    loaded: neural_amp_modeler_rs::dsp::cabsim::loader::CabSimLoadedIr,
    cab_path: &Path,
    cabsim_partition: u32,
    ir_level_policy: crate::standalone::cli_domain::IrLevelPolicy,
    cabsim_producer: &mut Producer<Box<neural_amp_modeler_rs::common::spsc::CabSimSwapPayload>>,
) -> anyhow::Result<InitialCabSimIr> {
    let partition_size = initial_cabsim_partition_size(cabsim_partition);
    let source_rate = loaded.original_rate;
    let raw_samples = loaded.samples_l;
    let raw_samples_r = loaded.samples_r;
    // Build policy-applied kernels from the preserved raw channels so
    // later partition/rate rebuilds re-apply the policy exactly once.
    let mut kernel_l = raw_samples.clone();
    let mut kernel_r = raw_samples_r.clone();
    let policy_gain_db = match kernel_r.as_mut() {
        Some(right) => neural_amp_modeler_rs::dsp::cabsim::apply_ir_level_policy_stereo(
            &mut kernel_l,
            right,
            ir_level_policy,
            source_rate,
        ),
        None => neural_amp_modeler_rs::dsp::cabsim::apply_ir_level_policy(
            &mut kernel_l,
            ir_level_policy,
            source_rate,
        ),
    };
    let build_adapter = |samples: &[f32]| {
        ConvEngine::new(samples, partition_size)
            .map_err(|e| anyhow::anyhow!("Cab-sim engine init: {e}"))
            .and_then(|engine| {
                CabSimAdapter::new(Box::new(engine))
                    .map_err(|e| anyhow::anyhow!("Cab-sim adapter init: {e:?}"))
            })
    };
    let ir_is_mono = kernel_r.as_deref().is_none_or(|r| r == kernel_l.as_slice());
    let l = build_adapter(&kernel_l)?;
    let r = match kernel_r.as_deref() {
        Some(right) => build_adapter(right)?,
        None => build_adapter(&kernel_l)?,
    };
    log::info!(
        "{} IR level policy {} applied: {:+.2} dB ({} channel{})",
        "🎚️".cyan(),
        ir_level_policy,
        policy_gain_db,
        if raw_samples_r.is_some() { 2 } else { 1 },
        if raw_samples_r.is_some() { "s" } else { "" },
    );
    // Publish the exact real latency of the cab-sim stage: the UPOLS
    // partition is causal, so the adapter stays silent for exactly
    // `partition_size` samples (`CabSimAdapter::latency_samples`).
    // The milliseconds figure uses the IR native rate as the
    // reference; the pair is recalibrated to the host rate on the
    // first rebuild, where the handler republishes the latency at the
    // applied rate.
    log::info!(
        "{} Cab-sim IR loaded: {} ({} Hz, {} partitions, FFT={}, \
         latency={} samples = {:.2} ms @ {} Hz)",
        "🎛️".cyan(),
        cab_path.display(),
        source_rate,
        l.num_partitions(),
        l.engine().fft_size(),
        l.latency_samples(),
        l.latency_samples() as f64 * 1000.0 / f64::from(source_rate.max(1)),
        source_rate,
    );
    let pair = CabSimPair::new(Box::new(l), Box::new(r), source_rate, ir_is_mono);
    cabsim_producer
        .push(Box::new(
            neural_amp_modeler_rs::common::spsc::CabSimSwapPayload::new(0, Some(Box::new(pair))),
        ))
        .map_err(|_| anyhow::anyhow!("Cab-sim swap command queue is full."))?;
    Ok(InitialCabSimIr {
        raw_samples,
        raw_samples_r,
        policy_gain_db,
        source_rate,
    })
}

/// Preserved original cab-sim IR kept for rate-calibrated rebuilds:
/// the raw samples and the rate they were recorded at.
pub struct InitialCabSimIr {
    /// Original left/mono IR samples at `source_rate`.
    pub raw_samples: Vec<f32>,
    /// Scalar gain (dB) applied by the selected IR level policy.
    pub policy_gain_db: f32,
    /// Original right IR samples when the source WAV is stereo.
    pub raw_samples_r: Option<Vec<f32>>,
    /// Sample rate of `raw_samples` (the IR file's native rate).
    pub source_rate: u32,
}

/// Derives the CabSim convolution partition from the `--cabsim-partition`
/// policy.
///
/// The policy (exact set `{32, 64, 128, 256}`, default `128`) is an
/// installation-time choice that fixes the cab-sim algorithmic latency at
/// exactly `partition_size` samples — decoupled from the host quantum, which
/// only flows through the block-agnostic `process_block` driver. The value
/// is clamped to the safe domain `[16, MAX_RESAMP_BUF]` before any
/// `ConvEngine` is instantiated, so an out-of-domain request can never
/// allocate an oversized FFT structure off-RT (defense-in-depth: the CLI
/// already fails fast on out-of-set values).
pub(crate) fn initial_cabsim_partition_size(cabsim_partition: u32) -> usize {
    (cabsim_partition as usize).clamp(16, MAX_RESAMP_BUF)
}

/// Encapsulates impulse response (Cab-Sim) loading, convolution pair assembly,
/// and SPSC dispatch.
///
/// The IR is loaded at its **native** rate (`target_rate = 0`: no resampling)
/// and a stereo-decoupled [`CabSimPair`] (independent L/R adapters) is built
/// and dispatched. The original samples and source rate are preserved: the
/// pair is recalibrated for the applied host output rate on the first rebuild
/// — never at the model rate, since the cab-sim stage runs after the return
/// to host rate. The partition comes from the `--cabsim-partition` policy
/// (never from the host quantum), so the published algorithmic latency is a
/// startup-stable choice of the user.
///
/// # Errors
///
/// An explicitly requested IR (`--cab <FILE>`) that fails to load is **fatal**
/// by default: the caller turns the `Err` into a
/// [`crate::standalone::exit::ExitKind::CabIr`] exit so a typo never silently
/// degrades to "amp without cabinet". Passing `true` for `cab_optional`
/// (`--cab-optional`) restores the graceful `warn` + `Ok(None)` contract.
pub fn load_initial_cabsim(
    cab_path: Option<&Path>,
    cabsim_partition: u32,
    cab_optional: bool,
    ir_level_policy: crate::standalone::cli_domain::IrLevelPolicy,
    cabsim_producer: &mut Producer<Box<neural_amp_modeler_rs::common::spsc::CabSimSwapPayload>>,
) -> anyhow::Result<Option<InitialCabSimIr>> {
    let Some(cab_path) = cab_path else {
        return Ok(None);
    };

    let _partition_size = initial_cabsim_partition_size(cabsim_partition);

    let bytes = match read_bounded_regular_file(cab_path, MAX_CAB_WAV_BYTES) {
        Ok(bytes) => bytes,
        Err(e) => {
            if cab_optional {
                log::warn!(
                    "{} Cab-sim IR load failed: {} — continuing without cab-sim \
                     (--cab-optional)",
                    "⚠️".yellow(),
                    e
                );
                return Ok(None);
            }
            return Err(anyhow::anyhow!("Cab-sim IR load failed: {e}"));
        }
    };

    match neural_amp_modeler_rs::dsp::cabsim::loader::CabSimLoadedIr::load_from_memory(
        &bytes,
        0,
        neural_amp_modeler_rs::dsp::cabsim::IrLevelPolicy::Preserved,
    ) {
        Ok(loaded) => {
            match build_and_enqueue_cabsim(
                loaded,
                cab_path,
                cabsim_partition,
                ir_level_policy,
                cabsim_producer,
            ) {
                Ok(ir) => Ok(Some(ir)),
                Err(e) => {
                    if cab_optional {
                        log::warn!(
                            "{} Cab-sim IR load failed: {} — continuing without cab-sim \
                             (--cab-optional)",
                            "⚠️".yellow(),
                            e
                        );
                        Ok(None)
                    } else {
                        Err(anyhow::anyhow!("Cab-sim IR load failed: {e}"))
                    }
                }
            }
        }
        Err(e) => {
            if cab_optional {
                log::warn!(
                    "{} Cab-sim IR load failed: {} — continuing without cab-sim \
                     (--cab-optional)",
                    "⚠️".yellow(),
                    e
                );
                Ok(None)
            } else {
                Err(anyhow::anyhow!("Cab-sim IR load failed: {e}"))
            }
        }
    }
}

/// Loads the single exclusive cabinet slot (`.wav` IR or 1-in/1-out `.nam`/`.namb` model)
/// and dispatches the initial runtime structure over the matching SPSC ring.
pub fn load_initial_cabinet(
    cab_path: Option<&Path>,
    cabsim_partition: u32,
    cab_optional: bool,
    ir_level_policy: crate::standalone::cli_domain::IrLevelPolicy,
    cabsim_producer: &mut Producer<Box<neural_amp_modeler_rs::common::spsc::CabSimSwapPayload>>,
    cab_nam_producer: &mut Producer<crate::standalone::cabinet::PipeCabNamPayload>,
    sys: &SystemSnapshot,
) -> anyhow::Result<Option<crate::standalone::cabinet::InitialCabSetup>> {
    use crate::standalone::cabinet::{
        CabAssetKind, InitialCabSetup, PipeCabNamPayload, disambiguate_cab_path,
    };

    let Some(cab_path) = cab_path else {
        return Ok(None);
    };
    let display_name = disambiguate_cab_path(cab_path);

    let result: anyhow::Result<InitialCabSetup> = (|| {
        let mut file = open_regular_file_nonblocking(cab_path)?;
        let mut prefix = Vec::with_capacity(16);
        file.by_ref()
            .take(16)
            .read_to_end(&mut prefix)
            .map_err(|e| anyhow::anyhow!("Failed to probe '{}': {e}", cab_path.display()))?;
        let kind = CabAssetKind::detect(cab_path, &prefix)?;
        let max_bytes = match kind {
            CabAssetKind::WavIr => MAX_CAB_WAV_BYTES,
            CabAssetKind::NamModel | CabAssetKind::NambModel => MAX_CAB_MODEL_BYTES,
        };
        let bytes = read_bounded_from_file(file, cab_path, prefix, max_bytes)?;
        match kind {
            CabAssetKind::WavIr => {
                // Parse directly from the single bounded read (no double read / TOCTOU).
                let loaded =
                    neural_amp_modeler_rs::dsp::cabsim::loader::CabSimLoadedIr::load_from_memory(
                        &bytes,
                        0,
                        neural_amp_modeler_rs::dsp::cabsim::IrLevelPolicy::Preserved,
                    )
                    .map_err(|e| anyhow::anyhow!("Cab-sim IR load failed: {e}"))?;
                let ir = build_and_enqueue_cabsim(
                    loaded,
                    cab_path,
                    cabsim_partition,
                    ir_level_policy,
                    cabsim_producer,
                )?;
                Ok(InitialCabSetup::WavIr {
                    raw_samples: ir.raw_samples,
                    raw_samples_r: ir.raw_samples_r,
                    policy_gain_db: ir.policy_gain_db,
                    source_rate: ir.source_rate,
                    display_name: display_name.clone(),
                })
            }
            CabAssetKind::NamModel | CabAssetKind::NambModel => {
                let (slot, meta) = crate::standalone::cabinet::build_cab_nam_slot_with_meta(
                    &bytes,
                    kind,
                    &display_name,
                    48_000,
                    sys,
                )?;
                let lat = slot.latency_samples();
                let source_rate = slot.source_rate;
                log::info!(
                    "{} Cabinet [{}] loaded: {} ({}, {} Hz, unity gain; latency={} samples @ 48000 Hz)",
                    "🎛️".cyan(),
                    kind.badge(),
                    display_name,
                    meta.architecture,
                    source_rate,
                    lat,
                );
                cab_nam_producer
                    .push(PipeCabNamPayload::from_slot(0, slot))
                    .map_err(|_| anyhow::anyhow!("Neural cabinet swap command queue is full."))?;
                Ok(InitialCabSetup::Nam {
                    raw_bytes: bytes,
                    kind,
                    source_rate,
                    display_name: display_name.clone(),
                    meta,
                })
            }
        }
    })();

    match result {
        Ok(setup) => Ok(Some(setup)),
        Err(e) => {
            if cab_optional {
                log::warn!(
                    "{} Cabinet load failed ({}): {} — continuing without cabinet (--cab-optional)",
                    "⚠️".yellow(),
                    display_name,
                    e
                );
                Ok(None)
            } else {
                Err(e)
            }
        }
    }
}
