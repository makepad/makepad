---
doc_id: rk3566.microduck-peripherals
platform: rk3566
last_verified: 2027-01-01
revision: 5
confidence: COMMUNITY-RE
upstream_baseline: "DYNAMIXEL Protocol 2.0 and XL330-M288-T e-manuals, SH-2 Reference Manual v1.2, BNO080 datasheet, LSM6DSV16X DS13510 Rev 3 (temperature, new data flags and turn-on time: Rev 4) and AN5763"
applies_to: "MicroDuck robot: 14 XL330-M288-T servos and a BNO085 or LSM6DSV16X IMU"
---

# MicroDuck servo and IMU protocols

This is a Stage A specification of wire formats and registers, from the manufacturers' published manuals. [COMMUNITY-RE] applies to every claim without its own tag. Only the head IMU, the servo bus and the body's IMU on it have been tried on hardware, where the text says so. **VERIFY ON HARDWARE** marks what must be confirmed on the assembled robot. Board pins are in [the RK3566 map](rk3566-soc-io-map.md).

All multi-byte fields are little-endian unless a table says otherwise.

## DYNAMIXEL Protocol 2.0

### Line

One data wire, half duplex, 8 data bits, no parity, 1 stop bit. The XL330 uses 3.3 V logic and tolerates 5 V. The host speaks first and only one instruction may be outstanding, apart from the ordered replies to a sync or bulk read.

### Packets

| Offset | Bytes | Instruction | Status |
|---|---|---|---|
| 0 | 4 | `FF FF FD 00` | `FF FF FD 00` |
| 4 | 1 | Target ID | Sender ID |
| 5 | 2 | Length | Length |
| 7 | 1 | Instruction | 0x55 |
| 8 | 1 | — | Error |
| 8 or 9 | n | Parameters (from byte 8) | Parameters (from byte 9) |
| end | 2 | CRC, low byte first | CRC, low byte first |

Length counts every byte after the length field, CRC included: n + 3 for an instruction, n + 4 for a status. IDs are 0 to 252; 0xfe is broadcast.

| Code | Instruction | Parameters |
|---|---|---|
| 0x01 | Ping | none. The reply holds model (2) and firmware (1) |
| 0x02 | Read | address (2), size (2) |
| 0x03 | Write | address (2), data |
| 0x04 / 0x05 | Reg Write / Action | as Write / none |
| 0x06 | Factory Reset | Erases settings. Do not expose it |
| 0x08 | Reboot | none |
| 0x55 | Status | only in replies |
| 0x82 | Sync Read | address (2), size (2), IDs. Sent to 0xfe |
| 0x83 | Sync Write | address (2), size (2), then ID and data for each servo. Sent to 0xfe |
| 0x8a | Fast Sync Read | as Sync Read, with one joined reply |
| 0x92 / 0x93 | Bulk Read / Bulk Write | per-servo address and size |

A broadcast gets replies only for Ping, Sync Read and Bulk Read. Sync Write has no reply, so its success must be seen in the next read. In a Sync Read the servos answer in the order of the listed IDs.

### Byte stuffing

The header pattern must not occur in a packet's body. In the bytes from the instruction to the last parameter, whenever the output ends in `FF FF FD`, one more `FD` follows.

- Sending: build the body, stuff it, set Length to the stuffed size, then compute the CRC over everything from the header to the last stuffed byte.
- Receiving: find the header, bound Length, wait for the whole packet, check the CRC over the bytes **as received**, then remove one `FD` after each `FF FF FD`.

Reject a packet before unstuffing if the CRC fails. After a failure, search for the next header from one byte past the last one, not past the claimed length.

### CRC

A 16-bit CRC with polynomial 0x8005, initial value 0, most significant bit first, no reflection and no final XOR. The ASCII text `123456789` gives 0xfee8. Feed each byte into the top half of the register, then shift eight times, applying the polynomial when a 1 leaves the top. A 256-entry table can be generated from that rule at compile time.

