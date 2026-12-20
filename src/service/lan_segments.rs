//! Per-segment color control for LAN API devices, via `ptReal` packets.
//!
//! Only applies to devices whose quirk declares a `segment_count` and that
//! are reachable over the LAN. Everything else, including those devices when
//! the LAN device isn't available, uses the existing code paths unchanged.
//! See `docs/SEGMENT_CONTROL.md`.

use crate::ble::{Base64HexBytes, SetSegmentColor};
use crate::hass_mqtt::instance::EntityList;
use crate::hass_mqtt::light::DeviceLight;
use crate::lan_api::{DeviceColor, LanDevice};
use crate::service::device::Device;
use crate::service::hass::{light_segment_state_topic, light_state_topic};
use crate::service::state::StateHandle;
use std::collections::HashMap;
use std::ops::Range;

const WHITE: DeviceColor = DeviceColor {
    r: 255,
    g: 255,
    b: 255,
};

/// The parts of a HASS light command that matter for segments.
pub struct SegmentCommand {
    pub off: bool,
    pub color: Option<DeviceColor>,
    pub brightness: Option<u8>,
}

/// What we last set on one segment. devStatus reports (0,0,0) in segment
/// mode, so we can't read this back from the lamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Segment {
    /// Whether the segment is lit while the lamp is on. The lamp keeps its
    /// segment colors while it is off, so this is independent of the lamp's
    /// power.
    on: bool,
    color: DeviceColor,
    /// 0-100. The LAN API has no per-segment brightness, so this scales
    /// `color` before it is sent.
    brightness: u8,
}

impl Default for Segment {
    /// Until we've set a segment, assume the lamp is in its normal mode,
    /// where every segment is lit.
    fn default() -> Self {
        Self {
            on: true,
            color: WHITE,
            brightness: 100,
        }
    }
}

impl Segment {
    /// Applies a command for this segment. Whatever the command leaves out
    /// keeps its last value.
    fn apply(&mut self, command: &SegmentCommand) {
        if command.off || command.brightness == Some(0) {
            self.on = false;
            return;
        }
        self.on = true;
        if let Some(color) = command.color {
            self.color = color;
        }
        if let Some(brightness) = command.brightness {
            self.brightness = brightness;
        }
    }

    /// The color to send to the lamp for this segment.
    fn output(&self) -> DeviceColor {
        if self.on {
            scale_color(self.color, self.brightness)
        } else {
            DeviceColor::default()
        }
    }

    fn hass_state(&self, lamp_on: bool) -> serde_json::Value {
        if !lamp_on || !self.on {
            return serde_json::json!({"state": "OFF"});
        }
        serde_json::json!({
            "state": "ON",
            "color_mode": "rgb",
            "color": {"r": self.color.r, "g": self.color.g, "b": self.color.b},
            "brightness": self.brightness,
        })
    }
}

/// The state of every segment of a device, kept for the current session.
#[derive(Default, Clone, Debug)]
pub struct SegmentState {
    segments: HashMap<u32, Segment>,
}

/// What to send to the lamp for a segment command.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    /// The lamp was off, so power it on and blank the other segments
    /// first, since it restores their previous colors when powered on.
    power_on: bool,
    /// Send the segment its new color. Not done while the lamp is off and
    /// stays off, because any segment packet powers the lamp on.
    send: bool,
    /// No segment is lit any more, so power the lamp off. Otherwise it
    /// reports being on while dark.
    power_off: bool,
}

impl SegmentState {
    fn get(&self, segment: u32) -> Segment {
        self.segments.get(&segment).copied().unwrap_or_default()
    }

    fn get_mut(&mut self, segment: u32) -> &mut Segment {
        self.segments.entry(segment).or_default()
    }

    fn any_on(&self, range: Range<u32>) -> bool {
        range.into_iter().any(|s| self.get(s).on)
    }

    /// Records a command for one segment, given whether the lamp is on.
    fn apply_segment_command(
        &mut self,
        range: Range<u32>,
        segment: u32,
        command: &SegmentCommand,
        lamp_on: bool,
    ) -> Plan {
        self.get_mut(segment).apply(command);
        let lit = self.get(segment).on;
        if lamp_on {
            return Plan {
                power_on: false,
                send: true,
                power_off: !self.any_on(range),
            };
        }
        if lit {
            for s in range.filter(|&s| s != segment) {
                self.get_mut(s).on = false;
            }
        }
        Plan {
            power_on: lit,
            send: lit,
            power_off: false,
        }
    }

