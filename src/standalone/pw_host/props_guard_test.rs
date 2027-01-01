// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;
use crate::standalone::pw_host::output_pw::SpaPodStorage;
use pw::spa::pod::{
    Object, Pod, Property, PropertyFlags, Value, ValueArray, serialize::PodSerializer,
};
use std::io::Cursor;

fn build_props_pod(storage: &mut SpaPodStorage<1024>, properties: Vec<Property>) -> &Pod {
    let obj = Value::Object(Object {
        type_: pw::spa::sys::SPA_TYPE_OBJECT_Props,
        id: pw::spa::param::ParamType::Props.as_raw(),
        properties,
    });
    let bytes = PodSerializer::serialize(Cursor::new(Vec::new()), &obj)
        .expect("serialize Props POD")
        .0
        .into_inner();
    assert!(bytes.len() <= storage.as_slice().len());
    storage.as_mut_slice()[..bytes.len()].copy_from_slice(&bytes);
    Pod::from_bytes(&storage.as_slice()[..bytes.len()]).expect("valid Props POD")
}

fn prop(key: u32, value: Value) -> Property {
    Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    }
}

#[test]
fn unity_props_pod_reports_no_deviation() {
    let mut storage = SpaPodStorage::new();
    let pod = build_props_pod(
        &mut storage,
        vec![
            prop(pw::spa::sys::SPA_PROP_volume, Value::Float(1.0)),
            prop(pw::spa::sys::SPA_PROP_mute, Value::Bool(false)),
            prop(
                pw::spa::sys::SPA_PROP_channelVolumes,
                Value::ValueArray(ValueArray::Float(vec![1.0, 1.0])),
            ),
            prop(pw::spa::sys::SPA_PROP_softMute, Value::Bool(false)),
            prop(
                pw::spa::sys::SPA_PROP_softVolumes,
                Value::ValueArray(ValueArray::Float(vec![1.0, 1.0])),
            ),
        ],
    );
    assert_eq!(detect_props_deviation(pod), None);
}

#[test]
fn zero_scalar_volume_with_unity_channel_volumes_is_detected() {
    // Exact failure mode observed in live PipeWire: Props.volume=0.0 while
    // channelVolumes=[1.0, 1.0] and softVolumes=[1.0, 1.0].
    let mut storage = SpaPodStorage::new();
    let pod = build_props_pod(
        &mut storage,
        vec![
            prop(pw::spa::sys::SPA_PROP_volume, Value::Float(0.0)),
            prop(pw::spa::sys::SPA_PROP_mute, Value::Bool(false)),
            prop(
                pw::spa::sys::SPA_PROP_channelVolumes,
                Value::ValueArray(ValueArray::Float(vec![1.0, 1.0])),
            ),
            prop(
                pw::spa::sys::SPA_PROP_softVolumes,
                Value::ValueArray(ValueArray::Float(vec![1.0, 1.0])),
            ),
        ],
    );
    let dev = detect_props_deviation(pod).expect("must detect Props.volume=0.0");
    assert_eq!(dev.volume, Some(0.0));
    assert_eq!(dev.mute, None);
    assert_eq!(dev.channel_volumes_len, 0);
    assert_eq!(dev.soft_volumes_len, 0);
    assert!(dev.to_string().contains("volume=0.000"));
}

#[test]
fn mute_soft_mute_and_attenuated_channels_are_all_detected() {
    let mut storage = SpaPodStorage::new();
    let pod = build_props_pod(
        &mut storage,
        vec![
            prop(pw::spa::sys::SPA_PROP_volume, Value::Float(1.0)),
            prop(pw::spa::sys::SPA_PROP_mute, Value::Bool(true)),
            prop(pw::spa::sys::SPA_PROP_softMute, Value::Bool(true)),
            prop(
                pw::spa::sys::SPA_PROP_channelVolumes,
                Value::ValueArray(ValueArray::Float(vec![1.0, 0.5])),
            ),
            prop(
                pw::spa::sys::SPA_PROP_softVolumes,
                Value::ValueArray(ValueArray::Float(vec![0.25, 1.0])),
            ),
        ],
    );
    let dev = detect_props_deviation(pod).expect("must detect mute/channel attenuation");
    assert_eq!(dev.volume, None);
    assert_eq!(dev.mute, Some(true));
    assert_eq!(dev.soft_mute, Some(true));
    assert_eq!(dev.channel_volumes_len, 2);
    assert_eq!(dev.soft_volumes_len, 2);
}

#[test]
fn mono_volume_deviation_restores_only_volume_without_two_channel_arrays() {
    let mut storage = SpaPodStorage::new();
    let pod = build_props_pod(
        &mut storage,
        vec![prop(pw::spa::sys::SPA_PROP_volume, Value::Float(0.0))],
    );
    let dev = detect_props_deviation(pod).expect("must detect Props.volume=0.0");
    let plan = RestorePlan::for_deviation(&dev, 1);
    assert_eq!(
        plan,
        RestorePlan {
            volume: true,
            mute: false,
            soft_mute: false,
            channel_volumes: None,
            soft_volumes: None,
        }
    );
}

