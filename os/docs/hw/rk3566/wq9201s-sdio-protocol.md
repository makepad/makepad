---
doc_id: rk3566.wq9201s-sdio-protocol
platform: rk3566
last_verified: 2027-01-01
revision: 4
confidence: PROVISIONAL
upstream_baseline: "Owned-hardware SDIO bus telemetry on MicroDuck face board V1.0 (RK3566 SDMMC1 at 0xfe2c0000); SDIO Simplified Specification 3.00"
applies_to: "MicroDuck face board V1.0, RK3566, WuQi WQ9201S SDIO Wi-Fi/BT combo module"
---

# WuQi WQ9201S SDIO Wire & Firmware Protocol (Gates 1–4)

Clean-room Stage-A hardware interface specification derived solely from owned-hardware SDIO bus telemetry on the MicroDuck Face Board V1.0 (`RK3566` `SDMMC1` at `0xfe2c0000`) and the SDIO Simplified Specification 3.00. Contains zero third-party source code, zero proprietary firmware contents, and zero private network identifiers.

| Tag | Meaning in this file |
|---|---|
| `[VERIFIED-HW]` | Directly observed on owned hardware bus telemetry |
| `[STANDARD]` | SDIO Simplified Specification 3.00 |
| `[PROVISIONAL]` | Deduced field semantics consistent with all observations |
| `[UNKNOWN]` | Not yet observed (driver must never guess) |

---

## 1. SDIO Enumeration, Functions, Block Sizes & Register Map

### 1.1 Cold Enumeration Sequence (`[VERIFIED-HW]`)

After `WIFI_REG_ON` (`GPIO2_C0`) power cycle (`>= 200 ms` high) at `<= 400 kHz` 1-bit mode:

1. Optional soft reset: `CMD52 R fn=0 0x06 -> 0x00`, `CMD52 W fn=0 0x06 = 0x08` (`arg=0x80000c08`).
2. `CMD0` (`arg=0`).
3. `CMD5` (`arg=0`): card may time out for ~2 ms while waking, then returns `R4 = 0x21ff8000`.
4. `CMD5` (`arg=0x01300000`, `S18R=1`, window `0x300000`): poll until ready -> `R4 = 0xf1ff8000` (ready=1, 7 functions, `S18A=1`).
5. `CMD11` (`arg=0`) -> `R1 = 0x00001e00` (1.8 V signalling switch; host pads stay at fixed 1.8 V).
6. `CMD3` (`arg=0`) -> `R6 = 0x00010000` (`RCA = 0x0001`).
7. `CMD7` (`arg=0x00010000`) -> `R1b = 0x00001e00`.
8. CCCR baseline reads (`fn=0`):
   - `0x00 = 0x43`, `0x08 = 0x87` (`SMB=1`), `0x12 = 0x00`, `0x13 = 0x01`, `0x14 = 0x07` (SDR50/SDR104/DDR50), `0x15 = 0x00`, `0x16 = 0x01` (async IRQ supported).
   - Enable async IRQ: `CMD52 W fn=0 0x16 = 0x03`.
   - Read common CIS pointer `0x09..0x0b` -> `0x001000` (17 B at `0x1000..0x1010`).
9. Bus width & speed:
   - `CMD52 R 0x07 -> 0x44`, `CMD52 W 0x07 = 0x46` (4-bit; bare-metal driver sets bit 7 `CD Disable` -> `0xc6` per SDIO 3.00).
   - Stock host writes `CMD52 W 0x13 = 0x07` (SDR104, 148.5 MHz, tuned sample phase 135 deg). Bare-metal bring-up stays at SDR12 (`<= 12–25 MHz`, no tuning) through Gate 4.
10. Function discovery:
    - `FBR1`: `0x100 = 0x00`, CIS at `0x002000` (`0x2000..0x2036`, `0x0297:0x5348`).
    - `FBR2`: `0x200 = 0x07` (WLAN), CIS at `0x003000` (`0x3000..0x3036`, `0x0298:0x5349`).
    - **Only `fn=1` and `fn=2` are required `[VERIFIED-HW]`:** On clean hardware rebind, only `fn=1` and `fn=2` are enabled (`fn=3..7` are never touched), and full firmware load, control IPC, scanning, association, and data TX/RX operate entirely over `fn=1` (boot/FW loader) and `fn=2` (unified WLAN control + data).

### 1.2 Function Enable & Vendor CCCR Registers (`[VERIFIED-HW]`)

All `CMD52` operations target `fn=0` with `raw=0` (bit 27 = `0`). Enable `fn=1` then `fn=2` strictly in order:

1. **Enable `fn=1`:**
   - `CCCR 0x02`: `0x00 -> 0x02`; poll `CCCR 0x03` until `0x02`.
   - `CCCR 0x04`: `0x00 -> 0x03` (master + `fn=1` IRQ enable).
   - `FBR1 0x110 = 0x00`, `0x111 = 0x01` (**block size = 256 B**).
   - `W 0xfa = 0x01` (`arg=0x8001f401`); verify `R 0xe9 -> 0x01`.
   - Service initial `fn=1` interrupt (mask `0x04=0x01`, `CMD53 R fn=0 0x09000` 256 B, unmask `0x04=0x03`).
2. **Enable `fn=2`:**
   - `CCCR 0x02`: `0x02 -> 0x06`; poll `CCCR 0x03` until `0x06`.
   - `CCCR 0x04`: `0x03 -> 0x07` (master + `fn=1,2` IRQ enable).
   - `FBR2 0x210 = 0x00`, `0x211 = 0x01` (**block size = 256 B**).
   - `W 0xfa = 0x02` (`arg=0x8001f402`); verify `R 0xe9 -> 0x03`.
3. **Post-enable init:**
   - `W 0xe7 = 0x00` (`arg=0x8001ce00`).
   - Verify snapshot: `0x02=0x06`, `0x03=0x06`, `0x04=0x07`, `0x05=0x00`, `0xe9=0x03`, `0xea=0x00`, `0xec=0x11`.

| `fn=0` Reg | Access | Observed Values & Role |
| --- | --- | --- |
| `0x02` / `0x03` | R/W / R | Standard SDIO I/O enable / ready (`0x02` = fn1, `0x06` = fn1+fn2) `[STANDARD]` |
| `0x04` / `0x05` | R/W / R | Standard SDIO IRQ enable (`0x07` active; mask fn1=`0x05`, fn2=`0x03`) / pending (`0x02`=fn1, `0x04`=fn2) `[STANDARD]` |
| `0xd8` | R | Read once (`0x00`) immediately after DTOP handoff `[VERIFIED-HW]` |
| `0xe7` | W | Written `0x00` once after enabling functions `[VERIFIED-HW]` |
| `0xe9` | R | Cumulative readback of `0xfa` function enable bits (`0x01 -> 0x03`) `[VERIFIED-HW]` |
| `0xea` | R | TX-wake state readback: `0x02` after `0xf7=0x02`, `0x00` after `0xf9=0x02` `[VERIFIED-HW]` |
| `0xec` | R | Read once (`0x11`) after post-enable init `[VERIFIED-HW]` |
| `0xf0` | W | Written `0x01` in post-Wi-Fi-probe doorbell (`0xf0=1 -> R 0xf5==1 -> 0xf3=1`) `[VERIFIED-HW]` |
| `0xf1` | W | Written `0x01` in post-Boot-ROM DTOP doorbell (`0xf1=1 -> R 0xf5==1 -> 0xf3=1`) `[VERIFIED-HW]` |
| `0xf3` | W | Written `0x01` to acknowledge/clear `0xf5` doorbell handshake `[VERIFIED-HW]` |
| `0xf5` | R | Doorbell status readback (`0x01`) after `0xf1=0x01` or `0xf0=0x01` `[VERIFIED-HW]` |
| `0xf7` | W | Write `0x02` (set bit 1) before every `ch=1` data TX on `fn=2`; confirm `0xea == 0x02` `[VERIFIED-HW]` |
| `0xf8` | R | Boot-ROM upload state: `0x38` ready for burst 1, `0x48` ready for bursts 2..N, `0x41` DTOP booted `[VERIFIED-HW]` |
| `0xf9` | W | Write `0x02` (clear bit 1) after every `ch=1` data TX on `fn=2`; confirm `0xea == 0x00` `[VERIFIED-HW]` |
| `0xfa` | W | Write-1-to-set per-function vendor enable (`0x01` for fn1, `0x02` for fn2) `[VERIFIED-HW]` |

### 1.3 Universal `CMD53` Wire Rules (`[VERIFIED-HW]`)

Every `CMD53` uses **fixed FIFO address (`inc=0`, bit 26 = `0`)** and **`block_size = 256 B`**. Except for Boot-ROM upload (`addr = 0`), the 17-bit `CMD53 addr` field carries the **exact transfer payload byte length**, not a chip RAM offset:

- **Status block read (`fn=0`):** `CMD53 R fn=0 BYT inc=0 addr=0x09000 cnt=256` (`arg=0x01200100`, `256 B`).
- **Host TX (`fn=1` or `fn=2`, non-Boot-ROM):** `addr = frame_len_field`.
  - If `addr <= 255`: byte mode `cnt = 256` (`256 B` on wire).
  - If `addr >= 256`: block mode `cnt = (addr / 256) + 1` (`((addr / 256) + 1) * 256 B` on wire).
- **Host RX (`fn=1` or `fn=2`):** `addr = pending_rx_bytes` (from `0x09000`).
  - Always block mode `cnt = ceil(addr / 256) + 1` (minimum `2 × 256 = 512 B`).
  - **Piggybacked status block `[VERIFIED-HW]`:** The extra `+256 B` block carries a fresh copy of the `0x09000` status block immediately at `rx_buf[addr .. addr + 256]`.
- **Interrupt handling:** Around each `fn=k` bus transaction, mask `fn=k` in `CCCR 0x04`, read `0x09000`, perform `CMD53`, then unmask `CCCR 0x04`. No separate `CMD52` IRQ-ack write exists; reading `0x09000` and draining pending RX clears the card interrupt.

### 1.4 `fn=0 0x09000` Status & Credit Block (`[VERIFIED-HW]`)

First 64 bytes of the 256-byte `0x09000` block (also appended at `rx_buf[addr..]` on every `CMD53 R fn=1/2`), little-endian:

| Offset | Type | Field | Meaning |
| --- | --- | --- | --- |
| `0x00..0x03` | `u32` | `fn1_rx_wr_ptr` | Cumulative bytes produced by chip on `fn=1` |
| `0x04..0x07` | `u32` | `fn2_rx_wr_ptr` | Cumulative bytes produced by chip on `fn=2` |
| `0x08..0x1b` | `[u32; 5]` | `reserved_wr` | Always `0` (unused functions) |
| `0x1c..0x1f` | `u32` | `fn1_rx_rd_ptr` | Cumulative bytes drained by host on `fn=1` |
| `0x20..0x23` | `u32` | `fn2_rx_rd_ptr` | Cumulative bytes drained by host on `fn=2` |
| `0x24..0x37` | `[u32; 5]` | `reserved_rd` | Always `0` |
| `0x38` (56) | `u8` | `fn1_credit_win` | `0x01` once DTOP is up |
| `0x39` (57) | `u8` | `fn1_tx_done_seq` | Wrapping count of `fn=1` TX frames consumed by DTOP |
| `0x3a` (58) | `u8` | `fn1_tx_credit_head` | `(fn1_credit_win + fn1_tx_done_seq) & 0xff` |
| `0x3b` (59) | `u8` | `fn1_active_mask` | `0x03` |
| `0x3c` (60) | `u8` | `fn2_credit_win` | `0x00` before Wi-Fi boot; `0x77` (`119` total TX credits) once Wi-Fi boots |
| `0x3d` (61) | `u8` | `fn2_tx_done_seq` | Wrapping count of `fn=2` TX frames consumed by Wi-Fi CPU |
| `0x3e` (62) | `u8` | `fn2_tx_credit_head` | `(fn2_credit_win + fn2_tx_done_seq) & 0xff` |
| `0x3f` (63) | `u8` | `fn2_active_mask` | `0x03` (active credit group mask once Wi-Fi boots) |
| `0x40..0x43` (64..67) | `[u8; 4]` | `fn3_credits` | `[0x02, 0x00, 0x02, 0x03]` (`fn=3` slot in `tx_credits[7]` at `0x38..0x53`; bytes `0x44..0xff` all zero) |

