// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Neural cabinet RT runtime slot, off-RT builder, and SPSC swap payload.

use super::asset::{CabAssetKind, parse_and_validate_cab_nam, prewarm_cab_model};
use anyhow::bail;
use neural_amp_modeler_rs::SystemSnapshot;
use neural_amp_modeler_rs::common::spsc::{GcItem, GcSink};
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::cabsim::compute_nam_tail_budget;
use neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF;
use neural_amp_modeler_rs::dsp::resampling::StreamingResampleBuffer;
use neural_amp_modeler_rs::loader::{ChannelMode, ModelLoader, validate_host_model_geometry};
use neural_amp_modeler_rs::models::{NamModel, StaticModel};

/// Latency contributed by the single active cabinet source (WAV pair or neural slot).
///
/// The two sources are mutually exclusive, so at most one contributes. Used both by the
/// reconnect path (initial latency snapshot) and the RT prologue (dry-delay alignment), so the
/// two never disagree about what the installed cabinet adds to the graph.
#[must_use]
#[inline]
pub fn active_cabinet_latency(wav: Option<&CabSimPair>, nam: Option<&CabNamSlot>) -> u32 {
    wav.map(|pair| pair.l.latency_samples() as u32)
        .or_else(|| nam.map(CabNamSlot::latency_samples))
        .unwrap_or(0)
}

/// Active neural cabinet runtime slot owned by the RT audio callback.
pub struct CabNamSlot {
    /// Format kind of the loaded neural cabinet model.
    pub kind: CabAssetKind,
    /// Host sample rate (Hz) for which this slot and resampler were built.
    pub host_rate: u32,
    /// Native sample rate (Hz) of the loaded cabinet model.
    pub source_rate: u32,
    /// Preallocated streaming resampler bridging host rate and `source_rate`.
    pub resampler: Box<StreamingResampleBuffer>,
    /// Primary (left or coupled `1 -> 2`) cabinet model instance.
    pub model_l: Box<StaticModel>,
    /// Optional right-channel model instance for dual-mono `1 -> 1` cabinets.
    pub model_r: Option<Box<StaticModel>>,
    /// Maximum tail drain budget in host-rate samples after input gate closure.
    pub tail_budget: usize,
    /// Remaining tail samples eligible for draining when the gate is closed.
    pub remaining_tail: usize,
}

impl CabNamSlot {
    /// Returns `true` when this cabinet slot wraps a coupled `1 -> 2` model.
    #[must_use]
    #[inline]
    pub fn is_stereo_out(&self) -> bool {
        self.model_l.num_output_channels() == 2
    }
    /// Algorithmic latency introduced by the cabinet streaming resampler in host samples.
    #[must_use]
    #[inline]
    pub fn latency_samples(&self) -> u32 {
        self.resampler.latency_samples()
    }

    /// Remaining host-rate tail samples available for gate-closed draining.
    #[must_use]
    #[inline]
    pub const fn remaining_tail_samples(&self) -> usize {
        self.remaining_tail
    }

    /// Rearms the full tail budget on active audio input (called after a wet block).
    #[inline]
    pub fn rearm_tail(&mut self) {
        self.remaining_tail = self.tail_budget;
    }

    /// Starts re-engaging from bypass: resets the resampler and arms the model prewarm
    /// without running it. The silence feed is drained over several callbacks by
    /// [`Self::warm_step`], so the RT callback never pays the full prewarm in one block.
    pub fn begin_reset(&mut self) {
        self.resampler.reset();
        self.model_l.prewarm_reset();
        if let Some(ref mut model_r) = self.model_r {
            model_r.prewarm_reset();
        }
    }

    /// Advances the armed prewarm by at most `budget` silence samples per model and reports
    /// whether every model is warm. Each call is bounded by the caller's per-callback budget.
    pub fn warm_step(&mut self, budget: usize) -> bool {
        self.model_l.prewarm_step(budget);
        let left_warm = self.model_l.prewarm_complete();
        let right_warm = self.model_r.as_mut().is_none_or(|model_r| {
            model_r.prewarm_step(budget);
            model_r.prewarm_complete()
        });
        left_warm && right_warm
    }

