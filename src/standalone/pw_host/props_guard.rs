// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! PipeWire stream volume isolation and external `Props` unity-gain guard.
//!
//! Volume and dynamics control in NAM-Audio-Pipe belong strictly to the internal
//! DSP pipeline (`--input-gain`, `--output-gain`, `--output-limit`). If PipeWire,
//! WirePlumber state restoration, or a desktop mixer attenuates/mutes either
//! `NAM-Audio-Pipe-input` or `NAM-Audio-Pipe-playback` via `SPA_PARAM_Props`
//! (e.g. `Props.volume = 0.0` even while `channelVolumes = [1.0, 1.0]`),
//! `libspa-audioconvert` silently scales or zeros the audio stream outside our DSP.
//!
//! Defense-in-depth across two layers:
//! 1. Stream properties lock `channelmix.lock-volumes = true` and disable
//!    WirePlumber `state.restore-props` (with `state.default-volume = 1.0`).
//! 2. `param_changed(ParamType::Props)` inspects incoming `Props` PODs on the
//!    non-RT `ThreadLoop` thread and immediately restores unity unmuted controls
//!    via `pw_stream_set_control` if any volume/mute field deviates.

use pipewire as pw;
use std::fmt;

const UNITY_TOLERANCE: f32 = 1e-5;
const MAX_LOCKED_CHANNELS: usize = 64;

/// Applies PipeWire and WirePlumber properties that isolate a DSP stream from
/// external volume/mute adjustments and session-manager prop restoration.
pub(crate) fn apply_internal_volume_lock_properties(props: &mut pw::properties::PropertiesBox) {
    props.insert("channelmix.lock-volumes", "true");
    props.insert("state.restore-props", "false");
    props.insert("state.default-volume", "1.0");
}

/// Detected deviation from unity unmuted gain in a `SPA_PARAM_Props` POD.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PropsDeviation {
    pub(crate) volume: Option<f32>,
    pub(crate) mute: Option<bool>,
    pub(crate) soft_mute: Option<bool>,
    pub(crate) channel_volumes_len: usize,
    pub(crate) soft_volumes_len: usize,
}

impl fmt::Display for PropsDeviation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        let mut sep = |f: &mut fmt::Formatter<'_>| -> fmt::Result {
            if first {
                first = false;
                Ok(())
            } else {
                f.write_str(", ")
            }
        };
        if let Some(v) = self.volume {
            sep(f)?;
            write!(f, "volume={v:.3}")?;
        }
        if let Some(m) = self.mute {
            sep(f)?;
            write!(f, "mute={m}")?;
        }
        if let Some(m) = self.soft_mute {
            sep(f)?;
            write!(f, "softMute={m}")?;
        }
        if self.channel_volumes_len > 0 {
            sep(f)?;
            write!(f, "channelVolumes!=1.0 (ch={})", self.channel_volumes_len)?;
        }
        if self.soft_volumes_len > 0 {
            sep(f)?;
            write!(f, "softVolumes!=1.0 (ch={})", self.soft_volumes_len)?;
        }
        Ok(())
    }
}

#[inline]
fn is_non_unity(v: f32) -> bool {
    !v.is_finite() || (v - 1.0).abs() > UNITY_TOLERANCE
}

