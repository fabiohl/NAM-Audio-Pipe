// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;
use crate::standalone::pw_host::StreamStatusFlags;
use neural_amp_modeler_rs::dsp::pipeline::MAX_BRIDGE_BUF;

#[test]
fn spa_pod_storage_is_8_byte_aligned() {
    assert!(std::mem::align_of::<SpaPodStorage<1024>>().is_multiple_of(8));
    assert!(std::mem::align_of::<SpaPodStorage<8>>().is_multiple_of(8));
    assert_eq!(SpaPodStorage::<8>::new().as_slice().len(), 8);
    let storage = SpaPodStorage::<8>::default();
    assert!(storage.as_slice().iter().all(|&b| b == 0));
}

#[test]
fn build_spa_format_pod_returns_aligned_pod_within_storage() {
    pw::init();
    let mut audio_info = pw::spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(pw::spa::param::audio::AudioFormat::F32P);
    audio_info.set_channels(2);
    let mut storage = SpaPodStorage::new();
    let base = storage.as_slice().as_ptr() as usize;
    let len = storage.as_slice().len();
    // SAFETY: storage outlives the returned pod for the duration of the test.
    let pod = unsafe { build_spa_format_pod(&audio_info, &mut storage) }.expect("pod build");
    let pod_addr = pod.as_raw_ptr() as usize;
    assert!(pod_addr.is_multiple_of(8));
    assert!(pod_addr >= base);
    assert!(pod_addr + std::mem::size_of::<pw::spa::sys::spa_pod>() <= base + len);
    assert_eq!(pod.type_(), pw::spa::utils::SpaTypes::Object);
}

#[test]
fn build_stereo_f32p_format_pod_announces_fl_fr_positions() {
    pw::init();
    let mut storage = SpaPodStorage::new();
    let pod = build_stereo_f32p_format_pod(&mut storage).expect("stereo pod build");

    let mut info = pw::spa::param::audio::AudioInfoRaw::default();
    info.parse(pod).expect("canonical pod must parse");
    assert_eq!(info.format(), pw::spa::param::audio::AudioFormat::F32P);
    assert_eq!(info.channels(), 2);
    let pos = info.position();
    assert_eq!(pos[0], pw::spa::sys::SPA_AUDIO_CHANNEL_FL);
    assert_eq!(pos[1], pw::spa::sys::SPA_AUDIO_CHANNEL_FR);

    // The same pod must satisfy the fail-closed negotiated-format validator.
    assert_eq!(validate_audio_raw_format(pod), Ok(0));
}

#[test]
fn validate_built_pod_rejects_null_and_out_of_bounds_pointers() {
    let storage = SpaPodStorage::new();
    assert!(validate_built_pod(&storage, std::ptr::null()).is_none());

    // One-past-the-end is outside the storage -> rejected.
    let base = storage.as_slice().as_ptr();
    // SAFETY: pointer offset is exactly one past the end of the allocated slice, which is valid to construct.
    let one_past_end = unsafe { base.add(storage.as_slice().len()) }.cast();
    assert!(validate_built_pod(&storage, one_past_end).is_none());
}

#[test]
fn validate_built_pod_rejects_misaligned_pointer() {
    let storage = SpaPodStorage::new();
    let base = storage.as_slice().as_ptr() as usize;
    let misaligned = (base + 4) as *const pw::spa::sys::spa_pod;
    assert!(validate_built_pod(&storage, misaligned).is_none());
}

#[test]
fn validate_built_pod_rejects_header_claiming_oversized_body() {
    let mut storage = SpaPodStorage::new();
    {
        let bytes = storage.as_mut_slice();
        bytes[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        bytes[4..8].copy_from_slice(&0u32.to_le_bytes());
    }
    let pod_ptr = storage.as_slice().as_ptr().cast();
    assert!(validate_built_pod(&storage, pod_ptr).is_none());
}

#[test]
fn validate_built_pod_accepts_valid_header_within_storage() {
    let mut storage = SpaPodStorage::new();
    {
        let bytes = storage.as_mut_slice();
        bytes[0..4].copy_from_slice(&16u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&0u32.to_le_bytes());
    }
    let pod_ptr = storage.as_slice().as_ptr().cast();
    let pod = validate_built_pod(&storage, pod_ptr).expect("valid pod");
    assert_eq!(
        pod.as_raw_ptr() as usize,
        storage.as_slice().as_ptr() as usize
    );
    assert_eq!(pod.size(), 16);
}

// ── Malformed FFI/SPA playback harness ──────────────────────────────────────
//
// `playback_dsp_cycle` funnels every dequeued output buffer through
// `handle_spa_pair_fail_closed` with the playback window `(0, n_bytes)`.
// These tests feed that exact function raw pointer values (no live PipeWire
// stream required) and assert the malformed descriptors are rejected
// fail-closed: `RT_STATUS_HOST_CONTRACT_VIOLATION` raised, no panic, and
// the output channels silenced.

/// Creates an SPA chunk descriptor with the given valid-data window.
fn chunk_of(offset: u32, size: u32) -> pw::spa::sys::spa_chunk {
    pw::spa::sys::spa_chunk {
        offset,
        size,
        stride: std::mem::size_of::<f32>() as i32,
        flags: 0,
    }
}

fn fill_bytes(buf: &mut [f32], byte: u8) {
    // SAFETY: Reinterpreting an aligned `&mut [f32]` slice as `&mut [u8]` of length `buf.len() * 4`.
    let bytes: &mut [u8] =
        unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * 4) };
    bytes.fill(byte);
}

