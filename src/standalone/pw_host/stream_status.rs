// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! PipeWire stream-specific telemetry, format latches, and clock synchronization status.
//!
//! Separated from core `RtStatusFlags` to maintain clear architectural boundaries:
//! stream lifecycle, capture/playback rate negotiation, and host clock delay tracking
//! belong strictly to the audio streaming host (`NAM-Audio-Pipe`), keeping the core
//! DSP engine host-agnostic.

#[cfg(any(feature = "testing", feature = "heap-audit"))]
use neural_amp_modeler_rs::dsp::telemetry::ExactLatencyReservoir;
use neural_amp_modeler_rs::dsp::telemetry::LatencyHistogram;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Mutex, PoisonError};

/// Number of lock-free capture-cycle classification slots kept between the
/// capture and playback RT callbacks.
const CAPTURE_CYCLE_STAMP_SLOTS: usize = 16;
/// Low 60 bits of a capture timestamp held in a packed cycle stamp.
const CAPTURE_CYCLE_STAMP_MASK: u64 = (1u64 << 60) - 1;

/// Per-cycle end-to-end timing classes.
///
/// A delivered cycle is assigned to exactly one class using the fixed
/// precedence `Renegotiation > Swap > Recording > Normal`. A delivered cycle
/// whose capture-cycle stamp is missing or was overwritten is assigned to the
/// explicit `Unattributed` class with no deadline (a GAP, never `Normal`).
/// `QueueFull` is reserved for a cycle whose bridge publication was skipped
/// because the previous generation was still unconsumed; the public bridge API
/// exposes no per-delivered-cycle queue-full signal, so that class is
/// documented as a GAP and stays empty in production.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum E2eCycleClass {
    /// Steady-state quantum with no transition, swap or recording enqueue.
    Normal = 0,
    /// Structural swap applied in the capture prologue or bridge epoch change.
    Swap = 1,
    /// Bridge write skipped on queue full (GAP: not observable on delivered cycles).
    QueueFull = 2,
    /// Recording transport was active for the quantum.
    Recording = 3,
    /// Host sample rate changed relative to the previous processed capture cycle.
    Renegotiation = 4,
    /// Missing or overwritten capture-cycle geometry (GAP, no deadline).
    Unattributed = 5,
}

impl E2eCycleClass {
    /// Number of classes (array length of [`StreamStatusFlags::e2e_class_metrics`]).
    pub const COUNT: usize = 6;

    /// All classes in declaration order.
    pub const ALL: [Self; Self::COUNT] = [
        Self::Normal,
        Self::Swap,
        Self::QueueFull,
        Self::Recording,
        Self::Renegotiation,
        Self::Unattributed,
    ];

    /// Stable array index for this class.
    #[must_use]
    #[inline(always)]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Resolves a stable array index back to a class.
    #[must_use]
    #[inline(always)]
    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Normal),
            1 => Some(Self::Swap),
            2 => Some(Self::QueueFull),
            3 => Some(Self::Recording),
            4 => Some(Self::Renegotiation),
            5 => Some(Self::Unattributed),
            _ => None,
        }
    }

    /// Human-readable class label used in off-RT telemetry.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Swap => "swap",
            Self::QueueFull => "queue_full",
            Self::Recording => "recording",
            Self::Renegotiation => "renegotiation",
            Self::Unattributed => "unattributed",
        }
    }
}

/// Per-class end-to-end cycle timing histogram and deadline violations.
///
/// `hist` provides the sampled cycle count (N), exact maximum, p99 and p999;
/// `violations` counts sampled cycles whose end-to-end time exceeded the
/// stream's own quantum period (`n_samples / host_rate`). Both are updated
/// with `Relaxed` atomics and no allocation from the playback RT callback.
#[repr(align(128))]
pub struct E2eCycleMetrics {
    /// End-to-end latency histogram for this cycle class.
    pub hist: LatencyHistogram,
    /// Sampled cycles whose end-to-end time was strictly greater than the deadline.
    pub violations: AtomicU64,
}

impl Default for E2eCycleMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl E2eCycleMetrics {
    /// Creates a zeroed per-class metric.
    #[cold]
    pub fn new() -> Self {
        Self {
            hist: LatencyHistogram::new(),
            violations: AtomicU64::new(0),
        }
    }

    /// Sampled cycle count in the current window.
    #[must_use]
    #[inline(always)]
    pub fn count(&self) -> u64 {
        self.hist.total_count()
    }

