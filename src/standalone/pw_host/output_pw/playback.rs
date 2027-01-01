// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Playback DSP cycle (Bridge → Hardware).

use super::super::rt_callback::silence_available_datas;
use super::delivery::deliver_playback_pair_fail_closed_with_limit;
use super::silence::{
    SilenceReason, active_quantum_frames, classify_missing_bridge_block, deliver_silence_block,
    deliver_silence_into,
};
use crate::standalone::pw_host::stream_status::{E2eCycleClass, StreamStatusFlags};
use crate::standalone::rt_setup;
use neural_amp_modeler_rs::common::spsc::RT_STATUS_HOST_CONTRACT_VIOLATION;
use neural_amp_modeler_rs::common::spsc::RtStatusFlags;
use neural_amp_modeler_rs::dsp::pipeline::{BridgeRead, DspBridgeReader};
use pipewire as pw;
use std::sync::atomic::Ordering;

/// Playback DSP Pipeline (Bridge → Hardware).
///
/// The output buffer is dequeued **before** the bridge is read, so a missing
/// buffer (`output_buffer_miss`) never consumes a bridge block: the block stays
/// unacknowledged and is delivered by the next quantum instead of being lost.
/// The bridge front-buffer is copied straight into the dequeued SPA buffer from
/// inside the read closure; no bridge pointer ever round-trips through `usize`.
#[inline(always)]
pub fn playback_dsp_cycle(
    stream: &pw::stream::Stream,
    bridge: &DspBridgeReader,
    last_bridge_gen: &mut u64,
    rt_status: &RtStatusFlags,
    stream_status: &StreamStatusFlags,
    pb_callback_count: u32,
    output_limiter: &mut neural_amp_modeler_rs::dsp::limiter::OutputLimiter,
) {
    // Production samples one callback in 16 to bound TSC overhead. Testing and
    // heap-audit builds measure every callback so the E2E histogram and the exact
    // reservoir reach the statistical minimum for p99/p999 (see `pw_integration`).
    let should_measure =
        cfg!(any(feature = "testing", feature = "heap-audit")) || (pb_callback_count & 0xF) == 0;
    let t_pb_start = if should_measure {
        rt_setup::rdtsc_nanos()
    } else {
        0
    };

    // Fail-closed mute: while the negotiated format contract is broken
    // (a divergent renegotiation was rejected by the param_changed listener),
    // no processed audio may reach the hardware. Deterministic silence is
    // delivered instead, reusing the starvation silence policy — the DAC never
    // repeats stale audio and never plays garbled wrong-format data.
    // The epoch is read through a seqlock: it is `None` while a mute/unmute or
    // active transition is in progress, so no block can be accepted across it.
    let Some(required_epoch) = stream_status.stable_unmuted_epoch() else {
        output_limiter.reset();
        deliver_silence_block(stream, rt_status, stream_status, SilenceReason::Muted);
        return;
    };

    // Every block is stamped with the stream epoch observed when capture began.
    // Only the stable current epoch is eligible; any pre-transition block is
    // acknowledged (so the writer can publish again) and replaced by silence.

    let Some(mut buf) = stream.dequeue_buffer() else {
        rt_status.output_buffer_miss.fetch_add(1, Ordering::Relaxed);
        return;
    };

    let datas = buf.datas_mut();
    if datas.len() < 2 {
        // Contract violation: the bridge block is still acknowledged (the
        // writer's skip-on-overflow protocol requires it) but never delivered.
        let _ = bridge.read_block_stamped(last_bridge_gen, |_, _| ());
        rt_status.set_flag(RT_STATUS_HOST_CONTRACT_VIOLATION);
        silence_available_datas(datas);
        return;
    }

    // Splits the Left and Right channels for final delivery.
    let prev_gen = *last_bridge_gen;
    let (datas_left, datas_right) = datas.split_at_mut(1);
    let data_l = &mut datas_left[0];
    let data_r = &mut datas_right[0];

    // Reads the raw SPA descriptors as integers/pointers before forming any
    // reference to the audio bytes: `Data::chunk()`/`chunk_mut()` panic on a
    // null chunk and `Data::data()` would form `&mut [u8]` aliases when L/R
    // share memory.
    let (ptr_l, max_l) = (
        data_l.as_raw().data as usize,
        data_l.as_raw().maxsize as usize,
    );
    let (ptr_r, max_r) = (
        data_r.as_raw().data as usize,
        data_r.as_raw().maxsize as usize,
    );
    let (chunk_l, chunk_r) = (data_l.as_raw().chunk, data_r.as_raw().chunk);

    // Reads the newest bridge block. The `src_l`/`src_r` slices are valid only inside
    // the closure (`DspBridgeReader::read_block_stamped` contract) and the copy happens
    // before it returns. Single-reader safety relies on playback `process()` being
    // non-reentrant on `pw_data_loop`, and on teardown stopping the streams and loops
    // before `reset_to_silence`/`prime_silence` touch the bridge.
    let delivered = bridge.read_block_for_epoch(last_bridge_gen, required_epoch, |src_l, src_r| {
        // SAFETY: `ptr_l`/`ptr_r`/`max_l`/`max_r`/`chunk_l`/`chunk_r` are the SPA
        // buffer descriptors of the current callback (the dequeued buffer is
        // alive and owned by this frame). `src_l`/`src_r` are the live bridge
        // front-buffer slices of `n_samples` f32 each and are valid for the
        // whole closure. The fail-closed harness validates the SPA pair before
        // any output slice is formed and returns `None` (silencing) on malformed
        // descriptors, so the call is sound in every case.
        unsafe {
            deliver_playback_pair_fail_closed_with_limit(
                ptr_l,
                max_l,
                chunk_l,
                ptr_r,
                max_r,
                chunk_r,
                src_l.as_ptr(),
                src_r.as_ptr(),
                std::mem::size_of_val(src_l),
                rt_status,
                output_limiter,
            )
        }
    });

    let delivered = match delivered {
        Some(BridgeRead::Fresh {
            generation,
            capture_tsc,
            value,
        }) => Some((generation, capture_tsc, value)),
        Some(BridgeRead::StaleEpoch { .. }) => {
            output_limiter.reset();
            stream_status
                .playback_last_capture_tsc
                .store(0, Ordering::Relaxed);
            deliver_silence_into(
                buf.datas_mut(),
                rt_status,
                stream_status,
                SilenceReason::StaleEpoch,
            );
            return;
        }
        Some(_) => {
            output_limiter.reset();
            stream_status
                .playback_last_capture_tsc
                .store(0, Ordering::Relaxed);
            rt_status.set_flag(RT_STATUS_HOST_CONTRACT_VIOLATION);
            deliver_silence_into(
                buf.datas_mut(),
                rt_status,
                stream_status,
                SilenceReason::Muted,
            );
            return;
        }
        None => None,
    };

    let Some((_generation, capture_tsc, delivered)) = delivered else {
        // Distinguish an acknowledged zero-frame silence generation
        // (`DspBridgeWriter::write_silence()`, e.g. `--gate-mode silence` closed)
        // from an absent generation: when `last_bridge_gen` advanced, capture
        // already executed for this quantum and intentionally sent silence.
        let reason = if *last_bridge_gen != prev_gen {
            stream_status
                .playback_last_capture_tsc
                .store(0, Ordering::Relaxed);
            SilenceReason::IntentionalSilence
        } else {
            // Bridge starvation or an early playback callback: the capture stream
            // produced no new block for this quantum. The delivered generation's
            // own capture timestamp (never the last global capture timestamp)
            // classifies the miss: if the next capture quantum could not have
            // started yet, the callback fired ahead of schedule (early); otherwise
            // the gap is a real starvation (paused input, pending resampler
            // rebuild, clock drift or capture quantum miss). Deterministic silence
            // policy: fill 100% of the output extension with analytical silence in
            // the buffer already dequeued above — the hardware never repeats stale
            // audio left in the previous buffer.
            //
            // `pb_callback_count` is the monotonic playback-callback counter, not
            // a quantum length: classifying the miss from it would make the derived
            // period grow without bound (FINDING-RES-01). The active stream quantum
            // is resolved from the RT frame counters instead, exactly like the
            // silence window below.
            classify_missing_bridge_block(stream_status, active_quantum_frames(rt_status))
        };
        deliver_silence_into(buf.datas_mut(), rt_status, stream_status, reason);
        return;
    };
    // Remember the capture timestamp of the generation actually delivered so a
    // later miss can be classified without the last global capture timestamp.
    if capture_tsc != 0 {
        stream_status
            .playback_last_capture_tsc
            .store(capture_tsc, Ordering::Relaxed);
    }

    let Some(n_out) = delivered else {
        return;
    };

    #[cfg(not(any(feature = "testing", feature = "heap-audit")))]
    let _ = n_out;
    #[cfg(any(feature = "testing", feature = "heap-audit"))]
    {
        // SAFETY: `deliver_playback_pair_fail_closed_with_limit` validated `ptr_l` for `n_out` f32s.
        let out_l = unsafe { std::slice::from_raw_parts(ptr_l as *const f32, n_out) };
        let block_peak = out_l.iter().fold(0.0f32, |a, &b| a.max(b.abs()));
        let prev = f32::from_bits(stream_status.playback_peak_bits.load(Ordering::Relaxed));
        if block_peak > prev {
            stream_status
                .playback_peak_bits
                .store(block_peak.to_bits(), Ordering::Relaxed);
        }
    }

    // 4. PLAYBACK TOTAL & 5. CAPTURE TO PLAYBACK (END-TO-END)
    // Measured: TSC overhead=~15ns per sample (LFENCE+RDTSC), total < 0.05% of 333µs quantum
    if should_measure && t_pb_start > 0 {
        let t_pb_end = rt_setup::rdtsc_nanos();
        let pb_nanos = t_pb_end.saturating_sub(t_pb_start);
        stream_status.playback_hist.record(pb_nanos);

        // Per-generation capture→playback latency: the timestamp published with
        // this exact generation, not the last global capture timestamp.
        let cap_start = capture_tsc;
        if cap_start > 0 && t_pb_end > cap_start {
            let e2e_nanos = t_pb_end.saturating_sub(cap_start);
            // Class and geometry belong to this generation only. A missing or
            // overwritten stamp is explicitly Unattributed with no deadline
            // (GAP bucket) instead of borrowing another cycle's geometry.
            let stamp = stream_status.lookup_capture_cycle(cap_start);
            let class = stamp.map_or(E2eCycleClass::Unattributed, |s| s.class);
            let (rate, n_samples) = stamp.map_or((0, 0), |s| (s.rate, s.n_samples));
            stream_status.record_e2e_cycle(class, e2e_nanos, rate, n_samples);
            // Mirror the sample into the exact reservoir so the test harness can
            // report true percentiles. Testing/heap-audit only; absent from the
            // default/release build.
            #[cfg(any(feature = "testing", feature = "heap-audit"))]
            stream_status.e2e_exact.record(e2e_nanos);
        }
    }
}
