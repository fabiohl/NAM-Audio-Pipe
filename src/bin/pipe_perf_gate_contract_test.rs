// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;

#[test]
fn effective_hardware_class_maps_avx512_server_without_feature_to_c8i_avx2() {
    assert_eq!(
        effective_hardware_class_for(HardwareClass::X86Avx512Server, false),
        "x86_avx2_c8i"
    );
    assert_eq!(
        effective_hardware_class_for(HardwareClass::X86Avx512Server, true),
        "x86_avx512_server"
    );
    assert_eq!(
        effective_hardware_class_for(HardwareClass::X86Zen3Laptop, false),
        "x86_zen3_laptop"
    );
}

#[test]
fn versioned_perf_contracts_validate_cleanly() {
    let c8i = load_and_validate_contract(Path::new("docs/perf-contract_x86_avx2_c8i.json"))
        .expect("c8i contract must load");
    assert_eq!(c8i.provenance.hardware_class, "x86_avx2_c8i");
    assert_eq!(c8i.provenance.avx512_feature_active, Some(false));
    assert_eq!(c8i.envelopes.latency_floor_us, 0.05);

    let zen3 = load_and_validate_contract(Path::new("docs/perf-contract_x86_zen3_laptop.json"))
        .expect("zen3 contract must load");
    assert_eq!(zen3.provenance.hardware_class, "x86_zen3_laptop");
    assert!(!zen3.provenance.git_dirty);
    assert!(
        zen3.provenance
            .engine_commit
            .as_deref()
            .is_some_and(|sha| { sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) })
    );
    assert_eq!(zen3.provenance.engine_dirty, Some(false));
}

#[test]
fn effective_limit_scales_floor_by_batch_factor() {
    assert!((effective_limit_us(0.00096, 1.1, 0.05, 1) - 0.05096).abs() < 1e-12);
    let batched = effective_limit_us(0.00096, 1.1, 0.05, 64);
    assert!((batched - (0.00096 + 0.05 / 64.0)).abs() < 1e-12);
    assert!(0.005 > batched);
}

#[test]
fn dirty_baseline_provenance_is_rejected() {
    let mut prov = ContractProvenance {
        git_commit: "abc".into(),
        git_dirty: false,
        effective_isa: "x86-64-v3".into(),
        cpu_model: "test".into(),
        rustc: "rustc 1.100.1".into(),
        host_triple: "x86_64-unknown-linux-gnu".into(),
        cargo_profile: "bench".into(),
        hardware_class: "x86_zen3_laptop".into(),
        frequency_governor: "performance".into(),
        engine_backend: Some("AVX2".into()),
        avx512_feature_active: Some(false),
        engine_source: None,
        engine_version: None,
        engine_checksum: None,
        engine_commit: Some("0".repeat(40)),
        engine_dirty: Some(false),
    };
    assert_eq!(baseline_dirty_reason(&prov), None);
    prov.git_dirty = true;
    assert_eq!(baseline_dirty_reason(&prov), Some("baseline_git_dirty"));
    prov.git_dirty = false;
    prov.engine_dirty = Some(true);
    assert_eq!(baseline_dirty_reason(&prov), Some("baseline_engine_dirty"));
}

#[test]
fn crates_io_engine_provenance_reports_version_and_checksum_without_unknown_commit() {
    use nam_audio_pipe::receipt::build::EngineProvenance;

    let legacy_prov = ContractProvenance {
        git_commit: "abc".into(),
        git_dirty: false,
        effective_isa: "x86-64-v3".into(),
        cpu_model: "test".into(),
        rustc: "rustc 1.100.1".into(),
        host_triple: "x86_64-unknown-linux-gnu".into(),
        cargo_profile: "bench".into(),
        hardware_class: "x86_zen3_laptop".into(),
        frequency_governor: "performance".into(),
        engine_backend: Some("AVX2".into()),
        avx512_feature_active: Some(false),
        engine_source: None,
        engine_version: None,
        engine_checksum: None,
        engine_commit: Some("f".repeat(40)),
        engine_dirty: Some(false),
    };
    let engine = EngineProvenance {
        dependency_type: "crates.io".into(),
        version: "5.0.0".into(),
        checksum: Some("2c6ab3e44738c5da".into()),
        resolved_commit: None,
        resolved_dirty: None,
        pinned_commit: None,
    };

    let lines = format_engine_provenance_lines(&legacy_prov, &engine);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("engine_source=crates.io") && l.contains("engine_version=5.0.0")),
        "expected crates.io source and version: {lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("engine_source_transition")),
        "expected transition warning against legacy git baseline: {lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("engine_commit=unknown")),
        "must not emit misleading engine_commit=unknown for crates.io: {lines:?}"
    );

    let mut current_prov = legacy_prov;
    current_prov.engine_source = Some("crates.io".into());
    current_prov.engine_version = Some("5.0.0".into());
    current_prov.engine_checksum = Some("2c6ab3e44738c5da".into());
    let clean = format_engine_provenance_lines(&current_prov, &engine);
    assert_eq!(
        clean.len(),
        1,
        "matching crates.io baseline emits no warnings: {clean:?}"
    );
}