/// Inspects a `SPA_PARAM_Props` POD and returns `Some(PropsDeviation)` if any
/// volume or mute control diverges from unity unmuted gain.
pub(crate) fn detect_props_deviation(param: &pw::spa::pod::Pod) -> Option<PropsDeviation> {
    use pw::spa::pod::{Value, ValueArray, deserialize::PodDeserializer};

    let (_, value) = PodDeserializer::deserialize_from::<Value>(param.as_bytes()).ok()?;
    let Value::Object(obj) = value else {
        return None;
    };

    let mut deviation = PropsDeviation {
        volume: None,
        mute: None,
        soft_mute: None,
        channel_volumes_len: 0,
        soft_volumes_len: 0,
    };

    for prop in obj.properties {
        match prop.key {
            pw::spa::sys::SPA_PROP_volume => {
                if let Value::Float(v) = prop.value
                    && is_non_unity(v)
                {
                    deviation.volume = Some(v);
                }
            }
            pw::spa::sys::SPA_PROP_mute => {
                if let Value::Bool(true) = prop.value {
                    deviation.mute = Some(true);
                }
            }
            pw::spa::sys::SPA_PROP_softMute => {
                if let Value::Bool(true) = prop.value {
                    deviation.soft_mute = Some(true);
                }
            }
            pw::spa::sys::SPA_PROP_channelVolumes => {
                if let Value::ValueArray(ValueArray::Float(vols)) = prop.value
                    && vols.iter().any(|&v| is_non_unity(v))
                {
                    deviation.channel_volumes_len = vols.len().max(2);
                }
            }
            pw::spa::sys::SPA_PROP_softVolumes => {
                if let Value::ValueArray(ValueArray::Float(vols)) = prop.value
                    && vols.iter().any(|&v| is_non_unity(v))
                {
                    deviation.soft_volumes_len = vols.len().max(2);
                }
            }
            _ => {}
        }
    }

    let deviated = deviation.volume.is_some()
        || deviation.mute.is_some()
        || deviation.soft_mute.is_some()
        || deviation.channel_volumes_len > 0
        || deviation.soft_volumes_len > 0;
    deviated.then_some(deviation)
}

/// Resets PipeWire stream volume and mute controls to unity unmuted (`1.0`, `false`).
///
/// Must be called outside the RT `process()` callback (on setup or `ThreadLoop`
/// `param_changed`). Errors are logged at debug level so transient teardown states
/// never panic or fail the host.
pub(crate) fn enforce_unity_controls(
    stream: &pw::stream::Stream,
    stream_name: &str,
    channels: usize,
) {
    let ch = channels.clamp(1, MAX_LOCKED_CHANNELS);
    let ones = [1.0f32; MAX_LOCKED_CHANNELS];
    let controls: &[(u32, &[f32])] = &[
        (pw::spa::sys::SPA_PROP_volume, &[1.0f32]),
        (pw::spa::sys::SPA_PROP_mute, &[0.0f32]),
        (pw::spa::sys::SPA_PROP_channelVolumes, &ones[..ch]),
        (pw::spa::sys::SPA_PROP_softMute, &[0.0f32]),
        (pw::spa::sys::SPA_PROP_softVolumes, &ones[..ch]),
    ];

    for &(prop_id, values) in controls {
        if let Err(err) = stream.set_control(prop_id, values) {
            log::debug!(
                "Failed to enforce unity control {prop_id:#x} on {stream_name} stream: {err}"
            );
        }
    }
}

/// Checks an incoming `ParamType::Props` POD and restores unity unmuted controls
/// if PipeWire or an external client altered volume or mute state.
pub(crate) fn enforce_unity_props_if_deviated(
    stream: &pw::stream::Stream,
    stream_name: &str,
    param: &pw::spa::pod::Pod,
) {
    let Some(deviation) = detect_props_deviation(param) else {
        return;
    };
    log::warn!(
        "External PipeWire volume/mute change detected on {stream_name} stream ({deviation}); \
         restoring unity gain (volume control is strictly internal)."
    );
    let channels = deviation
        .channel_volumes_len
        .max(deviation.soft_volumes_len)
        .max(2);
    enforce_unity_controls(stream, stream_name, channels);
}

#[cfg(test)]
mod tests {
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
    fn apply_internal_volume_lock_properties_sets_all_guards() {
        pw::init();
        let mut props = pw::properties::PropertiesBox::new();
        apply_internal_volume_lock_properties(&mut props);
        assert_eq!(props.get("channelmix.lock-volumes"), Some("true"));
        assert_eq!(props.get("state.restore-props"), Some("false"));
        assert_eq!(props.get("state.default-volume"), Some("1.0"));
    }
}
