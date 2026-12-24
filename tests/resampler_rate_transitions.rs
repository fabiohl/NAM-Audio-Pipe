// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
#![cfg(feature = "testing")]

//! Host-rate transitions across 44.1, 48 and 96 kHz with an active model.
//!
//! The NAM model runs at 48 kHz; the host (PipeWire) rate changes around it. Each
//! quantum delivers either a full block of host frames (`BLOCK`) or nothing while
//! the output is muted. The fail-closed policy requires that:
//! 1. a rate change mutes until the matching resampler is installed,
//! 2. a failed rebuild keeps the output muted instead of running the previous
//!    resampler at the wrong rate,
//! 3. returning to the active tuple or negotiating a valid new tuple recovers
//!    the stream with the full frame count,
//! 4. the settled output of a known DC input matches the Linear A oracle
//!    (`1.875·dc + 0.1`, unity resampler DC gain) at every installed rate.

mod common;

use common::swap::{BLOCK, SAMPLE_RATE, VALIDATION_DC_L, linear_a, linear_b};
use nam_audio_pipe::standalone::pw_host::RtSwapHarness;
use neural_amp_modeler_rs::common::spsc::{
    RT_STATUS_NEEDS_RESAMPLER_REBUILD, RT_STATUS_RESAMP_SWAP_PENDING,
};
use std::sync::atomic::Ordering;

const SETTLE_BLOCKS: usize = 96;
const RIGHT_DC: f32 = 0.21;
const LINEAR_A_DC_GAIN: f32 = 1.875;
const LINEAR_A_BIAS: f32 = 0.1;
const ORACLE_TOL: f32 = 1e-3;

fn quantum(h: &mut RtSwapHarness) -> usize {
    let mut l = [VALIDATION_DC_L; BLOCK];
    let mut r = [RIGHT_DC; BLOCK];
    h.run_callback(&mut l, &mut r, BLOCK)
}

fn requested_generation(h: &RtSwapHarness) -> u64 {
    h.rt_status()
        .requested_rate_generation
        .load(Ordering::Acquire)
}

fn assert_muted_for(h: &mut RtSwapHarness, quanta: usize, context: &str) {
    for i in 0..quanta {
        assert_eq!(
            quantum(h),
            0,
            "{context}: quantum {i} must deliver no frames while muted"
        );
    }
}

fn settle_and_check_oracle(h: &mut RtSwapHarness, context: &str) {
    for _ in 0..SETTLE_BLOCKS {
        assert_eq!(
            quantum(h),
            BLOCK,
            "{context}: settling must run at full rate"
        );
    }
    let expected = VALIDATION_DC_L * LINEAR_A_DC_GAIN + LINEAR_A_BIAS;
    let tail = &h.out_l()[BLOCK - 4..BLOCK];
    for (i, &sample) in tail.iter().enumerate() {
        assert!(sample.is_finite(), "{context}: tail sample {i} not finite");
        assert!(
            (sample - expected).abs() <= ORACLE_TOL,
            "{context}: tail sample {i} = {sample}, oracle {expected} (tol {ORACLE_TOL})"
        );
    }
}

fn install_rate(h: &mut RtSwapHarness, host_rate: u32, context: &str) {
    h.publish_host_rate(host_rate);
    assert_muted_for(h, 1, context);
    h.request_resampler_swap(host_rate, SAMPLE_RATE)
        .expect("resampler build");
    assert_eq!(
        quantum(h),
        BLOCK,
        "{context}: installed resampler resumes with a full quantum"
    );
    assert_eq!(h.current_host_rate(), host_rate, "{context}: active rate");
    assert!(
        !h.rt_status().check_flag(RT_STATUS_RESAMP_SWAP_PENDING),
        "{context}: installed generation must unmute"
    );
}

#[test]
fn transitions_44_48_96_with_active_model_keep_frame_accounting() {
    let mut h = RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("harness");
    h.push_load_model(Some(linear_a()), Some(linear_b()), 1.0, 1.0, SAMPLE_RATE);
    for _ in 0..8 {
        quantum(&mut h);
    }
    assert_eq!(quantum(&mut h), BLOCK, "steady 48 kHz quantum");
    settle_and_check_oracle(&mut h, "48 kHz steady");

    install_rate(&mut h, 44_100, "48 -> 44.1 kHz");
    settle_and_check_oracle(&mut h, "44.1 kHz installed");

    install_rate(&mut h, 96_000, "44.1 -> 96 kHz");
    settle_and_check_oracle(&mut h, "96 kHz installed");

    install_rate(&mut h, SAMPLE_RATE, "96 -> 48 kHz");
    settle_and_check_oracle(&mut h, "48 kHz restored");
}