#[test]
fn playback_harness_accepts_valid_disjoint_output_buffers() {
    let mut l = [0.0f32; 16];
    let mut r = [0.0f32; 16];
    let chunk_l = chunk_of(0, 64);
    let chunk_r = chunk_of(0, 64);
    let rt = RtStatusFlags::default();
    // SAFETY: disjoint, live, writable buffers and distinct initialized `spa_chunk`s.
    let got = unsafe {
        handle_spa_pair_fail_closed(
            l.as_mut_ptr() as usize,
            l.len() * 4,
            &chunk_l,
            0,
            64,
            r.as_mut_ptr() as usize,
            r.len() * 4,
            &chunk_r,
            0,
            64,
            &rt,
        )
    };
    assert_eq!(got, Some((64, 16)));
    assert!(!rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
}

#[test]
fn playback_harness_rejects_identical_output_buffers() {
    let mut buf = [0.0f32; 32];
    let chunk_l = chunk_of(0, 128);
    let chunk_r = chunk_of(0, 128);
    let rt = RtStatusFlags::default();
    let p = buf.as_mut_ptr() as usize;
    let m = buf.len() * 4;
    // A malformed host handing the same output buffer to both channels must
    // be rejected fail-closed (identical intervals -> aliasing).
    assert_eq!(
        // SAFETY: `buf` is live and writable (silencing uses raw `write_bytes` even when aliased).
        unsafe { handle_spa_pair_fail_closed(p, m, &chunk_l, 0, 128, p, m, &chunk_r, 0, 128, &rt) },
        None
    );
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
}

#[test]
fn playback_harness_rejects_partial_overlap() {
    let mut buf = [0.0f32; 32];
    let chunk_l = chunk_of(0, 128);
    let chunk_r = chunk_of(0, 128);
    let rt = RtStatusFlags::default();
    let p = buf.as_mut_ptr() as usize;
    let m = buf.len() * 4;
    // L: [0, 64); R: [32, 96) inside the same buffer -> partial overlap.
    assert_eq!(
        // SAFETY: `buf` is live and writable (silencing uses raw `write_bytes` even when aliased).
        unsafe { handle_spa_pair_fail_closed(p, m, &chunk_l, 0, 64, p, m, &chunk_r, 32, 64, &rt) },
        None
    );
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
}

#[test]
fn playback_harness_rejects_misaligned_output_base_1_2_3() {
    let mut buf = [0.0f32; 32];
    let chunk_l = chunk_of(0, 64);
    let chunk_r = chunk_of(0, 64);
    let base = buf.as_mut_ptr() as usize;
    let m = buf.len() * 4;
    for delta in [1usize, 2, 3] {
        let rt = RtStatusFlags::default();
        assert_eq!(
            // SAFETY: misaligned left pointer is skipped by `try_zero_region`; `base` is live and writable.
            unsafe {
                handle_spa_pair_fail_closed(
                    base + delta,
                    m.saturating_sub(delta),
                    &chunk_l,
                    0,
                    64,
                    base,
                    m,
                    &chunk_r,
                    0,
                    64,
                    &rt,
                )
            },
            None,
            "delta={delta}"
        );
        assert!(
            rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION),
            "delta={delta}"
        );
    }
}

#[test]
fn playback_harness_rejects_null_output_chunk() {
    let mut buf = [0.0f32; 32];
    let chunk = chunk_of(0, 128);
    let rt = RtStatusFlags::default();
    let p = buf.as_mut_ptr() as usize;
    let m = buf.len() * 4;
    assert_eq!(
        // SAFETY: `buf` is live and writable; right chunk is intentionally null.
        unsafe {
            handle_spa_pair_fail_closed(p, m, &chunk, 0, 128, p, m, std::ptr::null(), 0, 128, &rt)
        },
        None
    );
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
}

#[test]
fn playback_harness_rejects_odd_output_size() {
    let mut l = [0.0f32; 32];
    let mut r = [0.0f32; 32];
    let rt = RtStatusFlags::default();
    let chunk_l = chunk_of(0, 0);
    let chunk_r = chunk_of(0, 0);
    assert_eq!(
        // SAFETY: disjoint, live, writable buffers and distinct initialized `spa_chunk`s.
        unsafe {
            handle_spa_pair_fail_closed(
                l.as_mut_ptr() as usize,
                l.len() * 4,
                &chunk_l,
                0,
                6,
                r.as_mut_ptr() as usize,
                r.len() * 4,
                &chunk_r,
                0,
                6,
                &rt,
            )
        },
        None
    );
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
}

#[test]
fn playback_harness_rejects_quantum_exceeding_max_bridge_buf() {
    // A playback window of (MAX_BRIDGE_BUF + 1) frames (32,772 bytes) must be
    // rejected fail-closed — flag raised and both output channels silenced —
    // before any copy into the DSP buffers.
    let mut l = [0.0f32; MAX_BRIDGE_BUF + 1];
    let mut r = [0.0f32; MAX_BRIDGE_BUF + 1];
    fill_bytes(&mut l, 0x5A);
    fill_bytes(&mut r, 0xA5);
    let rt = RtStatusFlags::default();
    let size = (MAX_BRIDGE_BUF + 1) * 4;
    let chunk_l = chunk_of(0, size as u32);
    let chunk_r = chunk_of(0, size as u32);

    assert_eq!(
        // SAFETY: disjoint, live, writable buffers and distinct initialized `spa_chunk`s.
        unsafe {
            handle_spa_pair_fail_closed(
                l.as_mut_ptr() as usize,
                l.len() * 4,
                &chunk_l,
                0,
                size,
                r.as_mut_ptr() as usize,
                r.len() * 4,
                &chunk_r,
                0,
                size,
                &rt,
            )
        },
        None
    );
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
    assert!(
        l[..MAX_BRIDGE_BUF].iter().all(|&s| s == 0.0),
        "L must be zeroed up to MAX_BRIDGE_BUF on reject"
    );
    assert!(
        r[..MAX_BRIDGE_BUF].iter().all(|&s| s == 0.0),
        "R must be zeroed up to MAX_BRIDGE_BUF on reject"
    );
}

#[test]
fn playback_harness_zeroes_buffers_on_rejection() {
    let mut l = [1.0f32; 8];
    let mut r = [1.0f32; 8];
    let chunk_l = chunk_of(0, 64);
    let chunk_r = chunk_of(0, 64);
    let rt = RtStatusFlags::default();
    // Pass non-canonical base pointers with insufficient room for the window.
    // SAFETY: `l` and `r` are live writable 32-byte buffers matching `max_l`/`max_r`.
    let res = unsafe {
        handle_spa_pair_fail_closed(
            l.as_mut_ptr() as usize,
            32,
            &chunk_l,
            0,
            64,
            r.as_mut_ptr() as usize,
            32,
            &chunk_r,
            0,
            64,
            &rt,
        )
    };
    assert_eq!(res, None);
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
    assert!(
        l.iter().all(|&s| s == 0.0) && r.iter().all(|&s| s == 0.0),
        "playback fail-closed path must silence the output channels"
    );
}

#[test]
fn playback_harness_zeroes_aliased_buffer_on_rejection() {
    let mut buf = [1.0f32; 32];
    let chunk_l = chunk_of(0, 128);
    let chunk_r = chunk_of(0, 128);
    let rt = RtStatusFlags::default();
    let p = buf.as_mut_ptr() as usize;
    let m = buf.len() * 4;
    // SAFETY: `buf` is live and writable (silencing uses raw `write_bytes` even when aliased).
    let res =
        unsafe { handle_spa_pair_fail_closed(p, m, &chunk_l, 0, 128, p, m, &chunk_r, 0, 128, &rt) };
    assert_eq!(res, None);
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
    assert!(
        buf.iter().all(|&s| s == 0.0),
        "playback fail-closed path must silence the output channels"
    );
}

