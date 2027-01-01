// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Fixed-size, zero-allocation log record carried across the PipeWire RT SPSC ring.

use pipewire::spa::sys::spa_log_level;
use std::ffi::c_char;

/// Upper bound of the `file` field; longer paths truncate.
pub(super) const FILE_CAP: usize = 48;

/// Upper bound of the `topic` field; longer names truncate.
pub(super) const TOPIC_CAP: usize = 32;

/// Upper bound of the message body (msg ≤ 256).
pub(super) const MSG_CAP: usize = 256;

/// Compact captured log event transiting the SPSC ring.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RtLogRecord {
    /// Raw `spa_log_level` value as received (dispatch semantics preserved).
    pub(super) level: u32,
    /// Source line as received.
    pub(super) line: i32,
    /// Bytes of the decoded `file` field (valid UTF-8).
    file_len: u16,
    /// Bytes of the decoded topic text (valid UTF-8).
    topic_len: u16,
    /// Bytes of the message body (valid UTF-8).
    msg_len: u16,
    /// Copy of the file field (≤ [`FILE_CAP`], zero-padded tail).
    file: [u8; FILE_CAP],
    /// Copy of the topic text (≤ [`TOPIC_CAP`], zero-padded tail).
    topic: [u8; TOPIC_CAP],
    /// Copy of the message body (≤ [`MSG_CAP`], zero-padded tail). For an
    /// `rt_unformatted` record this is the raw format literal, not expanded.
    msg: [u8; MSG_CAP],
    /// `true` when the message came from the marked RT thread and must not be
    /// run through libc formatting; the drainer renders the marker.
    pub(super) rt_unformatted: bool,
}

impl RtLogRecord {
    /// Copies the already-decoded strings into fixed fields — zero
    /// allocation. Sources come from the handler's `str` decoders, so the
    /// drain side only re-validates defensively.
    pub(super) fn capture(
        level: spa_log_level,
        line: i32,
        file_str: &str,
        topic_str: &str,
        msg: &str,
    ) -> Self {
        let mut record = Self {
            level,
            line,
            file_len: 0,
            topic_len: 0,
            msg_len: 0,
            file: [0; FILE_CAP],
            topic: [0; TOPIC_CAP],
            msg: [0; MSG_CAP],
            rt_unformatted: false,
        };
        record.file_len = copy_bounded(&mut record.file, file_str);
        record.topic_len = copy_bounded(&mut record.topic, topic_str);
        record.msg_len = copy_bounded(&mut record.msg, msg);
        record
    }

    /// Captures a record directly from raw SPA log pointers on a marked RT
    /// thread using bounded byte loops (`copy_cstr_bounded`) for `topic`,
    /// `file`, and `fmt`. Zero `strlen`, zero libc formatting, zero UTF-8 scan
    /// on the audio thread (the off-RT drainer validates UTF-8 when rendering).
    ///
    /// # Safety
    ///
    /// When non-null, `topic`/`file`/`fmt` must point to valid NUL-terminated
    /// C strings for the duration of the call (PipeWire's SPA log contract).
    pub(super) unsafe fn capture_unformatted_ptrs(
        level: spa_log_level,
        line: i32,
        topic: *const pipewire::spa::sys::spa_log_topic,
        file: *const c_char,
        fmt: *const c_char,
    ) -> Option<Self> {
        if fmt.is_null() {
            return None;
        }
        let mut record = Self {
            level,
            line,
            file_len: 0,
            topic_len: 0,
            msg_len: 0,
            file: [0; FILE_CAP],
            topic: [0; TOPIC_CAP],
            msg: [0; MSG_CAP],
            rt_unformatted: true,
        };
        if !topic.is_null() {
            // SAFETY: caller guarantees valid `spa_log_topic` pointer.
            let topic_ptr = unsafe { (*topic).topic };
            if !topic_ptr.is_null() {
                // SAFETY: caller guarantees valid NUL-terminated string.
                record.topic_len = unsafe { copy_cstr_bounded(topic_ptr, &mut record.topic) };
            }
        }
        if file.is_null() {
            record.file_len = copy_bounded(&mut record.file, "<pipewire>");
        } else {
            // SAFETY: caller guarantees valid NUL-terminated string.
            record.file_len = unsafe { copy_cstr_bounded(file, &mut record.file) };
        }
        // SAFETY: documented precondition (valid NUL-terminated string).
        record.msg_len = unsafe { copy_cstr_bounded(fmt, &mut record.msg) };
        Some(record)
    }

    pub(super) fn file_str(&self) -> &str {
        let end = self.file_len.min(FILE_CAP as u16) as usize;
        std::str::from_utf8(&self.file[..end]).unwrap_or("<invalid>")
    }

    pub(super) fn topic_str(&self) -> &str {
        let end = self.topic_len.min(TOPIC_CAP as u16) as usize;
        std::str::from_utf8(&self.topic[..end]).unwrap_or("")
    }

    pub(super) fn msg_str(&self) -> &str {
        let end = self.msg_len.min(MSG_CAP as u16) as usize;
        std::str::from_utf8(&self.msg[..end]).unwrap_or("<non-utf8>")
    }
}

/// Copies a NUL-terminated C string into a fixed field without `strlen` or any
/// libc call, truncating at the capacity. Returns the stored length.
///
/// # Safety
///
/// `src` must be non-null and point at a valid NUL-terminated byte string.
#[inline]
unsafe fn copy_cstr_bounded(src: *const c_char, dst: &mut [u8]) -> u16 {
    let mut n = 0usize;
    while n < dst.len() {
        // SAFETY: the caller guarantees a valid NUL-terminated string; the
        // loop stops at the terminator before reading past it.
        let byte = unsafe { *src.cast::<u8>().add(n) };
        if byte == 0 {
            break;
        }
        dst[n] = byte;
        n += 1;
    }
    n as u16
}

/// Copies `src` bytes into a fixed field, truncating; returns the stored
/// length. Zero allocation, no locks.
#[inline]
fn copy_bounded(dst: &mut [u8], src: &str) -> u16 {
    let src_bytes = src.as_bytes();
    let n = src_bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&src_bytes[..n]);
    n as u16
}