### Status errors

Bit 7 is an alert: the servo's Hardware Error Status is not zero. Bits [6:0] are a number:

| Value | Error |
|---|---|
| 0 | None |
| 1 | The instruction failed |
| 2 | Unknown instruction |
| 3 | CRC mismatch |
| 4 | Value out of range |
| 5 | Data shorter than the item |
| 6 | Value beyond a limit in the control table |
| 7 | Access refused: read-only, write-only, or locked by torque |

### Test vectors

Each was recomputed from the rules above. All but the last are also printed in the manual.

| Packet | Bytes |
|---|---|
| Ping ID 1 | `FF FF FD 00 01 03 00 01 19 4E` |
| Its status, model 0x0406, firmware 0x26 | `FF FF FD 00 01 07 00 55 00 06 04 26 65 5D` |
| Broadcast Ping | `FF FF FD 00 FE 03 00 01 31 42` |
| Read ID 1, address 132, size 4 | `FF FF FD 00 01 07 00 02 84 00 04 00 1D 15` |
| Its status, value 166 | `FF FF FD 00 01 08 00 55 00 A6 00 00 00 8C C0` |
| Write ID 1, address 116, value 512 | `FF FF FD 00 01 09 00 03 74 00 00 02 00 00 CA 89` |
| Its status | `FF FF FD 00 01 04 00 55 00 A1 0C` |
| Sync Read 132, size 4, IDs 1 and 2 | `FF FF FD 00 FE 09 00 82 84 00 04 00 01 02 CE FA` |
| Sync Write 116, size 4, ID 1 = 150, ID 2 = 170 | `FF FF FD 00 FE 11 00 83 74 00 04 00 01 96 00 00 00 02 AA 00 00 00 82 87` |
| Stuffing: Write ID 1, address 224, data `FF FF FD 00` | `FF FF FD 00 01 0A 00 03 E0 00 FF FF FD FD 00 62 FA` |

## XL330-M288-T

Model number 1200. 4096 steps per turn, so one step is 0.0879 degrees and 2048 is the centre. Supply 3.7 to 6.0 V, 5.0 V recommended. Stall at 5 V: 0.52 N m, 1.47 A.

Fourteen servos can together draw about 20 A at stall. They need their own supply and a common ground. **Never feed them from the board's 5 V header pins.**

### Control table

Addresses below 64 are EEPROM: writable only while Torque Enable is 0, and worn by writes. Read first, and write only a value that differs.