#[test]
fn playback_harness_accepts_max_bridge_buf_quantum() {
    // Boundary: exactly MAX_BRIDGE_BUF frames (32,768 bytes) is the largest
    // legal playback window and must be accepted.
    let mut l = [0.0f32; MAX_BRIDGE_BUF];
    let mut r = [0.0f32; MAX_BRIDGE_BUF];
    let rt = RtStatusFlags::default();
    let size = MAX_BRIDGE_BUF * 4;
    let chunk_l = chunk_of(0, size as u32);
    let chunk_r = chunk_of(0, size as u32);

    assert_eq!(
        // SAFETY: disjoint, live, writable buffers and distinct initialized `spa_chunk`s.
        unsafe {
            handle_spa_pair_fail_closed(
                l.as_mut_ptr() as usize,
                l.len() * 4,
                &chunk_l,
                0,
                size,
                r.as_mut_ptr() as usize,
                r.len() * 4,
                &chunk_r,
                0,
                size,
                &rt,
            )
        },
        Some((size, MAX_BRIDGE_BUF))
    );
    assert!(!rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
}

#[test]
fn playback_harness_rejects_size_overflow_beyond_maxsize() {
    let mut l = [0.0f32; 16];
    let mut r = [0.0f32; 16];
    let rt = RtStatusFlags::default();
    let chunk_l = chunk_of(0, 64);
    let chunk_r = chunk_of(0, 64);
    // offset 48 + size 32 = 80 > 64 -> out of bounds (no silent clamp).
    assert_eq!(
        // SAFETY: disjoint, live, writable buffers and distinct initialized `spa_chunk`s.
        unsafe {
            handle_spa_pair_fail_closed(
                l.as_mut_ptr() as usize,
                l.len() * 4,
                &chunk_l,
                0,
                64,
                r.as_mut_ptr() as usize,
                r.len() * 4,
                &chunk_r,
                48,
                32,
                &rt,
            )
        },
        None
    );
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
}

#[test]
fn playback_harness_rejects_asymmetric_frame_counts() {
    let mut l = [0.0f32; 64];
    let mut r = [0.0f32; 32];
    let rt = RtStatusFlags::default();
    let chunk_l = chunk_of(0, 0);
    let chunk_r = chunk_of(0, 0);
    assert_eq!(
        // SAFETY: disjoint, live, writable buffers and distinct initialized `spa_chunk`s.
        unsafe {
            handle_spa_pair_fail_closed(
                l.as_mut_ptr() as usize,
                l.len() * 4,
                &chunk_l,
                0,
                l.len() * 4,
                r.as_mut_ptr() as usize,
                r.len() * 4,
                &chunk_r,
                0,
                r.len() * 4,
                &rt,
            )
        },
        None
    );
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
}

#[test]
fn playback_harness_silences_channels_on_violation() {
    let mut buf = [0.0f32; 32];
    fill_bytes(&mut buf, 0x5A);
    let chunk_l = chunk_of(0, 128);
    let chunk_r = chunk_of(0, 128);
    let rt = RtStatusFlags::default();
    let p = buf.as_mut_ptr() as usize;
    let m = buf.len() * 4;
    // Malformed partial-overlap pair: flag raised, both channels silenced,
    // no panic (reaching the end of this test proves it).
    // SAFETY: `buf` is live and writable (silencing uses raw `write_bytes` even when aliased).
    let res =
        unsafe { handle_spa_pair_fail_closed(p, m, &chunk_l, 0, 64, p, m, &chunk_r, 32, 64, &rt) };
    assert_eq!(res, None);
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
    assert!(
        buf.iter().all(|&s| s == 0.0),
        "playback fail-closed path must silence the output channels"
    );
}

// ── Bridge-starvation silence policy ─────────────────────────────────────────
//
// When `bridge.read_block` yields no new DSP block, `playback_dsp_cycle`
// must still dequeue, validate, silence-fill and recycle the output buffer.
// The pure kernel `deliver_silence_pair_fail_closed` is exercised with raw
// SPA descriptors (the mock stream) and proves: 100% of the output
// extension is zeroed (zero residual/stale audio), the chunk metadata is
// stamped consistently, no buffer miss is counted and the starvation
// telemetry counter advances.

#[test]
fn playback_bridge_starvation_zeroes_full_extension_and_stamps_chunks() {
    let mut l = [1.0f32; 32];
    let mut r = [1.0f32; 32];
    fill_bytes(&mut l, 0x5A);
    fill_bytes(&mut r, 0xA5);
    // Stale chunk metadata from a previous cycle — the silent recycling
    // path must overwrite it deterministically.
    let mut chunk_l = pw::spa::sys::spa_chunk {
        offset: 7,
        size: 4,
        stride: 0,
        flags: 0,
    };
    let mut chunk_r = pw::spa::sys::spa_chunk {
        offset: 3,
        size: 8,
        stride: 2,
        flags: 0,
    };
    let rt = RtStatusFlags::default();
    let stream_status = StreamStatusFlags::new();

    // SAFETY: `l`/`r` are disjoint `[f32; 32]` arrays (aligned, writable,
    // non-overlapping) and `chunk_l`/`chunk_r` are local, non-null structs
    // that outlive the call.
    let frames = unsafe {
        deliver_silence_pair_fail_closed(
            l.as_ptr() as usize,
            l.len() * 4,
            &mut chunk_l,
            r.as_ptr() as usize,
            r.len() * 4,
            &mut chunk_r,
            l.len() * 4,
            &rt,
            &stream_status,
        )
    };

    assert_eq!(frames, Some(32));
    assert!(
        l.iter().all(|&s| s == 0.0),
        "L must be fully silenced (no stale audio residue)"
    );
    assert!(
        r.iter().all(|&s| s == 0.0),
        "R must be fully silenced (no stale audio residue)"
    );
    assert_eq!(chunk_l.offset, 0);
    assert_eq!(chunk_l.size, 32 * 4);
    assert_eq!(chunk_l.stride, 4);
    assert_eq!(chunk_r.offset, 0);
    assert_eq!(chunk_r.size, 32 * 4);
    assert_eq!(chunk_r.stride, 4);
    assert_eq!(
        stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed),
        1,
        "the starvation occurrence must be registered on stream_status"
    );
    assert_eq!(
        rt.output_buffer_miss.load(Ordering::Relaxed),
        0,
        "a dequeued silence buffer is not a buffer miss"
    );
    assert!(!rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
}

#[test]
fn playback_bridge_starvation_rejects_aliased_channels_fail_closed() {
    let mut buf = [0.0f32; 32];
    fill_bytes(&mut buf, 0x5A);
    let mut chunk_l = chunk_of(0, 128);
    let mut chunk_r = chunk_of(0, 128);
    let rt = RtStatusFlags::default();
    let stream_status = StreamStatusFlags::new();
    let p = buf.as_mut_ptr() as usize;
    let m = buf.len() * 4;

    // SAFETY: `buf` is a local, aligned, writable `[f32; 32]` and `chunk_l`/`chunk_r`
    // are distinct local non-null structs; the kernel rejects the aliasing fail-closed.
    let frames = unsafe {
        deliver_silence_pair_fail_closed(
            p,
            m,
            &mut chunk_l,
            p,
            m,
            &mut chunk_r,
            m,
            &rt,
            &stream_status,
        )
    };

    assert_eq!(frames, None);
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
    assert!(
        buf.iter().all(|&s| s == 0.0),
        "aliased channels must be silenced fail-closed"
    );
    assert_eq!(
        stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed),
        0,
        "a host contract violation is not a starvation event"
    );
}

