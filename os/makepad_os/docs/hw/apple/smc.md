---
doc_id: apple.smc
platform: apple
last_verified: 2026-12-06
revision: 1
confidence: COMMUNITY-RE
upstream_baseline: "Aurora hardware facts and public DT snapshot, 2026-12-06"
applies_to: "Apple Silicon Mac, select by SoC and board"
---

# System Management Controller and key protocol

[COMMUNITY-RE] Discover `apple,smc`, bind its RTKit mailbox and wait for application endpoint 0x20. The initialisation exchange (0x17) supplies the shared memory window. Validate ownership and mapped length before accepting a reply. The classic client uses 0x1000 bytes. Later SoCs require matching transport evidence. [RTKit transport](rtkit-mailbox.md)

## Request and reply fields

| Payload bits | Meaning |
|---|---|
| 63:32 | Four-character key on keyed requests or index on enumeration. Short replies can carry inline data |
| 31:24 | Write length for a combined operation |
| 23:16 | Transfer length |
| 15:12 | Four-bit transaction ID |
| 7:0 | Operation on send, result on reply. Notification 0x18 is asynchronous |

Read 0x10, write 0x11, key by index 0x12, key info 0x13, combined access 0x20. A key uses four case-sensitive bytes with the first character in the most significant byte. Discover the count via `#KEY`, bounds-check the index and convert the returned key's byte order before comparing. The six-byte key info record contains byte length at 0, four-byte big-endian type at 1 and flags at 5. Decode each value according to that metadata. Numeric sensor payloads need their own type-specific byte order.

Serialise shared-memory requests. Stage a write before sending, correlate the reply ID, check status, then copy data before reusing the window. Reads of up to four bytes can return inline; larger reads use the window. After a timeout, resolve outstanding firmware ownership before reusing an ID or buffer. Keep notification dispatch independent of command completion.

| Function | Keys and constraints |
|---|---|
| CPU, GPU and SoC temperatures | Discover `Tp*` and `Tg*` keys and board sensor descriptions. Check unit and type for every key |
| Fan control | `FNum` count. `F0Ac` actual RPM, `F0Mn` minimum, `F0Mx` maximum, `F0Tg` target, `F0Md` mode. Dual-fan trees describe F1 equivalents. Default to firmware automatic control |
| Battery and charge | `B0AV` battery voltage, `CH0C` charge inhibit. Where present, `CHLS` is a 16-bit charge-limit control, with bit 8 used for forced discharge. Preserve existing policy during discovery |
| Events | `NTAP` enables host notification. Dispatch lid and power-button events according to the board event map |
| MagSafe LED, low-power mode, keyboard illumination | [UNKNOWN] The feature inventory establishes board applicability. Identify the owning service, 4CC, type and write permissions before enabling writes |

[COMMUNITY-RE] The macsmc power protocol has firmware-dependent widths even for an unchanged key name. Check key info before issuing a transfer.

| 4CC | Wire observation | Interpretation |
|---|---|---|
| `ACSt`, `CHIS` | 32 bits each | ACSt bits 1 and 2 permit iBoot and application-processor startup respectively. A nonzero CHIS reports external power online |
| `AC-n`, `AC-i`, `ACPW` | 16-bit mV, 16-bit mA, 32-bit mW | Adapter voltage, input current limit and input power limit |
| `BUIC`, `BSFC` | Byte percentage and Boolean flag | Battery capacity and full-charge indication |
| `B0TE`, `B0TF` | 16-bit minutes | Time to empty and full. Treat 0xffff as unavailable |
| `BCF0`, `B0RM` | Legacy BCF0 is 32 bits, the 27-series profile uses a byte. Remaining charge changed from big- to little-endian | Select the decoder from the probed key profile |
| `CHTE`, `CH0C`, `CH0I` | 32-bit inhibit on newer firmware, byte inhibit or forced discharge on older firmware | Discover each capability. Leave policy changes to the power owner |
| `CHNC` | 64-bit status mask | Bits 0/18 battery full, 7 charger absent, 23 battery manager busy, 24 at charge limit |

[COMMUNITY-RE] In the public macsmc reset protocol, prepare a clean shutdown by flushing storage and quiescing clients. Prepare `MBSE` with `offw` for shutdown or `rest` for restart. The terminal request is `off1` or `phra`, respectively. Keep the SMC mailbox powered through the terminal transaction. The architectural plan also mentions MSSP/MSSD; their meaning and scope on these systems are [UNKNOWN]. CHLS is a charge setting. Keep its ownership separate from S5. Register fields, power key meanings and fan properties derive from Linux `2800868f6322`, macsmc and hwmon-fan DTSI.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Obtain board/build-specific notification payloads and key metadata for lighting, LPM, lid and power switches. Confirm the final clean power-off sequence on each modern SMC transport.

## Revision Log

- 2026-12-06 · r1 · Recorded discoverable key metadata, fan and charging semantics and the qualified MBSE sequence.
