// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Expands a leading `~` in a user-supplied path against `home`.
///
/// Supported forms (a POSIX-shell subset; no `~user` lookup):
/// - `~`    → `home`;
/// - `~/x`  → `home/x`;
/// - `~user/..` → error: explicit user-home expansion is unsupported;
/// - a leading `~` with no `home` available → error requesting an absolute path;
/// - any other path is returned unchanged.
///
/// The function is pure (the `home` directory is injected) so the expansion
/// matrix is fully unit-testable without touching the process environment.
pub fn expand_user_path(raw: &str, home: Option<&OsStr>) -> Result<PathBuf, String> {
    if !raw.starts_with('~') {
        return Ok(PathBuf::from(raw));
    }

    // `~user` (tilde immediately followed by anything but a separator) is a
    // different feature (password-database lookup) that we deliberately do not
    // implement: fail with an actionable message instead of a literal `~user`.
    let rest = &raw[1..];
    if !(rest.is_empty() || rest.starts_with('/')) {
        return Err(format!(
            "Unsupported '~user' path expansion: '{raw}'. Use '~/' or an absolute path."
        ));
    }

    // An empty `HOME` is treated as unset: `Path::new("").join(tail)` would
    // otherwise produce a CWD-relative path and silently resolve `~/x` against
    // the current directory instead of failing with the documented error.
    let home = home.filter(|h| !h.is_empty()).ok_or_else(|| {
        "HOME is not set; use an absolute path instead of a '~' prefix.".to_string()
    })?;
    let home_path = Path::new(home);
    let tail = rest.trim_start_matches('/');
    if tail.is_empty() {
        Ok(home_path.to_path_buf())
    } else {
        Ok(home_path.join(tail))
    }
}

/// Validates that an explicitly provided input file exists and is a readable
/// regular file, returning its resolved absolute path on success.
///
/// `flag` is the spelling of the originating option (e.g. `--model`) and is
/// included in the error message so the user knows which argument is at fault.
pub fn validate_readable_file(flag: &str, path: &Path) -> Result<PathBuf, String> {
    // `absolute` makes the path absolute (relative to the CWD) without resolving
    // symlinks and without requiring the path to exist, so the error message
    // always shows the fully resolved location the user actually meant.
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(&abs).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!(
            "{flag}: file not found: '{}'. Check the path; '~' is only expanded at the start of the argument.",
            abs.display()
        ),
        _ => format!("{flag}: cannot access '{}': {e}", abs.display()),
    })?;
    if !meta.is_file() {
        return Err(format!(
            "{flag}: '{}' is not a regular file (a directory was given?).",
            abs.display()
        ));
    }
    std::fs::File::open(&abs)
        .map_err(|e| format!("{flag}: cannot read '{}': {e}", abs.display()))?;
    Ok(abs)
}

/// Resolves the capture output directory for `--record`.
///
/// Precedence (first match wins):
/// 1. an explicit `--record-dir` path;
/// 2. `$XDG_MUSIC_DIR/NAM-Audio-Pipe` when `XDG_MUSIC_DIR` is set and non-empty;
/// 3. `$HOME/Music/NAM-Audio-Pipe` when `HOME` is set and non-empty;
/// 4. the current working directory `cwd` — the returned `bool` is `true` to
///    signal this last-resort fallback so `main` can warn the user.
///
/// Pure (every environment value is injected), so the precedence matrix is
/// unit-testable without touching the process environment.
pub fn resolve_record_dir(
    explicit: Option<&Path>,
    xdg_music: Option<&OsStr>,
    home: Option<&OsStr>,
    cwd: &Path,
) -> (PathBuf, bool) {
    if let Some(dir) = explicit {
        return (dir.to_path_buf(), false);
    }
    if let Some(music) = xdg_music.filter(|v| !v.is_empty()) {
        return (Path::new(music).join("NAM-Audio-Pipe"), false);
    }
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        return (Path::new(home).join("Music").join("NAM-Audio-Pipe"), false);
    }
    (cwd.to_path_buf(), true)
}