#[test]
fn playback_bridge_starvation_rejects_asymmetric_extensions() {
    let mut l = [1.0f32; 32];
    let mut r = [1.0f32; 16];
    fill_bytes(&mut l, 0x5A);
    fill_bytes(&mut r, 0xA5);
    let mut chunk = chunk_of(16, 128);
    let rt = RtStatusFlags::default();
    let stream_status = StreamStatusFlags::new();

    // SAFETY: `l`/`r` are local aligned writable arrays and `chunk` is a local non-null struct; a silence window exceeding the smaller channel's capacity must be rejected fail-closed.
    let frames = unsafe {
        deliver_silence_pair_fail_closed(
            l.as_ptr() as usize,
            l.len() * 4,
            &mut chunk,
            r.as_ptr() as usize,
            r.len() * 4,
            &mut chunk,
            l.len() * 4,
            &rt,
            &stream_status,
        )
    };

    assert_eq!(frames, None);
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
    assert!(
        l.iter().all(|&s| s == 0.0) && r.iter().all(|&s| s == 0.0),
        "asymmetric extensions must silence both channels fail-closed"
    );
    assert_eq!(chunk.offset, 0);
    assert_eq!(chunk.size, 0);
    assert_eq!(chunk.stride, 4);
    assert_eq!(
        stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed),
        0
    );
}

#[test]
fn playback_bridge_starvation_stamps_safe_zero_metadata_on_64kib_validation_failure() {
    // 64 KiB buffer descriptor (16,384 samples) where silence_bytes exceeds MAX_BRIDGE_BUF * 4 (32 KiB).
    // The FFI contract validation must reject this fail-closed, raise E2304,
    // and stamp both chunk metadata descriptors with offset=0, size=0, stride=4
    // so downstream consumers consume zero bytes.
    let mut l = vec![0.75f32; 16384]; // 64 KiB
    let mut r = vec![0.75f32; 16384]; // 64 KiB
    fill_bytes(&mut l, 0x5A);
    fill_bytes(&mut r, 0xA5);
    let mut chunk_l = chunk_of(64, 65536);
    let mut chunk_r = chunk_of(128, 65536);
    let rt = RtStatusFlags::default();
    let stream_status = StreamStatusFlags::new();
    let silence_bytes = 65536; // 64 KiB exceeds MAX_BRIDGE_BUF * 4

    // SAFETY: l and r are allocated 64 KiB vectors whose raw pointers and lengths remain valid for the call.
    let frames = unsafe {
        deliver_silence_pair_fail_closed(
            l.as_ptr() as usize,
            l.len() * 4,
            &mut chunk_l,
            r.as_ptr() as usize,
            r.len() * 4,
            &mut chunk_r,
            silence_bytes,
            &rt,
            &stream_status,
        )
    };

    assert_eq!(frames, None);
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
    assert_eq!(chunk_l.offset, 0);
    assert_eq!(chunk_l.size, 0);
    assert_eq!(chunk_l.stride, 4);
    assert_eq!(chunk_r.offset, 0);
    assert_eq!(chunk_r.size, 0);
    assert_eq!(chunk_r.stride, 4);
}

#[test]
fn playback_bridge_starvation_with_huge_maxsize_bounds_to_max_bridge_buf() {
    // When host supplies a huge buffer (e.g. 1 MiB or > MAX_BRIDGE_BUF), the
    // caller quantizes the silence window to MAX_BRIDGE_BUF frames (32 KiB),
    // so the kernel delivers exactly that bounded interval: chunk.size matches
    // the zeroed interval and trailing memory stays untouched.
    let total_samples = MAX_BRIDGE_BUF + 1024;
    let mut l = vec![0.5f32; total_samples];
    let mut r = vec![0.5f32; total_samples];
    fill_bytes(&mut l, 0x5A);
    fill_bytes(&mut r, 0xA5);
    let mut chunk_l = chunk_of(0, 0);
    let mut chunk_r = chunk_of(0, 0);
    let rt = RtStatusFlags::default();
    let stream_status = StreamStatusFlags::new();

    let silence_bytes = MAX_BRIDGE_BUF * std::mem::size_of::<f32>();
    // SAFETY: the left/right vectors and both chunks remain live and non-overlapping for synchronous call.
    let frames = unsafe {
        deliver_silence_pair_fail_closed(
            l.as_ptr() as usize,
            l.len() * 4,
            &mut chunk_l,
            r.as_ptr() as usize,
            r.len() * 4,
            &mut chunk_r,
            silence_bytes,
            &rt,
            &stream_status,
        )
    };

    assert_eq!(frames, Some(MAX_BRIDGE_BUF));
    assert!(!rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
    assert_eq!(
        stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed),
        1,
        "bounded silence delivery is a starvation event"
    );
    assert_eq!(chunk_l.size, silence_bytes as u32);
    assert_eq!(chunk_l.stride, 4);
    assert_eq!(chunk_r.size, silence_bytes as u32);

    // Exactly MAX_BRIDGE_BUF samples must be zeroed
    assert!(
        l[..MAX_BRIDGE_BUF].iter().all(|&s| s == 0.0),
        "bounded range must be zeroed"
    );
    assert!(
        r[..MAX_BRIDGE_BUF].iter().all(|&s| s == 0.0),
        "bounded range must be zeroed"
    );

    // Samples past MAX_BRIDGE_BUF must remain untouched
    // SAFETY: pointer points into the remaining 1024 samples of `l` (total size MAX_BRIDGE_BUF + 1024), which is valid for reading 1024 * 4 bytes.
    let trailing_l = unsafe {
        std::slice::from_raw_parts(
            (l.as_ptr() as usize + MAX_BRIDGE_BUF * 4) as *const u8,
            1024 * 4,
        )
    };
    assert!(
        trailing_l.iter().all(|&b| b == 0x5A),
        "trailing memory past MAX_BRIDGE_BUF must not be touched"
    );

    // SAFETY: pointer points into the remaining 1024 samples of `r` (total size MAX_BRIDGE_BUF + 1024), which is valid for reading 1024 * 4 bytes.
    let trailing_r = unsafe {
        std::slice::from_raw_parts(
            (r.as_ptr() as usize + MAX_BRIDGE_BUF * 4) as *const u8,
            1024 * 4,
        )
    };
    assert!(
        trailing_r.iter().all(|&b| b == 0xA5),
        "trailing memory past MAX_BRIDGE_BUF must not be touched"
    );
}