    /// Exact maximum end-to-end time in nanoseconds (0 when empty).
    #[must_use]
    #[inline(always)]
    pub fn max_ns(&self) -> u64 {
        self.hist.get_exact_max()
    }

    /// Deadline violation count in the current window.
    #[must_use]
    #[inline(always)]
    pub fn violations(&self) -> u64 {
        self.violations.load(Ordering::Relaxed)
    }

    /// Clears the histogram and the violation counter (off-RT telemetry reset).
    pub fn reset(&self) {
        self.hist.reset();
        self.violations.store(0, Ordering::Relaxed);
    }

    #[inline(always)]
    fn note_violation(&self) {
        let _ = self
            .violations
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_add(1))
            });
    }
}

/// Class and capture geometry of one processed capture cycle, as published
/// for its generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CaptureCycleStamp {
    pub(crate) class: E2eCycleClass,
    pub(crate) rate: u32,
    pub(crate) n_samples: u32,
}

/// Host audio streaming telemetry, format latches, and clock synchronization.
///
/// Isolated cache-line aligned (`#[repr(align(128))]`) to avoid false sharing
/// between real-time streaming audio threads and the main telemetry/diagnostics loop.
#[repr(align(128))]
pub struct StreamStatusFlags {
    /// Latency histogram for capture stage (callback start → end of host format validation/dequeue).
    pub capture_hist: LatencyHistogram,

    /// Latency histogram for record enqueue stage (pre-push → post-push).
    pub record_hist: LatencyHistogram,

    /// Latency histogram for playback stage (callback start → hardware buffer write).
    pub playback_hist: LatencyHistogram,

    /// Log-linear latency histogram (≤ 12.5% resolution) for `2. DSP Core`
    /// telemetry, avoiding the power-of-2 bucket quantization where `p50 == max`
    /// inside `[256 µs, 512 µs)`.
    pub dsp_hist: LatencyHistogram,

    /// Latency histogram for end-to-end processing (capture start → hardware playback).
    ///
    /// Uses the log-linear [`LatencyHistogram`] (≤ 12.5 % error) so the E2E gate
    /// can be relative to the host quantum instead of snapping to a power of two.
    pub e2e_hist: LatencyHistogram,

    /// Per-class end-to-end timing breakdown indexed by [`E2eCycleClass::index`].
    ///
    /// Additive to [`Self::e2e_hist`]: every sampled delivered cycle is recorded
    /// in the global histogram and in exactly one class bucket. Precedence when
    /// several class signals coincide is `Renegotiation > Swap > Recording > Normal`.
    pub e2e_class_metrics: [E2eCycleMetrics; E2eCycleClass::COUNT],

    /// Deadline in nanoseconds derived from the stream's own nominal quantum
    /// period (`n_samples / host_rate`, floored to nanoseconds) for the last
    /// sampled end-to-end cycle. `0` until a valid rate and quantum are published.
    pub e2e_deadline_ns: AtomicU64,

    /// Exact-sample companion to [`Self::e2e_hist`], holding the most recent E2E
    /// samples so the harness can report true percentiles. The log-linear
    /// histogram quantises the tail (`p50 == p99 == p999` on a bucket boundary);
    /// this reservoir keeps them distinct. Gated on the same propagated features
    /// as the engine type (testing/heap-audit), so the default/release build is
    /// byte-identical. Not gated on `cfg(test)`: a dependency is never built with
    /// the host crate's test cfg, so `test` here would reference a type the
    /// engine configured out under `--no-default-features`.
    #[cfg(any(feature = "testing", feature = "heap-audit"))]
    pub e2e_exact: ExactLatencyReservoir,

    /// Incremented by the playback callback each time the bridge produced no
    /// new DSP block (capture paused, resampler rebuild pending, clock drift or
    /// quantum miss) and the deterministic silence policy delivered a recycled
    /// output buffer filled with `0.0f32`. Telemetry only —
    /// the hardware never repeats stale audio.
    pub playback_bridge_starvation: AtomicU32,

    /// Incremented by the playback callback when it asks the bridge for a new
    /// block *before* the next capture quantum could have started (the previous
    /// delivered generation's capture timestamp plus one quantum period is
    /// still in the future). Kept separate from
    /// [`Self::playback_bridge_starvation`] so an early callback is not
    /// misreported as a lost capture.
    pub playback_early_callbacks: AtomicU32,

    /// Capture-start timestamp (nanoseconds, TSC domain) of the last generation
    /// actually delivered to playback. Used to classify a missing block as an
    /// early callback versus a real starvation gap. `0` = nothing delivered yet.
    pub playback_last_capture_tsc: AtomicU64,