| Address | Size | Item | Unit, range and default |
|---|---|---|---|
| 0 | 2 | Model Number | 1200, read-only |
| 6 | 1 | Firmware Version | read-only |
| 7 | 1 | ID | 0-252, default 1 |
| 8 | 1 | Baud Rate | 0 9600, **1 57600 (default)**, 2 115200, 3 1 M, 4 2 M, 5 3 M, 6 4 M |
| 9 | 1 | Return Delay Time | 2 us, default 250 (500 us) |
| 10 | 1 | Drive Mode | bit 0 reverses direction; bit 2 time-based profile; bit 3 torque on by goal write |
| 11 | 1 | Operating Mode | 0 current, 1 velocity, **3 position (default)**, 4 extended position, 5 current-based position, 16 PWM |
| 12 | 1 | Secondary ID | 255 is off |
| 13 | 1 | Protocol Type | 2 |
| 20 | 4 | Homing Offset | steps, signed |
| 24 | 4 | Moving Threshold | 0.229 rpm |
| 31 | 1 | Temperature Limit | 1 °C |
| 32 / 34 | 2 | Max / Min Voltage Limit | 0.1 V |
| 36 | 2 | PWM Limit | 0.113 %, 885 maximum |
| 38 | 2 | Current Limit | 1 mA, 1750 maximum |
| 44 | 4 | Velocity Limit | 0.229 rpm, default 445 |
| 48 / 52 | 4 | Max / Min Position Limit | 0-4095 |
| 63 | 1 | Shutdown | the errors that stop the motor, default 53 |
| 64 | 1 | **Torque Enable** | 0 or 1 |
| 65 | 1 | LED | 0 or 1 |
| 68 | 1 | Status Return Level | 0 Ping only, 1 Ping and Read, 2 all (default) |
| 70 | 1 | Hardware Error Status | see below |
| 76 / 78 | 2 | Velocity I / P gain | |
| 80 / 82 / 84 | 2 | Position D / I / P gain | P defaults to 400 |
| 98 | 1 | **Bus Watchdog** | 20 ms, 1-127; 0 off; -1 tripped |
| 100 | 2 | Goal PWM | 0.113 %, signed |
| 102 | 2 | **Goal Current** | 1 mA, signed |
| 104 | 4 | **Goal Velocity** | 0.229 rpm, signed |
| 108 / 112 | 4 | Profile Acceleration / Velocity | 0 is unlimited |
| 116 | 4 | **Goal Position** | 0-4095 in position mode |
| 120 | 2 | Realtime Tick | 1 ms |
| 122 / 123 | 1 | Moving / Moving Status | |
| 124 | 2 | Present PWM | signed |
| 126 | 2 | **Present Current** | 1 mA, signed |
| 128 | 4 | **Present Velocity** | 0.229 rpm, signed |
| 132 | 4 | **Present Position** | steps, signed |
| 136 / 140 | 4 | Velocity / Position Trajectory | |
| 144 | 2 | **Present Input Voltage** | 0.1 V |
| 146 | 1 | **Present Temperature** | 1 °C |
| 168 up / 224 up | 2 / 1 | Indirect Address / Data | 28 entries; 20 entries at 168 and 208 before firmware 53 |

The XL330 has no Present Load item: address 126 is **Present Current**, measured at the supply input and not in the motor windings. Treat it as a coarse load signal, not as torque.

Changing the Operating Mode resets the gains, profiles and goals. Write gains after the mode. Present Position returns to one turn at power-on, reboot, and when torque turns on in position mode.

Hardware Error Status bits: 0 supply voltage, 2 overheating, 4 electrical shock or low power, 5 overload. An error in the Shutdown mask turns torque off until a Reboot instruction or a power cycle.

Radians to steps: `2048 + angle x 4096 / (2 pi)`, rounded, then clamped to the joint's own limits.

### Control loop

Addresses 126 to 135 are contiguous. One Sync Read of 10 bytes at 126 returns current, velocity and position together.

| Part of one cycle, 14 servos | Bytes |
|---|---|
| Sync Write of Goal Position | 84 |
| Sync Read request | 28 |
| 14 replies of 21 bytes | 294 |
| Total | 406 |

| Baud | Time on the wire |
|---|---|
| 1 M | 4.06 ms |
| 2 M | 2.03 ms |
| 3 M | 1.35 ms |
| 4 M | 1.02 ms |

These times leave out reply gaps and stuffing. The default return delay of 500 us can add up to 7 ms over 14 replies, so **set Return Delay Time to 0**. 1 Mbaud then suits a 50 or 100 Hz loop. A 200 Hz loop, 5 ms per cycle, needs 2 Mbaud or more. Read voltage, temperature and hardware errors in a slower round-robin.

A USB adapter adds its own delays: at USB full speed, transfers begin at 1 ms frame boundaries. **VERIFY ON HARDWARE** the round trip before fixing the loop rate.

### Safe start and stop

1. Ping each expected ID. Stop if one is missing or two models differ.
2. With torque off, check the mode, limits, return delay and Shutdown mask, and correct what differs.
3. Read Present Position. Write it as Goal Position, so that enabling torque does not cause a jump.
4. Set a low Goal Current in mode 5, or a low PWM limit, for the first run.
5. Set the Bus Watchdog. 5 (100 ms) stops the servos if the control loop dies.
6. Enable torque.