#[test]
fn playback_bridge_starvation_rejects_oversized_silence_window() {
    // A caller-requested silence window larger than MAX_BRIDGE_BUF × 4 is still
    // rejected fail-closed — the kernel never zeroes beyond the safety cap even
    // when the host buffer could hold it.
    let total_samples = MAX_BRIDGE_BUF + 1;
    let mut l = vec![0.5f32; total_samples];
    let mut r = vec![0.5f32; total_samples];
    fill_bytes(&mut l, 0x5A);
    fill_bytes(&mut r, 0xA5);
    let mut chunk_l = chunk_of(0, 0);
    let mut chunk_r = chunk_of(0, 0);
    let rt = RtStatusFlags::default();
    let stream_status = StreamStatusFlags::new();

    let oversized = (MAX_BRIDGE_BUF + 1) * std::mem::size_of::<f32>();
    // SAFETY: `l`/`r` are aligned writable vectors and `chunk_l`/`chunk_r` are valid local structs; oversized silence window is rejected fail-closed.
    let frames = unsafe {
        deliver_silence_pair_fail_closed(
            l.as_ptr() as usize,
            l.len() * 4,
            &mut chunk_l,
            r.as_ptr() as usize,
            r.len() * 4,
            &mut chunk_r,
            oversized,
            &rt,
            &stream_status,
        )
    };

    assert_eq!(frames, None);
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
    assert_eq!(
        stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed),
        0
    );
    assert!(
        l[..MAX_BRIDGE_BUF].iter().all(|&s| s == 0.0)
            && r[..MAX_BRIDGE_BUF].iter().all(|&s| s == 0.0),
        "oversized window must silence both channels up to MAX_BRIDGE_BUF"
    );
}

// ── SPA format negotiation validator ────────────────────────────────────────
//
// `validate_audio_raw_format` is the canonical fail-closed gate applied by
// both the capture and playback `param_changed` listeners. These tests
// build real SPA PODs (via `spa_format_audio_raw_build`) and prove that
// only `F32P` planar stereo passes, while mono, interleaved, S16, surround
// and non-format PODs are rejected with a typed `ContractViolation`.

/// Builds a real SPA format POD for the given audio info into `storage`.
fn build_raw_format_pod<'a>(
    audio_info: &pw::spa::param::audio::AudioInfoRaw,
    storage: &'a mut SpaPodStorage<1024>,
) -> &'a pw::spa::pod::Pod {
    // SAFETY: the returned pod borrows `storage`, which outlives the call.
    unsafe { build_spa_format_pod(audio_info, storage) }.expect("pod build")
}