- **Pending RX length for `fn=k` (`k in {1, 2}`):** `pending = wr_ptr.wrapping_sub(rd_ptr)`. If `pending > 0`, issue `CMD53 R fn=k addr=pending`.

---

## 2. Gate 2 — Complete Firmware Download Protocol (`fn=1`)

The driver reads the owner's existing firmware files read-only from `/lib/firmware/` on eMMC (never bundled). Only `fn=1` is used for loading, and `fn=1` remains idle once Wi-Fi boots.

### 2.1 Executable Image 64-Byte File Header (`[VERIFIED-HW]`)

Present on `wq9201_fw_dtop_1_1_sdio.bin` (`106,612 B`), `wq9201_fw_bt_1_1_uart.bin` (`51,324 B`), and `wq9201_fw_wifi_1_1_sdio.bin` (`330,396 B`). Raw blobs `wq9201_oem_1_1_0366.bin` (`256 B`) and `wq9201_phy_1_1_4366_0102.bin` (`12,288 B`) have **no** 64-byte header.

| Offset | Type | Field | Verified Values |
| --- | --- | --- | --- |
| `0x00` | `[u8; 4]` | `magic` | Bytes `17 9a e4 a4` in file order (all 3 images). Read as `u32 LE` like the other fields, that is `0xa4e49a17` |
| `0x04` | `u32 LE` | `img_type` | `0x00001101` (dtop), `0x00001102` (wifi), `0x00001103` (bt) |
| `0x08` | `u32 LE` | `load_addr` | Target subsystem RAM load address (read from file header at runtime) |
| `0x0c` | `u32 LE` | `entry_addr` | Target subsystem entry point (read from file header at runtime) |
| `0x10` | `u32 LE` | `hw_flags` | `0x0420305e` |
| `0x14` | `u32 LE` | `body_len` | Exact payload byte length (`file_len - 64`) |
| `0x18` | `u32 LE` | `body_crc32` | Standard IEEE 802.3 CRC-32 (`0xedb88320`) of `file[64..]` |
| `0x1c..0x3f` | `[u32; 9]` | `reserved` | Zero |

Every field behind the magic is `u32 LE`. The CRC-32 over `file[64..]` was computed for all 3 images on the owned robot and equals `body_crc32` in each.

### 2.2 Sub-Phase A — Boot-ROM Upload of `dtop` (`[VERIFIED-HW]`)

1. Parse `dtop` 64-byte header (`body = file[64..]`, verify `body.len() == body_len` and `crc32(body) == body_crc32`).
2. Poll `CMD52 R fn=0 0xf8` until `0x38` (Boot-ROM ready for burst 1).
3. For each 4,096-byte slice `chunk` of `body` (`27` bursts for `106,548 B`):
   - Before burst `i >= 2`, poll `CMD52 R fn=0 0xf8` until `0x48` (~1.6–8.6 ms).
   - Build a `4,352 B` (`17 × 256 B`) zero-initialized buffer:
     - `off 0x00..0x03`: ASCII `"WQFW"` (`57 51 46 57`)
     - `off 0x04..0x07`: `body_len` (`u32 LE`)
     - `off 0x08..0x0b`: `load_addr` (`u32 LE`)
     - `off 0x0c..0x0f`: `chunk.len()` (`u32 LE`: `0x1000` for full chunks, tail length `0x34` on last burst)
     - `off 0x10..0x10+chunk.len()`: raw `chunk` bytes (remainder zero-padded to `4,352 B`)
   - Write via `CMD53 W fn=1 BLK inc=0 addr=0x00000 cnt=17` (`arg=0x98000011`).
4. Poll `CMD52 R fn=0 0xf8` until `0x41` (~60 ms: DTOP firmware running).
5. **DTOP handoff doorbell:** `W 0xf1 = 0x01` -> `R 0xf5` (expect `0x01`) -> `W 0xf3 = 0x01` -> `R 0xd8` (expect `0x00`).

### 2.3 Sub-Phase B — DTOP `WQMG` Lockstep IPC (`fn=1`) (`[VERIFIED-HW]`)

Strictly alternating 1:1 `TX fn=1` -> wait `CCCR 0x05 & 0x02` -> read `0x09000` (`fn1_rx_wr_ptr - fn1_rx_rd_ptr`) -> `RX fn=1`.

**TX Frame (`fn=1 W`, `CMD53 addr = 24 + plen`):**

| Offset | Type | Value | Notes |
| --- | --- | --- | --- |
| `0x00..0x03` | `u32 LE` | `24 + plen` | Matches `CMD53 addr` (actual buffer length is `28 + plen`; SDIO block padding always covers the +4 B) |
| `0x04..0x07` | `u32 LE` | `7` | DTOP channel ID |
| `0x08..0x0b` | `u32 BE` | `16 + plen` | **Big-endian** inner length |
| `0x0c..0x0f` | `[u8; 4]` | `b"WQMG"` | `57 51 4d 47` |
| `0x10..0x13` | `u32 LE` | `cmd_id` | Opcode below |
| `0x14..0x17` | `u32 LE` | `plen` | Payload byte length |
| `0x18..0x1b` | `u32 LE` | `0` | Reserved/status (always `0`) |
| `0x1c..` | `[u8; plen]` | `payload` | Starts at byte **28** (`0x1c`) |

**RX Frame (`fn=1 R`, `CMD53 addr = 24 + rplen`):**

| Offset | Type | Value | Notes |
| --- | --- | --- | --- |
| `0x00..0x03` | `[u8; 4]` | `b"wqWQ"` | `77 71 57 51` |
| `0x04..0x05` | `u16 BE` | `0x0001` | Version/type |
| `0x06..0x07` | `u16 BE` | `16 + rplen` | **Big-endian** inner length |
| `0x08..0x0b` | `[u8; 4]` | `b"WQMG"` | `57 51 4d 47` |
| `0x0c` | `u8` | `cmd_id` | Echoes request `cmd_id` |
| `0x0d..0x0f` | `[u8; 3]` | `tag` | Firmware tag (e.g., `7d 01 2e`) |
| `0x10..0x13` | `u32 LE` | `rplen` | Reply payload length |
| `0x14..0x17` | `u32 LE` | `status_stamp` | Observed `0x5835cf00` on success |
| `0x18..` | `[u8; rplen]` | `reply_body` | Immediately followed at `0x18 + rplen` by piggybacked `0x09000` |

**Exact DTOP Boot & 4-Image Download Sequence (`[VERIFIED-HW]`):**

20-byte `ImageDesc` payload for `cmd=0x03` (`plen=20`): `[img_id: u32, load_addr: u32, entry_addr: u32, len: u32, crc32: u32]` (all LE). Data chunks use `cmd=0xa0` with `plen <= 1000` (`addr = 0x400` for 1,000 B chunks).

1. **Hello:** `cmd=0x20`, `plen=8`, payload `[4u32, 2u32]` -> `RX 0x20 (rplen=0)`.
2. **Chip Info & eFuse MAC (`GET_MAC`):** `cmd=0x07`, `plen=0` -> `RX 0x07 (rplen=32)`:
   - `off 0..1`: `u16 LE = 0x4366` (RF/chip ID, matches `wq9201_phy_1_1_4366_0102.bin`)
   - `off 2..3`: `u16 LE = 0x0102` (RF revision)
   - `off 4..9`: **6-byte eFuse WLAN MAC address** (e.g. `02:00:00:00:00:01`)
   - `off 10..15`: **6-byte eFuse BT MAC address** (`WLAN MAC + 1`)
   - `off 16..31`: 16-byte capability/SKU words
3. **OEM blob (`wq9201_oem_1_1_0366.bin`, `img_id = 4`, raw `256 B`, `load=0, entry=0, crc32=CRC32(oem)`):**
   - `cmd=0x02 (4 B: 4u32)` -> `RX 0x02 (4 B: 0u32)`
   - `cmd=0x05 (0 B)` -> `RX 0x05`
   - `cmd=0x03 (20 B: ImageDesc { 4, 0, 0, 256, crc32(oem) })` -> `RX 0x03`
   - `cmd=0xa0 (256 B: raw oem)` -> `RX 0xa0`
   - `cmd=0xa1 (0 B)` (commit OEM) -> `RX 0xa1`
   - `cmd=0x06 (0 B)` (close session) -> `RX 0x06`
4. **Board Config TLVs (`6 × cmd=0x30` + `cmd=0x21`, payload `[key: u32 LE, val_len: u32 LE, val: [u8; val_len]]`):**
   - `key=0x0101, len=2, val=[0x13, 0x02]`
   - `key=0x0101, len=2, val=[0x16, 0x00]`
   - `key=0x0101, len=2, val=[0x19, 0x00]`
   - `key=0x0101, len=2, val=[0x1a, 0x00]`
   - `key=0x0103, len=4, val=[0x00, 0x00, 0x01, 0x01]`
   - `key=0x0104, len=1, val=[0x00]`
   - `cmd=0x21 (0 B)` (apply config) -> `RX 0x21`
5. **Bluetooth FW (`wq9201_fw_bt_1_1_uart.bin`, `img_id = 3`, strip 64 B header -> `body_len`, `load/entry/crc32` from header):**
   - `cmd=0x02 (4 B: 3u32)` -> `RX 0x02 (4 B: 0u32)`
   - `cmd=0x05 (0 B)` -> `RX 0x05`
   - `cmd=0x03 (20 B: ImageDesc { 3, load_addr, entry_addr, body_len, body_crc32 })` -> `RX 0x03`
   - `51 × cmd=0xa0 (1000 B)` + `1 × cmd=0xa0 (260 B)` -> `RX 0xa0` each
   - `cmd=0xa3 (0 B)` (boot BT CPU) -> `RX 0xa3`
   - Wait ~90 ms, then `cmd=0x02 (4 B: 3u32)` -> `RX 0x02 (4 B: 0x00000008)` (bit 3 = BT running)
   - `cmd=0x06 (0 B)` -> `RX 0x06`
6. **PHY calibration (`wq9201_phy_1_1_4366_0102.bin`, `img_id = 5`, raw `12,288 B`, `load=0, entry=0, crc32=0`):**
   - `cmd=0x05 (0 B)` -> `RX 0x05`
   - `cmd=0x03 (20 B: ImageDesc { 5, 0, 0, 12288, 0 })` -> `RX 0x03`
   - `12 × cmd=0xa0 (1000 B)` + `1 × cmd=0xa0 (288 B)` -> `RX 0xa0` each
   - `cmd=0x06 (0 B)` -> `RX 0x06`
7. **Wi-Fi FW (`wq9201_fw_wifi_1_1_sdio.bin`, `img_id = 2`, strip 64 B header -> `body_len`, `load/entry/crc32` from header):**
   - `cmd=0x02 (4 B: 2u32)` -> `RX 0x02 (4 B: 0u32)`
   - `cmd=0x05 (0 B)` -> `RX 0x05`
   - `cmd=0x03 (20 B: ImageDesc { 2, load_addr, entry_addr, body_len, body_crc32 })` -> `RX 0x03`
   - `330 × cmd=0xa0 (1000 B)` + `1 × cmd=0xa0 (332 B)` -> `RX 0xa0` each
   - **`cmd=0xa2 (0 B)` (boot Wi-Fi CPU)** -> `RX 0xa2`
   - `cmd=0x06 (0 B)` -> `RX 0x06`
8. **Wi-Fi `BOOT_READY` signal (~3 ms after `cmd=0x06`):**
   - `CCCR 0x05` asserts `0x04` (`fn=2`).
   - `0x09000` reports `fn2_rx_wr_ptr = 0x24`, `fn2_rx_rd_ptr = 0x00`, `fn2_credit_win = 0x77` (119), `fn2_active_mask = 0x03`.
   - `CMD53 R fn=2 addr=0x24 (36 B)` returns a `0x33` RX subframe with `f0 = 6`, `seq = 0`, **`mt = 8` (`BOOT_READY`)**, `ilen = 8`, `body = [0; 8]`.
   - Card **does not re-enumerate** (`RCA=1` persists).
