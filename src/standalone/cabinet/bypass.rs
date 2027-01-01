// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Constant-latency cabinet dry alignment and lock-free raised-cosine bypass crossfade.

use super::slot::CabNamSlot;
use neural_amp_modeler_rs::common::spsc::RtStatusFlags;
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF;
use neural_amp_modeler_rs::dsp::utils::DelayLine;

/// Maximum additional delay capacity for the cabinet dry-alignment line.
pub const CAB_DRY_DELAY_MAX_EXTRA: usize = 3200;

/// Length in samples of the raised-cosine cabinet bypass crossfade (~1.33 ms @ 48 kHz).
pub const CAB_BYPASS_CROSSFADE_SAMPLES: usize = 64;

/// Pre-allocated dual-mono dry delay line keeping bypassed audio aligned with cabinet latency.
pub struct CabDryDelay {
    line_l: DelayLine<f32>,
    line_r: DelayLine<f32>,
    last_mono: bool,
}

impl CabDryDelay {
    /// Allocates both L/R circular buffers off-RT for `[0, MAX_RESAMP_BUF + CAB_DRY_DELAY_MAX_EXTRA]`.
    #[cold]
    #[must_use]
    pub fn new(delay: usize) -> Self {
        let cap = MAX_RESAMP_BUF + CAB_DRY_DELAY_MAX_EXTRA;
        Self {
            line_l: DelayLine::with_capacity(cap, delay),
            line_r: DelayLine::with_capacity(cap, delay),
            last_mono: false,
        }
    }

    /// Sets the delay in samples without reallocating.
    #[inline]
    pub fn set_delay(&mut self, delay: usize) {
        self.line_l.set_delay(delay);
        self.line_r.set_delay(delay);
    }

    /// Processes L/R blocks through the dry delay rings into `out_l`/`out_r`.
    pub fn process_block(
        &mut self,
        in_l: &[f32],
        in_r: &[f32],
        out_l: &mut [f32],
        out_r: &mut [f32],
        n: usize,
        mono: bool,
    ) {
        if n == 0 {
            return;
        }
        if self.last_mono && !mono {
            self.line_r.copy_state_from(&self.line_l);
        }
        self.last_mono = mono;
        self.line_l.process_block(&in_l[..n], &mut out_l[..n]);
        if mono {
            out_r[..n].copy_from_slice(&out_l[..n]);
        } else {
            self.line_r.process_block(&in_r[..n], &mut out_r[..n]);
        }
    }

    /// Feeds zeros when the upstream Silence gate closes so stale samples do not linger in the ring.
    pub fn process_zeros(&mut self, zeros: &[f32], scratch: &mut [f32], n: usize, mono: bool) {
        if n == 0 {
            return;
        }
        if self.last_mono && !mono {
            self.line_r.copy_state_from(&self.line_l);
        }
        self.line_l.process_block(&zeros[..n], &mut scratch[..n]);
        if !mono {
            self.line_r.process_block(&zeros[..n], &mut scratch[..n]);
        }
        self.last_mono = mono;
    }
}

/// Routes the delayed dry signal to both wet outputs (unity, no cabinet processing).
#[inline]
fn emit_dry(
    wet_l: &mut [f32],
    wet_r: &mut [f32],
    dry_l: &[f32],
    dry_r: &[f32],
    n: usize,
    process_mono: bool,
) {
    wet_l[..n].copy_from_slice(&dry_l[..n]);
    if process_mono {
        wet_r[..n].copy_from_slice(&dry_l[..n]);
    } else {
        wet_r[..n].copy_from_slice(&dry_r[..n]);
    }
}

/// Lock-free 64-sample raised-cosine crossfade state for the cabinet bypass switch.
pub struct CabBypassState {
    curve: [f32; CAB_BYPASS_CROSSFADE_SAMPLES + 1],
    step: usize,
    was_bypassed: bool,
    /// Set whenever the cabinet was bypassed; consumed by the next re-engage reset.
    warm_pending: bool,
    /// True while a neural cabinet's prewarm is being drained (output stays dry).
    warming: bool,
}

impl Default for CabBypassState {
    fn default() -> Self {
        Self::new(false)
    }
}

impl CabBypassState {
    /// Initializes precomputed raised-cosine crossfade coefficients off-RT.
    #[cold]
    #[must_use]
    pub fn new(initially_bypassed: bool) -> Self {
        let mut curve = [0.0f32; CAB_BYPASS_CROSSFADE_SAMPLES + 1];
        for (i, slot) in curve.iter_mut().enumerate() {
            let phase = core::f64::consts::PI * (i as f64) / (CAB_BYPASS_CROSSFADE_SAMPLES as f64);
            *slot = (0.5 * (1.0 - phase.cos())) as f32;
        }
        curve[0] = 0.0;
        curve[CAB_BYPASS_CROSSFADE_SAMPLES] = 1.0;
        Self {
            curve,
            step: if initially_bypassed {
                0
            } else {
                CAB_BYPASS_CROSSFADE_SAMPLES
            },
            was_bypassed: initially_bypassed,
            warm_pending: initially_bypassed,
            warming: false,
        }
    }

    /// Returns true if the previous block ran in steady bypassed mode (no wet signal processed).
    #[inline]
    #[must_use]
    pub const fn was_steady_bypassed(&self) -> bool {
        self.was_bypassed && self.step == 0
    }