fn raw_audio_info(
    format: pw::spa::param::audio::AudioFormat,
    channels: u32,
) -> pw::spa::param::audio::AudioInfoRaw {
    let mut info = pw::spa::param::audio::AudioInfoRaw::new();
    info.set_format(format);
    info.set_channels(channels);
    info.set_rate(48_000);
    let mut pos = [0u32; 64];
    pos[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_FL;
    pos[1] = pw::spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(pos);
    info
}

#[test]
fn validate_audio_raw_format_accepts_f32p_planar_stereo() {
    pw::init();
    let info = raw_audio_info(pw::spa::param::audio::AudioFormat::F32P, 2);
    let mut storage = SpaPodStorage::new();
    let pod = build_raw_format_pod(&info, &mut storage);
    assert_eq!(validate_audio_raw_format(pod), Ok(48_000));
}

#[test]
fn validate_audio_raw_format_rejects_swapped_positions_fr_fl() {
    pw::init();
    let mut info = raw_audio_info(pw::spa::param::audio::AudioFormat::F32P, 2);
    let mut pos = [0u32; 64];
    pos[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_FR;
    pos[1] = pw::spa::sys::SPA_AUDIO_CHANNEL_FL;
    info.set_position(pos);
    let mut storage = SpaPodStorage::new();
    let pod = build_raw_format_pod(&info, &mut storage);
    assert_eq!(
        validate_audio_raw_format(pod),
        Err(ContractViolation::InvalidChannelPositions {
            ch0: pw::spa::sys::SPA_AUDIO_CHANNEL_FR,
            ch1: pw::spa::sys::SPA_AUDIO_CHANNEL_FL,
        })
    );
}

#[test]
fn validate_audio_raw_format_rejects_fc_lfe_positions() {
    pw::init();
    let mut info = raw_audio_info(pw::spa::param::audio::AudioFormat::F32P, 2);
    let mut pos = [0u32; 64];
    pos[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_FC;
    pos[1] = pw::spa::sys::SPA_AUDIO_CHANNEL_LFE;
    info.set_position(pos);
    let mut storage = SpaPodStorage::new();
    let pod = build_raw_format_pod(&info, &mut storage);
    assert_eq!(
        validate_audio_raw_format(pod),
        Err(ContractViolation::InvalidChannelPositions {
            ch0: pw::spa::sys::SPA_AUDIO_CHANNEL_FC,
            ch1: pw::spa::sys::SPA_AUDIO_CHANNEL_LFE,
        })
    );
}

#[test]
fn validate_audio_raw_format_rejects_missing_positions() {
    pw::init();
    let mut info = raw_audio_info(pw::spa::param::audio::AudioFormat::F32P, 2);
    let pos = [0u32; 64];
    info.set_position(pos);
    let mut storage = SpaPodStorage::new();
    let pod = build_raw_format_pod(&info, &mut storage);
    assert_eq!(
        validate_audio_raw_format(pod),
        Err(ContractViolation::InvalidChannelPositions { ch0: 0, ch1: 0 })
    );
}

#[test]
fn validate_audio_raw_format_rejects_mono() {
    pw::init();
    let info = raw_audio_info(pw::spa::param::audio::AudioFormat::F32P, 1);
    let mut storage = SpaPodStorage::new();
    let pod = build_raw_format_pod(&info, &mut storage);
    assert_eq!(
        validate_audio_raw_format(pod),
        Err(ContractViolation::NotStereo(1))
    );
}

#[test]
fn validate_audio_raw_format_rejects_surround_5_1() {
    pw::init();
    let info = raw_audio_info(pw::spa::param::audio::AudioFormat::F32P, 6);
    let mut storage = SpaPodStorage::new();
    let pod = build_raw_format_pod(&info, &mut storage);
    assert_eq!(
        validate_audio_raw_format(pod),
        Err(ContractViolation::NotStereo(6))
    );
}

#[test]
fn validate_audio_raw_format_rejects_interleaved_f32() {
    pw::init();
    let info = raw_audio_info(pw::spa::param::audio::AudioFormat::F32LE, 2);
    let mut storage = SpaPodStorage::new();
    let pod = build_raw_format_pod(&info, &mut storage);
    assert_eq!(
        validate_audio_raw_format(pod),
        Err(ContractViolation::NotF32Planar(
            pw::spa::param::audio::AudioFormat::F32LE
        ))
    );
}

#[test]
fn validate_audio_raw_format_rejects_s16() {
    pw::init();
    let info = raw_audio_info(pw::spa::param::audio::AudioFormat::S16, 2);
    let mut storage = SpaPodStorage::new();
    let pod = build_raw_format_pod(&info, &mut storage);
    assert_eq!(
        validate_audio_raw_format(pod),
        Err(ContractViolation::NotF32Planar(
            pw::spa::param::audio::AudioFormat::S16
        ))
    );
}

#[test]
fn validate_audio_raw_format_rejects_non_format_pod() {
    // A well-formed SPA Struct POD (not an Object/Format) must fail
    // `spa_format_parse` fail-closed instead of panicking. The backing
    // buffer is `SpaPodStorage` (8-byte aligned) so `Pod::from_bytes`
    // receives a properly aligned slice (its safety contract requires a
    // well-aligned pod).
    let mut storage = SpaPodStorage::<8>::new();
    {
        let bytes = storage.as_mut_slice();
        bytes[4..8].copy_from_slice(&pw::spa::utils::SpaTypes::Struct.as_raw().to_le_bytes());
    }
    let pod = pw::spa::pod::Pod::from_bytes(storage.as_slice()).expect("struct pod");
    assert_eq!(
        validate_audio_raw_format(pod),
        Err(ContractViolation::NotAudioRaw)
    );
}

#[test]
fn reject_negotiated_format_violation_raises_host_contract_flag_and_latches() {
    let rt = RtStatusFlags::default();
    let stream_status = StreamStatusFlags::new();
    assert_eq!(
        stream_status.format_contract_ok.load(Ordering::Relaxed),
        1,
        "the latch defaults to contract-ok"
    );
    reject_negotiated_format_violation(
        &rt,
        &stream_status,
        "capture",
        ContractViolation::NotStereo(1),
    );
    assert!(rt.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION));
    assert_eq!(
        stream_status.format_contract_ok.load(Ordering::Relaxed),
        0,
        "a rejected negotiation must latch the RT mute guard"
    );
    assert_eq!(
        rt.flags_seen.load(Ordering::Relaxed),
        0,
        "the flag is telemetry for the main loop; it is not consumed here"
    );
}

#[test]
fn mark_format_contract_ok_restores_the_rt_mute_guard() {
    let rt = RtStatusFlags::default();
    let stream_status = StreamStatusFlags::new();
    reject_negotiated_format_violation(
        &rt,
        &stream_status,
        "playback",
        ContractViolation::NotF32Planar(pw::spa::param::audio::AudioFormat::S16),
    );
    assert_eq!(stream_status.format_contract_ok.load(Ordering::Relaxed), 0);

    mark_format_contract_ok(&stream_status, "playback");
    assert_eq!(
        stream_status.format_contract_ok.load(Ordering::Relaxed),
        1,
        "a subsequent valid F32P stereo negotiation must re-arm audio processing"
    );
}

#[test]
fn negotiated_rate_mismatch_detects_discrepant_streams() {
    let stream_status = StreamStatusFlags::new();
    assert_eq!(negotiated_rate_mismatch(&stream_status), None);

    stream_status
        .capture_negotiated_rate
        .store(48_000, Ordering::Release);
    assert_eq!(
        negotiated_rate_mismatch(&stream_status),
        None,
        "single negotiated stream is not a mismatch"
    );

    stream_status
        .playback_negotiated_rate
        .store(48_000, Ordering::Release);
    assert_eq!(
        negotiated_rate_mismatch(&stream_status),
        None,
        "equal negotiated rates are not a mismatch"
    );

    stream_status
        .playback_negotiated_rate
        .store(44_100, Ordering::Release);
    assert_eq!(
        negotiated_rate_mismatch(&stream_status),
        Some((48_000, 44_100)),
        "discrepant negotiated rates must be reported"
    );
}

#[test]
fn app_state_drop_order_drops_listeners_before_streams() {
    use std::sync::Mutex;

    struct DropTracker<'a> {
        name: &'static str,
        log: &'a Mutex<Vec<&'static str>>,
    }

    impl Drop for DropTracker<'_> {
        fn drop(&mut self) {
            self.log.lock().unwrap().push(self.name);
        }
    }

    let log = Mutex::new(Vec::new());
    {
        let _app_state = AppState {
            capture_listener: DropTracker {
                name: "capture_listener",
                log: &log,
            },
            capture_stream: DropTracker {
                name: "capture_stream",
                log: &log,
            },
            playback_listener: DropTracker {
                name: "playback_listener",
                log: &log,
            },
            playback_stream: DropTracker {
                name: "playback_stream",
                log: &log,
            },
        };
    }

    let drops = log.into_inner().unwrap();
    assert_eq!(
        drops,
        vec![
            "capture_listener",
            "capture_stream",
            "playback_listener",
            "playback_stream",
        ],
        "AppState drop order MUST drop listeners before their associated streams to prevent use-after-free"
    );
}

// ── Per-generation capture timestamp and miss classification ───────────────────
//
// A missing bridge block is classified from the capture timestamp of the last
// delivered generation (plus one quantum period), never from the last global
// capture timestamp stored by the capture callback.

#[test]
fn classify_missing_bridge_block_separates_early_from_starvation() {
    let stream_status = StreamStatusFlags::new();
    stream_status
        .capture_negotiated_rate
        .store(48_000, Ordering::Relaxed);

    // Nothing delivered yet: the miss cannot be an early callback.
    assert_eq!(
        classify_missing_bridge_block(&stream_status, 64),
        SilenceReason::Starvation
    );

    // A generation captured just now, with a 64-frame period at 48 kHz
    // (1_333_333 ns): the next capture quantum cannot have started yet.
    let now = crate::standalone::rt_setup::rdtsc_nanos();
    stream_status
        .playback_last_capture_tsc
        .store(now, Ordering::Relaxed);
    assert_eq!(
        classify_missing_bridge_block(&stream_status, 64),
        SilenceReason::Early
    );

    // A generation captured more than a full period ago: real starvation.
    stream_status
        .playback_last_capture_tsc
        .store(now.saturating_sub(10_000_000), Ordering::Relaxed);
    assert_eq!(
        classify_missing_bridge_block(&stream_status, 64),
        SilenceReason::Starvation
    );
}

