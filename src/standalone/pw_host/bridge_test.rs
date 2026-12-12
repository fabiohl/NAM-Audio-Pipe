// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;

#[test]
fn test_system_page_size_query() {
    let ps = query_system_page_size().expect("system page size query must succeed");
    assert!(ps >= 4096, "system page size must be at least 4096 bytes");
    assert!(
        ps.is_power_of_two(),
        "system page size must be a power of two"
    );
}

#[test]
fn test_calculate_bridge_layout_4k_16k_64k() {
    let raw_struct_size = std::mem::size_of::<DspBridge>();

    for &page_size in &[4096, 16384, 65536] {
        let layout = calculate_bridge_layout(page_size)
            .unwrap_or_else(|_| panic!("layout calculation for {page_size} must succeed"));

        assert_eq!(layout.align(), page_size);
        assert_eq!(layout.size() % page_size, 0);
        assert!(layout.size() >= raw_struct_size);
    }
}

#[test]
fn test_calculate_bridge_layout_invalid_page_sizes() {
    assert_eq!(
        calculate_bridge_layout(0),
        Err(BridgeAllocError::InvalidPageSize(0))
    );
    assert_eq!(
        calculate_bridge_layout(3000),
        Err(BridgeAllocError::InvalidPageSize(3000))
    );
    assert_eq!(
        calculate_bridge_layout(5000),
        Err(BridgeAllocError::InvalidPageSize(5000))
    );
    // Overflow / oversized layout
    assert!(matches!(
        calculate_bridge_layout(1 << (usize::BITS - 1)),
        Err(BridgeAllocError::LayoutCalculationFailed(_))
    ));
}

#[test]
fn test_allocate_dsp_bridge_with_page_size_16k_and_64k() {
    for &page_size in &[16384, 65536] {
        let bridge_ref = allocate_dsp_bridge_with_page_size(page_size)
            .unwrap_or_else(|e| panic!("allocation with {page_size} failed: {e}"));
        // SAFETY: bridge_ref was freshly returned by allocate_dsp_bridge_with_page_size,
        // referencing an intact, live DspBridge allocation.
        let ptr = unsafe { bridge_ref.as_ptr() };

        assert_eq!(
            ptr as usize % page_size,
            0,
            "Pointer must be aligned to requested page size {page_size}"
        );

        deallocate_dsp_bridge_with_page_size(bridge_ref, page_size)
            .expect("deallocation with the allocation page size must succeed");
    }
}

#[test]
fn test_allocate_dsp_bridge_page_alignment_and_initial_state() {
    let sys_page_size = query_system_page_size().unwrap_or(4096);
    let bridge_ref =
        try_allocate_dsp_bridge().expect("DSP bridge allocation must succeed on the host");
    // SAFETY: `bridge_ref` points to the DspBridge allocation created by `try_allocate_dsp_bridge`.
    let ptr = unsafe { bridge_ref.as_ptr() };

    // Must be aligned to real system page size for madvise compatibility
    assert_eq!(
        ptr as usize % sys_page_size,
        0,
        "DspBridge pointer must be page-aligned to {sys_page_size} bytes"
    );

    // SAFETY: the raw pointer was produced by `alloc(layout)` in this test and
    // the layout was verified page-aligned and sized above.
    let bridge = unsafe { &*ptr };
    assert_eq!(
        bridge
            .active_read_idx
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(
        bridge.generation.load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(
        bridge
            .consumed_gen
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(
        bridge
            .dropped_frames
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    // SAFETY: single-threaded read of the freshly initialized bridge; the
    // buffers are read race-free through `UnsafeCell::get`.
    assert_eq!(unsafe { (*bridge.buffers[0].get()).n_samples }, 0);
    // SAFETY: same single-owner read of the second freshly initialized buffer,
    // race-free through `UnsafeCell::get`.
    assert_eq!(unsafe { (*bridge.buffers[1].get()).n_samples }, 0);

    deallocate_dsp_bridge_with_page_size(bridge_ref, sys_page_size)
        .expect("deallocation with the system page size must succeed");
}

#[test]
fn test_allocation_errors_are_typed_and_describe_the_layout() {
    let oom = BridgeAllocError::AllocationFailed {
        size: 131072,
        align: 4096,
    };
    assert!(
        oom.to_string()
            .starts_with("Out of memory allocating DSP bridge")
    );
    assert!(oom.to_string().contains("131072 bytes"));

    let misaligned = BridgeAllocError::MisalignedAllocation {
        addr: 0x1001,
        align: 4096,
    };
    assert!(misaligned.to_string().contains("0x1001"));
    assert_ne!(oom, misaligned);
}