#[test]
fn mono_channel_deviation_keeps_single_channel_topology() {
    let mut storage = SpaPodStorage::new();
    let pod = build_props_pod(
        &mut storage,
        vec![prop(
            pw::spa::sys::SPA_PROP_channelVolumes,
            Value::ValueArray(ValueArray::Float(vec![0.5])),
        )],
    );
    let dev = detect_props_deviation(pod).expect("must detect mono attenuation");
    assert_eq!(dev.channel_volumes_len, 1);
    let plan = RestorePlan::for_deviation(&dev, 1);
    assert_eq!(plan.channel_volumes, Some(1));
    assert_eq!(plan.soft_volumes, None);
    assert!(!plan.volume && !plan.mute && !plan.soft_mute);
}

#[test]
fn stereo_restore_plan_touches_only_deviated_fields() {
    let mut storage = SpaPodStorage::new();
    let pod = build_props_pod(
        &mut storage,
        vec![
            prop(pw::spa::sys::SPA_PROP_volume, Value::Float(1.0)),
            prop(pw::spa::sys::SPA_PROP_mute, Value::Bool(false)),
            prop(
                pw::spa::sys::SPA_PROP_softVolumes,
                Value::ValueArray(ValueArray::Float(vec![0.25, 1.0])),
            ),
        ],
    );
    let dev = detect_props_deviation(pod).expect("must detect soft attenuation");
    let plan = RestorePlan::for_deviation(&dev, STEREO_CHANNELS);
    assert_eq!(
        plan,
        RestorePlan {
            volume: false,
            mute: false,
            soft_mute: false,
            channel_volumes: None,
            soft_volumes: Some(2),
        }
    );
}

#[test]
fn restore_plan_channel_count_is_clamped_to_locked_maximum() {
    let dev = PropsDeviation {
        volume: None,
        mute: None,
        soft_mute: None,
        channel_volumes_len: 1000,
        soft_volumes_len: 0,
    };
    let plan = RestorePlan::for_deviation(&dev, STEREO_CHANNELS);
    assert_eq!(plan.channel_volumes, Some(MAX_LOCKED_CHANNELS));
}

#[test]
fn breaker_opens_after_burst_and_suppresses_until_cooldown() {
    let t0 = Instant::now();
    let mut guard = PropsGuardState::default();
    for i in 0..MAX_BURST_RESTORES {
        let at = t0 + Duration::from_millis(u64::from(i) * 10);
        assert_eq!(guard.on_deviation(at), GuardDecision::Restore);
    }
    let burst_end = t0 + Duration::from_millis(80);
    assert_eq!(guard.on_deviation(burst_end), GuardDecision::Tripped);
    assert_eq!(
        guard.on_deviation(burst_end + Duration::from_millis(100)),
        GuardDecision::Suppressed
    );
    assert_eq!(
        guard.on_deviation(burst_end + BREAKER_COOLDOWN),
        GuardDecision::Restore
    );
}

#[test]
fn breaker_does_not_trip_when_restores_are_spread_beyond_burst_window() {
    let t0 = Instant::now();
    let mut guard = PropsGuardState::default();
    for i in 0..20u64 {
        let at = t0 + Duration::from_millis(600 * i);
        assert_eq!(guard.on_deviation(at), GuardDecision::Restore);
    }
}

#[test]
fn stable_props_closes_open_breaker() {
    let t0 = Instant::now();
    let mut guard = PropsGuardState::default();
    for i in 0..MAX_BURST_RESTORES {
        let _ = guard.on_deviation(t0 + Duration::from_millis(u64::from(i)));
    }
    assert_eq!(
        guard.on_deviation(t0 + Duration::from_millis(100)),
        GuardDecision::Tripped
    );
    guard.on_stable();
    assert_eq!(
        guard.on_deviation(t0 + Duration::from_millis(200)),
        GuardDecision::Restore
    );
}

#[test]
fn apply_internal_volume_lock_properties_sets_all_guards() {
    pw::init();
    let mut props = pw::properties::PropertiesBox::new();
    apply_internal_volume_lock_properties(&mut props);
    assert_eq!(props.get("channelmix.lock-volumes"), Some("true"));
    assert_eq!(props.get("state.restore-props"), Some("false"));
    assert_eq!(props.get("state.default-volume"), Some("1.0"));
}

#[test]
fn breaker_schedules_bounded_cooldown_retries_and_resets_on_stable() {
    let t0 = Instant::now();
    let mut guard = PropsGuardState::default();
    let plan = RestorePlan {
        volume: true,
        mute: true,
        soft_mute: false,
        channel_volumes: Some(2),
        soft_volumes: None,
    };
    for i in 0..MAX_BURST_RESTORES {
        assert_eq!(
            guard.on_deviation(t0 + Duration::from_millis(u64::from(i))),
            GuardDecision::Restore
        );
    }
    let trip_at = t0 + Duration::from_millis(100);
    assert_eq!(guard.on_deviation(trip_at), GuardDecision::Tripped);
    guard.record_pending_retry(plan);
    assert!(!guard.has_due_retry(trip_at + Duration::from_millis(500)));

    let mut now = trip_at;
    for _ in 0..MAX_COOLDOWN_RETRIES {
        now += BREAKER_COOLDOWN;
        assert_eq!(guard.take_due_retry(now), RetryAction::Restore(plan));
        // Simulate external client fighting back during cooldown.
        guard.record_pending_retry(plan);
    }
    now += BREAKER_COOLDOWN;
    assert_eq!(guard.take_due_retry(now), RetryAction::Exhausted);
    now += BREAKER_COOLDOWN;
    assert_eq!(guard.take_due_retry(now), RetryAction::None);

    // Observing stable Props clears exhaustion and restores normal operation.
    guard.on_stable();
    assert_eq!(guard.on_deviation(now), GuardDecision::Restore);
}