    /// Incremented by the playback callback when it delivers deterministic
    /// silence because the format contract is broken (fail-closed mute), which
    /// is neither a starvation gap nor an early callback.
    pub playback_muted_callbacks: AtomicU32,

    /// Cumulative count of frames dropped by the bridge due to clock drift (capture > playback).
    pub bridge_dropped_frames: AtomicU32,

    /// Incremented by the playback callback when the thread running it is not
    /// the PipeWire RT data thread marked by the capture callback. With
    /// multiple data loops (PipeWire ≥ 1.2) the playback callback may run on a
    /// distinct, unmarked thread: it then lacks SCHED_FIFO/affinity and its
    /// PipeWire logs follow the synchronous path. Diagnostic only — the
    /// playback thread is deliberately not promoted here, preserving the
    /// single-producer invariant of `RtProducer`.
    pub playback_thread_divergence: AtomicU64,

    /// Incremented by the capture callback when `pw_stream_trigger_process`
    /// fails while the playback stream is active.
    pub playback_trigger_errors: AtomicU32,

    /// `true` when at least one cab-sim slot (IR pair or NAM cabinet) is
    /// installed at a rate that differs from the host quantum rate, so the
    /// callback is currently bypassing it. The Pipe-local signal for the
    /// otherwise silent "cabinet ignored on rate mismatch" path.
    pub cab_rate_stale: AtomicBool,

    /// Playback quanta delivered since the playback stream last entered
    /// `Streaming` (reset to `0` by the state handler on that transition).
    ///
    /// Bounds the bring-up window: bridge clock-drift drops
    /// observed while this counter is below
    /// [`PLAYBACK_BRINGUP_QUANTUMS`](crate::standalone::pw_host::PLAYBACK_BRINGUP_QUANTUMS)
    /// are the expected startup ramp (the pre-rolled silence block plus the
    /// capture producer's first block), not real drift, so the telemetry loop
    /// suppresses the `Drifting detected` warning and does not account them.
    pub playback_quantums: AtomicU32,

    /// Last sample rate negotiated by the capture stream's host renegotiation
    /// listener (`0` = never negotiated). Written on the host stream-negotiation
    /// thread (cold path, outside the RT audio data thread); read by the playback
    /// listener for the cross-stream rate comparison and by the main loop for
    /// diagnostics.
    pub capture_negotiated_rate: AtomicU32,

    /// Last sample rate negotiated by the playback stream's host renegotiation
    /// listener (`0` = never negotiated). Written on the host stream-negotiation
    /// thread (cold path, outside the RT audio data thread); read by the capture
    /// listener for the cross-stream rate comparison and by the main loop for
    /// diagnostics.
    pub playback_negotiated_rate: AtomicU32,

    /// Last host sample rate observed on a valid capture format negotiation.
    ///
    /// Diagnostic-only companion to the RT rate inbox: the callback consumes
    /// that inbox with `swap(0)`, so after the first quantum it no longer
    /// reports the running rate. This cell is only ever stored (never swapped
    /// or cleared) and therefore keeps the last known rate available to
    /// control-loop diagnostics and the terminal backend-failure report.
    pub last_known_rate: AtomicU32,

    /// Sticky latch guarding the capture stream format contract negotiated with the host.
    pub capture_format_ok: AtomicU32,

    /// Sticky latch guarding the playback stream format contract negotiated with the host.
    pub playback_format_ok: AtomicU32,

    /// Active state of the capture stream (1 = Streaming, 0 = Paused/Unconnected/Error).
    pub capture_active: AtomicU32,

    /// Active state of the playback stream (1 = Streaming, 0 = Paused/Unconnected/Error).
    pub playback_active: AtomicU32,

    /// Aggregate sticky latch guarding the strict format contract negotiated
    /// with the host.
    ///
    /// `1` = both stream formats are valid (`F32P` planar stereo); `0` = a
    /// divergent format was negotiated on either stream. This derived value is
    /// diagnostic: each RT path gates on its own per-stream latch
    /// (`capture_format_ok` in the capture callback, `is_audio_unmuted` for
    /// playback), so a briefly stale aggregate cannot fail open.
    pub format_contract_ok: AtomicU32,

    /// Monotonic epoch of mute/unmute and stream-active transitions. Capture
    /// stamps each published bridge block with the epoch read at callback start
    /// and playback accepts only blocks matching the current epoch.
    pub bridge_epoch: AtomicU64,

    /// Serializes off-RT epoch transitions so the odd/even seqlock window has a
    /// single writer. The RT paths never take this lock.
    transition_writer: Mutex<()>,