    /// Processes stereo planar buffers in-place at unity gain using preallocated RT scratch buffers.
    pub fn process_block(
        &mut self,
        samples_l: &mut [f32],
        samples_r: &mut [f32],
        n: usize,
        process_mono: bool,
        scratch_l: &mut [f32],
        scratch_r: &mut [f32],
    ) {
        if n == 0 || samples_l.len() < n || samples_r.len() < n {
            return;
        }
        let model_l = &mut self.model_l;
        let model_r = &mut self.model_r;
        let is_one_to_two = model_l.in_channels() == 1 && model_l.num_output_channels() == 2;

        self.resampler.process(
            &samples_l[..n],
            &samples_r[..n],
            &mut scratch_l[..n],
            &mut scratch_r[..n],
            |in_l, in_r, out_l, out_r| {
                let len = in_l.len().min(out_l.len());
                if is_one_to_two {
                    if process_mono {
                        let in_ptrs = [in_l.as_ptr()];
                        let out_ptrs = [out_l.as_mut_ptr(), out_r.as_mut_ptr()];
                        // SAFETY: `in_ptrs` holds 1 valid mono slice and `out_ptrs` holds
                        // 2 disjoint output planes covering `len` frames.
                        unsafe {
                            model_l.process_raw(in_ptrs.as_ptr(), out_ptrs.as_ptr(), len);
                        }
                    } else {
                        const MIX_CHUNK: usize = 512;
                        let mut mix = [0.0f32; MIX_CHUNK];
                        let total = len.min(in_r.len()).min(out_r.len());
                        let mut pos = 0usize;
                        while pos < total {
                            let c = (total - pos).min(MIX_CHUNK);
                            for i in 0..c {
                                mix[i] = 0.5 * (in_l[pos + i] + in_r[pos + i]);
                            }
                            let in_ptrs = [mix.as_ptr()];
                            let out_ptrs = [out_l[pos..].as_mut_ptr(), out_r[pos..].as_mut_ptr()];
                            // SAFETY: `mix` is disjoint from `out_l`/`out_r` and each covers `c` frames.
                            unsafe {
                                model_l.process_raw(in_ptrs.as_ptr(), out_ptrs.as_ptr(), c);
                            }
                            pos += c;
                        }
                    }
                    return len;
                }
                model_l.process(&in_l[..len], &mut out_l[..len]);
                if !process_mono {
                    if let Some(mr) = model_r.as_mut() {
                        mr.process(&in_r[..len], &mut out_r[..len]);
                        return len;
                    }
                    let _ = in_r;
                    out_r[..len].copy_from_slice(&out_l[..len]);
                } else {
                    out_r[..len].copy_from_slice(&out_l[..len]);
                }
                len
            },
        );
        samples_l[..n].copy_from_slice(&scratch_l[..n]);
        if process_mono && !is_one_to_two {
            samples_r[..n].copy_from_slice(&scratch_l[..n]);
        } else {
            samples_r[..n].copy_from_slice(&scratch_r[..n]);
        }
    }

    /// Drains up to `n` tail frames with zero input into `samples_l`/`samples_r`.
    pub fn drain_tail(
        &mut self,
        samples_l: &mut [f32],
        samples_r: &mut [f32],
        n: usize,
        process_mono: bool,
        scratch_l: &mut [f32],
        scratch_r: &mut [f32],
    ) -> usize {
        let frames = n.min(samples_l.len()).min(samples_r.len());
        let count = frames.min(self.remaining_tail);
        if count == 0 {
            return 0;
        }
        samples_l[..frames].fill(0.0);
        samples_r[..frames].fill(0.0);
        self.process_block(
            samples_l,
            samples_r,
            count,
            process_mono,
            scratch_l,
            scratch_r,
        );
        self.remaining_tail -= count;
        count
    }

    /// Retires heap allocations directly to the GC ring without freeing on the RT thread.
    #[cold]
    pub fn retire_to_gc(self, gc: &mut GcSink<'_>) {
        gc.retire(GcItem::Model(self.model_l));
        if let Some(model_r) = self.model_r {
            gc.retire(GcItem::Model(model_r));
        }
        gc.retire(GcItem::Streaming(self.resampler));
    }
}

/// Off-RT builder for a calibrated neural cabinet slot (zero calibration gain, full prewarm).
pub fn build_cab_nam_slot(
    raw_bytes: &[u8],
    kind: CabAssetKind,
    label: &str,
    host_rate: u32,
    sys: &SystemSnapshot,
) -> anyhow::Result<CabNamSlot> {
    let (slot, _) = build_cab_nam_slot_with_meta(raw_bytes, kind, label, host_rate, sys)?;
    Ok(slot)
}