When the watchdog trips, address 98 reads -1 and goal writes fail with error 4. Write 0 to clear it, then start again at step 3. The watchdog runs only while torque is on, and any instruction packet on the bus feeds it. **VERIFY ON HARDWARE** that packets for other IDs feed it too, and whether a tripped servo holds or goes limp.

Emergency stop: a broadcast Write of 0 to address 64. It makes the robot fall, so a controlled crouch comes first when there is time.

### On a two-cell pack

[VERIFIED-HW] The robot feeds its servos 7.4 to 7.7 V from a two-cell pack, above their rating. Servo 10 has a Max Voltage Limit of 7.0 V, a Min Voltage Limit of 3.5 V, and 0x34 in Shutdown. All fifteen servos set the alert bit in every status, and servo 10's Hardware Error Status is 0x01, the supply voltage alone. Bit 0 of Shutdown is clear, so this error does not turn torque off.

- The alert bit then no longer tells a fault. After any alert, read address 70 and stop on every bit but bit 0.
- Accept a Shutdown that covers bits 2, 4 and 5. Bit 0 is needed only on a supply within the rating.
- Watch the supply by Present Input Voltage instead.

## Body IMU: `imu_to_dxl`

[VERIFIED-HW] A board at ID 200 on the servo bus. It answers Ping with model 1200 and firmware 7, and Reads of addresses 0 to 143. A Read that goes further returns a range error, so it cannot be listed in a Sync Read that takes the servos' voltage and temperature along. What it makes of any write is [UNKNOWN]: send it none.

The newest sample is 20 bytes at address 124:

