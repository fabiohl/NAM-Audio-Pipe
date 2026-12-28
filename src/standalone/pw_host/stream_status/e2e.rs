// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Per-cycle end-to-end timing classes, histograms, and capture stamps.

use neural_amp_modeler_rs::dsp::telemetry::LatencyHistogram;
use std::sync::atomic::{AtomicU64, Ordering};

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
    /// Number of classes (array length of [`super::StreamStatusFlags::e2e_class_metrics`]).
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
    pub(super) fn note_violation(&self) {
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