    /// Count of stale-epoch bridge blocks rejected and acknowledged at playback.
    pub playback_stale_epoch_blocks: AtomicU32,

    /// Algorithmic latency in samples of the resampler stage currently applied on the RT audio thread.
    /// Updated with `Ordering::Release` in `install_resampler` upon committing a swap.
    pub applied_resampler_latency: AtomicU32,

    /// Algorithmic latency in samples of the cab-sim stage currently applied on the RT audio thread
    /// (`0` when bypassed / no pair active). Updated with `Ordering::Release` in `install_cabsim`.
    pub applied_cabsim_latency: AtomicU32,

    /// Algorithmic latency in native model samples of the oversampling stage currently applied on the RT audio thread
    /// (`0` when bypassed / Off, `12` for X2, `18` for X4). Updated with `Ordering::Release` in `install_os_pair`.
    pub applied_oversample_latency: AtomicU32,

    /// Sample rate and latency of the playback output limiter installed on the
    /// RT thread, packed as `(rate << 32) | latency` (`0` = none published).
    /// Written with `Ordering::Release` only after the swap; never a prepared
    /// limiter still waiting in the install ring.
    pub applied_limiter: AtomicU64,

    /// Sample rate of the model actually installed behind the applied resampler
    /// (`0` = not published yet). Updated off-/RT with `Ordering::Release` when
    /// the resampler is installed, so latency conversion never assumes 48 kHz.
    pub applied_nam_rate: AtomicU32,

    /// Sequence lock counter for the coherent multi-component latency snapshot (resampler, cabsim, oversample).
    /// Odd = write in progress; Even = clean snapshot.
    pub latency_sequence: AtomicU64,

    /// Peak absolute output sample observed on the playback stream (`f32::to_bits`).
    #[cfg(any(feature = "testing", feature = "heap-audit"))]
    pub playback_peak_bits: AtomicU32,

    /// Coherent 64-bit atomic latency snapshot.
    /// High 32 bits: resampler latency in samples.
    /// Low 32 bits: cabsim latency in samples.
    /// Eliminates transient latency tearing when reading aggregate DSP latency off-RT.
    pub applied_latency_pair: AtomicU64,

    /// Host clock `time.now` from the last capture stream time() call (nanoseconds).
    pub capture_host_now: AtomicI64,
    /// Host clock `time.ticks` from the last capture stream time() call.
    pub capture_host_ticks: AtomicU64,
    /// Host clock `time.delay` from the last capture stream time() call (ticks).
    pub capture_host_delay: AtomicI64,
    /// Host clock `time.now` from the last playback stream time() call (nanoseconds).
    pub playback_host_now: AtomicI64,
    /// Host clock `time.ticks` from the last playback stream time() call.
    pub playback_host_ticks: AtomicU64,
    /// Host clock `time.delay` from the last playback stream time() call (ticks).
    pub playback_host_delay: AtomicI64,

    /// Lock-free capture-cycle class stamps, packed as
    /// `(class_index << 60) | (capture_tsc & CAPTURE_CYCLE_STAMP_MASK)`.
    /// Single writer: capture RT callback; single reader: playback RT callback.
    capture_cycle_stamps: [AtomicU64; CAPTURE_CYCLE_STAMP_SLOTS],
    /// Capture geometry of each stamp slot, packed as `(rate << 32) | n_samples`.
    /// Written before its stamp and validated against it on lookup.
    capture_cycle_geometry: [AtomicU64; CAPTURE_CYCLE_STAMP_SLOTS],
    /// Monotonic capture-cycle sequence selecting the next stamp slot.
    capture_cycle_seq: AtomicU32,
    /// Bridge epoch observed on the previous processed capture cycle.
    capture_last_epoch: AtomicU64,
    /// Host sample rate observed on the previous processed capture cycle.
    capture_last_rate: AtomicU32,
}

