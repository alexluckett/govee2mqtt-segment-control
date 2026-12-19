//! Per-segment color control for LAN API devices, via `ptReal` packets.
//!
//! Only applies to devices whose quirk declares a `segment_count` and that
//! are reachable over the LAN. Everything else, including those devices when
//! the LAN device isn't available, uses the existing code paths unchanged.
//! See `docs/SEGMENT_CONTROL.md`.

use crate::ble::Base64HexBytes;
use crate::hass_mqtt::instance::EntityList;
use crate::hass_mqtt::light::DeviceLight;
use crate::lan_api::{DeviceColor, LanDevice};
use crate::service::device::Device;
use crate::service::hass::{light_segment_state_topic, light_state_topic};
use crate::service::state::StateHandle;
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::ops::Range;

/// Serializes segment commands; see `handle_segment_command`.
static SEGMENT_COMMAND_LOCK: Lazy<tokio::sync::Mutex<()>> =
    Lazy::new(|| tokio::sync::Mutex::new(()));

const WHITE: DeviceColor = DeviceColor {
    r: 255,
    g: 255,
    b: 255,
};

/// Last color and brightness (0-100) sent to each segment.
/// devStatus returns (0,0,0) in segment mode, so we track this locally.
#[derive(Default, Clone, Debug)]
pub struct SegmentState {
    colors: HashMap<u32, DeviceColor>,
    brightness: HashMap<u32, u8>,
}

/// The parts of a HASS light command that matter for segments.
pub struct SegmentCommand {
    pub off: bool,
    pub color: Option<DeviceColor>,
    pub brightness: Option<u8>,
}

/// The segment range declared via the device's quirk, if any.
fn segment_range(device: &Device) -> Option<Range<u32>> {
    device
        .resolve_quirk()
        .and_then(|q| q.segment_count)
        .map(|count| 0..count as u32)
}

/// The LAN device and segment range, if this device's segments are
/// controlled locally right now.
fn lan_controlled(device: &Device) -> Option<(&LanDevice, Range<u32>)> {
    Some((device.lan_device.as_ref()?, segment_range(device)?))
}

/// Adds a light entity per quirk-declared segment. Skipped when the
/// Platform API already describes segments, since the enumerator has
/// added entities for those.
pub async fn add_segment_entities(
    d: &Device,
    state: &StateHandle,
    entities: &mut EntityList,
) -> anyhow::Result<()> {
    let platform_segments = d
        .http_device_info
        .as_ref()
        .and_then(|info| info.supports_segmented_rgb());
    if platform_segments.is_some() {
        return Ok(());
    }
    if let Some(segments) = segment_range(d) {
        for n in segments {
            entities.add(DeviceLight::for_device(d, state, Some(n)).await?);
        }
    }
    Ok(())
}

/// Called after a command to the whole light. That command applies to all
/// LEDs, so reflect it onto each locally controlled segment entity in HASS.
pub async fn sync_from_global_command(
    state: &StateHandle,
    device: &Device,
    command: SegmentCommand,
) -> anyhow::Result<()> {
    let Some((_, segments)) = lan_controlled(device) else {
        return Ok(());
    };
    let Some(hass) = state.get_hass_client().await else {
        return Ok(());
    };

    for seg in segments {
        let payload = if command.off {
            serde_json::json!({"state": "OFF"})
        } else {
            let (color, bri) = if let Some(color) = command.color {
                (color, command.brightness.unwrap_or(100))
            } else {
                // Power on or brightness-only: keep the stored color.
                let color = device.lan_segments.colors.get(&seg).copied();
                let bri = command
                    .brightness
                    .or_else(|| device.lan_segments.brightness.get(&seg).copied())
                    .unwrap_or(100);
                (color.unwrap_or(WHITE), bri)
            };
            {
                let mut dev = state.device_mut(&device.sku, &device.id).await;
                if command.color.is_some() {
                    dev.lan_segments.colors.insert(seg, color);
                }
                if command.color.is_some() || command.brightness.is_some() {
                    dev.lan_segments.brightness.insert(seg, bri);
                }
            }
            on_payload(color, bri)
        };
        hass.publish_obj(light_segment_state_topic(device, seg), &payload)
            .await?;
    }
    Ok(())
}

