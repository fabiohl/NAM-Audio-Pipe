// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Allocation of the `DspBridge` shared buffer for lock-free communication
//! between capture and playback streams.

use std::alloc::{Layout, alloc, dealloc};

use neural_amp_modeler_rs::dsp::pipeline::{BridgeRef, DspBridge};

/// Error conditions encountered during system page size discovery, bridge layout
/// calculation or bridge allocation. Allocation failures map to `E5000`.
#[derive(Debug, PartialEq, Eq)]
pub enum BridgeAllocError {
    /// POSIX `sysconf(_SC_PAGESIZE)` failed.
    PageSizeQueryFailed(i32),
    /// The page size returned or provided is not a valid positive power of two.
    InvalidPageSize(usize),
    /// Memory layout computation failed (e.g. arithmetic overflow).
    LayoutCalculationFailed(String),
    /// The global allocator returned null for the bridge layout (`E5000`).
    AllocationFailed { size: usize, align: usize },
    /// The allocator returned an address that does not satisfy the page alignment (`E5000`).
    MisalignedAllocation { addr: usize, align: usize },
}

impl std::fmt::Display for BridgeAllocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PageSizeQueryFailed(errno) => {
                write!(
                    f,
                    "Failed to query system page size via sysconf (errno: {errno})"
                )
            }
            Self::InvalidPageSize(sz) => {
                write!(f, "Invalid page size {sz}: must be a positive power of two")
            }
            Self::LayoutCalculationFailed(msg) => {
                write!(f, "Failed to compute bridge memory layout: {msg}")
            }
            Self::AllocationFailed { size, align } => {
                write!(
                    f,
                    "Out of memory allocating DSP bridge ({size} bytes, align {align})"
                )
            }
            Self::MisalignedAllocation { addr, align } => {
                write!(
                    f,
                    "DSP bridge allocation at {addr:#x} is not aligned to {align} bytes"
                )
            }
        }
    }
}

impl std::error::Error for BridgeAllocError {}

/// Queries the effective runtime system page size in bytes via POSIX `sysconf(_SC_PAGESIZE)`.
///
/// Validates that the returned value is positive and a power of two.
pub fn query_system_page_size() -> Result<usize, BridgeAllocError> {
    // SAFETY: sysconf with _SC_PAGESIZE is a standard POSIX runtime query with no
    // pointer dereferences or memory mutation side-effects.
    let res = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if res <= 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return Err(BridgeAllocError::PageSizeQueryFailed(errno));
    }
    let page_size = res as usize;
    if !page_size.is_power_of_two() {
        return Err(BridgeAllocError::InvalidPageSize(page_size));
    }
    Ok(page_size)
}

/// Computes the memory layout for `DspBridge` aligned to and padded by the specified page size.
///
/// Enforces:
/// 1. `page_size` must be non-zero and a power of two.
/// 2. `align = page_size.max(align_of::<DspBridge>())`.
/// 3. `layout.pad_to_align()` ensures that `layout.size()` is an exact multiple of `align`.
///
/// This guarantees that both the starting address and the end address of the allocation
/// are exact page boundaries. As a result, `madvise(MADV_DONTFORK)` / `madvise(MADV_DONTDUMP)`
/// will never affect any preceding or succeeding heap objects.
pub fn calculate_bridge_layout(page_size: usize) -> Result<Layout, BridgeAllocError> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(BridgeAllocError::InvalidPageSize(page_size));
    }
    let struct_align = std::mem::align_of::<DspBridge>();
    let align = page_size.max(struct_align);
    let size = std::mem::size_of::<DspBridge>();

    Layout::from_size_align(size, align)
        .map(|l| l.pad_to_align())
        .map_err(|e| BridgeAllocError::LayoutCalculationFailed(e.to_string()))
}