/// Off-RT builder returning both the loaded cabinet slot and its validated metadata,
/// avoiding redundant parsing/validation at startup sites.
pub fn build_cab_nam_slot_with_meta(
    raw_bytes: &[u8],
    kind: CabAssetKind,
    label: &str,
    host_rate: u32,
    sys: &SystemSnapshot,
) -> anyhow::Result<(CabNamSlot, super::asset::CabNamMeta)> {
    let (data, meta) = parse_and_validate_cab_nam(raw_bytes, kind)?;
    let source_rate = data
        .sample_rate
        .unwrap_or(48_000.0)
        .round()
        .clamp(1.0, 768_000.0) as u32;
    let loaded = ModelLoader::from_bytes_named(raw_bytes, label)
        .channel_mode(ChannelMode::DualMono)
        .load(sys)
        .map_err(|e| anyhow::anyhow!("Cabinet model load failed: {e}"))?;

    let mut model_l = loaded
        .model_l
        .ok_or_else(|| anyhow::anyhow!("Cabinet model loader produced no left channel"))?;
    validate_host_model_geometry(&model_l).map_err(|e| {
        let (in_ch, out_ch) = e.channels();
        anyhow::anyhow!(
            "Cabinet neural models must be 1-in/1-out or 1-in/2-out (built {in_ch}x{out_ch})."
        )
    })?;
    let (_cab_in_ch, _cab_out_ch) = (model_l.in_channels(), model_l.num_output_channels());
    model_l
        .set_max_buffer_size(MAX_RESAMP_BUF)
        .map_err(|e| anyhow::anyhow!("Cabinet model_l max buffer init failed: {e}"))?;
    prewarm_cab_model(&mut model_l);

    let model_r = if _cab_out_ch == 2 {
        None
    } else {
        let mut mr = loaded.model_r;
        if let Some(ref mut model_r) = mr {
            if let Err((in_ch, out_ch)) = validate_host_model_geometry(model_r)
                .map_err(|e| e.channels())
                .and_then(|()| {
                    let (ri, ro) = (model_r.in_channels(), model_r.num_output_channels());
                    if ri == _cab_in_ch && ro == _cab_out_ch {
                        Ok(())
                    } else {
                        Err((ri, ro))
                    }
                })
            {
                bail!(
                    "Cabinet right model channel must be strictly 1-in/1-out (built {in_ch}x{out_ch})."
                );
            }
            model_r
                .set_max_buffer_size(MAX_RESAMP_BUF)
                .map_err(|e| anyhow::anyhow!("Cabinet model_r max buffer init failed: {e}"))?;
            prewarm_cab_model(model_r);
        }
        mr
    };

    let resampler = StreamingResampleBuffer::new(host_rate.max(1), source_rate, MAX_RESAMP_BUF)
        .map_err(|e| anyhow::anyhow!("Cabinet resampler init failed: {e:?}"))?;

    let tail_budget = compute_nam_tail_budget(&model_l, source_rate, host_rate.max(1));

    Ok((
        CabNamSlot {
            kind,
            host_rate: host_rate.max(1),
            source_rate,
            resampler: Box::new(resampler),
            model_l,
            model_r,
            tail_budget,
            remaining_tail: 0,
        },
        meta,
    ))
}

/// Unboxed SPSC payload carrying a newly built neural cabinet slot (or clear) off-RT -> RT.
pub struct PipeCabNamPayload {
    /// Monotonic rebuild generation used for latest-wins staleness checks.
    pub generation: u64,
    /// Host sample rate (Hz) this payload was built for.
    pub host_rate: u32,
    /// Format kind of the neural cabinet model.
    pub kind: CabAssetKind,
    /// Native sample rate (Hz) of the neural cabinet model.
    pub source_rate: u32,
    /// Preallocated streaming resampler, or `None` on clear/failure payloads.
    pub resampler: Option<Box<StreamingResampleBuffer>>,
    /// Primary (left or coupled `1 -> 2`) cabinet model, or `None` on clear/failure payloads.
    pub model_l: Option<Box<StaticModel>>,
    /// Optional right-channel cabinet model for dual-mono `1 -> 1` slots.
    pub model_r: Option<Box<StaticModel>>,
    /// Precomputed host-rate tail budget for gate-closed draining.
    pub tail_budget: usize,
    /// `Some(partition)` marks a failed build: nothing is installed and the RT drain
    /// latches `(host_rate, partition)` so the same request is not rebuilt until it changes.
    pub failed_partition: Option<u32>,
}

impl PipeCabNamPayload {
    /// Wraps a newly built [`CabNamSlot`] into an unboxed SPSC swap payload.
    #[must_use]
    pub fn from_slot(generation: u64, slot: CabNamSlot) -> Self {
        Self {
            generation,
            host_rate: slot.host_rate,
            kind: slot.kind,
            source_rate: slot.source_rate,
            resampler: Some(slot.resampler),
            model_l: Some(slot.model_l),
            model_r: slot.model_r,
            tail_budget: slot.tail_budget,
            failed_partition: None,
        }
    }

    /// Builds the failure notice for a neural cabinet rebuild that produced no slot.
    #[must_use]
    pub fn failed(generation: u64, kind: CabAssetKind, host_rate: u32, partition: u32) -> Self {
        Self {
            generation,
            host_rate,
            kind,
            source_rate: 0,
            resampler: None,
            model_l: None,
            model_r: None,
            tail_budget: 0,
            failed_partition: Some(partition),
        }
    }

    /// Consumes a clear/empty payload by retiring any leftover boxed components to GC.
    #[cold]
    pub fn retire_remainder_to_gc(self, gc: &mut GcSink<'_>) {
        if let Some(m) = self.model_l {
            gc.retire(GcItem::Model(m));
        }
        if let Some(m) = self.model_r {
            gc.retire(GcItem::Model(m));
        }
        if let Some(r) = self.resampler {
            gc.retire(GcItem::Streaming(r));
        }
    }
}