9. **Clean subsystem teardown (`fn=1`, observed before unbind):** `cmd=0xb1 (plen=0)` -> `RX 0xb1 (rplen=0)` before clearing `CCCR 0x04/0x02`.

---

## 3. Gate 3 — WLAN Control IPC Framing (`fn=2`)

### 3.1 SDIO `0x33` Transport Wrapper (`[VERIFIED-HW]`)

Every `fn=2` TX and RX packet uses the same `0x33` sync header word (`h0`):

```text
h0 = ((sub_len as u32) << 12) | class_flags
  bits [7:0]   = 0x33 (magic)
  bits [13:8]  = 0x20 (control IPC -> class_flags = 0x2033)
               | 0x08 (data / mgmt -> class_flags = 0x0833)
  bits [31:14] = sub_len >> 2 (sub_len is always 4-byte aligned)
```

**TX Frame (`fn=2 W`, `CMD53 addr = tot = 8 + sub_len`, where `sub_len = align4(24 + ilen)`):**

| Offset | Type | Field | Control (`ch=2`) | Data (`ch=1`) |
| --- | --- | --- | --- | --- |
| `0x00..0x03` | `u32 LE` | `tot` | `8 + sub_len` (`== CMD53 addr`) | `8 + sub_len` (`== CMD53 addr`) |
| `0x04..0x07` | `u32 LE` | `ch` | `2` | `1` |
| `0x08..0x0b` | `u32 LE` | `h0` | `(sub_len << 12) \| 0x2033` | `(sub_len << 12) \| 0x0833` |
| `0x0c..0x0f` | `u32 LE` | `h1` | `(tx_seq << 16) \| 0x4001` | `(tx_seq << 16) \| 0x1003` |
| `0x10..0x13` | `u32 LE` | `mt` | `1` (IPC command) | `0` (normal data), `1` (EAPOL/high-prio) |
| `0x14..0x1b` | `[u32; 2]` | `reserved` | `0, 0` | `0, 0` |
| `0x1c..0x1f` | `u32 LE` | `ilen` | `8 + param_len` | `96 + eth_len` |
| `0x20..` | `[u8; ilen]` | `body` | 8-byte `rwnx` msg header + `param` | 96-byte TX descriptor + payload |

- `tx_seq` is a 16-bit per-channel counter starting at `1` (`ch=2` and `ch=1` maintain independent counters).

**RX Subframe (`fn=2 R`, one or more concatenated subframes totaling `CMD53 addr` bytes, followed at `rx_buf[addr..]` by piggybacked `0x09000`):**

- **Exact RX subframe length formula (`0` exceptions across all frames):** `sub_len = align4(24 + ilen) + 4` (includes a 4-byte trailing footer after the aligned payload).

| Offset | Type | Field | Meaning |
| --- | --- | --- | --- |
| `0x00..0x03` | `u32 LE` | `h0` | `(sub_len << 12) \| 0x2033` (control) or `0x0833` (data/mgmt) |
| `0x04..0x05` | `u16 LE` | `f0` | `6` = control/event stream, `7` = RX data/mgmt stream |
| `0x06..0x07` | `u16 LE` | `rx_seq` | Per-stream incrementing `u16` (`f0=6` and `f0=7` independent) |
| `0x08..0x0b` | `u32 LE` | `mt` | `8`=BOOT_READY, `5`=CMD_ACK, `6`=MSG_CFM/IND, `11`=TX_CREDIT/CFM, `16`=TX_STATUS, `0x1000`=RX_FRAME |
| `0x0c..0x13` | `[u32; 2]` | `reserved` | `0, 0` |
| `0x14..0x17` | `u32 LE` | `ilen` | Payload byte length starting at `0x18` |
| `0x18..` | `[u8; ilen]` | `body` | `mt=5`: echoed `u16 msg_id` + 6 B; `mt=6`: 8 B `rwnx` hdr + param; `mt=0x1000`: 80 B RX desc + payload |

- **Two-part control reply:** Every `ch=2` TX command first gets an `mt=5` (`36 B`, `ilen=8`) command ACK echoing `msg_id`, followed (often concatenated in the same `CMD53 R fn=2` burst) by an `mt=6` `*_CFM` subframe carrying the confirmation payload.

### 3.2 `rwnx` 8-Byte Control Header (`[VERIFIED-HW]`)

At TX offset `0x20` (`ilen = 8 + param_len`) and RX `mt=6` offset `0x18` (`ilen = 8 + param_len`):

```text
id:        u16 LE  ((task_id << 10) | msg_idx)
dest_id:   u16 LE  TX: task_id (0=MM, 4=SCANU, 5=ME, 6=SM)
src_id:    u16 LE  TX: 0x001f (31 = host driver)
param_len: u16 LE  bytes following this 8-byte header
```

### 3.3 Observed Control Message Catalog & Boot/Scan Choreography (`[VERIFIED-HW]`)

| `(task-idx)` | `u16 id` | Name | Dir | `param_len` | Verified Fields / Notes |
| --- | --- | --- | --- | ---: | --- |
| `(0 - 0)` / `(0 - 1)` | `0x0000`/`0x0001` | `MM_RESET_REQ/CFM` | TX/RX | `0` / `0` | Soft MAC reset |
| `(0 - 2)` / `(0 - 3)` | `0x0002`/`0x0003` | `MM_START_REQ/CFM` | TX/RX | `92` / `0` | Starts MAC (Section 4.6; cold RF calibration takes `~550 ms`, split ACK + CFM) |
| `(0 - 4)` / `(0 - 5)` | `0x0004`/`0x0005` | `MM_VERSION_REQ/CFM` | TX/RX | `0` / `36` | First boot query; returns FW/LMAC/PHY version & feature bitmask |
| `(0 - 6)` / `(0 - 7)` | `0x0006`/`0x0007` | `MM_ADD_IF_REQ/CFM` | TX/RX | `10` / `2` | TX: `[iftype: u8 (0=STA), pad: u8=0, mac: [u8;6], p2p: u8=0, pad: u8=0]`; RX: `[status: u8, vif_idx: u8]` |
| `(0 - 8)` / `(0 - 9)` | `0x0008`/`0x0009` | `MM_REMOVE_IF_REQ/CFM` | TX/RX | `1` / `0` | TX: `[vif_idx: u8]` |
| `(0 - 36)`/`(0 - 37)` | `0x0024`/`0x0025` | `MM_KEY_ADD_REQ/CFM` | TX/RX | `44` / `4` | Install PTK/GTK (`[UNKNOWN]` body) |
| `(0 - 38)` | `0x0026` | `MM_KEY_DEL_REQ` | TX | — | Key deletion on teardown |
| `(0 - 68)` | `0x0044` | `MM_CHANNEL_SWITCH_IND` | RX | `4` | Channel switch complete (`sub=40 B`) |
| `(0 - 69)` | `0x0045` | `MM_CHANNEL_PRE_SWITCH_IND` | RX | `4` | Pre-switch pause TXQs (`sub=40 B`) |
| `(0 - 79)` | `0x004f` | `MM_CHANNEL_SURVEY_IND` | RX | `12` | `[freq: u16, noise_dbm: i8, pad: u8, time_ms: u32, busy_ms: u32]` (`sub=48 B`) |
| `(0 - 86)` | `0x0056` | `MM_CFG_RSSI_REQ` | TX | `3` | RSSI threshold config |
| `(0 - 109)`/`(0 - 110)` | `0x006d`/`0x006e` | `MM_SET_IP_REQ/CFM` | TX/RX | `5` / — | Post-DHCP IPv4 notify |
| `(0 - 111)`/`(0 - 112)` | `0x006f`/`0x0070` | `MM_INFO_NOTIFY_REQ/CFM` | TX/RX | `36` / `6` | Periodic/state notify |
| `(0 - 124)`/`(0 - 125)` | `0x007c`/`0x007d` | `MM_VERSION_EXT_REQ/CFM` | TX/RX | `0` / `23` | Extended version info (`ilen=31`) |
| `(0 - 128)` | `0x0080` | `MM_INI_CONF_REQ` | TX | `36` | INI settings (`mt=5` ACK only, no `mt=6` CFM) |
| `(0 - 132)` | `0x0084` | `MM_REG_DM_CODE_REQ` | TX | `1` | Regulatory domain code (`0x00`; `mt=5` ACK only) |
| `(4 - 0)` / `(4 - 1)` | `0x1000`/`0x1001` | `SCANU_START_REQ/CFM` | TX/RX | `340+ie` / `3` | Fixed `340 B` struct + inline `add_ies` (Section 4.7); CFM `[vif_idx, status, result_cnt]` |
| `(4 - 4)` | `0x1004` | `SCANU_RESULT_IND` | RX | `12+len` | Beacon/probe-resp scan result (`12 B` metadata + raw 802.11 mgmt frame, Section 4.7) |
| `(5 - 0)` / `(5 - 1)` | `0x1400`/`0x1401` | `ME_CONFIG_REQ/CFM` | TX/RX | `112` / `0` | HT/VHT/HE/PHY capabilities (Section 4.4) |
| `(5 - 2)` / `(5 - 3)` | `0x1402`/`0x1403` | `ME_CHAN_CONFIG_REQ/CFM` | TX/RX | `254` / `0` | 2.4 + 5 GHz channel table (`ChanDef`: `u16 freq, u8 band, u8 flags, i8 tx_power, u8 pad`, Section 4.5) |
| `(5 - 4)` / `(5 - 5)` | `0x1404`/`0x1405` | `ME_SET_CONTROL_PORT_REQ/CFM` | TX/RX | `2` / `0` | Open/close 802.1X controlled port after 4-way handshake |
| `(5 - 11)` | `0x140b` | `ME_TX_CREDITS_UPDATE_IND` | RX | — | Unsolicited TX credit update |
| `(5 - 19)`/`(5 - 20)` | `0x1413`/`0x1414` | `ME_SET_PS_MODE_REQ/CFM` | TX/RX | `1` / `0` | TX: `[ps_mode: u8]` (`0` = off) |
| `(5 - 25)`/`(5 - 26)` | `0x1419`/`0x141a` | `ME_TX_CREDIT_SIZE_REQ/CFM` | TX/RX | `0` / `1` | Queries TX credit pool size (`ilen=9`) |
| `(5 - 33)` | `0x1421` | `ME_SET_SECURE_PARAM_REQ` | TX | — | Security params before connect (`[UNKNOWN]` body) |
| `(5 - 35)` | `0x1423` | `ME_SET_REKEY_DATA_REQ` | TX | `41` | WoWLAN GTK rekey (`[UNKNOWN]` body) |
| `(6 - 0)` / `(6 - 1)` | `0x1800`/`0x1801` | `SM_CONNECT_REQ/CFM` | TX/RX | `123` / `4` | Association request (`[UNKNOWN]` body) |
| `(6 - 2)` | `0x1802` | `SM_CONNECT_IND` | RX | — | Association complete indication |
| `(6 - 3)` | `0x1803` | `SM_DISCONNECT_REQ` | TX | — | Disconnect STA |

---

## 4. Gate 3: FullMAC Init, STA Interface Creation, and Passive/Active Scan (`[VERIFIED-HW]`)

All payloads below were captured un-truncated (`cap = 512 B`, `perr = 0`) on `fn = 2` (`CMD53`, fixed `256 B` block size, `inc = 0`) during a cold unconfigured boot, STA interface creation, and single-channel passive scan on the owned RK3566 board, and cross-checked against `iw phy` capability reports from the same hardware.

### 4.1 Wire Framing & Parser Invariants (`[VERIFIED-HW]`)

Every `fn = 2` transaction follows Section 3.1 with these verified invariants:

- **`h0` length extraction:** Because `0x2033` sets bit 13 (`0x2000`) and `sub_len` is always 4-byte aligned, the host decoder must compute `sub_len = (h0 >> 12) & !3` (equivalently `(h0 >> 14) << 2`) and `class_flags = h0 & 0x3fff` (`0x2033` control, `0x0833` data/mgmt). Shifting `h0 >> 12` without clearing bit 13 over-reads control subframes by 2 bytes.
- **TX `RwnxMsgHdr` (`+0x20..+0x27`):** Across all observed host control commands (`68/68`), `dest_id == id >> 10` (`0` = MM, `4` = SCANU, `5` = ME, `6` = SM) and `src_id == 31` (`0x001f`).
- **RX uninitialized header/trailer fields:**
  - In `mt = 8` (`BOOT_READY`, `ilen = 8`), `body[4..8]` may be non-zero (`0x00000000` or `0x0000b070`). Match `f0 == 6 && mt == 8` without checking `body`.
  - In `mt = 5` (`CMD_ACK`, `ilen = 8`), only `body[0..2]` (`ack_id: u16 LE`) is valid; `body[2..8]` and the 4-byte subframe trailer contain stale IPC ring bytes.
  - In `mt = 6` (`MSG_CFM` / `MSG_IND`), `dest_id`, `src_id`, alignment padding, and the 4-byte subframe trailer contain stale uninitialized firmware memory (no checksum/CRC is present). Dispatch strictly on `id: u16` and `param_len: u16`.
- **ACK-only vs ACK+CFM commands:** Every TX command triggers an immediate `mt = 5` ACK (`~0.9–5.6 ms`), usually concatenated in the same `CMD53 R` burst as the `mt = 6` CFM. Two exceptions must be handled:
  1. **ACK-only (no `mt = 6` CFM):** `MM_REG_DM_CODE_REQ` (`0x0084`) and `MM_INI_CONF_REQ` (`0x0080`).
  2. **Split ACK + delayed CFM:** `MM_START_REQ` (`0x0002`) and `SCANU_START_REQ` (`0x1000`) deliver `mt = 5` ACK immediately and deliver their `mt = 6` CFM in a later RX burst.

### 4.2 Exact Gate 3 Boot-to-Scan Sequence & Timings (`[VERIFIED-HW]`)

| Step | TX Command (`id`, `dst`, `plen`) | `CMD53 W` (`addr`, `blk`) | RX Response (`addr`, subframes) | Observed Latency |
| --- | --- | --- | --- | --- |
| 0 | *(after `fn=1` `cmd=0xa2` + `cmd=0x06`)* | — | `addr=36`: `mt=8 BOOT_READY` (`rseq=0`) | ~3 ms after Wi-Fi boot |
| 1 | `MM_VERSION_REQ` (`0x0004`, `0`, `0 B`) | `40`, `1×256` | `addr=108`: `ACK(0x0004)` + `MM_VERSION_CFM` (`36 B`) | `0.93 ms` |
| 2 | `MM_VERSION_EXT_REQ` (`0x007c`, `0`, `0 B`) | `40`, `1×256` | `addr=96`: `ACK(0x007c)` + `MM_VERSION_EXT_CFM` (`23 B`) | `1.11 ms` |
| 3 | `ME_TX_CREDIT_SIZE_REQ` (`0x1419`, `5`, `0 B`) | `40`, `1×256` | `addr=76`: `ACK(0x1419)` + `ME_TX_CREDIT_SIZE_CFM` (`1 B`) | `0.98 ms` |
| 4 | `ME_CONFIG_REQ` (`0x1400`, `5`, `112 B`) | `152`, `1×256` | `addr=72`: `ACK(0x1400)` + `ME_CONFIG_CFM` (`0 B`) | `1.57 ms` |
| 5 | `MM_REG_DM_CODE_REQ` (`0x0084`, `0`, `1 B`) | `44`, `1×256` | `addr=36`: `ACK(0x0084)` only | `1.34 ms` |
| 6 | `ME_CHAN_CONFIG_REQ` (`0x1402`, `5`, `254 B`) | `296`, `2×256` | `addr=72`: `ACK(0x1402)` + `ME_CHAN_CONFIG_CFM` (`0 B`) | `1.54 ms` |
| 7 | `MM_INI_CONF_REQ` (`0x0080`, `0`, `36 B`) | `76`, `1×256` | `addr=36`: `ACK(0x0080)` only | `1.64 ms` |
| 8 | `MM_INFO_NOTIFY_REQ` (`0x006f`, `0`, `36 B`) ×2 | `76`, `1×256` | `addr=80`: `ACK(0x006f)` + `MM_INFO_NOTIFY_CFM` (`6 B`) | `1.0–1.4 ms` |
| 9 | `MM_START_REQ` (`0x0002`, `0`, `92 B`) | `132`, `1×256` | `addr=36`: `ACK(0x0002)` (`+1.5 ms`), then separate `addr=36`: `MM_START_CFM` (`0 B`) | **`550.1 ms`** cold (`3.9 ms` after soft `MM_RESET_REQ`) |
| 10 | `MM_ADD_IF_REQ` (`0x0006`, `0`, `10 B`) | `52`, `1×256` | `addr=76`: `ACK(0x0006)` + `MM_ADD_IF_CFM` (`2 B`) | `1.62 ms` |
| 11 | `ME_SET_PS_MODE_REQ` (`0x1413`, `5`, `1 B`) | `44`, `1×256` | `addr=72`: `ACK(0x1413)` + `ME_SET_PS_MODE_CFM` (`0 B`) | `2.41 ms` |
| 12 | `SCANU_START_REQ` (`0x1000`, `4`, `340 + add_ie_len`) | `380`, `2×256` | `addr=36`: `ACK(0x1000)` (`+5.6 ms`); `SCANU_RESULT_IND` (`+48.7 ms`); `addr=88`: `MM_CHANNEL_SURVEY_IND` + `SCANU_START_CFM` (`3 B`) | `119.1 ms` (1-ch passive) |

### 4.3 Version, Credit & Regulatory Messages

#### `MM_VERSION_CFM` (`id = 0x0005`, `plen = 36 B`) (`[VERIFIED-HW]`)

| Offset | Type | Field | Observed Value | Provenance / Notes |
| --- | --- | --- | --- | --- |
| `0x00..0x03` | `u32 LE` | `version_lmac` | `0x06080200` | Encodes `6.8.2.0` (`[31:24].[23:16].[15:8].[7:0]`) `[VERIFIED-HW]` |
| `0x04..0x07` | `u32 LE` | `version_machw_1` | `0x0012fffb` | MAC HW revision word 1 `[PROVISIONAL]` |
| `0x08..0x0b` | `u32 LE` | `version_machw_2` | `0x00014047` | MAC HW revision word 2 `[PROVISIONAL]` |
| `0x0c..0x0f` | `u32 LE` | `version_phy_1` | `0x02000000` | PHY version word 1 `[PROVISIONAL]` |
| `0x10..0x13` | `u32 LE` | `version_phy_2` | `0x00000000` | PHY version word 2 `[PROVISIONAL]` |
| `0x14..0x17` | `u32 LE` | `features` | `0xd03bffff` | Firmware feature bitmask; bits set: `0..17, 19, 20, 21, 28, 30, 31` `[VERIFIED-HW]` |
| `0x18..0x19` | `u16 LE` | `max_sta_nb` | `0x000c` (`12`) | Maximum station table entries `[PROVISIONAL]` |
| `0x1a` | `u8` | `max_vif_nb` | `0x04` (`4`) | Matches `iw phy` interface combination total `<= 4` `[VERIFIED-HW]` |
| `0x1b..0x1c` | `[u8; 2]` | `default_country` | `"CN"` (`43 4e`) | ASCII default regulatory code `[VERIFIED-HW]` |
| `0x1d..0x23` | `[u8; 7]` | `ext_tail` | `01 00 ff 03 00 00 00` | `[UNKNOWN]` field semantics |

#### `MM_VERSION_EXT_REQ` / `MM_VERSION_EXT_CFM` (`0x007c` / `0x007d`) (`[VERIFIED-HW]`)

- `REQ`: `plen = 0`.
- `CFM`: `plen = 23 B`. Format: `[0x69, wlan_mac[6], 0x00 * 16]` (e.g., `69 02 00 00 00 00 01 00 ... 00`; bytes `+0x01..+0x06` echo the 6-byte eFuse WLAN MAC address).

#### `ME_TX_CREDIT_SIZE_REQ` / `ME_TX_CREDIT_SIZE_CFM` (`0x1419` / `0x141a`) (`[VERIFIED-HW]`)

- `REQ`: `plen = 0`.
- `CFM`: `plen = 1 B`. Byte `0 = 0x77` (`119`), matching `0x09000` byte `0x3c` (`fn2_credit_win = 119`).

#### `MM_REG_DM_CODE_REQ` (`0x0084`, `plen = 1 B`) (`[VERIFIED-HW]`)

- Byte `0 = 0x00` (default regulatory domain selector). Returns `mt = 5` ACK only (no `mt = 6` CFM).

#### `MM_INI_CONF_REQ` (`0x0080`, `plen = 36 B`) (`[VERIFIED-HW]`)

- Observed 36-byte payload: `00 20 00 01 1d 00 bf 00` followed by `28` zero bytes (`[UNKNOWN]` individual field meanings). Returns `mt = 5` ACK only (no `mt = 6` CFM).

#### `MM_INFO_NOTIFY_REQ` / `MM_INFO_NOTIFY_CFM` (`0x006f` / `0x0070`) (`[VERIFIED-HW]`)

- Boot-time `REQ` (`plen = 36 B`): `[0x00, 0xff, 0x25, 0x00, 0x00 * 32]`.
- Boot-time `CFM` (`plen = 6 B`): `25 00 02 00 00 11` (`u16 info_id = 0x0025`, `u16 data_len = 2`, `data = [0x00, 0x11]` `[PROVISIONAL]`).
- Observed twice at boot; whether omitting `0x006f` is safe during minimal bare-metal bring-up is `[UNKNOWN]` (sending the exact 36-byte boot query is low-risk and verified).

### 4.4 `ME_CONFIG_REQ` / `ME_CONFIG_CFM` (`0x1400` / `0x1401`, `plen = 112 B` / `0 B`) (`[VERIFIED-HW]`)

Every capability word in the 112-byte (`0x70 B`) `ME_CONFIG_REQ` matches the hardware's `iw phy` report bit-for-bit (1×1 SISO, HT20/40, VHT20/40/80, HE20/40/80):

