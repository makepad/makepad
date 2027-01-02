---
doc_id: usb.moza-ab9
platform: usb
last_verified: 2026-12-28
revision: 3
confidence: COMMUNITY-RE
upstream_baseline: "USB HID 1.11, HID Usage Tables 1.5, USB-IF Device Class Definition for Physical Interface Devices (PID) 1.0, and public MOZA AB9 / FFB-Probe / LibreCorsa / FFB-Bridge interface references"
applies_to: "MOZA AB9 Force Feedback Flight Stick Base and attached compatible grips (e.g. MH16)"
---

# MOZA AB9 Force Feedback Flight Base USB interface

## Device identity and bus presentation

[COMMUNITY-RE] Public hardware inventories (LibreCorsa, FFB-Bridge, FFB-Probe) and vendor documentation identify the MOZA AB9 Force Feedback Base as a USB Human Interface Device (HID) exposing standard Physical Interface Device (PID 1.0) force feedback alongside flight-stick inputs:

| Field | Value | Evidence |
|---|---|---|
| Vendor ID (`idVendor`) | `0x346E` (Shenzhen Gudsen Technology Co., Ltd. / MOZA) | [VERIFIED-HW] |
| Product ID (`idProduct`), primary PC / DirectInput mode | `0x1000` | [VERIFIED-HW] |
| Product ID (`idProduct`), alternate compatibility mode | `0x1080` | [COMMUNITY-RE] |
| Sister flight bases (distinct PIDs, not matched by AB9-only matchers unless opted in) | `0x1002` (AB6), `0x1001` / `0x1009` (AY210) | [COMMUNITY-RE] |
| USB update cadence | 1000 Hz (1 ms interrupt interval) | [VERIFIED-HW] endpoint interval; the achieved report rate is not measured |
| Physical travel envelope | Dual-servo direct drive, 9 N·m continuous / 12 N·m peak, approximately +/-20 degrees in roll (X) and pitch (Y) | [COMMUNITY-RE] |

## Live enumeration

[VERIFIED-HW] On 2026-12-28 an attached `346e:1000` (device release 1.00) was read on a Linux host from the descriptors the host had cached. No report was sent to the device. It enumerates at full speed (12 Mbit/s) with one configuration of three interfaces:

| Interface | Class | Endpoints | Role |
|---|---|---|---|
| 0 | `02:02:00` CDC ACM control | `0x81` interrupt IN, 8 bytes, 16 ms | Vendor serial function |
| 1 | `0a:00:00` CDC data | `0x02` bulk OUT, `0x82` bulk IN, 64 bytes | Vendor serial function |
| 2 | `03:00:00` HID, no boot protocol | `0x03` interrupt OUT, `0x83` interrupt IN, 64 bytes, 1 ms | Stick input and PID force feedback |

[VERIFIED-HW] The HID report descriptor is 1244 bytes, with 26 collections. Lengths below exclude the report ID byte:

| ID | Kind | Bytes | Content |
|---|---|---|---|
| `0x01` | Input | 33 | X, Y, Z, Rx, Ry, Rz, Slider, Dial (16-bit, 0..65535); 4-bit hat 0..7 with null; 128 one-bit buttons from bit 132 |
| `0x12` | Input | 2 | PID State: block index, then Device Paused, Actuators Enabled, Safety Switch, Actuator Power, Effect Playing |
| `0x11` | Output | 21 | Set Effect |
| `0x12` | Output | 13 | Set Envelope |
| `0x13` | Output | 14 | Set Condition: 4-bit axis index, signed 16-bit center and coefficients, 0..32767 saturations and dead band |
| `0x14` | Output | 11 | Set Periodic, with a 32-bit period field |
| `0x15`, `0x16` | Output | 3, 5 | Set Constant Force, Set Ramp Force: signed 16-bit |
| `0x1a`, `0x1b` | Output | 3, 1 | Effect Operation, PID Block Free |
| `0x1c`, `0x1d` | Output | 1, 1 | PID Device Control (array, 1..6), Device Gain (0..255) |
| `0x21`, `0x22`, `0x23` | Feature | 3, 4, 4 | Create New Effect, PID Block Load, PID Pool |
| `0xaf` | Input, Output, Feature | 17 each | Vendor page `0xff00`; includes a 64-bit item. Do not write |

[VERIFIED-HW] Effect block indices span 1..80. The descriptor declares the constant, ramp, five periodic and four condition effect types, no Custom Force and no Actuator Override Switch. Duration, Trigger Repeat Interval, Sample Period and Start Delay are 0..32767 ms in 16-bit fields, so `0xFFFF` is a null value. Direction uses two ordinal fields of 0..36000 without a unit. Effect Gain is 0..255 and Trigger Button 1..8.