    /// Executes the exclusive cabinet stage on `resamp_out_l`/`resamp_out_r` (in-place).
    #[expect(
        clippy::too_many_arguments,
        reason = "Cabinet stage combines exclusive WavIr/NamModel slots, dry delay, and RT scratch buffers cleanly"
    )]
    pub fn process_stage(
        &mut self,
        target_bypass: bool,
        wav_pair: Option<&mut CabSimPair>,
        nam_slot: Option<&mut CabNamSlot>,
        dry_delay: &mut CabDryDelay,
        dry_l: &mut [f32],
        dry_r: &mut [f32],
        wet_l: &mut [f32],
        wet_r: &mut [f32],
        scratch_l: &mut [f32],
        scratch_r: &mut [f32],
        n: usize,
        process_mono: bool,
        rt_status: &RtStatusFlags,
    ) -> bool {
        if n == 0 || (wav_pair.is_none() && nam_slot.is_none()) {
            return false;
        }
        let has_active_wav = wav_pair.is_some();
        let wav_ir_stereo = wav_pair.as_deref().is_some_and(|pair| !pair.ir_is_mono);
        let mut wav_pair = wav_pair;
        let mut nam_slot = nam_slot;
        let nam_is_stereo_out = nam_slot.as_deref().is_some_and(CabNamSlot::is_stereo_out);

        dry_delay.process_block(&wet_l[..n], &wet_r[..n], dry_l, dry_r, n, process_mono);

        if target_bypass {
            self.warm_pending = true;
        }

        if target_bypass && self.step == 0 {
            self.warming = false;
            self.was_bypassed = true;
            emit_dry(wet_l, wet_r, dry_l, dry_r, n, process_mono);
            return true;
        }

        if !target_bypass && self.step == 0 && self.warm_pending {
            self.warm_pending = false;
            if let Some(pair) = wav_pair.as_deref_mut() {
                pair.l.reset();
                pair.r.reset();
            } else if let Some(nam) = nam_slot.as_deref_mut() {
                nam.begin_reset();
                self.warming = true;
            }
        }

        if self.warming {
            let warm = nam_slot.as_deref_mut().is_none_or(|nam| nam.warm_step(n));
            if !warm {
                self.was_bypassed = true;
                emit_dry(wet_l, wet_r, dry_l, dry_r, n, process_mono);
                return true;
            }
            self.warming = false;
        }
        self.was_bypassed = false;

        if let Some(pair) = wav_pair {
            if process_mono && pair.ir_is_mono {
                pair.l.process_block(&mut wet_l[..n], Some(rt_status));
                wet_r[..n].copy_from_slice(&wet_l[..n]);
            } else if process_mono {
                // Mono amp feeding a stereo IR: run both adapters so the R
                // channel convolves with the right IR instead of mirroring L.
                wet_r[..n].copy_from_slice(&wet_l[..n]);
                pair.l.process_block(&mut wet_l[..n], Some(rt_status));
                pair.r.process_block(&mut wet_r[..n], Some(rt_status));
            } else {
                pair.process_block_stereo(&mut wet_l[..n], &mut wet_r[..n], Some(rt_status));
            }
            pair.rearm_tail();
        } else if let Some(nam) = nam_slot {
            nam.process_block(wet_l, wet_r, n, process_mono, scratch_l, scratch_r);
            nam.rearm_tail();
        }

        let target_step = if target_bypass {
            0
        } else {
            CAB_BYPASS_CROSSFADE_SAMPLES
        };
        let out_mono = process_mono && !nam_is_stereo_out && !wav_ir_stereo;
        if self.step != target_step {
            for i in 0..n {
                if self.step < target_step {
                    self.step += 1;
                } else if self.step > target_step {
                    self.step -= 1;
                }
                let g_wet = self.curve[self.step];
                let g_dry = 1.0 - g_wet;
                let d_l = dry_l[i];
                let d_r = if process_mono { d_l } else { dry_r[i] };
                wet_l[i] = wet_l[i] * g_wet + d_l * g_dry;
                wet_r[i] = if out_mono {
                    wet_l[i]
                } else {
                    wet_r[i] * g_wet + d_r * g_dry
                };
            }
        } else if !has_active_wav && out_mono {
            wet_r[..n].copy_from_slice(&wet_l[..n]);
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::CabDryDelay;

    #[test]
    fn process_zeros_mono_to_stereo_clears_stale_right_history() {
        let mut delay = CabDryDelay::new(8);
        let in_l = [1.0f32; 8];
        let in_r = [9.0f32; 8];
        let zeros = [0.0f32; 8];
        let mut scratch = [0.0f32; 8];
        let mut out_l = [0.0f32; 8];
        let mut out_r = [0.0f32; 8];

        // Seed distinct L/R history, then enter mono silence (only L advances),
        // then continue silence in stereo, then resume stereo audio.
        delay.process_block(&in_l, &in_r, &mut out_l, &mut out_r, 8, false);
        delay.process_zeros(&zeros, &mut scratch, 4, true);
        delay.process_zeros(&zeros, &mut scratch, 4, false);
        delay.process_block(&zeros, &zeros, &mut out_l, &mut out_r, 8, false);

        assert!(
            out_r.iter().all(|&s| s == 0.0),
            "stale right-channel history leaked across mono->stereo silence: {out_r:?}"
        );
        assert!(
            out_l.iter().all(|&s| s == 0.0),
            "left channel should be flushed to zero: {out_l:?}"
        );
    }
}