// Regression for FINDING-RES-01: the classifier used to derive the quantum
// period from `pb_frame_count`, the monotonic playback-callback counter. After
// ~64 s of audio (48_000 callbacks at a 64-frame quantum) the derived period
// grew to one full second, masking every real bridge starvation as `Early`.
// The quantum must come from the RT frame counters and stay invariant to the
// accumulated callback magnitude.
#[test]
fn classify_missing_bridge_block_ignores_accumulated_pb_frame_count() {
    let stream_status = StreamStatusFlags::new();
    stream_status
        .capture_negotiated_rate
        .store(48_000, Ordering::Relaxed);

    // Active stream quantum: 64 frames, independent of elapsed callbacks.
    let rt_status = RtStatusFlags::default();
    rt_status.last_n_samples.store(64, Ordering::Relaxed);
    assert_eq!(active_quantum_frames(&rt_status), 64);

    // Simulate 100_000 delivered playback callbacks.
    let mut pb_frame_count: u32 = 0;
    for _ in 0..100_000 {
        pb_frame_count = pb_frame_count.wrapping_add(1);
    }
    assert_eq!(pb_frame_count, 100_000);

    // A 5 ms gap exceeds 3 periods of 1.333 ms: real starvation, no matter
    // how many callbacks the stream has already delivered. The old code
    // derived a ~2 s period here and returned `Early`.
    let now = 100_000_000u64;
    stream_status
        .playback_last_capture_tsc
        .store(now - 5_000_000, Ordering::Relaxed);
    assert_eq!(
        classify_missing_bridge_block_at(&stream_status, active_quantum_frames(&rt_status), now),
        SilenceReason::Starvation
    );

    // A fresh generation with the same 100_000-callback history is still
    // classified as an early wakeup, with the correct 1.333 ms period.
    stream_status
        .playback_last_capture_tsc
        .store(now - 500_000, Ordering::Relaxed);
    assert_eq!(
        classify_missing_bridge_block_at(&stream_status, active_quantum_frames(&rt_status), now),
        SilenceReason::Early
    );
}

#[test]
fn classify_missing_bridge_block_tracks_quantum_multiple_variations() {
    let stream_status = StreamStatusFlags::new();
    stream_status
        .capture_negotiated_rate
        .store(48_000, Ordering::Relaxed);
    let now = 100_000_000u64;

    for quantum in [32u32, 64, 128, 256, 512] {
        let period_ns = (quantum as u64) * 1_000_000_000 / 48_000;
        // Half a period ago: well inside the next capture quantum window.
        stream_status
            .playback_last_capture_tsc
            .store(now - period_ns / 2, Ordering::Relaxed);
        assert_eq!(
            classify_missing_bridge_block_at(&stream_status, quantum, now),
            SilenceReason::Early,
            "quantum {quantum} within its period must be Early"
        );
        // Past the period: starvation.
        stream_status
            .playback_last_capture_tsc
            .store(now - period_ns - 200_000, Ordering::Relaxed);
        assert_eq!(
            classify_missing_bridge_block_at(&stream_status, quantum, now),
            SilenceReason::Starvation,
            "quantum {quantum} past its period must be Starvation"
        );
    }
}

#[test]
fn silence_delivery_counters_are_disjoint_by_reason() {
    // The untracked kernel attributes nothing; the tracking wrapper keeps its
    // historical starvation semantics, so every silence block lands in exactly
    // one counter.
    let mut l = [0.0f32; 8];
    let mut r = [0.0f32; 8];
    let mut chunk_l = chunk_of(0, 32);
    let mut chunk_r = chunk_of(0, 32);
    let rt = RtStatusFlags::default();
    let stream_status = StreamStatusFlags::new();
    let m = l.len() * 4;

    // SAFETY: disjoint aligned writable arrays and distinct local non-null chunks.
    let frames = unsafe {
        deliver_silence_pair_fail_closed(
            l.as_mut_ptr() as usize,
            m,
            &mut chunk_l,
            r.as_mut_ptr() as usize,
            m,
            &mut chunk_r,
            m,
            &rt,
            &stream_status,
        )
    };
    assert_eq!(frames, Some(8));
    assert_eq!(
        stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        stream_status
            .playback_early_callbacks
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        stream_status
            .playback_muted_callbacks
            .load(Ordering::Relaxed),
        0
    );
}

#[test]
fn intentional_gate_silence_does_not_count_as_early_or_starvation() {
    use neural_amp_modeler_rs::dsp::pipeline::{BridgeRef, DspBridge, DspBridgeWriter};

    let mut bridge = DspBridge::new_boxed();
    let bridge_ptr: *mut DspBridge = &mut *bridge;
    // SAFETY: `bridge` lives for the entire test and SPSC writer/reader are single-threaded here.
    let (writer, reader) = unsafe {
        DspBridgeWriter::split_spsc(BridgeRef::new(bridge_ptr)).expect("non-null bridge")
    };

    let stream_status = StreamStatusFlags::new();
    stream_status
        .capture_negotiated_rate
        .store(48_000, Ordering::Relaxed);
    let mut last_bridge_gen: u64 = 0;

    // 1. Normal audio block published and consumed within the same quantum.
    let samples = [0.25f32; 128];
    let now = 100_000_000u64;
    writer.write_block_stamped(&samples, &samples, 128, false, now);
    let prev_gen = last_bridge_gen;
    let block = reader.read_block_stamped(&mut last_bridge_gen, |l, r| (l.len(), r.len()));
    assert_eq!(block, Some((1, now, (128, 128))));
    assert_ne!(last_bridge_gen, prev_gen);
    stream_status
        .playback_last_capture_tsc
        .store(now, Ordering::Relaxed);

    // 2. Gate closes: capture writes an intentional silence block and triggers playback immediately.
    writer.write_silence();
    let prev_gen = last_bridge_gen;
    let silence_read = reader.read_block_stamped(&mut last_bridge_gen, |l, r| (l.len(), r.len()));
    assert!(
        silence_read.is_none(),
        "zero-frame silence block yields None on read_block_stamped"
    );
    assert_ne!(
        last_bridge_gen, prev_gen,
        "intentional silence advances last_bridge_gen so playback can distinguish it from missing data"
    );

    stream_status
        .playback_last_capture_tsc
        .store(0, Ordering::Relaxed);
    record_silence_reason(&stream_status, SilenceReason::IntentionalSilence);
    assert_eq!(
        stream_status
            .playback_early_callbacks
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        stream_status
            .playback_muted_callbacks
            .load(Ordering::Relaxed),
        0
    );

    // 3. A subsequent genuine miss without a new generation classifies as Starvation, not Early.
    assert_eq!(
        classify_missing_bridge_block_at(&stream_status, 128, now + 500_000),
        SilenceReason::Starvation
    );
}

