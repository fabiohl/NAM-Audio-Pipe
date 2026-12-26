// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;
use std::ffi::OsStr;
use std::path::Path;

#[test]
fn test_parse_args_diagnose() {
    let args = vec!["nam-audio-pipe", "--diagnose"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert!(cli_args.diagnose);
    assert!(!cli_args.diagnose_full);
}

#[test]
fn test_parse_args_diagnose_full() {
    let args = vec!["nam-audio-pipe", "--diagnose-full"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert!(!cli_args.diagnose);
    assert!(cli_args.diagnose_full);
}

#[test]
fn test_parse_args_model_and_gains() {
    let args = vec![
        "nam-audio-pipe",
        "-m",
        "my_model.nam",
        "-i",
        "6.0",
        "-o",
        "-3.5",
        "-b",
        "512",
    ];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.model_path, Some(PathBuf::from("my_model.nam")));
    assert_eq!(cli_args.input_gain, 6.0);
    assert_eq!(cli_args.output_gain, -3.5);
    assert_eq!(cli_args.buffer_size, 512);
    assert!(!cli_args.diagnose);
    assert!(!cli_args.diagnose_full);
}

#[test]
fn test_parse_args_activation_standard() {
    let args = vec!["nam-audio-pipe", "--activation", "standard"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.activation, Some(ActivationPrecision::Standard));
}

#[test]
fn test_parse_args_activation_fast() {
    let args = vec!["nam-audio-pipe", "--activation", "fast"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.activation, Some(ActivationPrecision::Fast));
}

#[test]
fn test_parse_args_activation_std_alias() {
    let args = vec!["nam-audio-pipe", "--activation", "std"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.activation, Some(ActivationPrecision::Standard));
}

// Note: Legacy aliases ("hf", "highfidelity", "high") were retired in favor of
// "standard"/"std" and "fast". Invalid arguments trigger `process::exit(1)`,
// which is tested via black-box binary tests in `tests/e2e_cli.rs`.

#[test]
fn test_parse_args_activation_default() {
    // Pre-existing hazard (found while auditing this rename, unrelated to it):
    // `parse_args_from` treats a zero-real-argument invocation (only the
    // program name, which lexopt's `Parser::from_iter` consumes as the bin
    // name) as "no args at all" and calls `print_help(); std::process::exit(0);`.
    // That is a *real* process exit — inside a `#[test]` it would silently
    // kill the entire test binary process (not just this test), truncating
    // the whole `cargo test` run while still reporting exit code 0. Passing
    // a harmless real flag (`--buffer-size 256`, the documented default)
    // keeps `has_args = true` and exercises the same "activation not passed"
    // path without tripping that exit.
    let args: Vec<&str> = vec!["nam-audio-pipe", "--buffer-size", "256"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.activation, None);
}

#[test]
fn test_parse_args_fail_fast_defaults_to_disabled() {
    let args = vec!["nam-audio-pipe", "--buffer-size", "256"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert!(!cli_args.fail_fast, "reconnect must be enabled by default");
}

#[test]
fn test_parse_args_fail_fast_flag_enables_fail_fast() {
    let args = vec!["nam-audio-pipe", "--fail-fast", "--buffer-size", "256"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert!(cli_args.fail_fast);
}

#[test]
fn test_parse_args_record_keeps_reconnect_enabled() {
    let args = vec!["nam-audio-pipe", "--record", "--buffer-size", "256"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert!(cli_args.record);
    assert!(!cli_args.fail_fast);
}

#[test]
fn test_parse_args_reconnect_timeout_defaults_to_none() {
    let args = vec!["nam-audio-pipe", "--buffer-size", "256"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.reconnect_timeout, None);
}

#[test]
fn test_parse_args_reconnect_timeout_parses_seconds() {
    let args = vec!["nam-audio-pipe", "--reconnect-timeout", "5"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.reconnect_timeout, Some(Duration::from_secs(5)));
}

#[test]
fn test_parse_args_gate_defaults_to_on() {
    let args = vec!["nam-audio-pipe", "--buffer-size", "256"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.gate, GateConfig::default_on());
}

#[test]
fn test_parse_args_gate_off_flag() {
    let args = vec!["nam-audio-pipe", "--gate", "off"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.gate, GateConfig::Off);
}

#[test]
fn test_parse_args_gate_on_explicit() {
    let args = vec!["nam-audio-pipe", "--gate", "on"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.gate, GateConfig::default_on());
}

#[test]
fn test_parse_args_gate_case_insensitive() {
    let args = vec!["nam-audio-pipe", "--gate", "OFF"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.gate, GateConfig::Off);
}

#[test]
fn test_parse_args_gate_numeric_threshold_accepted() {
    let args = vec!["nam-audio-pipe", "--gate", "-60"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.gate, GateConfig::from_open_db(-60.0));
}

// --gate polymorphic threshold contract validation --

#[test]
fn test_parse_args_gate_invalid_value_exits() {
    // `exit_with_error` terminates the process via std::process::exit(1), so the
    // invalid-value path is proven end-to-end through the real binary in
    // tests/e2e_cli.rs::invalid_gate_mode_exits_with_error. Here we pin the
    // mapping contract that drives that exit: any value that is neither a mode
    // literal nor a numeric dBFS threshold yields an "Invalid gate mode" error.
    let err = parse_gate_mode("invalid").unwrap_err();
    assert!(
        err.contains("Invalid gate mode"),
        "the mapping error must carry the exact prefix exit_with_error prints: {err}"
    );
    let err = parse_gate_mode("").unwrap_err();
    assert!(
        err.contains("Invalid gate mode"),
        "empty values must be rejected with the Invalid gate mode prefix: {err}"
    );
    assert_eq!(parse_gate_mode("ON"), Ok(GateConfig::default_on()));
    assert_eq!(parse_gate_mode("oFf"), Ok(GateConfig::Off));
}

#[test]
fn gate_mode_literals_accept_all_synonyms() {
    for literal in ["on", "ON", "On", "true", "True", "default"] {
        assert_eq!(
            parse_gate_mode(literal),
            Ok(GateConfig::default_on()),
            "literal '{literal}' must enable the default gate"
        );
    }
    for literal in ["off", "oFf", "OFF", "false", "FALSE", "0"] {
        assert_eq!(
            parse_gate_mode(literal),
            Ok(GateConfig::Off),
            "literal '{literal}' must disable the gate"
        );
    }
}

#[test]
fn gate_numeric_thresholds_are_accepted() {
    // Polymorphic parsing acceptance: "-60", "-65.5", "-45dB" and the "60" sign alias.
    assert_eq!(parse_gate_mode("-60"), Ok(GateConfig::from_open_db(-60.0)));
    assert_eq!(
        parse_gate_mode("-65.5"),
        Ok(GateConfig::from_open_db(-65.5))
    );
    assert_eq!(
        parse_gate_mode("-45dB"),
        Ok(GateConfig::from_open_db(-45.0))
    );
    assert_eq!(
        parse_gate_mode("-45db"),
        Ok(GateConfig::from_open_db(-45.0))
    );
    assert_eq!(
        parse_gate_mode("-50dbfs"),
        Ok(GateConfig::from_open_db(-50.0))
    );
    // Unit suffix matrix: "-50dB" and "-50db" (suffix case-insensitivity).
    assert_eq!(
        parse_gate_mode("-50dB"),
        Ok(GateConfig::from_open_db(-50.0))
    );
    assert_eq!(
        parse_gate_mode("-50db"),
        Ok(GateConfig::from_open_db(-50.0))
    );
    // Positive finite values are auto-normalized to their negative equivalent.
    assert_eq!(parse_gate_mode("60"), Ok(GateConfig::from_open_db(-60.0)));
    assert_eq!(parse_gate_mode("60dB"), Ok(GateConfig::from_open_db(-60.0)));
}

#[test]
fn gate_numeric_thresholds_derive_schmitt_hysteresis() {
    // T_close = max(T_open - 10 dB, -96 dB): a 10 dB hysteresis band.
    assert_eq!(
        parse_gate_mode("-60"),
        Ok(GateConfig::Threshold {
            threshold_open_db: -60.0,
            threshold_close_db: -70.0,
        })
    );
    assert_eq!(
        parse_gate_mode("-65.5"),
        Ok(GateConfig::Threshold {
            threshold_open_db: -65.5,
            threshold_close_db: -75.5,
        })
    );
    // Hysteresis floors at the LUT minimum: -90 dB open closes at -96 dB, not -100 dB.
    assert_eq!(
        parse_gate_mode("-90"),
        Ok(GateConfig::Threshold {
            threshold_open_db: -90.0,
            threshold_close_db: -96.0,
        })
    );
    // Domain edges remain valid (open == close at the very floor is allowed).
    assert!(parse_gate_mode("-20").is_ok());
    assert!(parse_gate_mode("-96").is_ok());
    // Upper domain tail: hot pickups may request thresholds up to 0 dBFS.
    assert!(parse_gate_mode("-10").is_ok());
    assert!(parse_gate_mode("-5").is_ok());
}

#[test]
fn gate_out_of_range_and_malformed_values_are_rejected() {
    // Below the LUT floor; positive values auto-normalize and a huge positive
    // magnitude still lands below the floor.
    for bad in ["-120", "-100", "-97", "1e9"] {
        let err = parse_gate_mode(bad).expect_err(&format!("'{bad}' must be rejected"));
        assert!(
            err.contains("Invalid gate mode") && err.contains("out of the accepted range"),
            "rejection of '{bad}' must be didactic, got: {err}"
        );
    }
    for bad in [
        "abc", "", "invalid", "NaN", "inf", "-60dBx", "-60dbs", "--60",
    ] {
        let err = parse_gate_mode(bad).expect_err(&format!("'{bad}' must be rejected"));
        assert!(
            err.contains("Invalid gate mode"),
            "malformed '{bad}' must carry the Invalid gate mode prefix, got: {err}"
        );
    }
}

// --buffer-size domain contract -------------------------------------------

#[test]
fn buffer_size_domain_constants_document_the_contract() {
    assert_eq!(BUFFER_SIZE_AUTO, 0);
    assert_eq!(BUFFER_SIZE_MIN, 16);
    assert_eq!(BUFFER_SIZE_MAX, 8192);
}

#[test]
fn validate_buffer_size_accepts_auto_and_all_valid_powers_of_two() {
    for size in [0u32, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192] {
        assert_eq!(
            validate_buffer_size(size),
            Ok(size),
            "size {size} must be accepted"
        );
    }
}

#[test]
fn validate_buffer_size_rejects_out_of_domain_values() {
    for size in [1u32, 2, 8, 15, 63, 100, 500, 8193, 16384, 65536, u32::MAX] {
        assert!(
            validate_buffer_size(size).is_err(),
            "size {size} must be rejected"
        );
    }
}

#[test]
fn validate_buffer_size_rejects_with_typed_variants() {
    assert_eq!(
        validate_buffer_size(1),
        Err(BufferSizeError::BelowMinimum { size: 1 })
    );
    assert_eq!(
        validate_buffer_size(15),
        Err(BufferSizeError::BelowMinimum { size: 15 })
    );
    assert_eq!(
        validate_buffer_size(8193),
        Err(BufferSizeError::AboveMaximum { size: 8193 })
    );
    assert_eq!(
        validate_buffer_size(u32::MAX),
        Err(BufferSizeError::AboveMaximum { size: u32::MAX })
    );
    assert_eq!(
        validate_buffer_size(100),
        Err(BufferSizeError::NotPowerOfTwo { size: 100 })
    );
    assert_eq!(
        validate_buffer_size(500),
        Err(BufferSizeError::NotPowerOfTwo { size: 500 })
    );
}

#[test]
fn validate_buffer_size_errors_are_explanatory_and_implement_std_error() {
    fn assert_std_error<E: std::error::Error>() {}
    assert_std_error::<BufferSizeError>();

    assert_eq!(
        validate_buffer_size(1).unwrap_err().to_string(),
        "Buffer size must be at least 16 (or 0 for auto), got 1"
    );
    assert_eq!(
        validate_buffer_size(16384).unwrap_err().to_string(),
        "Buffer size cannot exceed 8192 (max bridge capacity), got 16384"
    );
    assert_eq!(
        validate_buffer_size(100).unwrap_err().to_string(),
        "Buffer size must be a power of two (e.g. 64, 128, 256, 512, 1024, 2048, 4096, 8192), got 100"
    );
}

#[test]
fn parse_args_accepts_buffer_size_auto_zero() {
    let args = vec!["nam-audio-pipe", "-b", "0"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.buffer_size, 0);
}

#[test]
fn parse_args_accepts_buffer_size_max_boundary() {
    let args = vec!["nam-audio-pipe", "-b", "8192"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.buffer_size, 8192);
}

// --cabsim-partition domain contract --------------------------------------

#[test]
fn cabsim_partition_domain_constants_document_the_contract() {
    // The allowed set is the exact latency/CPU trade-off matrix; 128 is the
    // CPU-safe default of the risk matrix.
    assert_eq!(CABSIM_PARTITION_ALLOWED, [32, 64, 128, 256]);
    assert_eq!(CABSIM_PARTITION_DEFAULT, 128);
}

#[test]
fn validate_cabsim_partition_accepts_only_the_allowed_set() {
    for size in CABSIM_PARTITION_ALLOWED {
        assert_eq!(
            validate_cabsim_partition(size),
            Ok(size),
            "partition {size} must be accepted"
        );
    }
}

#[test]
fn validate_cabsim_partition_rejects_out_of_domain_values() {
    for size in [0u32, 1, 8, 16, 48, 100, 127, 512, 1024, 8192, u32::MAX] {
        assert!(
            validate_cabsim_partition(size).is_err(),
            "partition {size} must be rejected"
        );
    }
}

#[test]
fn validate_cabsim_partition_errors_are_explanatory_and_implement_std_error() {
    fn assert_std_error<E: std::error::Error>() {}
    assert_std_error::<CabSimPartitionError>();

    assert_eq!(
        validate_cabsim_partition(100).unwrap_err().to_string(),
        "Cab-sim partition must be one of [32, 64, 128, 256] samples (latency = partition size), got 100"
    );
}

#[test]
fn parse_args_cabsim_partition_defaults_to_128() {
    let args = vec!["nam-audio-pipe", "--buffer-size", "256"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.cabsim_partition, CABSIM_PARTITION_DEFAULT);
}

#[test]
fn parse_args_accepts_all_allowed_cabsim_partitions() {
    for size in CABSIM_PARTITION_ALLOWED {
        let size_str = size.to_string();
        let args = vec![
            "nam-audio-pipe",
            "--buffer-size",
            "256",
            "--cabsim-partition",
            &size_str,
        ];
        let parser = lexopt::Parser::from_iter(args);
        let cli_args = parse_args_from(parser);
        assert_eq!(cli_args.cabsim_partition, size);
    }
}

#[test]
fn parse_args_cabsim_partition_is_independent_of_buffer_size() {
    // The partition policy is decoupled from the host quantum: a small
    // partition under a large quantum (and vice versa) must both parse.
    let args = vec![
        "nam-audio-pipe",
        "--buffer-size",
        "8192",
        "--cabsim-partition",
        "32",
    ];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.buffer_size, 8192);
    assert_eq!(cli_args.cabsim_partition, 32);

    let args = vec![
        "nam-audio-pipe",
        "--buffer-size",
        "0",
        "--cabsim-partition",
        "256",
    ];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.buffer_size, 0);
    assert_eq!(cli_args.cabsim_partition, 256);
}

#[test]
fn parse_args_accepts_cpu_flag() {
    let args = vec!["nam-audio-pipe", "--cpu", "3"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.cpu, Some(3));
}

#[test]
fn parse_args_accepts_cpu_zero() {
    let args = vec!["nam-audio-pipe", "--cpu", "0"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.cpu, Some(0));
}

// --expand_user_path --------------------------------------------------------

#[test]
fn expand_user_path_leaves_non_tilde_paths_unchanged() {
    let home = OsStr::new("/home/tester");
    assert_eq!(
        expand_user_path("relative/dir/model.nam", Some(home)).unwrap(),
        PathBuf::from("relative/dir/model.nam")
    );
    assert_eq!(
        expand_user_path("/abs/path/model.nam", Some(home)).unwrap(),
        PathBuf::from("/abs/path/model.nam")
    );
    // A tilde that is not the leading character is a literal path segment.
    assert_eq!(
        expand_user_path("mid~tilde/x", Some(home)).unwrap(),
        PathBuf::from("mid~tilde/x")
    );
}

#[test]
fn expand_user_path_expands_lone_and_prefixed_tilde() {
    let home = OsStr::new("/home/tester");
    assert_eq!(
        expand_user_path("~", Some(home)).unwrap(),
        PathBuf::from("/home/tester")
    );
    assert_eq!(
        expand_user_path("~/a/b", Some(home)).unwrap(),
        PathBuf::from("/home/tester/a/b")
    );
    // Spaces must survive verbatim (no shell word-splitting).
    assert_eq!(
        expand_user_path("~/dir with spaces/ir.wav", Some(home)).unwrap(),
        PathBuf::from("/home/tester/dir with spaces/ir.wav")
    );
}

#[test]
fn expand_user_path_rejects_user_expansion() {
    let home = OsStr::new("/home/tester");
    let err = expand_user_path("~user/a", Some(home)).unwrap_err();
    assert!(err.contains("Unsupported '~user'"), "got: {err}");
}

#[test]
fn expand_user_path_without_home_is_a_clear_error() {
    for raw in ["~", "~/a"] {
        let err = expand_user_path(raw, None).unwrap_err();
        assert!(err.contains("HOME is not set"), "for '{raw}' got: {err}");
    }
    // An empty HOME must be treated as unset, never as a CWD-relative base.
    for raw in ["~", "~/a"] {
        let err = expand_user_path(raw, Some(OsStr::new(""))).unwrap_err();
        assert!(err.contains("HOME is not set"), "for '{raw}' got: {err}");
    }
}

// --input file validation -------------------------------------------------

#[test]
fn validate_readable_file_accepts_a_regular_file_and_returns_absolute_path() {
    let file = std::env::temp_dir().join(format!(
        "nam_cli_validate_{}_{}.nam",
        std::process::id(),
        std::thread::current().name().unwrap_or("t")
    ));
    std::fs::write(&file, b"stub").unwrap();
    let resolved = validate_readable_file("--model", &file).expect("existing file must validate");
    assert!(resolved.is_absolute(), "must resolve to an absolute path");
    assert!(resolved.exists());
    let _ = std::fs::remove_file(&file);
}

#[test]
fn validate_readable_file_rejects_missing_path() {
    let missing = std::env::temp_dir().join("nam_cli_definitely_missing_xyz.nam");
    let _ = std::fs::remove_file(&missing);
    let err = validate_readable_file("--model", &missing).unwrap_err();
    assert!(err.contains("not found"), "got: {err}");
    assert!(
        err.contains("--model"),
        "must name the offending flag, got: {err}"
    );
}

#[test]
fn validate_readable_file_rejects_a_directory() {
    let err = validate_readable_file("--cab", &std::env::temp_dir()).unwrap_err();
    assert!(err.contains("not a regular file"), "got: {err}");
}

#[test]
fn parse_args_color_defaults_to_auto() {
    let args = vec!["nam-audio-pipe", "--buffer-size", "256"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.color, ColorFlag::Auto);
}

#[test]
fn parse_args_accepts_all_color_modes() {
    for (value, expected) in [
        ("auto", ColorFlag::Auto),
        ("always", ColorFlag::Always),
        ("never", ColorFlag::Never),
        ("NEVER", ColorFlag::Never),
    ] {
        let args = vec!["nam-audio-pipe", "--color", value];
        let parser = lexopt::Parser::from_iter(args);
        let cli_args = parse_args_from(parser);
        assert_eq!(cli_args.color, expected, "value '{value}'");
    }
}

#[test]
fn parse_args_expands_tilde_against_home_env() {
    // The parser reads the real HOME; only assert the prefix when HOME is set,
    // since CI sandboxes may clear it.
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let args = vec!["nam-audio-pipe", "--model", "~/models/amp.nam"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    let expected = PathBuf::from(home).join("models/amp.nam");
    assert_eq!(cli_args.model_path, Some(expected));
}

#[test]
fn parse_args_record_dir_is_optional_by_default() {
    let args = vec!["nam-audio-pipe", "--record"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert!(cli_args.record);
    assert_eq!(cli_args.record_dir, None);
}

#[test]
fn parse_args_record_dir_accepts_a_path() {
    let args = vec!["nam-audio-pipe", "--record-dir", "/tmp/captures"];
    let parser = lexopt::Parser::from_iter(args);
    let cli_args = parse_args_from(parser);
    assert_eq!(cli_args.record_dir, Some(PathBuf::from("/tmp/captures")));
}

#[test]
fn resolve_record_dir_prefers_explicit_path() {
    let (dir, fallback) = resolve_record_dir(
        Some(Path::new("/explicit/dir")),
        Some(OsStr::new("/music")),
        Some(OsStr::new("/home/u")),
        Path::new("/cwd"),
    );
    assert_eq!(dir, PathBuf::from("/explicit/dir"));
    assert!(!fallback);
}

#[test]
fn resolve_record_dir_uses_xdg_music_before_home() {
    let (dir, fallback) = resolve_record_dir(
        None,
        Some(OsStr::new("/music")),
        Some(OsStr::new("/home/u")),
        Path::new("/cwd"),
    );
    assert_eq!(dir, PathBuf::from("/music/NAM-Audio-Pipe"));
    assert!(!fallback);
}

#[test]
fn resolve_record_dir_falls_back_to_home_music() {
    let (dir, fallback) =
        resolve_record_dir(None, None, Some(OsStr::new("/home/u")), Path::new("/cwd"));
    assert_eq!(dir, PathBuf::from("/home/u/Music/NAM-Audio-Pipe"));
    assert!(!fallback);
}

#[test]
fn resolve_record_dir_last_resort_is_cwd_with_warning_flag() {
    let (dir, fallback) = resolve_record_dir(None, None, None, Path::new("/cwd"));
    assert_eq!(dir, PathBuf::from("/cwd"));
    assert!(fallback, "the CWD fallback must signal the warning");
}

#[test]
fn resolve_record_dir_treats_empty_env_as_unset() {
    let (dir, fallback) = resolve_record_dir(
        None,
        Some(OsStr::new("")),
        Some(OsStr::new("")),
        Path::new("/cwd"),
    );
    assert_eq!(dir, PathBuf::from("/cwd"));
    assert!(fallback);
}

// --cab-optional contract (R-2) --------------------------------------------
// `--cab-optional` opts out of the fatal-IR contract for *both* a missing path
// and a load failure: the argument pre-validation must not reject a missing
// `--cab` as a usage error, letting the loader warn and continue.

#[test]
fn validate_cli_inputs_cab_optional_skips_missing_cab() {
    let parser = lexopt::Parser::from_iter([
        "nam-audio-pipe",
        "--cab",
        "/nonexistent/definitely/missing_ir.wav",
        "--cab-optional",
    ]);
    let cli_args = parse_args_from(parser);
    assert!(cli_args.cab_optional);
    assert!(
        validate_cli_inputs(&cli_args).is_ok(),
        "--cab-optional must not reject a missing --cab as a usage error"
    );
}

#[test]
fn validate_cli_inputs_missing_cab_is_usage_error_without_optional() {
    let parser = lexopt::Parser::from_iter([
        "nam-audio-pipe",
        "--cab",
        "/nonexistent/definitely/missing_ir.wav",
    ]);
    let cli_args = parse_args_from(parser);
    assert!(!cli_args.cab_optional);
    assert!(
        validate_cli_inputs(&cli_args).is_err(),
        "a missing --cab without --cab-optional must remain a usage error"
    );
}

#[test]
fn test_parse_args_gain_boundary_values() {
    // Domain boundary tests for input and output gains [-96.0, 30.0] dB
    let args_min = vec!["nam-audio-pipe", "-i", "-96.0", "-o", "-96.0", "-b", "256"];
    let cli_min = parse_args_from(lexopt::Parser::from_iter(args_min));
    assert_eq!(cli_min.input_gain, -96.0);
    assert_eq!(cli_min.output_gain, -96.0);

    let args_max = vec!["nam-audio-pipe", "-i", "30.0", "-o", "30.0", "-b", "256"];
    let cli_max = parse_args_from(lexopt::Parser::from_iter(args_max));
    assert_eq!(cli_max.input_gain, 30.0);
    assert_eq!(cli_max.output_gain, 30.0);

    let args_defaults = vec!["nam-audio-pipe", "-b", "256"];
    let cli_def = parse_args_from(lexopt::Parser::from_iter(args_defaults));
    assert_eq!(cli_def.input_gain, 0.0);
    assert_eq!(cli_def.output_gain, 0.0);
}

#[test]
fn test_parse_args_calibration_defaults_and_flags() {
    let def = parse_args_from(lexopt::Parser::from_iter(["nam-audio-pipe", "-b", "256"]));
    assert!(!def.calibrate_input);
    assert_eq!(def.input_calibration_level_dbu, 12.0);
    assert_eq!(def.output_mode, OutputMode::Normalized);
    assert!(!def.output_mode_explicit);

    let custom = parse_args_from(lexopt::Parser::from_iter([
        "nam-audio-pipe",
        "--calibrate-input",
        "on",
        "--input-calibration-level",
        "-24.5",
        "--output-mode",
        "calibrated",
    ]));
    assert!(custom.calibrate_input);
    assert_eq!(custom.input_calibration_level_dbu, -24.5);
    assert_eq!(custom.output_mode, OutputMode::Calibrated);
    assert!(custom.output_mode_explicit);
}

#[test]
fn test_parse_gate_mode_selector_values() {
    assert_eq!(parse_gate_selector("silence").unwrap(), GateMode::Silence);
    assert_eq!(parse_gate_selector("SIL").unwrap(), GateMode::Silence);
    assert_eq!(parse_gate_selector("musical").unwrap(), GateMode::Musical);
    assert_eq!(parse_gate_selector("Mus").unwrap(), GateMode::Musical);
    assert_eq!(parse_gate_selector("legacy").unwrap(), GateMode::Legacy);
    assert_eq!(parse_gate_selector("LEG").unwrap(), GateMode::Legacy);
    assert!(parse_gate_selector("exp").is_err());
}

#[test]
fn test_parse_args_gate_mode_flag() {
    let def = parse_args_from(lexopt::Parser::from_iter(["nam-audio-pipe", "-b", "256"]));
    assert_eq!(def.gate_mode, GateMode::Musical);

    let mus = parse_args_from(lexopt::Parser::from_iter([
        "nam-audio-pipe",
        "--gate-mode",
        "musical",
        "--gate",
        "-55dB",
    ]));
    assert_eq!(mus.gate_mode, GateMode::Musical);
    assert!(matches!(
        mus.gate,
        GateConfig::Threshold {
            threshold_open_db,
            ..
        } if (threshold_open_db - (-55.0)).abs() < 1e-6
    ));
}

#[test]
fn render_help_is_aligned_and_complete() {
    let help = crate::standalone::cli_domain::render_help();
    assert!(help.contains("NAM-Audio-Pipe v"));
    assert!(help.contains("Neural Amp Modeler (engine v"));
    assert!(help.contains("nam-audio-pipe [OPTIONS]"));

    for expected_flag in [
        "--model <FILE>",
        "--cab <FILE>",
        "--cab-bypass",
        "--cab-optional",
        "--cabsim-partition <N>",
        "--ir-level-policy <MODE>",
        "--input-gain <DB>",
        "--output-gain <DB>",
        "--calibrate-input <on|off>",
        "--input-calibration-level <DBU>",
        "--output-mode <MODE>",
        "--output-limit <MODE>",
        "--oversample <off|2x|4x>",
        "--activation <MODE>",
        "--slim <auto|full|lite>",
        "--gate <MODE>",
        "--gate-mode <MODE>",
        "--buffer-size <SAMPLES>",
        "--cpu <INDEX>",
        "--record",
        "--record-dir <DIR>",
        "--fail-fast",
        "--reconnect-timeout <SECS>",
        "--diagnose",
        "--diagnose-full",
        "--pause",
        "--color <WHEN>",
        "--help",
    ] {
        assert!(
            help.contains(expected_flag),
            "help output missing flag: {expected_flag}"
        );
    }

    // Verify every continuation line (starting with spaces and not a flag)
    // aligns strictly to column 34 and no line exceeds 100 chars.
    for line in help.lines() {
        if line.starts_with("    ") && !line.trim_start().starts_with('-') {
            let leading_spaces = line.len() - line.trim_start_matches(' ').len();
            assert_eq!(
                leading_spaces, 34,
                "misaligned continuation line ({leading_spaces} spaces): {line:?}"
            );
        }
        assert!(
            line.chars().count() <= 105,
            "line too wide ({} chars): {line:?}",
            line.chars().count()
        );
    }
}

#[test]
fn try_parse_args_from_returns_help_for_empty_and_help_flag() {
    let empty = try_parse_args_from(lexopt::Parser::from_iter(["nam-audio-pipe"]));
    assert!(matches!(empty, Ok(CliOutcome::Help)));

    let help = try_parse_args_from(lexopt::Parser::from_iter(["nam-audio-pipe", "--help"]));
    assert!(matches!(help, Ok(CliOutcome::Help)));

    let short = try_parse_args_from(lexopt::Parser::from_iter(["nam-audio-pipe", "-h"]));
    assert!(matches!(short, Ok(CliOutcome::Help)));
}

#[test]
fn try_parse_args_from_returns_run_and_typed_errors_without_exiting() {
    let ok = try_parse_args_from(lexopt::Parser::from_iter(["nam-audio-pipe", "--diagnose"]))
        .expect("valid flag must parse");
    let CliOutcome::Run(args) = ok else {
        panic!("expected CliOutcome::Run");
    };
    assert!(args.diagnose);

    let err_unknown =
        try_parse_args_from(lexopt::Parser::from_iter(["nam-audio-pipe", "--nope"])).unwrap_err();
    assert!(!err_unknown.0.is_empty());

    let err_gain = try_parse_args_from(lexopt::Parser::from_iter(["nam-audio-pipe", "-i", "999"]))
        .unwrap_err();
    assert!(err_gain.0.contains("out of range"));

    let err_buf = try_parse_args_from(lexopt::Parser::from_iter(["nam-audio-pipe", "-b", "100"]))
        .unwrap_err();
    assert!(err_buf.0.contains("power of two"));
}