A host's report parser must accept items wider than 32 bits, or it rejects this descriptor. Drivers still resolve report IDs and bit offsets from the live descriptor at attach time, since a firmware update or the compatibility mode may move them.

## Input capabilities

[COMMUNITY-RE] Hardware capability probes (FFB-Probe) report the following HID input surface for the AB9 base with attached grips (such as the MH16 fighter grip and optional Z-axis twist module):

- **Analog axes:** Up to 8 axes (Generic Desktop usage page `0x01`: primarily `X` = roll, `Y` = pitch, plus optional `Z` / `Rx` / `Ry` / `Rz` / `Slider` / `Dial` from attached grip or twist module). High-precision axis inputs should not have software deadzone/fuzz applied by default.
- **Buttons:** Up to **128 digital buttons** (Button usage page `0x09`, usages `1..=128`). Drivers must not truncate button state to 32 or 80 bits.
- **POV hat switch:** At least 1 hat switch (`0x01:0x39`, typically 8-way with null state when centered).

[PROVISIONAL] Grip modules such as the MH16 route roughly 30 inputs (multi-stage triggers, 8-way thumb hat, paddle lever, modular side switches) through the base's single HID input report stream.

## USB-IF HID PID 1.0 Force Feedback protocol

[COMMUNITY-RE] The AB9 implements the standard **USB-IF Device Class Definition for Physical Interface Devices (PID) 1.0** (`Usage Page 0x0F`, Physical Interface Device) over HID Output and Feature reports, supporting 2-axis (X/Y) control loading:

### Supported effect types (PID Usage Page `0x0F`)
- **Constant Force** (`Usage 0x26`): 2-axis vector magnitude via `Set Constant Force Report` (`0x73`) plus envelope (`0x5A`), direction, and start delay.
- **Ramp Force** (`Usage 0x27`): linear start-to-end ramp via `Set Ramp Force Report` (`0x74`).
- **Periodic Effects**: Square (`0x30`), Sine (`0x31`), Triangle (`0x32`), Sawtooth Up (`0x33`), Sawtooth Down (`0x34`) via `Set Periodic Report` (`0x6E`: magnitude, offset, phase, period).
- **Condition Effects**: Spring (`0x40`), Damper (`0x41`), Inertia (`0x42`), Friction (`0x43`) via `Set Condition Report` (`0x5F`: parameter block offset `0` = X / `1` = Y, center-point offset, positive/negative coefficients, positive/negative saturation, dead band) for centering, aircraft trim, and mechanical damping.

### Core PID 1.0 report roles (resolved dynamically from the HID Report Descriptor)
1. **Create New Effect** (Feature report, `0xAB`): requests allocation of an effect slot for an `Effect Type` (`0x25`).
2. **PID Block Load Report** (Feature report read, `0x89`): returns allocated `Effect Block Index` (`0x22`), `Block Load Status` (`0x8B`: Success `0x8C`, Full `0x8D`, Error `0x8E`), and `RAM Pool Available` (`0xAC`).
3. **Set Effect Report** (Output report, `0x21`): sets `Effect Block Index`, `Effect Type`, `Duration` (`0x50`), `Sample Period` (`0x51`), `Gain` (`0x52`), `Trigger Button` (`0x53`), `Trigger Repeat Interval` (`0x54`), `Axes Enable` (`0x55`), `Direction Enable` (`0x56`), `Direction` (`0x57`), `Type Specific Block Offset` (`0x58`), and `Start Delay` (`0xA7`).
4. **Effect Parameter Reports** (Output reports): `Set Envelope` (`0x5A`), `Set Condition` (`0x5F`), `Set Periodic` (`0x6E`), `Set Constant Force` (`0x73`), `Set Ramp Force` (`0x74`).
5. **Effect Operation Report** (Output report, `0x77`): starts (`0x79` Op Effect Start, `0x7A` Op Effect Solo Start) or stops (`0x7B` Op Effect Stop) an effect with `Loop Count` (`0x7C`).
6. **PID Block Free Report** (Output report, `0x90`): releases an effect block index.
7. **PID Device Control Report** (Output report, collection `0x95`, selector `0x96`): `DC Enable Actuators` (`0x97`), `DC Disable Actuators` (`0x98`), **`DC Stop All Effects` (`0x99`)**, `DC Device Reset` (`0x9A`), `DC Device Pause` (`0x9B`), `DC Device Continue` (`0x9C`).
8. **Device Gain Report** (Output report, `0x7D`): global output gain (`0x7E`, scaled to descriptor logical min..max).
9. **PID State Report** (Input report, `0x92`): reports `Device Paused` (`0x9F`), `Actuators Enabled` (`0xA0`), `Safety Switch` (`0xA4`), `Actuator Override Switch` (`0xA5`), `Actuator Power` (`0xA6`), `Effect Playing` (`0x94`), and `Effect Block Index` (`0x22`).