fn bridge_pair() -> (
    *mut neural_amp_modeler_rs::dsp::pipeline::DspBridge,
    neural_amp_modeler_rs::dsp::pipeline::DspBridgeWriter,
    neural_amp_modeler_rs::dsp::pipeline::DspBridgeReader,
) {
    use neural_amp_modeler_rs::dsp::pipeline::{
        BridgeRef, DspBridge, DspBridgeReader, DspBridgeWriter,
    };
    let ptr = Box::into_raw(DspBridge::new_boxed());
    // SAFETY: `ptr` is a fresh, exclusively owned allocation freed only by `free_bridge`
    // after both faces are dropped.
    let bref = unsafe { BridgeRef::new(ptr) };
    // SAFETY: `bref` refers to the live bridge above; the test is the single writer and reader.
    let writer = unsafe { DspBridgeWriter::from_ref(bref) }.expect("writer");
    // SAFETY: see above.
    let reader = unsafe { DspBridgeReader::from_ref(bref) }.expect("reader");
    (ptr, writer, reader)
}

fn free_bridge(ptr: *mut neural_amp_modeler_rs::dsp::pipeline::DspBridge) {
    // SAFETY: `ptr` came from `Box::into_raw` in `bridge_pair` and both faces are gone.
    drop(unsafe { Box::from_raw(ptr) });
}

fn publish_block_epoch(
    writer: &neural_amp_modeler_rs::dsp::pipeline::DspBridgeWriter,
    value: f32,
    epoch: u64,
) {
    let block = [value; 64];
    writer.write_block_epoch(&block, &block, 64, false, 0, epoch);
}

fn read_block_for_epoch_value(
    reader: &neural_amp_modeler_rs::dsp::pipeline::DspBridgeReader,
    last_gen: &mut u64,
    epoch: u64,
) -> Option<f32> {
    use neural_amp_modeler_rs::dsp::pipeline::BridgeRead;
    match reader.read_block_for_epoch(last_gen, epoch, |l, _| l[0]) {
        Some(BridgeRead::Fresh { value, .. }) => Some(value),
        _ => None,
    }
}

#[test]
fn pre_mute_block_published_before_reopen_is_rejected_by_epoch() {
    use crate::standalone::pw_host::spa_format::mark_stream_active;

    let (ptr, writer, reader) = bridge_pair();
    let ss = crate::standalone::pw_host::StreamStatusFlags::default();
    let mut last_gen = 0u64;

    mark_stream_active(&ss, "capture", true);
    mark_stream_active(&ss, "playback", true);
    let old_epoch = ss.bridge_epoch();
    publish_block_epoch(&writer, 0.1, old_epoch);

    // Mute + reopen occur between callbacks: both transitions advance the
    // observable epoch, so the pending pre-mute block is stale at first unmute.
    mark_stream_active(&ss, "capture", false);
    mark_stream_active(&ss, "playback", false);
    mark_stream_active(&ss, "capture", true);
    mark_stream_active(&ss, "playback", true);
    let new_epoch = ss.bridge_epoch();
    assert_ne!(old_epoch, new_epoch);

    assert_eq!(
        read_block_for_epoch_value(&reader, &mut last_gen, new_epoch),
        None,
        "the pre-mute block must be acknowledged and never delivered"
    );

    publish_block_epoch(&writer, 0.3, new_epoch);
    assert_eq!(
        read_block_for_epoch_value(&reader, &mut last_gen, new_epoch),
        Some(0.3),
        "a block captured in the new epoch is eligible"
    );
    free_bridge(ptr);
}

#[test]
fn block_published_after_reopen_but_stamped_before_is_rejected() {
    use crate::standalone::pw_host::spa_format::mark_stream_active;

    let (ptr, writer, reader) = bridge_pair();
    let ss = crate::standalone::pw_host::StreamStatusFlags::default();
    let mut last_gen = 0u64;

    mark_stream_active(&ss, "capture", true);
    mark_stream_active(&ss, "playback", true);
    // Capture callback began before unmute (old epoch) and publishes only
    // after playback already armed for the reopen.
    let in_flight_epoch = ss.bridge_epoch();
    mark_stream_active(&ss, "capture", false);
    mark_stream_active(&ss, "capture", true);
    let current_epoch = ss.bridge_epoch();
    assert_ne!(in_flight_epoch, current_epoch);
    publish_block_epoch(&writer, 0.2, in_flight_epoch);

    assert_eq!(
        read_block_for_epoch_value(&reader, &mut last_gen, current_epoch),
        None,
        "an in-flight pre-unmute capture must not become eligible after reopen"
    );

    publish_block_epoch(&writer, 0.4, current_epoch);
    assert_eq!(
        read_block_for_epoch_value(&reader, &mut last_gen, current_epoch),
        Some(0.4)
    );
    free_bridge(ptr);
}

#[test]
fn steady_state_without_mute_keeps_fresh_blocks() {
    let (ptr, writer, reader) = bridge_pair();
    let mut last_gen = 0u64;
    let ss = crate::standalone::pw_host::StreamStatusFlags::default();
    let epoch = ss.bridge_epoch();

    publish_block_epoch(&writer, 0.4, epoch);
    assert_eq!(
        read_block_for_epoch_value(&reader, &mut last_gen, epoch),
        Some(0.4),
        "without a transition the current epoch stays eligible"
    );
    free_bridge(ptr);
}

#[test]
fn skip_rebuild_epoch_invalidation_rejects_pending_block() {
    use crate::standalone::pw_host::spa_format::mark_stream_active;

    let (ptr, writer, reader) = bridge_pair();
    let ss = crate::standalone::pw_host::StreamStatusFlags::default();
    let mut last_gen = 0u64;

    mark_stream_active(&ss, "capture", true);
    mark_stream_active(&ss, "playback", true);
    let epoch = ss.stable_unmuted_epoch().expect("streams unmuted");
    // Block published by the previous rate/generation and still pending when
    // the capture prologue takes the Skip path (`invalidate_bridge_epoch`).
    publish_block_epoch(&writer, 0.6, epoch);

    ss.invalidate_bridge_epoch();

    let new_epoch = ss
        .stable_unmuted_epoch()
        .expect("latches stay unmuted across the epoch invalidation");
    assert_ne!(epoch, new_epoch);
    assert_eq!(
        read_block_for_epoch_value(&reader, &mut last_gen, new_epoch),
        None,
        "the pending pre-Skip block must become StaleEpoch and never be delivered"
    );

    publish_block_epoch(&writer, 0.7, new_epoch);
    assert_eq!(
        read_block_for_epoch_value(&reader, &mut last_gen, new_epoch),
        Some(0.7),
        "blocks stamped with the post-invalidation epoch remain eligible"
    );
    free_bridge(ptr);
}