impl Default for StreamStatusFlags {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamStatusFlags {
    /// Creates a new instance with standard initial values.
    #[cold]
    pub fn new() -> Self {
        Self {
            capture_hist: LatencyHistogram::new(),
            record_hist: LatencyHistogram::new(),
            playback_hist: LatencyHistogram::new(),
            dsp_hist: LatencyHistogram::new(),
            e2e_hist: LatencyHistogram::new(),
            e2e_class_metrics: core::array::from_fn(|_| E2eCycleMetrics::new()),
            e2e_deadline_ns: AtomicU64::new(0),
            #[cfg(any(feature = "testing", feature = "heap-audit"))]
            e2e_exact: ExactLatencyReservoir::new(),
            playback_bridge_starvation: AtomicU32::new(0),
            playback_early_callbacks: AtomicU32::new(0),
            playback_last_capture_tsc: AtomicU64::new(0),
            playback_muted_callbacks: AtomicU32::new(0),
            bridge_dropped_frames: AtomicU32::new(0),
            playback_thread_divergence: AtomicU64::new(0),
            playback_trigger_errors: AtomicU32::new(0),
            cab_rate_stale: AtomicBool::new(false),
            playback_quantums: AtomicU32::new(0),
            capture_negotiated_rate: AtomicU32::new(0),
            playback_negotiated_rate: AtomicU32::new(0),
            last_known_rate: AtomicU32::new(0),
            capture_format_ok: AtomicU32::new(1),
            playback_format_ok: AtomicU32::new(1),
            capture_active: AtomicU32::new(1),
            playback_active: AtomicU32::new(1),
            format_contract_ok: AtomicU32::new(1),
            bridge_epoch: AtomicU64::new(0),
            transition_writer: Mutex::new(()),
            playback_stale_epoch_blocks: AtomicU32::new(0),
            applied_resampler_latency: AtomicU32::new(0),
            applied_cabsim_latency: AtomicU32::new(0),
            applied_oversample_latency: AtomicU32::new(0),
            applied_limiter: AtomicU64::new(0),
            applied_nam_rate: AtomicU32::new(0),
            latency_sequence: AtomicU64::new(0),
            #[cfg(any(feature = "testing", feature = "heap-audit"))]
            playback_peak_bits: AtomicU32::new(0),
            applied_latency_pair: AtomicU64::new(0),
            capture_host_now: AtomicI64::new(0),
            capture_host_ticks: AtomicU64::new(0),
            capture_host_delay: AtomicI64::new(0),
            playback_host_now: AtomicI64::new(0),
            playback_host_ticks: AtomicU64::new(0),
            playback_host_delay: AtomicI64::new(0),
            capture_cycle_stamps: [const { AtomicU64::new(0) }; CAPTURE_CYCLE_STAMP_SLOTS],
            capture_cycle_geometry: [const { AtomicU64::new(0) }; CAPTURE_CYCLE_STAMP_SLOTS],
            capture_cycle_seq: AtomicU32::new(0),
            capture_last_epoch: AtomicU64::new(0),
            capture_last_rate: AtomicU32::new(0),
        }
    }

    /// Derives the end-to-end deadline in nanoseconds from the stream's own
    /// nominal quantum period: `floor(n_samples * 1_000_000_000 / rate)`.
    ///
    /// Returns `None` while either geometry value is still unpublished (`0`),
    /// so no constant threshold is ever substituted for missing stream state.
    #[must_use]
    #[inline]
    pub fn e2e_deadline_nanos(rate: u32, n_samples: u32) -> Option<u64> {
        if rate == 0 || n_samples == 0 {
            return None;
        }
        Some((n_samples as u64).saturating_mul(1_000_000_000) / rate as u64)
    }

    /// Applies the fixed class precedence for a captured cycle.
    ///
    /// `Renegotiation > Swap > Recording > Normal`; `QueueFull` is not emitted
    /// here because queue-full drops are not delivered cycles (documented GAP).
    #[must_use]
    #[inline]
    pub(crate) const fn classify_capture_cycle(
        renegotiation: bool,
        swap: bool,
        recording: bool,
    ) -> E2eCycleClass {
        if renegotiation {
            E2eCycleClass::Renegotiation
        } else if swap {
            E2eCycleClass::Swap
        } else if recording {
            E2eCycleClass::Recording
        } else {
            E2eCycleClass::Normal
        }
    }

