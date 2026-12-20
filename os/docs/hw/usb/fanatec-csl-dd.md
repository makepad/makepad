---
doc_id: usb.fanatec-csl-dd
platform: usb
last_verified: 2026-12-12
revision: 5
confidence: COMMUNITY-RE
upstream_baseline: "CSL DD and wheel guides, Fanatec driver 467 input changes, USB HID 1.11, HID Usage Tables 1.5, MS-GIPUSB and a PC-mode enumeration"
applies_to: "Fanatec CSL DD wheel base, attached wheels and base-connected pedals"
---

# Fanatec CSL DD USB interface

## Connection and mode

[COMMUNITY-RE] The [Fanatec manual §§4–5](https://assets.fanatec.com/image/upload/v1741630191/downloads-prod/pdfs/P1904A-CSL-DD-Manual-EN_03.pdf)
and [QR2 guide §§F–G](https://www.fanatec.com/eu/en/explorer/products/racing-wheels-wheel-bases/csl-dd-qr2l/)
identify the host USB port separately from the accessory port marked DATA.
Connect the base peripherals before power-up. A short power-button press on a
running base cycles modes. The power-button LED indicates the current mode.

| LED | Host presentation | Evidence |
|---|---|---|
| Red | PC, USB `0eb7:0020` | [VERIFIED-HW] PC enumeration below. [COMMUNITY-RE] GT DD Pro and ClubSport DD also use this pair. |
| Yellow | PC compatibility, ClubSport Wheel Base V2.5 identity, `0eb7:0004` | [COMMUNITY-RE] A physical V2.5 has the same ID. |
| Green | Xbox One or Xbox Series X/S, requires an Xbox-licensed Fanatec wheel | [UNKNOWN] The CSL DD USB identity and wheel payload in this mode have not been measured. |

[COMMUNITY-RE] The [wheel support inventory](https://github.com/JacKeTUs/linux-steering-wheels)
and [LibreCorsa hardware reference, Fanatec section](https://docs.librecorsa.org/porting/wheel-hardware/#fanatec)
corroborate the shared PC identities. The mode alone does not establish a
particular rim, supply, torque rating or control layout. Base-connected wheel
buttons and pedals appear through the base. Pedals connected independently
over USB have a separate device identity.

[COMMUNITY-RE] Fanatec's [Xbox compatibility matrix](https://www.fanatec.com/us/en/explorer/products/racing-wheels-wheel-bases/understanding-fanatec-xbox-compatibility/)
lists both CSL DD power options. The Xbox license resides in the wheel or
licensed hub. Examples include the CSL Steering Wheel GT3, CSL Elite WRC,
CSL Elite McLaren GT3 V2, ClubSport Formula V2.5 X and ClubSport Universal
Hub V2 for Xbox. Xbox receives the pedals, shifter and handbrake through
the base. Fanatec's [Xbox layout update](https://www.fanatec.com/eu/en/explorer/products/steering-wheel/a-new-era-for-xbox-enhanced-compatibility-with-fanatec-steering-wheels/)
documents a firmware change distributed with driver 467. Some secondary
controls that duplicated other buttons gained independent assignments
requiring game support. The hub's button-cluster wiring also affects layout.

[COMMUNITY-RE] On PC, the [BeamNG controller inventory](https://documentation.beamng.com/support/hardware/)
distinguishes CSL Pedals with the Load Cell Kit on USB (`0eb7:6205`) and
CSL Elite Pedals V2 on USB (`0eb7:6206`) from pedals routed through the
ClubSport USB Adapter (`0eb7:1a95`). Those are independent input devices.

## PC descriptor evidence

[VERIFIED-HW] On 2026-12-12 an attached `0eb7:0020` reported product
`FANATEC Wheel`, bcdDevice `0x0801`, full speed (12 Mbit/s). Interface 0
reported HID class/subclass/protocol `03/00/00`. Interrupt IN `0x81` and
interrupt OUT `0x01` each advertised 64-byte maximum packets and interval 1
(1 ms at full speed). This interval gives a polling opportunity. Actual
report cadence depends on the device.

[VERIFIED-HW] Two HID device views beneath the same USB interface were
bound to the host Fanatec driver. Their report descriptors measured 296 and
922 bytes. Removing 626 bytes at offset 134 of the longer descriptor makes
them identical. Only that extra region declares a Physical Interface Device
(PID) page. The HID class descriptor in the USB configuration advertises
one report descriptor with length `0x0128` (296 bytes). A direct read of
that report descriptor was busy with the host driver attached. Its exact
contents remain unconfirmed.

[VERIFIED-HW] An idle host input snapshot showed X near midscale and Y, Z
and Rz all at 65535. All four advertised the range 0–65535. This observation
cannot identify individual pedals.

[VERIFIED-HW] A second inspection found one active USB interface. The
296-byte host view exposed the input device. Only the 922-byte view
exposed a `hidraw` node. Two read-only observations of that node, lasting
1.5 s and 2.5 s, received no reports. This leaves both the on-wire cadence
and the host driver's forwarding behavior unresolved.

[VERIFIED-HW] In a separate input-only MakepadOS session with `0eb7:0020`,
an idle 1 ms interrupt IN request on endpoint `0x81` timed out. The same
attachment later delivered a 34-byte packet including report ID `0x01`
during physical input. The first decoded X was near center (+0.01059 on
the normalized steering scale). Y, Z and Rz initially read 65535. Z, then
Y, then Z crossed the midpoint and returned across it. This establishes
input after an idle timeout without a wheel output report. The observation
does not identify the individual pedals or establish a fixed report rate.

### Common input reports

[VERIFIED-HW] Sizes and offsets below describe both host views, with the
one-byte report ID at offset 0. Byte offsets are decimal. Multi-byte values
are little-endian. Bits count from the least significant bit of the first
byte. See [USB HID 1.11 §§6.2.2, 8](https://www.usb.org/sites/default/files/documents/hid1_11.pdf)
and [HID Usage Tables 1.5](https://www.usb.org/sites/default/files/hut1_5.pdf).

| ID / total bytes | Offset | Descriptor fields in transmission order |
|---|---|---|
| `0x01` / 34 | 1, bits 0–3 | Hat, logical 0–7, physical 0–315 degrees |
| | 1, bit 4 through byte 16 | 124 one-bit fields, Button usage range 1–108 |
| | 17, 19, 21, 23 | X, Z, Rz, Y respectively, each unsigned 16-bit, 0–65535 |
| | 25, 26 | Rx, Ry, each signed 8-bit, −128 to 127 |
| | 27, 28 | Slider unsigned 8-bit, Dial signed 8-bit |
| | 29–33 | Five bytes on vendor page `0xff00`, usage 1 |
| `0x02` / 34 | 1–2 | Four 4-bit hats, logical 0–7 |
| | 3–10 | 64 one-bit fields, Button usage range 1–63 |
| | 11 through 26 | X, Y, Z, Rx, Ry, Rz, Slider, Slider, each unsigned 16-bit |
| | 27–30 | Four signed 8-bit dials |
| | 31–33 | Three vendor bytes, page `0xff00`, usage 1 |
| `0xff` / 64 | 1–63 | 63 bytes, Generic Desktop usage `0x3b` |

[VERIFIED-HW] Both `0x01` and `0x02` declare joystick inputs and include
X, Y, Z and Rz in different orders. Each has 264 input bits before adding
the report ID. The 504-bit input on `0xff` determines the largest packet
size, while a complete `0x01` needs only 34 bytes including its ID.

[VERIFIED-HW] The number of button bits exceeds the number of named usages
in both reports. The extra bits occupy space regardless of their meaning.
The hats have no explicit Null State flag. [UNKNOWN] The neutral encoding,
the purpose of the additional controls and the cadence of each report need
actual input samples.

[COMMUNITY-RE] PC observations in the LibreCorsa reference associate X with
steering, resting around midscale, and Y, Z and Rz with pedals, resting near
65535 and decreasing under pressure. Which pedal occupies each axis is
unresolved. Logical width does not determine sensor resolution. The manual's
SEN setting describes total travel, adjustable over 180–1080 degrees in
standard mode and 90–2520 degrees in advanced mode, with an automatic option
in both. A raw sample alone cannot establish the configured angle.

[COMMUNITY-RE] The [CSL Steering Wheel GT3 guide](https://www.fanatec.com/uk/en/explorer/products/steering-wheel/csl-sw-gt3-s/)
labels analogue paddle mode C brake and throttle as Rz and Y respectively.
The [McLaren GT3 V2 guide, pp. 7–8](https://assets.fanatec.com/fanatec-pwa/image/upload/downloads-prod/pdfs/CSL-E-SWRMcL-V2-QG-EN_Web_08_MO.pdf#page=2)
assigns the left paddle to braking and the right to throttle in this mode.
These are wheel paddle functions. [UNKNOWN] Their labels alone cannot
assign the three foot pedals to specific bytes of report `0x01`.

[COMMUNITY-RE] The CSL Steering Wheel GT3 guide pairs PC buttons 5 and 6
with Xbox RB and LB respectively. The McLaren GT3 V2 guide numbers the
right and left shift paddles 4 and 5 from zero, also RB and LB on Xbox.
[PROVISIONAL] For one-based HID button usages 5 and 6, report `0x01`
places those paddles at byte 2 bits 0 and 1. The 34-byte report's byte 30
has been reported as a rim hint, but this descriptor assigns it only a
vendor usage.

### Outputs and attachment identity

[VERIFIED-HW] Both views declare OUT `0x01` and `0x02`, each 8 bytes
including ID, with seven vendor bytes on page `0xff00`, usage 2. OUT
`0xff` is 64 bytes including ID, with 63 vendor bytes on that page, usage 1.
Neither view declares HID Feature reports. These fields carry no standard
motor semantics.

[COMMUNITY-RE] The [FanaBridge protocol reference](https://github.com/kelchm/FanaBridge/blob/main/docs/reference/protocol.md)
describes identity on modern bases via 64-byte report `0xff`. Byte 1 is
`0x08`. On output, byte 2 value 2 requests the current identity, while
value 1 controls attachment-change notifications using byte 3 (`0xff`
enabled, zero disabled). Unused bytes are zero. On input, offsets include
the report ID. Bytes 2–3 form a configuration word. Only when byte 3 is zero
does byte 2 provide a base hint, with 10 reported for CSL DD. Byte 24
identifies the wheel or hub, zero for absent and `0xff` for extended
identity. Byte 31 identifies an attached button module. The
[device reference](https://github.com/kelchm/FanaBridge/blob/main/docs/reference/devices.md)
associates wheel code `0x0b` with McLaren GT3 V2 and `0x12` with WRC.
These are separate from the vendor fields in report `0x01`.

[COMMUNITY-RE] FanaBridge and the
[fanatec-tuner display reference](https://github.com/t-hovestadt/fanatec-tuner/blob/main/PROTOCOL.md)
agree on the short display report for rims with three seven-segment digits.
For bases using ID `0x01`, the eight-byte output has `0xf8`, `0x09`,
`0x01`, `0x02` at offsets 1–4. The last three bytes drive the digits from
left to right. In each, bits 0–5 walk clockwise around the perimeter from
the top. Bit 6 is the middle bar and bit 7 the decimal point. This format
does not establish OLED support.

[UNKNOWN] No observed response establishes that this particular revision
accepts those requests. Collection names used on other hosts do not specify
USB interface or endpoint numbers.

### PID in the longer host descriptor only

[VERIFIED-HW] The following **host-side** fields appear exclusively in the
922-byte descriptor. Lengths include the ID. Usage meanings follow
[USB PID 1.0](https://www.usb.org/sites/default/files/documents/pid1_01.pdf)
and Usage Tables §18. An effect index is one byte, logical 1–40.

| Direction / ID | Bytes | Declared fields |
|---|---:|---|
| IN `0x10` | 3 | Effect index, then bits 0–3 for playing, actuators enabled, safety switch and actuator power |
| OUT `0x10` | 2 | Six one-bit controls in order from bit 0 for enable, disable, stop all, reset, pause and continue |
| OUT `0x11` | 19 | Effect index, type selector (1 is constant), four 16-bit times in ms for duration, trigger repeat, sample period and start delay, gain 0–100, trigger, axis flags, direction flag and two 16-bit directions in hundredths of a degree |
| OUT `0x12` | 10 | Effect index and four 16-bit envelope parameters |
| OUT `0x13` | 15 | Effect index, parameter block offset and six 16-bit condition parameters |
| OUT `0x14` | 4 | Effect index, then signed 16-bit constant magnitude at offset 2, −32768 to 32767 mapped to −10000 to 10000 physical units |
| OUT `0x15` | 9 | Effect index, magnitude, offset, phase and period |
| OUT `0x1a` | 4 | Effect index, operation selector (1 start, 2 solo, 3 stop) and loop count |

[UNKNOWN] This does not establish a USB force-control path. In particular
there is no evidence that the hardware accepts these PID IDs, that the
physical units are torque in Nm, or that a stop command reaches the motor.
Neither descriptor identifies a dedicated rumble report.

## Xbox transport boundary

[COMMUNITY-RE] [MS-GIPUSB §2.2.9.1](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/9c679e2d-9af0-433b-a43a-527b8976f166)
specifies interface 0, alternate 0, class/subclass/protocol `ff/47/d0` and two
interrupt endpoints, IN and OUT, each capable of 64-byte packets. This
identifies the GIP data transport across multiple device types. In a
simple [GIP message](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/15ad7aff-5ede-4fec-b047-9ddc6686973b)
the four header bytes contain type, flags, sequence and payload length.
Segmentation and coalescing change the relationship between USB packets and
messages.

[COMMUNITY-RE] [MS-GIPUSB §2.2.1.2](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/57faa6d2-440b-4936-9c69-e10e01f7b1a7)
requires distinct product IDs for a wheel's HID and GIP modes. The
[primary Hello](https://learn.microsoft.com/fr-fr/openspecs/windows_protocols/ms-gipusb/767240e3-ec9e-443e-b364-9cfba82b9fe6)
has type `0x02`, flags `0x20` and 28 payload bytes. Counting from the
start of this message, the little-endian 16-bit fields at offsets 12 and
14 are the VID and PID. They [must match the USB descriptor](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/867ca711-7986-493c-b3dd-b0159057e567).
Firmware major and minor follow at 16 and 18. Bytes 4–11 identify an
individual device and should be excluded from published observations.

[COMMUNITY-RE] During [GIP arrival](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/09351525-aa34-4a00-ac36-510fcf2fb106)
the device repeats Hello every 500 ms until the host responds. A passive
listener can therefore see Hello alone. The metadata's
[preferred types](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/fe6924cd-1f9a-4648-b05c-aec39c399d5f)
can include `Windows.Xbox.Input.Wheel` or `Microsoft.Xbox.Input.Wheel`.
These identify a wheel class across vendors.

[COMMUNITY-RE] [MS-GIPUSB §3.1.5.6.1.1](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/ff8092de-b56e-4bbc-8e6e-71957afa9172)
defines type `0x20` for multiple controller classes. The first two payload
bytes form the little-endian digital button field. Racing navigation uses
Menu, View, A and B at bits 2–5 and D-pad up, down, left and right at
bits 8–11. The standard positions for optional X and Y are bits 6 and 7,
and for LB and RB bits 12 and 13. The gamepad's 14-byte payload does not
define the remaining wheel fields. [UNKNOWN] A CSL DD green-mode
capture is needed to establish which USB identity and input layout are
present. Licensed authentication remains outside this interface description.

## Physical safety

[COMMUNITY-RE] Fanatec specifies a secured mounting and clear space around
the shaft during automatic startup calibration. Keep hands away during this
motion. For the standard 90 W supply and Boost Kit 180 respectively, the
manual gives limits of 5 and 8 Nm in peak mode, 4 and 6 Nm in linear mode.
Steering force (FF) and optional vibration (SHO)
are distinct. For example, the [Formula V2.5 X](https://www.fanatec.com/us/en/p/steering-wheels/crd-9020013-ww/clubsport-steering-wheel-formula-v2-5x-qr-2)
has two grip vibration motors and an Xbox license. Neither property follows
from the base's USB ID. Tuning intensity is distinct from a time-bounded
vibration or torque command.

[UNKNOWN] No motor-driving output, including a guessed zero or reset, is
established as safe on the physical bus. Torque polarity, scale, duration,
unconditional disarm and behavior on lost communication are unmeasured.
Leave actuation disabled. Loss of USB communication is not evidence that
the separately powered motor stopped.

## Open Unknowns & Active RE Frontier

- [UNKNOWN] Compare the 296-byte report descriptor read directly at
  enumeration with the common input fields in the two host views.
- [UNKNOWN] For red-mode foot pedals connected to the base, compare bytes
  19–24 of report `0x01` at rest and during a separate press and release of
  each fitted pedal. Keep the analogue paddles untouched. Record the pedal
  model and connection path.
- [UNKNOWN] Yellow and green need separate USB enumerations. For green,
  record the rim or hub, firmware versions, VID/PID, device revision,
  interfaces and endpoints. If GIP is present, compare the primary Hello
  identity and observe upstream input in an already working session.
  Record message types, lengths and changed fields at neutral, left/right,
  and one pedal or button at a time, including releases.
- [UNKNOWN] A documented device-specific protocol or authorized on-bus
  observations are required to distinguish force control from host emulation.

## Revision Log

- 2026-12-12 · r1 · Recorded PC HID field widths, the two distinct host
  descriptor views, the Xbox transport boundary and actuation limits.
- 2026-12-12 · r2 · Distinguished wheel paddles from pedal inputs, documented
  Xbox-compatible attachments and GIP identity fields, and specified the
  remaining input measurements.
- 2026-12-12 · r3 · Verified the USB report length and idle host axis values.
- 2026-12-12 · r4 · Checked which host view exposes raw input and confirmed
  the two joystick layouts and their report lengths independently.
- 2026-12-12 · r5 · Observed primary input on the physical interrupt
  endpoint after an idle timeout and confirmed movement on Y and Z.