    /// Records a command for the whole light. Only a color changes the
    /// segments: it applies to every LED and is shown unscaled, so it lights
    /// every segment at full brightness. Power and brightness are the lamp's
    /// own, applied on top of the segment colors.
    fn apply_global_command(&mut self, range: Range<u32>, command: &SegmentCommand) {
        let Some(color) = command.color.filter(|_| !command.off) else {
            return;
        };
        for s in range {
            *self.get_mut(s) = Segment {
                on: true,
                color,
                brightness: 100,
            };
        }
    }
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

/// The caller holds the device's control permit (see `Coordinator`), so
/// commands for the device are handled one at a time. But the caller's copy
/// of the device was taken before the permit was granted, so it can predate
/// the previous command. Re-read it to see what that command did.
async fn reload(state: &StateHandle, device: &Device) -> Option<Device> {
    state.device_by_id(&device.id).await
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

/// Called after a command to the whole light, to reflect it onto each
/// locally controlled segment entity in HASS.
pub async fn sync_from_global_command(
    state: &StateHandle,
    device: &Device,
    command: SegmentCommand,
) -> anyhow::Result<()> {
    if lan_controlled(device).is_none() {
        return Ok(());
    }
    let Some(device) = reload(state, device).await else {
        return Ok(());
    };
    let Some(range) = segment_range(&device) else {
        return Ok(());
    };

    let mut segments = device.lan_segments.clone();
    segments.apply_global_command(range.clone(), &command);
    state.device_mut(&device.sku, &device.id).await.lan_segments = segments.clone();

    let Some(hass) = state.get_hass_client().await else {
        return Ok(());
    };
    for s in range {
        hass.publish_obj(
            light_segment_state_topic(&device, s),
            &segments.get(s).hass_state(!command.off),
        )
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
    let Some(device) = reload(state, device).await else {
        return Ok(false);
    };
    let Some((lan_dev, range)) = lan_controlled(&device) else {
        return Ok(false);
    };
    anyhow::ensure!(
        range.contains(&segment),
        "segment {segment} out of range (device has {} segments)",
        range.end
    );

    log::info!("Using LAN API to control {device} segment {segment}");

    // Unknown counts as on, so that we never blank segments that might be lit.
    let lamp_on = device.lan_device_status.as_ref().is_none_or(|s| s.on);
    let mut segments = device.lan_segments.clone();
    let plan = segments.apply_segment_command(range.clone(), segment, &command, lamp_on);
    state.device_mut(&device.sku, &device.id).await.lan_segments = segments.clone();

    if plan.power_on {
        log::info!("Powering on {device} for segment {segment}");
        state.device_power_on(&device, true).await?;
        for s in range.clone().filter(|&s| s != segment) {
            send_segment_color(lan_dev, s, DeviceColor::default()).await?;
        }
    }
    if plan.send {
        send_segment_color(lan_dev, segment, segments.get(segment).output()).await?;
    }
    if plan.power_off {
        log::info!("All segments of {device} are off; powering off");
        state.device_power_on(&device, false).await?;
    }

    let Some(hass) = state.get_hass_client().await else {
        return Ok(true);
    };
    let lamp_on = (lamp_on || plan.power_on) && !plan.power_off;
    hass.publish_obj(
        light_segment_state_topic(&device, segment),
        &segments.get(segment).hass_state(lamp_on),
    )
    .await?;
    let global = if lamp_on { "ON" } else { "OFF" };
    hass.publish_obj(
        light_state_topic(&device),
        &serde_json::json!({"state": global}),
    )
    .await?;

    Ok(true)
}

/// Scales a color by a brightness of 0-100, rounding to the nearest value
/// but never turning a lit channel fully off.
fn scale_color(color: DeviceColor, brightness: u8) -> DeviceColor {
    let scale = |c: u8| {
        if c == 0 || brightness == 0 {
            return 0;
        }
        let scaled = (c as u32 * brightness.min(100) as u32 + 50) / 100;
        scaled.max(1) as u8
    };
    DeviceColor {
        r: scale(color.r),
        g: scale(color.g),
        b: scale(color.b),
    }
}

async fn send_segment_color(
    lan_dev: &LanDevice,
    segment: u32,
    color: DeviceColor,
) -> anyhow::Result<()> {
    let segments = 1u16
        .checked_shl(segment)
        .ok_or_else(|| anyhow::anyhow!("segment {segment} can't be addressed"))?;
    let packet = SetSegmentColor {
        r: color.r,
        g: color.g,
        b: color.b,
        segments,
    };
    let bytes = Base64HexBytes::encode_for_sku("Generic:Light", &packet)?;
    lan_dev.send_real(bytes.base64()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: DeviceColor = DeviceColor { r: 255, g: 0, b: 0 };
    const BLUE: DeviceColor = DeviceColor { r: 0, g: 0, b: 255 };

    fn command(off: bool, color: Option<DeviceColor>, brightness: Option<u8>) -> SegmentCommand {
        SegmentCommand {
            off,
            color,
            brightness,
        }
    }

    #[test]
    fn scale_color_applies_brightness() {
        assert_eq!(scale_color(RED, 100), RED);
        assert_eq!(scale_color(RED, 50), DeviceColor { r: 128, g: 0, b: 0 });
        assert_eq!(scale_color(RED, 0), DeviceColor::default());
        // Dim, but not dark.
        let dim = DeviceColor { r: 20, g: 0, b: 0 };
        assert_eq!(scale_color(dim, 1), DeviceColor { r: 1, g: 0, b: 0 });
    }

    #[test]
    fn color_only_command_keeps_brightness() {
        let mut state = SegmentState::default();
        state.apply_segment_command(0..3, 0, &command(false, Some(RED), Some(40)), true);
        state.apply_segment_command(0..3, 0, &command(false, Some(BLUE), None), true);
        assert_eq!(
            state.get(0),
            Segment {
                on: true,
                color: BLUE,
                brightness: 40
            }
        );
    }

    #[test]
    fn turning_on_keeps_color_and_brightness() {
        let mut state = SegmentState::default();
        state.apply_segment_command(0..3, 1, &command(false, Some(RED), Some(40)), true);
        state.apply_segment_command(0..3, 1, &command(true, None, None), true);
        state.apply_segment_command(0..3, 1, &command(false, None, None), true);
        assert_eq!(
            state.get(1),
            Segment {
                on: true,
                color: RED,
                brightness: 40
            }
        );
    }

    #[test]
    fn segment_on_while_lamp_off_powers_on() {
        let mut state = SegmentState::default();
        let plan = state.apply_segment_command(0..3, 2, &command(false, None, None), false);
        assert_eq!(
            plan,
            Plan {
                power_on: true,
                send: true,
                power_off: false
            }
        );
        assert!(!state.get(0).on);
        assert!(!state.get(1).on);
        assert!(state.get(2).on);
    }

    #[test]
    fn segment_off_while_lamp_off_sends_nothing() {
        let mut state = SegmentState::default();
        let plan = state.apply_segment_command(0..3, 0, &command(true, None, None), false);
        assert_eq!(
            plan,
            Plan {
                power_on: false,
                send: false,
                power_off: false
            }
        );
        assert!(!state.get(0).on);
        assert!(state.get(1).on);
    }

    #[test]
    fn last_segment_off_powers_off() {
        let mut state = SegmentState::default();
        let off = command(true, None, None);
        let not_yet = Plan {
            power_on: false,
            send: true,
            power_off: false,
        };
        assert_eq!(state.apply_segment_command(0..3, 0, &off, true), not_yet);
        assert_eq!(state.apply_segment_command(0..3, 1, &off, true), not_yet);
        assert_eq!(
            state.apply_segment_command(0..3, 2, &off, true),
            Plan {
                power_on: false,
                send: true,
                power_off: true
            }
        );
    }

    #[test]
    fn global_brightness_and_power_leave_segments_alone() {
        let mut state = SegmentState::default();
        state.apply_segment_command(0..3, 0, &command(false, Some(RED), Some(40)), true);
        state.apply_segment_command(0..3, 1, &command(true, None, None), true);
        let before = state.clone();
        state.apply_global_command(0..3, &command(false, None, Some(10)));
        state.apply_global_command(0..3, &command(true, None, None));
        state.apply_global_command(0..3, &command(false, None, None));
        for s in 0..3 {
            assert_eq!(state.get(s), before.get(s));
        }
    }

    #[test]
    fn global_color_lights_every_segment_at_full_brightness() {
        let mut state = SegmentState::default();
        state.apply_segment_command(0..3, 0, &command(false, Some(RED), Some(40)), true);
        state.apply_segment_command(0..3, 1, &command(true, None, None), true);
        state.apply_global_command(0..3, &command(false, Some(BLUE), None));
        for s in 0..3 {
            assert_eq!(
                state.get(s),
                Segment {
                    on: true,
                    color: BLUE,
                    brightness: 100
                }
            );
        }
    }
}