| Address | Field | Format |
|---|---|---|
| 124 - 129 | Angular rate x, y, z | signed 16-bit, 17.5 mdps per bit (the LSM6DSV16X's 500 dps range) |
| 130 - 135 | Quaternion x, y, z | **IEEE half-precision**. `w = sqrt(1 - x² - y² - z²)`, never negative, not sent |
| 136 - 141 | Acceleration x, y, z | signed 16-bit, 1/8192 g per bit |
| 142 - 143 | Sample counter | unsigned 16-bit, wraps. About 120 a second |

What shows the formats:

- [VERIFIED-HW] Quaternion: in four samples from two boots, robot at rest, "up" from the half-precision quaternion is 0.03 to 0.27 degrees from the measured acceleration. Read as signed fractions of 2^15 the same bytes are 6.3 to 6.6 degrees off. The quaternions that the stock system reports are exact half-precision numbers too.
- [VERIFIED-HW] Angular rate: each rate that the stock system reports, in rad/s, is a whole multiple of 17.5 mdps, and its multiples at rest are those of the raw words: about -25, 20 and 10. [UNKNOWN] The signs under a real rotation: nobody has compared them yet.
- [VERIFIED-HW] Acceleration: 0.991 g in total at rest.
- [PROVISIONAL] Axes: the stock system computes gravity in the trunk's frame straight from the quaternion that it reports, and its rates at rest have the raw words' signs. So the board's axes are the trunk's: x forward, y left, z up. **VERIFY ON HARDWARE** with a tilt forward, left and a turn in heading, torque off, before balancing on it.

A reader should drop a sample whose counter has not moved on, and whose acceleration is all zero: with a zero quaternion that would pass for a level body.

## BNO085 over I2C

[PROVISIONAL] The byte formats are from the SH-2 manual and the BNO080 datasheet. The BNO085 is specified as compatible. Check the product ID response on the real part.

| Item | Value |
|---|---|
| Address | 0x4a, or 0x4b with SA0 high. 0x28 and 0x29 are the bootloader |
| Speed | Up to 400 kHz |
| Clock stretching | The host must support it |
| Interrupt | H_INTN, active low: a packet is ready |
| Reset | NRST, active low |
| Bus choice | PS1 and PS0 low select I2C at reset |

There are no registers. A write transaction sends one packet, a read transaction receives one. Do not use a register address or a repeated start.

### SHTP packets

| Byte | Meaning |
|---|---|
| 0, 1 | Length including these 4 bytes, bits [14:0]. Bit 15 marks a continuation. 0xffff is invalid |
| 2 | Channel |
| 3 | Sequence, counted per channel and direction |
| 4 up | Cargo |

A read may stop early. The rest then comes in the next read, behind a new 4-byte header with bit 15 set. The simplest reader reads 4 bytes for the length, and then makes a second read of that length: a new header and the cargo. The cheaper one always reads the size of the expected packet. A length of 0 means that there is nothing to read. Bound the length against the buffer before the second read. The host must not split its own packets.

| Channel | Use |
|---|---|
| 0 | SHTP commands, and the advertisement after reset |
| 1 | Executable: write 1 reset, 2 on, 3 sleep. Reads 1 after a reset |
| 2 | Control |
| 3 | Input reports |
| 4 | Wake-up input reports |
| 5 | Gyro-integrated rotation vector |

After reset, wait for H_INTN and read the advertisement on channel 0, the reset message on channel 1 and the initialise response on channel 2. Only then configure. A later reset message on channel 1 means that the part restarted and every report is off: configure again.

### Control reports

| ID | Report |
|---|---|
| 0xf9 / 0xf8 | Product ID request / response |
| 0xfd | Set Feature |
| 0xfe / 0xfc | Get Feature request / response |
| 0xf2 / 0xf1 | Command request / response |

Set Feature, 17 bytes on channel 2 (21 with the header):

| Byte | Field |
|---|---|
| 0 | 0xfd |
| 1 | Report ID to enable |
| 2 | Flags: 0 relative sensitivity, 1 sensitivity on, 2 wake-up, 3 always on. Use 0 |
| 3, 4 | Change sensitivity. Use 0 |
| 5 - 8 | Report interval in microseconds. 0 turns the report off |
| 9 - 12 | Batch interval. Use 0 |
| 13 - 16 | Sensor-specific. Use 0 |

| Loop | Interval |
|---|---|
| 50 Hz | 20000 us |
| 100 Hz | 10000 us |
| 200 Hz | 5000 us |

The part picks a rate between 0.9 and 2.1 times the request and reports the choice in a Get Feature response. Read it. Maximum rates are 400 Hz for the rotation vectors and gyroscope and 1000 Hz for the gyro-integrated vector.

### Input reports

Each channel 3 packet starts with a 5-byte time base: 0xfb (Base Timestamp Reference) and a signed 32-bit offset in units of 100 us before the interrupt. Batched packets can also insert 0xfa (Timestamp Rebase, 5 bytes: ID plus signed 32-bit 100 us delta) between reports. Reports follow back to back. Common first bytes: report ID, sequence, status, delay. Status bits [1:0] are the accuracy from 0 (unreliable) to 3 (high). Status bits [7:2] are the upper six bits of a 14-bit delay in units of 100 us, and byte 3 the lower eight.

Values are signed 16-bit fixed point; "Qn" means divide by 2^n.

| ID | Report | Bytes | Fields from byte 4 |
|---|---|---|---|
| 0x02 | Gyroscope, calibrated | 10 | x, y, z in rad/s, Q9 |
| 0x05 | Rotation vector | 14 | i, j, k, real, Q14; accuracy in rad, Q12 |
| 0x08 | Game rotation vector | 12 | i, j, k, real, Q14 |
| 0x2a | Gyro-integrated rotation vector | 14 | see below |

0x2a is enabled by its ID on channel 2 but arrives on channel 5 with no common bytes and no ID: i, j, k, real in Q14 at byte 0, then x, y, z in rad/s, Q10, at byte 8.

Use **0x08 with 0x02** for balance. The rotation vector 0x05 uses the magnetometer, which fourteen motors will disturb; the game vector drifts slowly in heading, which balance does not need. The wire order puts the real part last. Normalise the quaternion and reject a norm far from 1. Skip an unknown report only if its length is known; otherwise drop the rest of the packet.

A 21-byte game vector packet with its time base takes about 0.5 ms at 400 kHz.

## LSM6DSV16X over I2C

| Item | Value |
|---|---|
| Address | 0x6a, or 0x6b with SA0 high |
| WHO_AM_I | register 0x0f reads 0x70. [VERIFIED-HW] On the robot's head IMU, at 0x6a |
| Read | Register address, repeated start, data. The address increments by itself |

### Main registers

| Address | Register | Fields |
|---|---|---|
| 0x01 | FUNC_CFG_ACCESS | bit 7 opens the embedded function page |
| 0x07 | FIFO_CTRL1 | watermark |
| 0x09 | FIFO_CTRL3 | batch rates of the raw data. 0 leaves only fusion output |
| 0x0a | FIFO_CTRL4 | [2:0] FIFO mode: 0 off and cleared, 6 continuous |
| 0x0d / 0x0e | INT1_CTRL / INT2_CTRL | interrupt routing |
| 0x10 / 0x11 | CTRL1 / CTRL2 | accelerometer / gyroscope: [6:4] mode, 0 high performance; [3:0] rate |
| 0x12 | CTRL3 | software reset 0, address increment 2, block update 6, reboot 7. Resets to 0x44 |
| 0x15 | CTRL6 | [3:0] gyroscope range |
| 0x17 | CTRL8 | [1:0] accelerometer range |
| 0x1b / 0x1c | FIFO_STATUS1 / 2 | word count: 8 bits, then bit 0; full 5, overrun 6, watermark 7 |
| 0x1e | STATUS_REG | new data: accelerometer 0, gyroscope 1, temperature 2 |
| 0x20 - 0x21 | Temperature | signed 16-bit, 256 per degree C, 0 at 25 C. The offset may be up to 15 C. Good only with its own new data flag |
| 0x22 - 0x27 | Gyroscope x, y, z | signed 16-bit |
| 0x28 - 0x2d | Accelerometer x, y, z | signed 16-bit |
| 0x78 | FIFO tag | [7:3] tag |
| 0x79 - 0x7e | FIFO data | 6 bytes |

Rate codes: 2 7.5 Hz, 3 15, 4 30, 5 60, 6 120, 7 240, 8 480, 9 960.

| Gyroscope code | Range | mdps per bit | Accelerometer code | Range | mg per bit |
|---|---|---|---|---|---|
| 0 | 125 dps | 4.375 | 0 | 2 g | 0.061 |
| 1 | 250 dps | 8.75 | 1 | 4 g | 0.122 |
| 2 | 500 dps | 17.50 | 2 | 8 g | 0.244 |
| 3 | 1000 dps | 35 | 3 | 16 g | 0.488 |
| 4 | 2000 dps | 70 | | | |
| 12 | 4000 dps | 140 | | | |

### On-chip fusion

The part computes a game rotation vector from the gyroscope and accelerometer. It is read only through the FIFO. These registers are on the embedded page, visible while FUNC_CFG_ACCESS bit 7 is set:

| Address | Register | Fields |
|---|---|---|
| 0x04 | EMB_FUNC_EN_A | fusion on 1 |
| 0x44 | EMB_FUNC_FIFO_EN_A | to the FIFO: game vector 1, gravity 4, gyroscope bias 5 |
| 0x5e | SFLP_ODR | [5:3] rate: 0 15 Hz, 1 30, 2 60, 3 120, 4 240, 5 480. Bits 6, 1 and 0 must stay 1, bits 7 and 2 must stay 0 |
| 0x66 | EMB_FUNC_INIT_A | restart fusion 1 |

The application note names register B in one place for the FIFO bits; the datasheet's table and the note's own FIFO section put them in 0x44.

Both sensors must run at least as fast as the fusion. For a 100 Hz loop: sensors at 240 Hz (code 7), fusion at 120 Hz (SFLP_ODR = 0x5b, the reset value). For 200 Hz: sensors at 480 Hz, fusion at 240 Hz (0x63).

| Tag | FIFO word |
|---|---|
| 0x01 / 0x02 | Gyroscope / accelerometer |
| 0x04 | Timestamp |
| 0x13 | Game rotation vector |
| 0x16 | Gyroscope bias |
| 0x17 | Gravity |

The game vector holds x, y, z as IEEE half-precision numbers. The real part is `sqrt(1 - x² - y² - z²)`; clamp the difference at 0, as rounding can make it slightly negative. 0x3800 decodes to 0.5 and 0xb400 to -0.25.

[VERIFIED-HW] After this start-up at 120 Hz, the 4 g and 2000 dps ranges and 100 ms of settling, the robot at rest read 1.002 g in total, at most 0.005 rad/s on an axis, and 46.6 C. The 1 g confirms the accelerometer's scale, the byte order and its registers 0x28 to 0x2d. The angular rate shows only a quiet sensor at rest: it does not confirm the gyroscope's scale, which needs a known rotation. The temperature was logged without a check of its new data flag, so it may have been read before the first conversion ended. A later boot read 46.9 C with that flag set, which confirms the register and its flag, not the offset. The fusion output has not been read yet.

Start-up: check WHO_AM_I; software reset and wait for the bit to clear; set block update, ranges and rates; open the embedded page, set the rate, enable fusion and its FIFO output, close the page; select continuous FIFO mode. Always close the page, also on an error, as the main registers are hidden while it is open. The gyroscope takes 30 ms to turn on, typically.

## What the policy receives

| Input | BNO085 | LSM6DSV16X |
|---|---|---|
| Orientation | Report 0x08 | FIFO tag 0x13 |
| Angular rate, rad/s | Report 0x02 | `signed i16(Registers 0x22-0x27) x (mdps per bit / 1000) x pi / 180` |
| Projected gravity | Rotate (0, 0, -1) by the inverse orientation | The same |

**VERIFY ON HARDWARE** the sensor's mounting rotation and each axis sign: tilt the robot forward, left and in heading, and compare the signs with the simulator before enabling torque. Use one time base: stamp the sample at the interrupt and subtract the reported delay. Stop the policy when a sample is older than two periods.

## Open Unknowns & Active RE Frontier

- [VERIFIED-HW] The face board V1.0 carries an LSM6DSV16X in the head. The body's IMU is behind `imu_to_dxl`. [UNKNOWN] The IMU of other boards: probe 0x4a, 0x4b, 0x6a and 0x6b.
- [PROVISIONAL] The body IMU's axes and the signs of its rates. Settled by a tilt and a turn by hand.
- [UNKNOWN] The mechanical joint limits of the assembled robot. Its servo IDs and settings are in [the board's specification](microduck-face-board-v1.md#servo-bus).
- [UNKNOWN] Which USB serial adapter is used, and its round-trip time.
- [PROVISIONAL] BNO085 formats taken from the BNO080 documents. Settled by the product ID and a captured report.
- [PROVISIONAL] The cycle times are computed, not measured.

## Revision Log

- 2027-01-01 · r5 · Added the `imu_to_dxl` registers, with the quaternion as half-precision numbers and the gyroscope's scale, and the servos' settings on a two-cell pack.
- 2027-01-01 · r4 · Recorded a head IMU temperature read with its new data flag set.
- 2027-01-01 · r3 · Recorded the first reading of the head IMU: identity, accelerometer scale, angular rate at rest, and a temperature read without its new data flag.
- 2027-01-01 · r2 · Added the LSM6DSV16X temperature register, new data flags and gyroscope turn-on time from the datasheet.
- 2026-12-29 · r1 · Initial Stage A protocol and register specification. Packet vectors recomputed.