## Known firmware quirks and interoperability rules

- **Infinite effect duration (`0xFFFF`):** [COMMUNITY-RE] Per USB-IF PID 1.0 §A.2 and Linux `hid-universal-pidff` findings, firmware expects `0xFFFF` (or the descriptor's logical maximum for Duration) to represent infinite duration. Sending `0x0000` can cause effects to fail or immediately expire.
- **Extended button range (>80 buttons):** [COMMUNITY-RE] Descriptor button usages extend up to 128 buttons; parsers must preserve all 128 button bits.
- **Pitch axis sign / force polarity:** [COMMUNITY-RE] DirectInput / simulator integrations have reported pitch-axis force inversion depending on host coordinate convention; drivers should expose a per-axis sign/invert setting without altering raw normalized sensor coordinates.
- **Vendor-specific configuration endpoints:** [COMMUNITY-RE] Deep configuration commands (firmware updates, hardware torque-limit profile storage, vendor capability queries such as report `0x20`) reside on vendor-specific HID/serial interfaces and are outside standard PID 1.0 control. Do not issue undocumented vendor writes.

- **Reset enables the motors:** Per USB-IF PID 1.0 §5.13, `DC Device Reset` clears any pause, clears all effects from memory and *enables all actuators*. A host that wants the base limp after a reset must follow it with `DC Disable Actuators`.
- **Ramp duration:** Per USB-IF PID 1.0 §5.7, a ramp effect cannot have an infinite duration.
- **Selector encoding:** PID selectors (`Effect Type`, `Effect Operation`, `PID Device Control`) are positions in the descriptor's own usage list, not usage IDs. The PID 1.0 example also declares `PID Device Control` as one bit per command. Resolve both forms from the live descriptor.

## Actuator safety boundaries (mandatory for 12 N·m direct-drive motors)

Because the AB9 produces up to 12 N·m of torque across a +/-20 degree mechanical stop, every driver implementation must enforce these fail-safe invariants:

1. **Zero-output bring-up and teardown:** On attach, send `DC Stop All Effects` (`0x99`) and `DC Device Reset` (`0x9A`) before enabling actuators. On detach, USB error, or application disconnect, issue `DC Stop All Effects` (`0x99`) followed by `DC Disable Actuators` (`0x98`).
2. **Dead-man command watchdog:** If no force-feedback update or keepalive arrives from the owning app/domain within a bounded timeout (default `250 ms` while any active effect is playing), the USB worker must automatically zero constant forces and send `DC Stop All Effects` (`0x99`).
3. **Bounded torque / gain envelope:** Default initial `Device Gain` must start conservatively clamped (e.g. <= 25% unless explicitly raised by an authorized caller) and all normalized force inputs must be clamped to `[-1.0, 1.0]` with `NaN`/`Inf` rejected as `0.0` (triggering immediate zero-force).
4. **Safety switch observability:** Surface `PID State Report` (`Safety Switch`, `Actuators Enabled`, `Actuator Power`) to callers so UI and flight apps can display hardware interlock status.

## Open Unknowns & Active RE Frontier

- [UNKNOWN] Descriptors of the compatibility mode (`0x1080`) and of other firmware releases.
- [UNKNOWN] Whether the firmware honors `Device Gain` as a torque limit. Confirm at the lowest usable gain, with nobody holding the stick, before raising it.
- [UNKNOWN] Which physical grip and base controls the eight axes and 128 buttons report.
- [UNKNOWN] Whether the firmware reads a polar `Direction` as the way the force pushes or the way it comes from. PID 1.0 does not define this. Confirm at a low `Device Gain` and correct with the per-axis invert settings.
- [UNKNOWN] Whether a `Set Effect Report` sent to a playing effect interrupts its output.
- [UNKNOWN] Exact behavior of hardware auto-centering (`DIPROPAUTOCENTER_OFF` equivalent) when actuators are enabled with zero active host effects.

## Revision Log

- 2026-12-28 · r1 · Initial Stage-A factual specification for the MOZA AB9 Force Feedback Flight Base based on USB HID 1.11, USB-IF PID 1.0, and public `[COMMUNITY-RE]` interface references; awaits `[VERIFIED-HW]` live USB/HID descriptor capture.
- 2026-12-28 · r2 · Corrected the usage IDs of Sample Period, Gain, Trigger Button and Trigger Repeat Interval and the Device Control collection against HID Usage Tables 1.5 table 18.1; added the PID 1.0 reset, ramp and selector rules and two direction unknowns.
- 2026-12-28 · r3 · Recorded the live USB configuration and HID report layout from a read-only capture; resolved the endpoint, range and report transport unknowns.