| Offset | Size | Field | Observed Bytes / Value | Cross-Check vs `iw phy` |
| --- | --- | --- | --- | --- |
| `0x00..0x01` | `2 B` | `ht_capa_info` (`u16 LE`) | `0x0963` (`63 09`) | Exact match (`0x963`: RX LDPC, HT20/40, Static SM PS, SGI 20/40, 1-stream RX STBC, 7935 AMSDU, No DSSS/CCK HT40) |
| `0x02` | `1 B` | `a_mpdu_param` (`u8`) | `0x1f` | Bits `[1:0]=3` (65,535 B), `[4:2]=7` (16 us spacing) |
| `0x03..0x12` | `16 B` | `mcs_rate` (`[u8; 16]`) | `ff 00 ... 00` | 1×1 SISO MCS 0–7 |
| `0x13` | `1 B` | `pad` | `0x00` | Alignment pad |
| `0x14..0x15` | `2 B` | `ht_extended_capa` (`u16 LE`) | `0x0000` | `0` |
| `0x16..0x17` | `2 B` | `pad` | `0x0000` | Alignment pad |
| `0x18..0x1b` | `4 B` | `tx_beamforming_capa` (`u32 LE`) | `0x00000000` | `0` |
| `0x1c` | `1 B` | `asel_capa` (`u8`) | `0x00` | `0` |
| `0x1d..0x1f` | `3 B` | `pad` | `00 00 00` | Ends 32-byte `mac_htcapability` at `0x20` |
| `0x20..0x23` | `4 B` | `vht_capa_info` (`u32 LE`) | `0x33907131` (`31 71 90 33`) | Exact match (`0x33907131`) |
| `0x24..0x25` | `2 B` | `rx_mcs_map` (`u16 LE`) | `0xfffe` (`fe ff`) | 1 stream MCS 0–9 (`0b10`), streams 2–8 unsupported (`0b11`) |
| `0x26..0x27` | `2 B` | `rx_highest` (`u16 LE`) | `0x0186` (`390`) | Exact match (`390 Mbps`) |
| `0x28..0x29` | `2 B` | `tx_mcs_map` (`u16 LE`) | `0xfffe` (`fe ff`) | 1 stream MCS 0–9 |
| `0x2a..0x2b` | `2 B` | `tx_highest` (`u16 LE`) | `0x0186` (`390`) | Exact match (`390 Mbps`; ends 12-byte `mac_vhtcapability` at `0x2c`) |
| `0x2c..0x31` | `6 B` | `he_mac_cap_info` (`[u8; 6]`) | `02 00 02 00 00 00` | Exact match (TWT Requester + All Ack) |
| `0x32..0x3c` | `11 B` | `he_phy_cap_info` (`[u8; 11]`) | `06 70 fa 5b 0d c0 cf 04 82 32 00` | Exact match (`0x0670fa5b0dc0cf04823200`) |
| `0x3d` | `1 B` | `pad` | `0x00` | Alignment pad before `u16` MCS table |
| `0x3e..0x49` | `12 B` | `he_mcs_supp` (`[u16 LE; 6]`) | `fffe, fffe, ffff, ffff, ffff, ffff` | RX/TX `<=80 MHz` 1-stream MCS 0–11; 160 & 80+80 unsupported |
| `0x4a..0x62` | `25 B` | `he_ppe_thres` (`[u8; 25]`) | `38 1c c7 01` + `21 × 0x00` | Exact match (`0x38 0x1c 0xc7 0x01`) |
| `0x63` | `1 B` | `pad` | `0x00` | Ends 56-byte `mac_hecapability` at `0x64` |
| `0x64..0x65` | `2 B` | `tx_lft` (`u16 LE`) `[PROVISIONAL]` | `0x0064` (`100`) | TX lifetime (ms) `[PROVISIONAL]` |
| `0x66` | `1 B` | `phy_bw_max` (`u8`) `[PROVISIONAL]` | `0x02` | Max PHY bandwidth (`0`=20, `1`=40, `2`=80 MHz) `[PROVISIONAL]` |
| `0x67` | `1 B` | `ht_supp` (`u8`) `[PROVISIONAL]` | `0x01` | HT enabled |
| `0x68` | `1 B` | `vht_supp` (`u8`) `[PROVISIONAL]` | `0x01` | VHT enabled |
| `0x69` | `1 B` | `he_supp` (`u8`) `[PROVISIONAL]` | `0x01` | HE enabled |
| `0x6a` | `1 B` | `he_ul_on` (`u8`) `[PROVISIONAL]` | `0x00` | HE UL OFDMA off |
| `0x6b` | `1 B` | `ps_on` (`u8`) `[PROVISIONAL]` | `0x00` | Power save off |
| `0x6c` | `1 B` | `ant_div_on` (`u8`) `[PROVISIONAL]` | `0x00` | Antenna diversity off |
| `0x6d` | `1 B` | `dpsm` (`u8`) `[PROVISIONAL]` | `0x01` | Dynamic power save flag `[PROVISIONAL]` |
| `0x6e..0x6f` | `2 B` | `pad` | `00 00` | Struct tail alignment to `112 B` |

- `ME_CONFIG_CFM` (`0x1401`): `plen = 0`.

### 4.5 `ME_CHAN_CONFIG_REQ` / `ME_CHAN_CONFIG_CFM` (`0x1402` / `0x1403`, `plen = 254 B` / `0 B`) (`[VERIFIED-HW]`)

#### 6-Byte `ChanDef` Element (`#[repr(C)]`, shared by `ME_CHAN_CONFIG_REQ` and `SCANU_START_REQ`)

| Offset | Type | Field | Verified Values |
| --- | --- | --- | --- |
| `0x00..0x01` | `u16 LE` | `freq` | Center frequency in MHz (e.g., `2412` = `0x096c`, `5180` = `0x143c`) |
| `0x02` | `u8` | `band` | `0` = 2.4 GHz, `1` = 5 GHz |
| `0x03` | `u8` | `flags` | `0x00` = unrestricted active; bit 0 (`0x01`) = `NO_IR` / passive-only; bit 2 (`0x04`) = `RADAR` / DFS (`0x05` = `NO_IR \| RADAR`) |
| `0x04` | `i8` | `tx_power` | Max TX power in dBm (`20` = `0x14`) |
| `0x05` | `u8` | `pad` | `0x00` |

#### `ME_CHAN_CONFIG_REQ` Layout (`254 B` = `0xfe B`)

| Offset | Size | Field | Observed Contents |
| --- | --- | --- | --- |
| `0x00..0x53` | `84 B` | `chan2G4[14]` | 14 entries: ch 1–11 (`2412..2462 MHz`, `band=0`, `flags=0x00`, `txp=20`); ch 12–14 (`2467, 2472, 2484 MHz`, `band=0`, `flags=0x01`, `txp=20`) |
| `0x54..0xfb` | `168 B` | `chan5G[28]` | 25 populated entries (`band=1`, `txp=20`): UNII-1 (`5180..5240`, `flags=0x01`), UNII-2A/2C DFS (`5260..5320` & `5500..5720`, `flags=0x05`), UNII-3 (`5745..5825`, `flags=0x01`); slots `[25..27]` all zero |
| `0xfc` | `1 B` | `chan2G4_cnt` | `14` (`0x0e`) |
| `0xfd` | `1 B` | `chan5G_cnt` | `25` (`0x19`) |

- `ME_CHAN_CONFIG_CFM` (`0x1403`): `plen = 0`.

### 4.6 `MM_START_REQ` / `MM_START_CFM` (`0x0002` / `0x0003`) & `MM_ADD_IF_REQ` / `MM_ADD_IF_CFM` (`0x0006` / `0x0007`) (`[VERIFIED-HW]`)

#### `MM_START_REQ` (`plen = 92 B`) / `MM_START_CFM` (`plen = 0 B`)

Only two 32-bit words in the 92-byte payload are non-zero:

| Offset | Type | Field | Observed Value | Notes |
| --- | --- | --- | --- | --- |
| `0x00..0x03` | `u32 LE` | `phy_cfg.parameters[0]` | `0x0000000f` (`15`) | Identical across both captures `[VERIFIED-HW]` |
| `0x04..0x3f` | `[u32; 15]` | `phy_cfg.parameters[1..16]` | all `0` | 60 bytes zero |
| `0x40..0x43` | `u32 LE` | `uapsd_timeout` `[PROVISIONAL]` | `0x00000000` | `0` |
| `0x44..0x47` | `u32 LE` | `lp_clk_accuracy` `[PROVISIONAL]` | `0x00000014` (`20`) | 20 ppm low-power clock accuracy `[PROVISIONAL]` |
| `0x48..0x5b` | `[u32; 5]` | `tx_timeout[4]` / `reserved` | all `0` | 20 bytes zero |

- **Timing constraint `[VERIFIED-HW]`:** The first `MM_START_REQ` after cold firmware boot triggers internal RF/PHY calibration and takes **`~550 ms`** (`550.1–552.8 ms`) between TX and `MM_START_CFM` (delivered as a separate RX burst after the immediate `1.5 ms` `mt = 5` ACK). Subsequent warm `MM_START_REQ` after `MM_RESET_REQ` completes in `~3.9 ms`. Use a timeout `>= 2,000 ms` on `MM_START_CFM`.

#### `MM_ADD_IF_REQ` (`plen = 10 B`) / `MM_ADD_IF_CFM` (`plen = 2 B`)

| Offset | Type | Field | Observed Value | Notes |
| --- | --- | --- | --- | --- |
| `0x00` | `u8` | `if_type` | `0x00` | `0` = STA (`managed`) `[VERIFIED-HW]` |
| `0x01` | `u8` | `pad` | `0x00` | **Mandatory 1-byte alignment pad before `mac_addr`** `[VERIFIED-HW]` |
| `0x02..0x07` | `[u8; 6]` | `mac_addr` | e.g., `02:00:00:00:00:01` | Exact match to eFuse WLAN MAC from `fn=1 cmd=0x07` (offset `+0x02`, NOT `+0x01`) `[VERIFIED-HW]` |
| `0x08` | `u8` | `p2p` | `0x00` | Non-P2P interface `[VERIFIED-HW]` |
| `0x09` | `u8` | `pad` | `0x00` | Struct tail padding to `10 B` |

- **`MM_ADD_IF_CFM` (`plen = 2 B`):** Observed `[0x00, 0x00]` (`status = 0` OK, `inst_nbr = 0` first VIF; exact byte ordering `[status, inst_nbr]` vs `[inst_nbr, status]` is `[PROVISIONAL]` until a second VIF with `inst_nbr = 1` is observed).
- **`ME_SET_PS_MODE_REQ` / `CFM` (`0x1413` / `0x1414`):** `REQ` `plen = 1 B` (`[0x00]` = power save off); `CFM` `plen = 0 B`.

### 4.7 Scanning: `SCANU_START_REQ`, `SCANU_RESULT_IND`, `RX_FRAME`, `MM_CHANNEL_SURVEY_IND`, `SCANU_START_CFM` (`[VERIFIED-HW]`)

#### `SCANU_START_REQ` (`id = 0x1000`, `plen = 340 + add_ie_len`)

Fixed 340-byte (`0x154 B`) header followed immediately by optional inline probe-request IEs (`add_ie_len <= 200 B` per `iw phy`; `plen = 340` when `add_ie_len == 0`, observed `plen = 479 = 340 + 139` when extra IEs are present):

| Offset | Size | Field | Observed (1-ch Passive ch 1) | Notes |
| --- | --- | --- | --- | --- |
| `0x000..0x0fb` | `252 B` | `chan[42]` (`[ChanDef; 42]`) | `[0] = {2412, band=0, flags=0x01, txp=20, pad=0}`; `[1..41] = 0` | Same 6-byte `ChanDef` as `ME_CHAN_CONFIG_REQ`. Set `flags = 0x01` for passive scan, `0x00` for active scan on unrestricted 2.4 GHz channels. |
| `0x0fc..0x13d` | `66 B` | `ssid[2]` (`[MacSsid; 2]`) | all `0` (`ssid_cnt = 0`) | `MacSsid = { length: u8, array: [u8; 32] }` (`33 B` packed, matching `iw phy` `max # scan SSIDs: 2` and verified against `SM_CONNECT_REQ` byte `0 = ssid_len`) `[VERIFIED-HW]` |
| `0x13e..0x143` | `6 B` | `bssid` | `ff ff ff ff ff ff` | Wildcard broadcast BSSID |
| `0x144..0x147` | `4 B` | `add_ies` (`u32 LE`) `[PROVISIONAL]` | `0x00000000` | `0` on SDIO (IEs are passed inline at `+0x154`) |
| `0x148..0x149` | `2 B` | `add_ie_len` (`u16 LE`) `[PROVISIONAL]` | `0x0000` | Inline IE byte count at `+0x154..+0x154+add_ie_len` |
| `0x14a` | `1 B` | `vif_idx` (`u8`) | `0x00` | VIF index from `MM_ADD_IF_CFM` |
| `0x14b` | `1 B` | `chan_cnt` (`u8`) | `0x01` | Number of valid entries in `chan[0..chan_cnt]` (`<= 42`) `[VERIFIED-HW]` |
| `0x14c` | `1 B` | `ssid_cnt` (`u8`) | `0x00` | `0` = passive (no probe reqs); `1` with `ssid[0].length = 0` = wildcard active scan `[PROVISIONAL]` |
| `0x14d` | `1 B` | `no_cck` (`u8`) `[PROVISIONAL]` | `0x00` | `0` = allow CCK rates |
| `0x14e..0x14f` | `2 B` | `pad` | `00 00` | Alignment pad before `duration` |
| `0x150..0x153` | `4 B` | `duration` (`u32 LE`) `[PROVISIONAL]` | `0x00000000` | `0` = firmware default dwell (`110,000 us` passive observed in `MM_CHANNEL_SURVEY_IND`) |
| `0x154..` | `add_ie_len` | `inline_ies` | *(absent when `add_ie_len == 0`)* | Present in active scans with extra IEs (`340 + 139 = 479 B` observed) `[VERIFIED-HW]` |