/// Allocates `DspBridge` using double-buffering with memory aligned and padded to `page_size`.
///
/// Applies `madvise(MADV_DONTFORK)` and `madvise(MADV_DONTDUMP)` separately to avoid Copy-on-Write
/// overhead on forks and exclude audio ringbuffers from core dumps.
///
/// Returns [`BridgeAllocError::AllocationFailed`] on allocator exhaustion and
/// [`BridgeAllocError::MisalignedAllocation`] if the returned address violates
/// `page_size`; the memory is released before the error is returned and the
/// bridge is never initialized in that case.
pub fn allocate_dsp_bridge_with_page_size(page_size: usize) -> Result<BridgeRef, BridgeAllocError> {
    let layout = calculate_bridge_layout(page_size)?;

    // SAFETY: `layout` has non-zero size (`DspBridge` is a non-ZST) and is validated
    // by `calculate_bridge_layout`; the returned pointer is checked for null below
    // before any dereference.
    let raw_ptr = unsafe { alloc(layout) as *mut DspBridge };
    if raw_ptr.is_null() {
        return Err(BridgeAllocError::AllocationFailed {
            size: layout.size(),
            align: layout.align(),
        });
    }

    let addr = raw_ptr as usize;
    if !addr.is_multiple_of(page_size) {
        // SAFETY: `raw_ptr` was returned by `alloc(layout)` above with this exact
        // layout and has not been initialized or shared, so it is released once here.
        unsafe { dealloc(raw_ptr as *mut u8, layout) };
        return Err(BridgeAllocError::MisalignedAllocation {
            addr,
            align: page_size,
        });
    }

    // SAFETY: `raw_ptr` points to freshly allocated, properly aligned and sized memory
    // (null and alignment checked above); all fields of `DspBridge` are initialized in place.
    unsafe {
        DspBridge::init_in_place(raw_ptr);
    }

    // SAFETY: `raw_ptr` was just initialized in place by `init_in_place`; the
    // returned reference is tied to the same live, uniquely owned allocation.
    let bridge_ptr = unsafe { BridgeRef::new(raw_ptr) };

    let bridge_void = raw_ptr as *mut libc::c_void;
    let bridge_size = layout.size();

    debug_assert_eq!(
        bridge_size % page_size,
        0,
        "Bridge allocation size must be a multiple of page size"
    );

    // SAFETY: `bridge_void`/`bridge_size` describe the live allocation owned by
    // this function for the whole call; `MADV_DONTFORK` is advisory and cannot
    // invalidate the mapping on failure.
    let ret = unsafe { libc::madvise(bridge_void, bridge_size, libc::MADV_DONTFORK) };
    if ret != 0 {
        let err = std::io::Error::last_os_error();
        log::warn!(
            "madvise(MADV_DONTFORK, addr={:p}, len={}) returned {} (errno: {}). \
             Buffer may be included in forks.",
            bridge_void,
            bridge_size,
            ret,
            err
        );
    }

    // SAFETY: `bridge_void`/`bridge_size` describe the live allocation owned by
    // this function for the whole call; `MADV_DONTDUMP` is advisory and cannot
    // invalidate the mapping on failure.
    let ret = unsafe { libc::madvise(bridge_void, bridge_size, libc::MADV_DONTDUMP) };
    if ret != 0 {
        let err = std::io::Error::last_os_error();
        log::warn!(
            "madvise(MADV_DONTDUMP, addr={:p}, len={}) returned {} (errno: {}). \
             Buffer may be included in core-dumps.",
            bridge_void,
            bridge_size,
            ret,
            err
        );
    }

    Ok(bridge_ptr)
}

/// Releases a `DspBridge` allocation created by
/// [`allocate_dsp_bridge_with_page_size`] with the same `page_size`.
///
/// Test-only companion to the production allocator: production keeps a single
/// process-lifetime bridge, while unit tests must return the 131 KiB mapping
/// deterministically instead of leaking one allocation per test.
///
/// Returns [`BridgeAllocError::InvalidPageSize`] when `page_size` cannot
/// reproduce the layout used at allocation time (a programming error in the
/// test); the caller must then not free the pointer with a different layout.
#[cfg(test)]
pub fn deallocate_dsp_bridge_with_page_size(
    ptr: BridgeRef,
    page_size: usize,
) -> Result<(), BridgeAllocError> {
    let layout = calculate_bridge_layout(page_size)?;
    // SAFETY: `ptr` was returned by `allocate_dsp_bridge_with_page_size` with
    // this same `page_size`, so `layout` matches the allocation exactly and the
    // pointer is still uniquely owned by the caller. Called once per allocation.
    unsafe {
        std::alloc::dealloc(ptr.as_ptr() as *mut u8, layout);
    }
    Ok(())
}

/// Allocates `DspBridge` with double-buffering using memory aligned and padded to the real system page size.
///
/// Page alignment is required for `libc::madvise` to succeed. Standard heap allocation
/// only guarantees the struct alignment (128 bytes), which causes `madvise` to fail with `EINVAL (errno 22)`.
///
/// The effective page size is obtained at runtime via `query_system_page_size()`. If discovery fails,
/// a diagnostic warning is logged and a safe fallback of 4096 bytes is used.
///
/// Allocation failures are returned as typed errors (`E5000`) so the caller can
/// shut the host down cleanly; this function never panics.
///
/// The allocated buffer has a `'static` lifetime matching the process duration
/// in the standalone PipeWire host binary.
pub fn try_allocate_dsp_bridge() -> Result<BridgeRef, BridgeAllocError> {
    let page_size = match query_system_page_size() {
        Ok(ps) => ps,
        Err(e) => {
            log::warn!(
                "[E2120 | PAGE_SIZE_QUERY_FAILED] Could not query system page size ({e}); falling back to 4096 bytes"
            );
            4096
        }
    };

    allocate_dsp_bridge_with_page_size(page_size)
}

#[cfg(test)]
#[path = "bridge_test.rs"]
mod tests;