    /// Publishes the classification metadata of one processed capture cycle so
    /// the playback callback can attribute the delivered generation by its
    /// capture timestamp.
    ///
    /// Called once per processed capture quantum. Lock-free and allocation-free:
    /// one packed atomic store into a 16-slot ring plus three `Relaxed` scalar
    /// updates. A slot overwritten after 16 newer cycles simply misses the
    /// lookup, which falls back to [`E2eCycleClass::Normal`] on playback.
    #[inline]
    pub(crate) fn publish_capture_cycle(
        &self,
        capture_tsc: u64,
        current_host_rate: u32,
        n_samples: u32,
        bridge_epoch: u64,
        structural_applied: usize,
        recording_active: bool,
    ) {
        if capture_tsc == 0 {
            return;
        }
        let previous_epoch = self.capture_last_epoch.load(Ordering::Relaxed);
        let previous_rate = self.capture_last_rate.load(Ordering::Relaxed);
        self.capture_last_epoch
            .store(bridge_epoch, Ordering::Relaxed);
        self.capture_last_rate
            .store(current_host_rate, Ordering::Relaxed);

        let renegotiation = previous_rate != 0 && previous_rate != current_host_rate;
        let swap = structural_applied > 0 || previous_epoch != bridge_epoch;
        let class = Self::classify_capture_cycle(renegotiation, swap, recording_active);

        let seq = self
            .capture_cycle_seq
            .load(Ordering::Relaxed)
            .wrapping_add(1);
        self.capture_cycle_seq.store(seq, Ordering::Relaxed);
        let slot = (seq as usize) & (CAPTURE_CYCLE_STAMP_SLOTS - 1);
        let packed = ((class.index() as u64) << 60) | (capture_tsc & CAPTURE_CYCLE_STAMP_MASK);
        let geometry = (u64::from(current_host_rate) << 32) | u64::from(n_samples);
        if let (Some(stamp), Some(geo)) = (
            self.capture_cycle_stamps.get(slot),
            self.capture_cycle_geometry.get(slot),
        ) {
            // Invalidate the slot first, so a reader that overlaps this write
            // can never pair the old stamp with the new geometry.
            stamp.store(0, Ordering::Relaxed);
            core::sync::atomic::fence(Ordering::Release);
            geo.store(geometry, Ordering::Relaxed);
            stamp.store(packed, Ordering::Release);
        }
    }

    /// Looks up the class and capture geometry published for the generation whose
    /// capture timestamp is `capture_tsc`. Returns `None` when the stamp was not
    /// published, was overwritten, or was overwritten while being read; the caller
    /// then treats the cycle as unattributed (no deadline is borrowed from another).
    #[must_use]
    #[inline]
    pub(crate) fn lookup_capture_cycle(&self, capture_tsc: u64) -> Option<CaptureCycleStamp> {
        let key = capture_tsc & CAPTURE_CYCLE_STAMP_MASK;
        for (stamp, geo) in self
            .capture_cycle_stamps
            .iter()
            .zip(self.capture_cycle_geometry.iter())
        {
            let packed = stamp.load(Ordering::Acquire);
            if packed == 0 || (packed & CAPTURE_CYCLE_STAMP_MASK) != key {
                continue;
            }
            let geometry = geo.load(Ordering::Relaxed);
            core::sync::atomic::fence(Ordering::Acquire);
            if stamp.load(Ordering::Relaxed) != packed {
                return None;
            }
            return Some(CaptureCycleStamp {
                class: E2eCycleClass::from_index((packed >> 60) as usize)?,
                rate: (geometry >> 32) as u32,
                n_samples: geometry as u32,
            });
        }
        None
    }

    /// Records one sampled end-to-end cycle in the global histogram and in the
    /// selected class bucket, counting a deadline violation when
    /// `e2e_nanos > deadline` (equality is not a violation).
    ///
    /// The deadline is derived from `rate` and `n_samples`; when either is
    /// unknown the sample is still recorded but no violation is counted.
    #[inline]
    pub fn record_e2e_cycle(
        &self,
        class: E2eCycleClass,
        e2e_nanos: u64,
        rate: u32,
        n_samples: u32,
    ) {
        self.e2e_hist.record(e2e_nanos);
        let deadline = Self::e2e_deadline_nanos(rate, n_samples);
        self.e2e_deadline_ns
            .store(deadline.unwrap_or(0), Ordering::Relaxed);
        let Some(metrics) = self.e2e_class_metrics.get(class.index()) else {
            return;
        };
        metrics.hist.record(e2e_nanos);
        if deadline.is_some_and(|deadline| e2e_nanos > deadline) {
            metrics.note_violation();
        }
    }

    /// Packs resampler and cabsim latencies into a single 64-bit snapshot.
    #[inline(always)]
    pub fn pack_latency_pair(resampler: u32, cabsim: u32) -> u64 {
        ((resampler as u64) << 32) | (cabsim as u64)
    }

    /// Unpacks a 64-bit snapshot into (resampler_latency, cabsim_latency).
    #[inline(always)]
    pub fn unpack_latency_pair(packed: u64) -> (u32, u32) {
        ((packed >> 32) as u32, packed as u32)
    }

    /// Atomically reads the coherent (resampler, cabsim) latency snapshot.
    #[inline(always)]
    pub fn read_applied_latency_pair(&self) -> (u32, u32) {
        Self::unpack_latency_pair(self.applied_latency_pair.load(Ordering::Acquire))
    }

