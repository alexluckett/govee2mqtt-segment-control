# Segment Control via the LAN API

Some devices, such as the **H60B2** Tree Floor Lamp, can have their segments
colored individually over the LAN API, with no Govee API key or internet
connection. This was added in response to
[issue #493](https://github.com/wez/govee2mqtt/issues/493).

| SKU   | Name            | Segments |
|-------|-----------------|----------|
| H60B2 | Tree Floor Lamp | 3        |

## How it works

Devices are registered in `src/service/quirks.rs` with a segment count.
govee2mqtt creates a Home Assistant light entity per segment (`Segment 001`,
`Segment 002`, …), unless the Platform API already describes the device's
segments.

Segment commands use the LAN API while the device is reachable over the LAN,
and otherwise fall back to the existing Platform API segment handling.

The LAN API's JSON commands can't address segments, so govee2mqtt sends a
binary `ptReal` packet instead:

```
Byte:   0     1     2     3     4  5  6  7–11   12      13      14–18  19
Data:  0x33  0x05  0x15  0x01   R  G  B  0×5    SEG_LO  SEG_HI  0×5    CHECKSUM
```

`SEG_LO`/`SEG_HI` form a little-endian bitmask with bit N addressing
segment N, and the checksum is the XOR of bytes 0–18. See `SetSegmentColor`
in `src/ble.rs`.

There is no per-segment brightness, so a segment's brightness scales its
RGB values: red at 50% is sent as `(128, 0, 0)`. The whole light's
brightness is the lamp's own, and applies on top of that.

When a segment is turned on while the lamp is off, govee2mqtt powers the
lamp on and blanks the other segments. When the last segment is turned
off, it powers the lamp off. Any segment packet powers the lamp on, so
turning a segment off while the lamp is off only records it.

## Limitations

The LAN API's `devStatus` reports `(0, 0, 0)` in segment mode, so segment
state can't be read back from the lamp. govee2mqtt remembers what it last
sent to each segment, which means:

- Segment colors are forgotten when govee2mqtt restarts. Until a segment's
  color is set from Home Assistant, it is assumed to be lit white.
- Changes made from the Govee app or other controllers aren't seen. Setting
  the segment's color from Home Assistant once brings it back in sync.

Only the H60B2 has been tested. Other RGBIC devices that accept `ptReal` are
expected to use the same packet; to try one, register it with
`.with_segments(N)`:

```rust
Quirk::lan_api_capable_light("HXXXX", ICON).with_segments(3),
```

## Sources

The packet format comes from
[issue #105](https://github.com/wez/govee2mqtt/issues/105) and the
[govee-local-api](https://github.com/Galorhallen/govee-local-api) Python
library.