#[test]
fn failed_rebuild_stays_muted_then_recovers_on_active_and_new_rates() {
    let mut h = RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("harness");
    h.push_load_model(Some(linear_a()), Some(linear_b()), 1.0, 1.0, SAMPLE_RATE);
    for _ in 0..8 {
        quantum(&mut h);
    }
    install_rate(&mut h, 44_100, "active 44.1 kHz");
    settle_and_check_oracle(&mut h, "active 44.1 kHz");

    // 44.1 -> 96 kHz: the build fails and the failure latch is raised
    h.publish_host_rate(96_000);
    assert_muted_for(&mut h, 1, "request 96 kHz");
    let failed = requested_generation(&h);
    h.rt_status().clear_flag(RT_STATUS_NEEDS_RESAMPLER_REBUILD);
    h.rt_status()
        .resampler_failed_generation
        .store(failed, Ordering::Release);
    assert_muted_for(&mut h, 32, "failed 96 kHz build");
    assert!(
        h.rt_status().check_flag(RT_STATUS_RESAMP_SWAP_PENDING),
        "failed build must keep the mute armed"
    );
    assert!(
        !h.rt_status().check_flag(RT_STATUS_NEEDS_RESAMPLER_REBUILD),
        "failed build must not re-arm an automatic retry"
    );
    assert_eq!(
        h.rt_status()
            .applied_rate_generation
            .load(Ordering::Relaxed),
        failed - 1,
        "failed generation must never be marked applied"
    );

    // Host returns to the active 44.1 kHz tuple: unmute on the installed resampler
    h.publish_host_rate(44_100);
    assert_eq!(quantum(&mut h), BLOCK, "return to active 44.1 kHz unmutes");
    assert!(!h.rt_status().check_flag(RT_STATUS_RESAMP_SWAP_PENDING));
    settle_and_check_oracle(&mut h, "recovered on active 44.1 kHz");

    // The failed tuple is not rebuilt again: it stays muted (bounded retry)
    let settled = requested_generation(&h);
    h.publish_host_rate(96_000);
    assert_muted_for(&mut h, 8, "failed 96 kHz tuple republished");
    assert_eq!(
        requested_generation(&h),
        settled,
        "failed tuple must not trigger a new rebuild"
    );
    assert!(!h.rt_status().check_flag(RT_STATUS_NEEDS_RESAMPLER_REBUILD));
    h.publish_host_rate(44_100);
    assert_eq!(
        quantum(&mut h),
        BLOCK,
        "return to active 44.1 kHz unmutes again"
    );
    settle_and_check_oracle(&mut h, "active 44.1 kHz after failed tuple");

    // A different valid tuple recovers the stream with a fresh rebuild
    install_rate(&mut h, SAMPLE_RATE, "recovery 44.1 -> 48 kHz");
    settle_and_check_oracle(&mut h, "recovered 48 kHz");
}

#[test]
fn superseded_failed_build_does_not_mute_newer_request() {
    let mut h = RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("harness");
    h.push_load_model(Some(linear_a()), Some(linear_b()), 1.0, 1.0, SAMPLE_RATE);
    for _ in 0..8 {
        quantum(&mut h);
    }

    h.publish_host_rate(96_000);
    assert_muted_for(&mut h, 1, "request 96 kHz");
    let stale = requested_generation(&h);

    // Renegotiation to 44.1 kHz supersedes the 96 kHz request before its build fails
    h.publish_host_rate(44_100);
    assert_muted_for(&mut h, 1, "supersede with 44.1 kHz");
    assert!(requested_generation(&h) > stale);
    h.rt_status()
        .resampler_failed_generation
        .store(stale, Ordering::Release);
    assert_muted_for(&mut h, 1, "stale failure observed");
    assert_eq!(
        h.rt_status()
            .resampler_failed_generation
            .load(Ordering::Relaxed),
        0,
        "stale failure marker must be discarded"
    );

    install_rate(&mut h, 44_100, "newer 44.1 kHz request");
    settle_and_check_oracle(&mut h, "newer 44.1 kHz installed");
}