    /// Atomically reads the coherent (resampler, cabsim, oversample_native) latency snapshot via seqlock.
    ///
    /// Single writer (the RT audio thread); writers bump the sequence before and
    /// after the stores. The `Acquire` fence before the closing sequence load
    /// orders the field loads before the validation, so a concurrent writer can
    /// never expose a torn snapshot.
    #[inline]
    pub fn read_applied_latencies(&self) -> (u32, u32, u32) {
        loop {
            let s0 = self.latency_sequence.load(Ordering::Acquire);
            if s0 & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            let res = self.applied_resampler_latency.load(Ordering::Relaxed);
            let cab = self.applied_cabsim_latency.load(Ordering::Relaxed);
            let os = self.applied_oversample_latency.load(Ordering::Relaxed);
            core::sync::atomic::fence(Ordering::Acquire);
            let s1 = self.latency_sequence.load(Ordering::Relaxed);
            if s0 == s1 {
                return (res, cab, os);
            }
        }
    }

    /// Publishes the limiter actually installed on the playback RT thread.
    #[inline(always)]
    pub fn publish_applied_limiter(&self, rate: u32, latency: u32) {
        self.applied_limiter.store(
            (u64::from(rate) << 32) | u64::from(latency),
            Ordering::Release,
        );
    }

    /// Returns `(sample_rate, latency_samples)` of the applied playback limiter.
    #[inline]
    pub fn read_applied_limiter(&self) -> (u32, u32) {
        let packed = self.applied_limiter.load(Ordering::Acquire);
        ((packed >> 32) as u32, packed as u32)
    }

    /// Atomically updates resampler latency and the coherent latency snapshots.
    #[inline]
    pub fn update_resampler_latency(&self, resampler: u32) {
        self.latency_sequence.fetch_add(1, Ordering::Release);
        self.applied_resampler_latency
            .store(resampler, Ordering::Release);
        self.update_latency_pair_compat(
            resampler,
            self.applied_cabsim_latency.load(Ordering::Relaxed),
        );
        self.latency_sequence.fetch_add(1, Ordering::Release);
    }

    /// Atomically updates cabsim latency and the coherent latency snapshots.
    #[inline]
    pub fn update_cabsim_latency(&self, cabsim: u32) {
        self.latency_sequence.fetch_add(1, Ordering::Release);
        self.applied_cabsim_latency.store(cabsim, Ordering::Release);
        self.update_latency_pair_compat(
            self.applied_resampler_latency.load(Ordering::Relaxed),
            cabsim,
        );
        self.latency_sequence.fetch_add(1, Ordering::Release);
    }

    /// Atomically updates oversample latency (native model samples) and the coherent latency snapshot.
    #[inline]
    pub fn update_oversample_latency(&self, oversample: u32) {
        self.latency_sequence.fetch_add(1, Ordering::Release);
        self.applied_oversample_latency
            .store(oversample, Ordering::Release);
        self.latency_sequence.fetch_add(1, Ordering::Release);
    }