#### `SCANU_RESULT_IND` (`id = 0x1004`, `f0 = 6`, `mt = 6`, `plen = 12 + length`) (`[VERIFIED-HW]`)

Beacons and Probe Responses matched during scan arrive as standard control-channel (`f0 = 6`, `mt = 6`) indications carrying a **12-byte metadata header** immediately followed by the complete FCS-free 802.11 management frame (`plen == 12 + length` across `11/11` checked samples):

| Offset in `param` | Type | Field | Observed Values |
| --- | --- | --- | --- |
| `0x00..0x01` | `u16 LE` | `length` | Exact 802.11 frame length in bytes (no trailing 4-byte FCS; e.g., `303 B` for a `315 B` `plen`) |
| `0x02..0x03` | `u16 LE` | `framectrl` | 802.11 Frame Control (`0x0080` Beacon, `0x0050` / `0x0850` Probe Response) |
| `0x04..0x05` | `u16 LE` | `center_freq` | Channel center frequency in MHz (e.g., `2412`, `2437`, `2462`, `2472`) |
| `0x06` | `u8` | `band` | `0` = 2.4 GHz, `1` = 5 GHz |
| `0x07` | `u8` | `sta_idx` | `0xff` (`255`, unassociated) |
| `0x08` | `u8` | `inst_nbr` | `0` (VIF index) |
| `0x09` | `i8` | `rssi` | Signed dBm (e.g., `0xb5` = `-75 dBm`, range `-40..-79 dBm` observed) |
| `0x0a..0x0b` | `[u8; 2]` | `reserved` | `0x00, 0x00` |
| `0x0c..` | `[u8; length]` | `frame` | Raw 802.11 mgmt frame: 24 B MAC header (`FC`, `Dur`, `A1`, `A2`, `A3`, `SeqCtrl`) + 12 B fixed (`TSF: u64`, `beacon_int: u16`, `cap: u16`) + tagged IEs (`0` = SSID, `1` = Rates, `3` = DS/Channel, `48` = RSN, etc.) |

#### Unsolicited Management Frames via `RX_FRAME` (`f0 = 7`, `mt = 0x1000`) (`[VERIFIED-HW]`)

Non-scan management frames (such as overheard Probe Requests during scan, and later Auth/Assoc/Action/Deauth frames) arrive on the `f0 = 7` (`class_flags = 0x0833`) RX channel with an 80-byte RX descriptor (`sub+0x18..+0x67`, i.e., `desc+0x00..+0x4f`) followed by the raw FCS-free 802.11 MPDU at **`sub+0x68`** (`ilen = 80 + mpdu_len`). Full 512-byte capture settles the tail of the 80-byte RX descriptor (`desc+0x40..+0x4f`):

| `sub` Off | `desc` Off | Type | Field | Observed (Probe Req on ch 1) |
| --- | --- | --- | --- | --- |
| `+0x18..+0x19` | `+0x00..+0x01` | `u16 LE` | `rx_desc_tag` | `0x0003` (constant across mgmt and data RX) |
| `+0x1a..+0x1b` | `+0x02..+0x03` | `u16 LE` | `seq_ctrl` | Matches 802.11 Sequence Control (`0xe310`) |
| `+0x28..+0x2b` | `+0x10..+0x13` | `u32 LE` | `mpdu_len` | `46` (`0x2e`; `80 + 46 = 126 = ilen`) |
| `+0x2c..+0x33` | `+0x14..+0x1b` | `u64 LE` | `tsf_us` | 64-bit TSF timestamp in microseconds |
| `+0x34..+0x3f` | `+0x1c..+0x27` | `[u32; 3]` | `phy_rx_vec` | Hardware PHY RX vector (`desc+0x24` low byte carries signed RSSI1, `0xff` on unused chain 2) |
| `+0x58` | `+0x40` | `u8` | `band` | `0` (2.4 GHz) `[VERIFIED-HW]` |
| `+0x59` | `+0x41` | `u8` | `bw` | `0` (20 MHz) `[PROVISIONAL]` |
| `+0x5a..+0x5b` | `+0x42..+0x43` | `u16 LE` | `prim20_freq` | `2412` (`0x096c`, MHz) `[VERIFIED-HW]` |
| `+0x5c..+0x5d` | `+0x44..+0x45` | `u16 LE` | `center1_freq` | `2412` (`0x096c`, MHz) `[VERIFIED-HW]` |
| `+0x5e..+0x5f` | `+0x46..+0x47` | `u16 LE` | `center2_freq` | `2412` (`0x096c`, MHz) `[VERIFIED-HW]` |
| `+0x60` | `+0x48` | `u8` | `flags` | `0x02` (non-AMSDU MPDU / mgmt) `[PROVISIONAL]` |
| `+0x61` | `+0x49` | `u8` | `vif_idx` | `0xff` (`255`, matches `mgmt_rx vif=255`) `[VERIFIED-HW]` |
| `+0x62` | `+0x4a` | `u8` | `sta_idx` | `0xff` (`255`, matches `mgmt_rx sta=255`) `[VERIFIED-HW]` |
| `+0x63..+0x67` | `+0x4b..+0x4f` | `[u8; 5]` | `reserved` | all `0` |
| `+0x68..` | `+0x50..` | `[u8; mpdu_len]` | `mpdu` | Raw 802.11 management frame (no FCS) `[VERIFIED-HW]` |

#### `MM_CHANNEL_SURVEY_IND` (`0x004f`, `plen = 12 B`) & `SCANU_START_CFM` (`0x1001`, `plen = 3 B`) (`[VERIFIED-HW]`)

Arriving concatenated in the final scan-completion RX burst (`addr = 88 = 48 + 40`):

- **`MM_CHANNEL_SURVEY_IND` (`plen = 12 B`):** `[freq: u16 LE = 2412, noise_dbm: i8 = -94 (0xa2), pad: u8 = 0, chan_time_us: u32 LE = 110000, chan_time_busy_us: u32 LE = 31]`.
- **`SCANU_START_CFM` (`plen = 3 B`):** `[vif_idx: u8 = 0, status: u8 = 0, result_cnt: u8 = 1]` (`status == 0` indicates success; `result_cnt` counts the `SCANU_RESULT_IND` messages emitted during the scan).

### 4.8 Piggybacked `0x09000` Credit/Pointer Progression & Gate 4 Notes (`[VERIFIED-HW]`)

Across all 18 `fn = 2` RX transfers from `BOOT_READY` through `SCANU_START_CFM`:

- **`fn2_rx_wr_ptr` / `fn2_rx_rd_ptr`:** Advance monotonically from `36` (`BOOT_READY`) to `1,544` (`SCANU_START_CFM`) by exact `CMD53 addr` increments; every piggybacked status block at `rx_buf[addr..]` reflects the post-read state (`rd_ptr == wr_ptr`, `pending == 0`), allowing the host to skip a redundant `0x09000` poll when `pending == 0`.
- **Control TX credit accounting (`0x3c..0x3f`):** Starts at `[119, 0, 119, 3]` on `BOOT_READY` and advances `fn2_tx_done_seq` by `+1` on every `ch = 2` TX command (`0 -> 13` across 13 commands, `head = (119 + done_seq) & 0xff`), confirming `ch = 2` control commands consume and return 1 credit from the same 119-credit `fn = 2` pool.
- **Full 7-function credit layout (`0x38..0x53`):** The un-truncated piggyback tail reveals `0x40..0x43 = [0x02, 0x00, 0x02, 0x03]` (`fn = 3` credit slot, `win = 2`) and zeros across `0x44..0xff`, confirming the 256-byte `0x09000` block consists of `rx_wr_ptr[7]` (`0x00..0x1b`), `rx_rd_ptr[7]` (`0x1c..0x37`), and `tx_credits[7]` (`0x38..0x53`).

---

## 5. Gate 4 — WPA2-PSK Association, Key Install, and Ethernet TX/RX Data Path (`[VERIFIED-HW]`)

All verified wire formats and timings below come from owned-hardware `fn = 2` (`CMD53`) bus telemetry during WPA2-PSK (AES-CCMP-128) association, 4-way EAPOL handshake, DHCPv4, ARP, and IPv4/IPv6 data transfer. All identifiers below use synthetic RFC/IEEE values (`02:00:00:00:00:01` STA MAC, `02:00:00:00:00:02` AP BSSID, `192.0.2.2` IPv4, `"example"` SSID).

### 5.1 End-to-End Gate 4 Choreography (`[VERIFIED-HW]`)

Starting from an initialized STA interface (`vif_idx = 0` from Section 4.6, `ME_SET_PS_MODE_REQ(0)` complete):

| Phase | Direction & Message (`id`, `plen`) | `CMD53` Wire Size | Response / Observed Timing |
| --- | --- | --- | --- |
| 1. Security params | TX `ch=2`: `ME_SET_SECURE_PARAM_REQ` (`0x1421`, `16 B`) | `tot = 56`, `1×256` | `mt = 5` ACK only (`+1.1 ms`) |
| 2. Associate | TX `ch=2`: `SM_CONNECT_REQ` (`0x1800`, `123 B`) | `tot = 164`, `1×256` | `ACK(0x1800)` + `SM_CONNECT_CFM` (`0x1801`, `1 B`, `+0.9 ms`) |
| 3. FW Auth/Assoc | RX `f0=6`: targeted `SCANU_RESULT_IND` ×N, `MM_CHANNEL_SURVEY_IND`, `MM_CHANNEL_SWITCH_IND` (`0x0044`, `4 B`), then `SM_CONNECT_IND` (`0x1802`, `1,024 B`) | `sub = 1,060 B` (`SM_CONNECT_IND`) | Autonomous 802.11 Open Auth + Assoc in FW (`+612 ms` after `SM_CONNECT_REQ`) |
| 4a. EAPOL M1 | RX `f0=7`, `mt = 0x1000` (may concatenate right after `SM_CONNECT_IND` in the same `CMD53 R` burst!) | `sub = 224 B`, `ilen = 193`, `mpdu = 113 B` | Decapsulated Ethernet II (`0x888e`) at `sub+0x68` (`14 + 4 + 95 = 113 B`) |
| 4b. EAPOL M2 | TX `ch=1`, `mt = 1`, `tx_flags = 0x0042` | `tot = 264`, `ilen = 231`, `eth = 135 B` | Raw Ethernet II (`0x888e`) at `+0x80` (`14 + 121 = 135 B`, `+12 ms`) |
| 4c. EAPOL M3 | RX `f0=7`, `mt = 0x1000` | `sub = 280 B`, `ilen = 249`, `mpdu = 169 B` | Decapsulated Ethernet II (`0x888e`) at `sub+0x68` (`14 + 155 = 169 B`, `+2 ms`) |
| 4d. EAPOL M4 | TX `ch=1`, `mt = 1`, `tx_flags = 0x0042` | `tot = 244`, `ilen = 209`, `eth = 113 B` | Firmware sends `f0 = 6, mt = 0x10` (`ilen = 1, body = [0x01]`, `+1.7 ms`) confirming M4 TX |
| 5a. Install GTK | TX `ch=2`: `MM_KEY_ADD_REQ` (`0x0024`, `44 B`, `key_idx = 1`, `sta_idx = 0xff`) | `tot = 84`, `1×256` | `ACK(0x0024)` + `MM_KEY_ADD_CFM` (`0x0025`, `2 B`, `+2.1 ms`) |
| 5b. Install PTK | TX `ch=2`: `MM_KEY_ADD_REQ` (`0x0024`, `44 B`, `key_idx = 0`, `sta_idx = ap_idx`) | `tot = 84`, `1×256` | `ACK(0x0024)` + `MM_KEY_ADD_CFM` (`0x0025`, `2 B`, `+1.0 ms`) |
| 5c. RSSI *(opt.)* | TX `ch=2`: `MM_CFG_RSSI_REQ` (`0x0056`, `3 B`) | `tot = 44`, `1×256` | `mt = 5` ACK only (`+1.0 ms`) |
| 6. Open port | TX `ch=2`: `ME_SET_CONTROL_PORT_REQ` (`0x1404`, `2 B`: `[ap_idx, 1]`) | `tot = 44`, `1×256` | `ACK(0x1404)` + `ME_SET_CONTROL_PORT_CFM` (`0x1405`, `0 B`, `+1.4 ms`) |
| 7. Data / DHCP | TX `ch=1`, `mt = 0`, `tx_flags = 0x0002` / RX `f0=7`, `mt = 0x1000` (`flags = 0x00`) | `tot = 8 + align4(120 + eth_len)` | Raw Ethernet II frames (`0x0800` IPv4 / `0x0806` ARP / `0x86dd` IPv6) |
| 8. Notify IPv4 | TX `ch=2`: `MM_SET_IP_REQ` (`0x006d`, `5 B`: `[vif_idx, ipv4[4]]`) | `tot = 48`, `1×256` | `ACK(0x006d)` + `MM_SET_IP_CFM` (`0x006e`, `0 B`, `+1.5 ms`) |
| 9. Teardown | TX `ch=2`: `SM_DISCONNECT_REQ` (`0x1803`) -> `MM_REMOVE_IF_REQ` (`0x0008`, `[vif_idx]`) -> `MM_RESET_REQ` (`0x0000`, `0 B`) + `MM_KEY_DEL_REQ` (`0x0026`) | — | Clean STA disconnect and key flush |