/// Handles a segment command over the LAN API when this device's segments
/// are controlled locally. Returns `Ok(false)` otherwise, in which case the
/// caller carries on with the existing Platform API path.
pub async fn handle_segment_command(
    state: &StateHandle,
    device: &Device,
    segment: u32,
    command: SegmentCommand,
) -> anyhow::Result<bool> {
    if lan_controlled(device).is_none() {
        return Ok(false);
    }

    // MQTT commands are dispatched concurrently, and HASS often sends one
    // per segment at the same moment. Handle them one at a time, and re-read
    // the device once we hold the lock, so that only the first command
    // powers the lamp on and none of them blanks a segment another has set.
    let _guard = SEGMENT_COMMAND_LOCK.lock().await;
    let Some(fresh_device) = state.device_by_id(&device.id).await else {
        return Ok(false);
    };
    let device = &fresh_device;
    let Some((lan_dev, range)) = lan_controlled(device) else {
        return Ok(false);
    };
    anyhow::ensure!(
        range.contains(&segment),
        "segment {segment} out of range (device has {} segments)",
        range.end
    );

    log::info!("Using LAN API to control {device} segment {segment}");

    let (color, bri) = if command.off {
        (DeviceColor::default(), 0)
    } else {
        let color = command
            .color
            .or_else(|| device.lan_segments.colors.get(&segment).copied())
            .unwrap_or(WHITE);
        (color, command.brightness.unwrap_or(100))
    };
    // Per the last LAN status. Unknown counts as on, so we never re-blank
    // segments that might be lit.
    let lamp_was_off = device
        .lan_device_status
        .as_ref()
        .map(|status| !status.on)
        .unwrap_or(false);
    let powering_on = bri > 0 && lamp_was_off;

    {
        let mut dev = state.device_mut(&device.sku, &device.id).await;
        if !command.off && command.color.is_some() {
            dev.lan_segments.colors.insert(segment, color);
        }
        dev.lan_segments.brightness.insert(segment, bri);
        if powering_on {
            // The lamp was off, so every other segment is off too.
            for s in range.clone().filter(|&s| s != segment) {
                dev.lan_segments.brightness.insert(s, 0);
            }
        }
    }

    // ON if any segment is on. Re-read the store so sibling brightness
    // reflects all prior writes, not just the snapshot captured at handler
    // entry.
    let fresh = state.device_by_id(&device.id).await;
    let any_on = bri > 0
        || range.clone().filter(|&s| s != segment).any(|s| {
            fresh
                .as_ref()
                .and_then(|d| d.lan_segments.brightness.get(&s).copied())
                .unwrap_or(0)
                > 0
        });

    if powering_on {
        // The lamp may restore its previous segment colors when powered on,
        // so explicitly blank the segments that should stay off.
        log::info!("Powering on {device} for segment {segment}");
        state.device_power_on(device, true).await?;
        for s in range.clone().filter(|&s| s != segment) {
            send_segment_color(lan_dev, s, DeviceColor::default()).await?;
        }
    }

    send_segment_color(lan_dev, segment, scale_color(color, bri)).await?;

    if !any_on && !lamp_was_off {
        // Every segment is now dark. Power the lamp off so that the state it
        // reports when polled agrees, instead of it reporting on while dark.
        log::info!("All segments of {device} are off; powering off");
        state.device_power_on(device, false).await?;
    }

    let Some(hass) = state.get_hass_client().await else {
        return Ok(true);
    };

    let payload = if command.off {
        serde_json::json!({"state": "OFF"})
    } else {
        on_payload(color, bri)
    };
    hass.publish_obj(light_segment_state_topic(device, segment), &payload)
        .await?;

    // Reflect aggregate segment state onto the whole-light entity.
    let global = if any_on { "ON" } else { "OFF" };
    hass.publish_obj(
        light_state_topic(device),
        &serde_json::json!({"state": global}),
    )
    .await?;

    Ok(true)
}

fn on_payload(color: DeviceColor, bri: u8) -> serde_json::Value {
    serde_json::json!({
        "state": "ON",
        "color_mode": "rgb",
        "color": {"r": color.r, "g": color.g, "b": color.b},
        "brightness": bri,
    })
}

/// The LAN API has no per-segment brightness, so brightness (0-100)
/// is encoded by scaling the RGB values.
fn scale_color(color: DeviceColor, bri: u8) -> DeviceColor {
    let scale = bri as f32 / 100.0;
    DeviceColor {
        r: (color.r as f32 * scale) as u8,
        g: (color.g as f32 * scale) as u8,
        b: (color.b as f32 * scale) as u8,
    }
}

/// Segment color packet for ptReal:
/// `0x33 0x05 0x15 0x01 R G B 0x00×5 SEG_LO SEG_HI`, where SEG_LO/SEG_HI
/// is a little-endian bitmask with bit N = segment N. `Base64HexBytes`
/// pads to 19 bytes and appends the XOR checksum.
/// Reverse-engineered format: <https://github.com/wez/govee2mqtt/issues/105>
fn segment_packet(segment: u32, color: DeviceColor) -> Vec<u8> {
    let mask: u16 = 1u16.checked_shl(segment).unwrap_or(0);
    vec![
        0x33,
        0x05,
        0x15,
        0x01,
        color.r,
        color.g,
        color.b,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        (mask & 0xff) as u8,
        (mask >> 8) as u8,
    ]
}

async fn send_segment_color(
    lan_dev: &LanDevice,
    segment: u32,
    color: DeviceColor,
) -> anyhow::Result<()> {
    let bytes = Base64HexBytes::with_bytes(segment_packet(segment, color));
    lan_dev.send_real(bytes.base64()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_encodes_color_and_segment_mask() {
        let color = DeviceColor { r: 1, g: 2, b: 3 };
        assert_eq!(
            segment_packet(0, color),
            vec![0x33, 0x05, 0x15, 0x01, 1, 2, 3, 0, 0, 0, 0, 0, 0x01, 0x00]
        );
        assert_eq!(segment_packet(9, color)[12..], [0x00, 0x02]);
    }

    #[test]
    fn scale_color_applies_brightness() {
        let red = DeviceColor { r: 255, g: 0, b: 0 };
        assert_eq!(scale_color(red, 100), red);
        assert_eq!(scale_color(red, 50), DeviceColor { r: 127, g: 0, b: 0 });
        assert_eq!(scale_color(red, 0), DeviceColor::default());
    }
}