    #[inline]
    fn update_latency_pair_compat(&self, resampler: u32, cabsim: u32) {
        let mut cur = self.applied_latency_pair.load(Ordering::Relaxed);
        loop {
            let next = Self::pack_latency_pair(resampler, cabsim);
            match self.applied_latency_pair.compare_exchange_weak(
                cur,
                next,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Advances the playback bring-up quantum counter without a
    /// load-then-store (which would lose updates against concurrent bumps).
    ///
    /// Saturates at `limit` so a long-running stream can never re-open the
    /// suppression window.
    #[inline]
    pub fn bump_playback_quantums(&self, limit: u32) {
        let _ = self
            .playback_quantums
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |quanta| {
                (quanta < limit).then_some(quanta + 1)
            });
    }

    /// Publishes whether the installed cabinet slots are at a stale rate.
    ///
    /// Written once per capture quantum with `Relaxed` (diagnostic only); the
    /// telemetry loop reports the episode off-RT.
    #[inline]
    pub fn note_cab_rate_stale(&self, stale: bool) {
        self.cab_rate_stale.store(stale, Ordering::Relaxed);
    }

    /// Whether the installed cabinet slots are currently rate-stale.
    #[must_use]
    #[inline]
    pub fn is_cab_rate_stale(&self) -> bool {
        self.cab_rate_stale.load(Ordering::Relaxed)
    }

    /// Records whether the playback callback ran on the marked RT data thread.
    ///
    /// The check itself is a TLS read performed by the caller (no syscall, no
    /// lock); this method only advances a `Relaxed` telemetry counter when the
    /// playback thread differs from the capture-marked data thread.
    #[inline]
    pub fn note_playback_thread_divergence(&self, on_rt_thread: bool) {
        if !on_rt_thread {
            self.playback_thread_divergence
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Atomically restarts the playback bring-up window.
    #[inline]
    pub fn reset_playback_quantums(&self) {
        self.playback_quantums.swap(0, Ordering::Relaxed);
    }

    /// Restarts the playback-thread divergence window for a fresh stream
    /// instance.
    #[inline]
    pub fn reset_playback_thread_divergence(&self) {
        self.playback_thread_divergence.store(0, Ordering::Relaxed);
    }

    /// Restarts the playback-trigger error window for a fresh stream instance.
    #[inline]
    pub fn reset_playback_trigger_errors(&self) {
        self.playback_trigger_errors.store(0, Ordering::Relaxed);
    }

    /// Applies one latch transition as a seqlock write section of the bridge epoch.
    ///
    /// Off-RT only; writers are serialized by `transition_writer`. The epoch is
    /// odd while `apply` runs, and playback accepts nothing read in that window.
    /// When `apply` reports a change the epoch ends at the next even value (net
    /// +2), making every block captured before the transition stale. When nothing
    /// changed, the epoch returns to its previous value so repeated identical
    /// events never discard audio.
    pub(crate) fn publish_transition(&self, apply: impl FnOnce(&Self) -> bool) -> bool {
        let _writer = self
            .transition_writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.bridge_epoch.fetch_add(1, Ordering::AcqRel);
        let changed = apply(self);
        if changed {
            self.bridge_epoch.fetch_add(1, Ordering::AcqRel);
        } else {
            self.bridge_epoch.fetch_sub(1, Ordering::AcqRel);
        }
        changed
    }

    /// Makes every block captured before this call stale without touching any
    /// latch. RT-safe: a single atomic add that preserves the parity of an
    /// in-flight transition.
    #[inline(always)]
    pub fn invalidate_bridge_epoch(&self) {
        self.bridge_epoch.fetch_add(2, Ordering::AcqRel);
    }

    /// Current stream epoch read by the capture producer at callback start and
    /// by the playback consumer to select eligible bridge blocks.
    #[inline(always)]
    pub fn bridge_epoch(&self) -> u64 {
        self.bridge_epoch.load(Ordering::Acquire)
    }

    /// Re-arms the format-contract latches for a fresh stream instance.
    ///
    /// The latches live on the process-wide backend status, so a violation
    /// observed on a previous instance would otherwise keep the RT mute guard
    /// closed forever when the new graph never re-emits a `Format` event.
    /// A fresh graph starts fail-open: the streams re-latch their own contract
    /// when (and if) they negotiate a format.
    #[inline]
    pub fn reset_format_contract(&self) {
        self.publish_transition(|status| {
            let capture_previous = status.capture_format_ok.swap(1, Ordering::AcqRel);
            let playback_previous = status.playback_format_ok.swap(1, Ordering::AcqRel);
            let aggregate_previous = status.format_contract_ok.swap(1, Ordering::AcqRel);
            capture_previous != 1 || playback_previous != 1 || aggregate_previous != 1
        });
    }

    /// Returns the bridge epoch when audio is unmuted and no transition overlaps
    /// the read; `None` otherwise.
    ///
    /// Seqlock reader: the epoch must be even before and after the latch loads,
    /// so playback accepts blocks stamped with the returned value only while that
    /// epoch's latch state is final.
    #[inline(always)]
    pub fn stable_unmuted_epoch(&self) -> Option<u64> {
        let before = self.bridge_epoch.load(Ordering::Acquire);
        if before & 1 != 0 {
            return None;
        }
        let unmuted = self.is_audio_unmuted();
        fence(Ordering::Acquire);
        let after = self.bridge_epoch.load(Ordering::Relaxed);
        (unmuted && before == after).then_some(before)
    }

    /// Whether audio is unmuted across both streams (capture and playback format contracts
    /// valid AND both streams active).
    #[inline(always)]
    pub fn is_audio_unmuted(&self) -> bool {
        self.capture_format_ok.load(Ordering::Relaxed) != 0
            && self.playback_format_ok.load(Ordering::Relaxed) != 0
            && self.capture_active.load(Ordering::Relaxed) != 0
            && self.playback_active.load(Ordering::Relaxed) != 0
    }
}

#[cfg(test)]
#[path = "stream_status_test.rs"]
mod tests;