- **Optional WoWLAN message:** Stock Linux also sends `ME_SET_REKEY_DATA_REQ` (`0x1423`, `41 B`, ACK-only) right after opening the controlled port for WoWLAN GTK rekey offload; not required for active bare-metal STA operation.

### 5.2 Association & Security Control Messages

#### `ME_SET_SECURE_PARAM_REQ` (`id = 0x1421`, `dst = 5`, `plen = 16 B`) (`[VERIFIED-HW]`)

Sent immediately before `SM_CONNECT_REQ`; returns `mt = 5` ACK only (no `mt = 6` CFM).

| Offset | Type | Field | Observed (WPA2-PSK CCMP) | Notes |
| --- | --- | --- | --- | --- |
| `0x00` | `u8` | `vif_idx` | `0x00` | STA VIF index |
| `0x01` | `u8` | `wpa_versions` | `0x02` | `2` = WPA2 / RSN |
| `0x02..0x03` | `u16 LE` | `pad` | `0x0000` | Alignment pad |
| `0x04..0x07` | `u32 LE` | `akm_suite` | `0x000fac02` (`02 ac 0f 00`) | IEEE 802.11 RSNA AKM `00-0f-ac:2` (PSK) |
| `0x08..0x0b` | `u32 LE` | `cipher_pairwise` | `0x000fac04` (`04 ac 0f 00`) | IEEE 802.11 RSNA cipher `00-0f-ac:4` (AES-CCMP-128) |
| `0x0c..0x0f` | `u32 LE` | `cipher_group` | `0x000fac04` (`04 ac 0f 00`) | IEEE 802.11 RSNA cipher `00-0f-ac:4` (AES-CCMP-128) |

#### `SM_CONNECT_REQ` (`id = 0x1800`, `dst = 6`, `plen = 123 B`) & `SM_CONNECT_CFM` (`id = 0x1801`, `plen = 1 B`) (`[VERIFIED-HW]`)

| Offset | Size | Type | Field | Observed (WPA2-PSK CCMP on 5200 MHz) | Notes |
| --- | --- | --- | --- | --- | --- |
| `0x00..0x20` | `33 B` | `MacSsid` | `ssid` | `[len: u8, bytes: [u8; 32]]` | Zero-padded SSID (`length <= 32`) `[VERIFIED-HW]` |
| `0x21..0x26` | `6 B` | `[u8; 6]` | `bssid` | `02:00:00:00:00:02` | Target AP BSSID (or wildcard `ff*6`) `[VERIFIED-HW]` |
| `0x27` | `1 B` | `u8` | `pad` | `0x00` (uninitialized in Linux) | Alignment pad before `ChanDef` `[VERIFIED-HW]` |
| `0x28..0x2d` | `6 B` | `ChanDef` | `chan` | `{ freq: 5200 (0x1450), band: 1, flags: 0, tx_power: 0, pad: 0 }` | Target channel (`u16 LE freq, u8 band, u8 flags, i8 txp, u8 pad`) `[VERIFIED-HW]` |
| `0x2e..0x2f` | `2 B` | `[u8; 2]` | `pad` | `00 00` | Alignment pad before `u32 flags` `[VERIFIED-HW]` |
| `0x30..0x33` | `4 B` | `u32 LE` | `flags` | `0x00000009` (`09 00 00 00`) | Bit 0 (`0x01`) = `CONTROL_PORT_HOST` \| Bit 3 (`0x08`) = `WPA_WPA2_IN_USE` `[VERIFIED-HW]` |
| `0x34..0x35` | `2 B` | `u16 BE` | `ctrl_port_ethertype` | **`0x888e`** (`88 8e`, big-endian!) | 802.1X EAPOL EtherType in network byte order `[VERIFIED-HW]` |
| `0x36..0x37` | `2 B` | `u16 LE` | `listen_interval` | `0x0000` | `0` (firmware default) `[VERIFIED-HW]` |
| `0x38` | `1 B` | `u8` | `dont_wait_bcmc` | `0x00` | `0` `[VERIFIED-HW]` |
| `0x39` | `1 B` | `u8` | `auth_type` | `0x00` | `0` = Open System (for WPA2-PSK) `[VERIFIED-HW]` |
| `0x3a` | `1 B` | `u8` | `uapsd_queues` | `0x01` | WMM U-APSD queue mask `[VERIFIED-HW]` |
| `0x3b` | `1 B` | `u8` | `vif_idx` | `0x00` | STA VIF index `[VERIFIED-HW]` |
| `0x3c..0x3d` | `2 B` | `u16 LE` | `ie_len` | `59` (`0x003b`; `0x40 + ie_len == plen`) | Exact byte length of appended association IEs `[VERIFIED-HW]` |
| `0x3e..0x3f` | `2 B` | `[u8; 2]` | `pad` | `00 00` | Alignment pad before `ie_buf` `[VERIFIED-HW]` |
| `0x40..` | `ie_len` | `[u8]` | `ie_buf` | `30 14 01 00 000fac04 01 00 000fac04 01 00 000fac02 8c 00` (22 B RSN IE) + optional ExtCaps (`0x7f`) & OpClasses (`0x3b`) | Standard IEEE 802.11 RSN IE (`0x30`, WPA2-PSK AES-CCMP-128) `[VERIFIED-HW]` |

- **`SM_CONNECT_CFM` (`0x1801`, `plen = 1 B`):** `[status: u8]` (`0x00` = association initiated) `[VERIFIED-HW]`.

#### `SM_CONNECT_IND` (`id = 0x1802`, `plen = 1,024 B`, `sub = 1,060 B`) (`[VERIFIED-HW]`)

Fixed 32-byte association summary header verified from owned-hardware telemetry (followed by association request/response IEs up to `1,024 B`; note EAPOL M1 may arrive concatenated in the same `CMD53 R` immediately after byte `1,060`):

| Offset | Type | Field | Observed Value | Notes |
| --- | --- | --- | --- | --- |
| `0x00..0x01` | `u16 LE` | `status_code` | `0x0000` | IEEE 802.11 status (`0` = success) `[VERIFIED-HW]` |
| `0x02..0x07` | `[u8; 6]` | `bssid` | `02:00:00:00:00:02` | Associated AP BSSID `[VERIFIED-HW]` |
| `0x08` | `u8` | `roamed` | `0x00` | `0` = initial association `[PROVISIONAL]` |
| `0x09` | `u8` | `vif_idx` | `0x00` | STA VIF index `[VERIFIED-HW]` |
| `0x0a` | `u8` | `ap_idx` | `0x00` | Firmware STA-table index for AP (pass to `MM_KEY_ADD_REQ` PTK and `ME_SET_CONTROL_PORT_REQ`) `[VERIFIED-HW]` |
| `0x0b` | `u8` | `ch_idx` | `0x00` | Firmware channel context index `[PROVISIONAL]` |
| `0x0c` | `u8` | `qos` | `0x01` | WMM/QoS active `[PROVISIONAL]` |
| `0x0d` | `u8` | `acm` | `0x00` | Admission control mask `[PROVISIONAL]` |
| `0x0e..0x0f` | `u16 LE` | `assoc_req_ie_len` | `176` (`0x00b0`) | Byte length of Assoc Request IEs `[PROVISIONAL]` |
| `0x10..0x11` | `u16 LE` | `assoc_rsp_ie_len` | `187` (`0x00bb`) | Byte length of Assoc Response IEs `[PROVISIONAL]` |
| `0x12..0x13` | `u16 LE` | `pad` | `0x0000` | Alignment pad before channel op struct |
| `0x14` | `u8` | `band` | `1` (5 GHz) | Matches `RX_FRAME` `desc+0x40` `[VERIFIED-HW]` |
| `0x15` | `u8` | `width` | `2` (80 MHz) | `0`=20, `1`=40, `2`=80 MHz; matches `RX_FRAME` `desc+0x41` `[VERIFIED-HW]` |
| `0x16..0x17` | `u16 LE` | `prim20_freq` | `5200` (`0x1450`) | Primary 20 MHz center frequency (MHz) `[VERIFIED-HW]` |
| `0x18..0x19` | `u16 LE` | `center1_freq` | `5210` (`0x145a`) | Channel center frequency 1 (MHz) `[VERIFIED-HW]` |
| `0x1a..0x1b` | `u16 LE` | `center2_freq` | `0` (`0x0000`) | Channel center frequency 2 (MHz, `0` for non-80+80) `[VERIFIED-HW]` |
| `0x1c..0x1d` | `u16 LE` | `aid` `[PROVISIONAL]` | `23` (`0x0017`) | 802.11 Association ID `[PROVISIONAL]` |
| `0x1e..0x1f` | `u16 LE` | `reserved` | `0x0000` | Remaining bytes `0x20..0x3ff` (`ac_param` + Assoc IEs) `[UNKNOWN]` |

#### `MM_KEY_ADD_REQ` (`id = 0x0024`, `dst = 0`, `plen = 44 B`) & `MM_KEY_ADD_CFM` (`id = 0x0025`, `plen = 2 B`)

| Offset | Size | Type | Field | Observed (GTK / PTK) | Status |
| --- | --- | --- | --- | --- | --- |
| `0x00` | `1 B` | `u8` | `key_idx` | `1` (GTK) / `0` (PTK) | `[VERIFIED-HW]` |
| `0x01` | `1 B` | `u8` | `sta_idx` | `0xff` (GTK) / `0` (`ap_idx`, PTK) | `[VERIFIED-HW]` |
| `0x02..0x03` | `2 B` | `[u8; 2]` | `pad` | `00 00` | `[VERIFIED-HW]` |
| `0x04` | `1 B` | `u8` | `key.length` | `16` (`0x10`, AES-CCMP-128) | `[VERIFIED-HW]` |
| `0x05..0x07` | `3 B` | `[u8; 3]` | `pad` | `00 00 00` | `[VERIFIED-HW]` |
| `0x08..0x27` | `32 B` | `[u8; 32]` | `key.array` | 16 B key in `0x08..0x17`, zero-padded in `0x18..0x27` | `[VERIFIED-HW]` |
| `0x28` | `1 B` | `u8` | `cipher_suite` | `0x02` (`2` = AES-CCMP-128) | `[VERIFIED-HW]` |
| `0x29` | `1 B` | `u8` | `inst_nbr` | `0x00` (`vif_idx`) | `[VERIFIED-HW]` |
| `0x2a` | `1 B` | `u8` | `spp` | `0x00` (no SPP A-MSDU) | `[VERIFIED-HW]` |
| `0x2b` | `1 B` | `u8` | `pairwise` | `0x00` (GTK) / `0x01` (PTK) | `[VERIFIED-HW]` |

- **`MM_KEY_ADD_CFM` (`0x0025`, `plen = 2 B`):** `[status: u8, hw_key_idx: u8]` (`[0x00, 0x01]` for GTK, `[0x00, 0x10]` for STA 0 PTK; `status == 0` = installed) `[VERIFIED-HW]`.

#### Companion Gate 4 Control Messages (`[VERIFIED-HW]`)

- **`MM_CFG_RSSI_REQ` (`0x0056`, `dst = 0`, `plen = 3 B`, ACK-only):** `[vif_idx: u8 = 0, rssi_thold: i8 = -70 (0xba), rssi_hyst: u8 = 4]`.
- **`ME_SET_CONTROL_PORT_REQ` / `CFM` (`0x1404` / `0x1405`, `dst = 5`, `plen = 2 B` / `0 B`):** `[sta_idx: u8 = ap_idx, control_port_open: u8 = 1]` (`0` closes, `1` opens 802.1X data port).
- **`MM_SET_IP_REQ` / `CFM` (`0x006d` / `0x006e`, `dst = 0`, `plen = 5 B` / `0 B`):** `[vif_idx: u8 = 0, ipv4: [u8; 4]]` (e.g., `[0, 192, 0, 2, 2]`).
- **`ME_TX_CREDITS_UPDATE_IND` (`0x140b`, RX `f0 = 6`, `plen = 3 B`):** `[sta_idx: u8, tid: u8, credits: i8]` (observed `00 00 3c` -> `sta 0`, `tid 0`, `+60` credits).
- **`MM_REMOVE_IF_REQ` / `CFM` (`0x0008` / `0x0009`, `plen = 1 B` / `0 B`):** `[inst_nbr: u8]`.
- **`MM_RESET_REQ` / `CFM` (`0x0000` / `0x0001`, `plen = 0 B` / `0 B`):** Soft MAC reset (preserves RF calibration; subsequent `MM_START_REQ` completes in `~3.9 ms`).

### 5.3 Complete 96-Byte `ch = 1` Data & EAPOL TX Descriptor (`[VERIFIED-HW]`)

1. **Mandatory TX wake bracket:** Surround every `ch = 1` `CMD53 W` with `CMD52 W 0xf7 = 0x02` (verify `0xea == 0x02`) before and `CMD52 W 0xf9 = 0x02` (verify `0xea == 0x00`) after, checking `fn = 2` credit availability `(fn2_tx_credit_head.wrapping_sub(next_tx_seq)) > 0`.
2. **Complete `ch = 1` TX Buffer Layout (`tot = 8 + align4(24 + 96 + eth_len)`, `ilen = 96 + eth_len`):**

| Buffer Off | Desc Off | Size | Type | Field | EAPOL (`mt = 1`) | Normal Data (`mt = 0`) |
| --- | --- | --- | --- | --- | --- | --- |
| `0x00..0x03` | — | `4 B` | `u32 LE` | `tot` | `8 + sub_len` (`== CMD53 addr`) | `8 + sub_len` (`== CMD53 addr`) |
| `0x04..0x07` | — | `4 B` | `u32 LE` | `ch` | `1` | `1` |
| `0x08..0x0b` | — | `4 B` | `u32 LE` | `h0` | `(sub_len << 12) \| 0x0833` | `(sub_len << 12) \| 0x0833` |
| `0x0c..0x0f` | — | `4 B` | `u32 LE` | `h1` | `(tx_seq << 16) \| 0x1003` | `(tx_seq << 16) \| 0x1003` |
| `0x10..0x13` | — | `4 B` | `u32 LE` | `mt` | `1` (EAPOL / high-priority) | `0` (normal IPv4/ARP/IPv6) |
| `0x14..0x1b` | — | `8 B` | `[u32; 2]` | `reserved` | `0, 0` | `0, 0` |
| `0x1c..0x1f` | — | `4 B` | `u32 LE` | `ilen` | `96 + eth_len` | `96 + eth_len` |
| `0x20..0x3f` | `+0x00..+0x1f` | `32 B` | `[u8; 32]` | `host_hdr` | all `0` | all `0` |
| `0x40..0x41` | `+0x20..+0x21` | `2 B` | `u16 LE` | `eth_len` | Exact Ethernet II byte len (e.g. `135`, `113`) | Exact Ethernet II byte len (e.g. `42`, `86`, `349`) |
| `0x42..0x4b` | `+0x22..+0x2b` | `10 B` | `[u8; 10]` | `reserved` | all `0` | all `0` |
| `0x4c..0x4f` | `+0x2c..+0x2f` | `4 B` | `u32 LE` | `nb_seg` | `1` (`0x00000001`) | `1` (`0x00000001`) |
| `0x50..0x53` | `+0x30..+0x33` | `4 B` | `u32 LE` | `reserved` | `0` | `0` |
| `0x54..0x59` | `+0x34..+0x39` | `6 B` | `[u8; 6]` | `eth_dest_addr` | Destination MAC (`02:00:00:00:00:02`) | Destination MAC (unicast or multicast) |
| `0x5a..0x5f` | `+0x3a..+0x3f` | `6 B` | `[u8; 6]` | `eth_src_addr` | Source STA MAC (`02:00:00:00:00:01`) | Source STA MAC (`02:00:00:00:00:01`) |
| `0x60..0x61` | `+0x40..+0x41` | `2 B` | `u16 BE` | `ethertype` | **`0x888e`** (network byte order `88 8e`) | **`0x0800`** / **`0x0806`** / **`0x86dd`** (network byte order) |
| `0x62..0x75` | `+0x42..+0x55` | `20 B` | `[u8; 20]` | `reserved` | all `0` | all `0` |
| `0x76` | `+0x56` | `1 B` | `u8` | `tid` `[PROVISIONAL]` | `0xff` | `0xff` |
| `0x77` | `+0x57` | `1 B` | `u8` | `vif_idx` `[PROVISIONAL]` | `0x00` | `0x00` |
| `0x78..0x79` | `+0x58..+0x59` | `2 B` | `u16 LE` | `tx_flags` | **`0x0042`** (`42 00`, also used for ARP/broadcast DHCP) `[VERIFIED-HW]` | **`0x0002`** (`02 00`, unicast IPv4/IPv6) `[VERIFIED-HW]` |
| `0x7a..0x7b` | `+0x5a..+0x5b` | `2 B` | `u16 LE` | `reserved` | `0x0000` | `0x0000` |
| `0x7c..0x7f` | `+0x5c..+0x5f` | `4 B` | `u32 LE` | `pattern` | **`0xa5a5a5a5`** `[VERIFIED-HW]` | **`0xa5a5a5a5`** `[VERIFIED-HW]` |
| `0x80..` | `+0x60..` | `eth_len` | `[u8; eth_len]` | `eth_frame` | Raw Ethernet II (`dst[6]`, `src[6]`, `ethertype BE`, payload) + 0..3 B align4 pad | Raw Ethernet II (`dst[6]`, `src[6]`, `ethertype BE`, payload) + 0..3 B align4 pad |

- **Asynchronous TX status events on `f0 = 6` (`[VERIFIED-HW]`):**
  - `mt = 0x10` (`sub = 32 B`, `ilen = 1`, `body[0] = 0x01`): observed `1.7 ms` after EAPOL M4 TX (port-control TX delivery confirm).
  - `mt = 0x0b` (`sub = 36 B`, `ilen = 8`, `body = 00 00 00 00 40 00 01 00`): asynchronous TX credit/completion notification.

### 5.4 Data & EAPOL RX Path (`f0 = 7`, `mt = 0x1000`) (`[VERIFIED-HW]`)

Received data frames and EAPOL frames arrive on `f0 = 7` (`class_flags = 0x0833`, `mt = 0x1000`) with the exact same 80-byte RX descriptor (`sub+0x18..+0x67`) as Section 4.7, **hardware-decapsulated into raw Ethernet II frames starting at `sub+0x68`** (`mpdu_len = ilen - 80`, no 802.11 header or LLC/SNAP header present):

| `sub+0x60` (`flags`) | `vif_idx` (`+0x61`) | `sta_idx` (`+0x62`) | Payload Format at `sub+0x68 .. sub+0x68+mpdu_len` |
| --- | --- | --- | --- |
| **`flags & 0x0f == 0x00`** (`0x00` BE data, **`0x70` QoS TID 7** on EAPOL M1/M3 & DHCP) | `0` (`vif_idx`) | `0` (`ap_idx`) | **Raw Ethernet II frame** (`[dst_mac: 6, src_mac: 6, ethertype: u16 BE, payload]`): IPv4 (`0x0800`), ARP (`0x0806`), IPv6 (`0x86dd`), and EAPOL M1/M3 (`0x888e`) `[VERIFIED-HW]` |
| **`flags & 0x0f == 0x02`** (`0x02`) | `0xff` (or `0`) | `0xff` (or `0`) | **Raw FCS-free 802.11 management frame** (Probe Requests, associated AP Beacons at 102.4 ms intervals) `[VERIFIED-HW]` |

- **RX descriptor length field (`desc+0x10`, `u32 LE`):** `[VERIFIED-HW]` Lower 16 bits (`desc+0x10..0x11`, `u16 LE`) hold the exact Ethernet II / MPDU payload length (`ilen - 80`, verified `117/117` in owned-hardware Gate 4 capture). Upper 16 bits (`desc+0x12..0x13`) carry firmware RX flags (`0x4000` on unicast ICMP echo and `0x8000` on unicast IPv4/ARP frames observed).
- **RX batching note:** Multiple `f0 = 6` control subframes and `f0 = 7` `RX_FRAME` subframes may be concatenated in a single `CMD53 R fn = 2` transfer (e.g., `SM_CONNECT_IND` followed immediately by EAPOL M1 in one `1,284 B` read). Always walk subframes until `off == addr`, dispatching each subframe independently by `(f0, mt)`.

---

## Open Unknowns & Active RE Frontier

- **Gates 1, 2, 3 & 4:** **Zero open unknowns** for cold boot -> `GET_MAC` -> `BOOT_READY` -> FullMAC init -> STA VIF creation -> 2.4/5 GHz scan -> WPA2-PSK association -> 4-way EAPOL handshake -> AES-CCMP PTK/GTK install -> raw Ethernet II TX/RX -> DHCPv4 & IPv4 notify!
- `[UNKNOWN]` WPA3-SAE (`key-mgmt = sae`) auth-type/external-auth sequence (not required for standard WPA2-PSK networks).

## Revision Log

- 2027-01-01 · r1 · Initial Stage-A clean-room specification of WuQi WQ9201S SDIO wire protocol (Gates 1–4) from owned-hardware bus telemetry.
- 2027-01-01 · r2 · Added full 512-byte un-truncated Gate 3 protocol decode (Section 4): `MM_VERSION_CFM`, `ME_CONFIG_REQ`, `ME_CHAN_CONFIG_REQ`, `MM_START_REQ` (~550 ms cold RF calibration), `MM_ADD_IF_REQ` (`+0x02` alignment pad), `SCANU_START_REQ`/`RESULT_IND`/`CFM`, and full 80-byte `RX_FRAME` descriptor tail.
- 2027-01-01 · r3 · Corrected the byte order of the image magic: `17 9a e4 a4` in the file, `0xa4e49a17` as `u32 LE`. Confirmed the CRC-32 of all 3 images.
- 2027-01-01 · r4 · Redacted eFuse WLAN MAC bytes in Section 4.3 (`MM_VERSION_EXT_CFM`) and added Section 5 Gate 4 decode (`ME_SET_SECURE_PARAM_REQ`, `SM_CONNECT_IND`, full 96-byte `ch=1` TX descriptor, hardware-decapsulated Ethernet II RX, `MM_KEY_ADD_REQ` layout).
- 2027-01-01 · r5 · Documented `desc+0x10` bit 31 (`0x8000_0000`) observed on unicast Ethernet RX frames in Section 5.4.
- 2027-01-01 · r6 · Corrected `desc+0x10` layout in Section 5.4: lower 16 bits carry `u16 LE mpdu_len` (`117/117` exact match) while upper 16 bits carry RX flags (`0x4000` and `0x8000` observed).
