# Apple M4 BCM4388C2 PCIe Wi-Fi on Sakhalin

The WLAN function is `14e4:4434` on port 0 of the internal `apcie` controller. The owned `J773gAP` capture identifies its two apertures, interrupt route, DMA mapper, board and antenna. The installed firmware set identifies the matching files down to the module-vendor variant. **The evidence reaches PCI enumeration and file selection. The first missing transaction is a function-0 ChipCommon window read with a known selector and result.** Firmware execution, shared memory and Ethernet traffic have yet to be demonstrated under MakepadOS.

## Evidence and scope

| Mark | Evidence used in this card |
| --- | --- |
| [DT-VERIFIED] | Properties in the owned M4 IODeviceTree capture. Paths omit unit addresses where unambiguous. Integer cells in the captured binary properties are decoded little-endian. |
| [VERIFIED-HW] | PCI resources published by the running OS in that capture, or **file metadata** observed separately in the host macOS firmware installation. File observations describe that installation and do not establish which bytes reached the chip. |
| [COMMUNITY-RE] | Shared controller register facts inherited from the [BCM4388 Bluetooth card, §§1–2](apple-m4-bcm4388-bt.md). Its endpoint register maps describe function 1. |
| [PROVISIONAL] | Proposed function-0 test, host ownership rule or candidate protocol from the bring-up brief. Requires the specified observation before use as a target ABI. |
| [UNKNOWN] | The available sources give no transaction or versioned definition for this field or operation. |

This Stage-A handoff contains interface facts for an independent `MIT OR Apache-2.0` implementation. Firmware, signatures, manifests, board settings, calibration, ADT contents, device addresses identifying a unit and captures stay on the owner's system. The board card gives the system boot and memory-reservation contract. [Provenance policy](../legal/PROVENANCE-AND-CLEAN-ROOM.md) · [M4 board card](apple-m4-t8132.md)

## 1. Find the function and its resources

### Device tree and PCI enumeration

| Resource | Observation and binding |
| --- | --- |
| Platform [DT-VERIFIED] | Root compatible includes `J773gAP`, arm-io compatible is `arm-io,t8132`, and `/product/wifi-chipset` is the string `4388`. |
| WLAN platform node [DT-VERIFIED] | `/arm-io/wlan` has `device_type="wlan"`, `module-instance="sakhalin"` and the empty property `amfm-managed-port-control`. `pcie-throttle-firmware-load`, `wlan.nan.enabled` and `wlan.lowlatency` are each a u32 with value 1. The capture supplies no throttle interval or transfer size. |
| Antenna and identity [DT-VERIFIED] | `wifi-antenna-sku-info` is 16 bytes. The four u32 cells are 1, 0, 0x3358, 0. Bytes 8 and 9 spell `X3`. `local-mac-address` is six octets in network order and agrees byte for byte with `/chosen/mac-address-wifi0`. Keep that order for Ethernet. Bluetooth has its own address. |
| Calibration and board properties [DT-VERIFIED] | The platform WLAN node, port-0 WLAN child and enumerated WLAN endpoint lack `brcm,board-type`, `nvram`, `txcap`, `cal` and `wifi-calibration` in this capture. Board selection uses the observed module and antenna properties. The global system NVRAM is a different object. |
| Port and endpoint [DT-VERIFIED] | `/arm-io/apcie/pci-bridge0` has `apcie-port=0`, `manual-enable` and `maximum-link-speed=2`. Children `wlan@00000000` and `bluetooth-pcie@00000001` **both** advertise `wlan-pcie,bcm4387` and `wlan-pcie,bcm`. Use enumerated vendor, device and function to distinguish them. |
| Endpoint identity [VERIFIED-HW] | The captured secondary bus is **2**. WLAN `02:00.0` is `14e4:4434`, PCI class `02:80:00`, revision `0x06`, subsystem `106b:4388`. BT `02:00.1` is `14e4:5f72`. PCI revision and OTP silicon stepping have different encodings. Read the assigned secondary bus each boot. |
| Reset and wake [DT-VERIFIED] | Shared module power is `/amfm/function-reg_on` (SMC `gP13`). Bridge `function-perst` names GPIO 0xa3 and `function-clkreq` GPIO 0xa0, mux 2. `/arm-io/wlan/interrupt-parent` resolves to `gpio0`, `interrupts` is the cell pair (0x10, 0x02), and `function-sac` references `sacm`. The WLAN nodes have no named reset or wake GPIO. The role and polarity of that GPIO interrupt in a wake handshake are [UNKNOWN]. |

**Apertures [VERIFIED-HW].** `assigned-addresses` supplies PCI bus addresses and sizes. The corresponding `IODeviceMemory` entries give CPU physical addresses. These assignments are a cross-check for one boot. Stage B should use the root complex's resources and preserve the current assignments during a read-only probe.

| Function | BAR (config offset) | PCI bus address | Host physical address | Bytes |
| --- | --- | ---: | ---: | ---: |
| WLAN 0 | BAR0 (0x10) | 0x83000000 | 0xb83000000 | 0x10000 |
| WLAN 0 | BAR2 (0x18) | 0x82000000 | 0xb82000000 | 0x1000000 |
| BT 1 | BAR0 (0x10) | 0x83010000 | 0xb83010000 | 0x8000 |
| BT 1 | BAR2 (0x18) | 0x81000000 | 0xb81000000 | 0x1000000 |

### DMA isolation and MSI

- **DART [DT-VERIFIED].** The node name is `dart-apcie0`, compatible `dart,t8110`, register base 0x490000000, size 0x20000. `page-size=0x4000`, `sid-count=19`, `vm-base=0x10000100000`, `vm-size=0x3fe00000`. The half-open IOVA interval ends at 0x1003ff00000. Follow each endpoint's `iommu-parent`. WLAN resolves to `mapper-apcie0-wlan/reg=1`, BT to `mapper-apcie0-bt/reg=2`. The controller also declares streams 16, 17 and 18, including PIO-DMA at 17.
- **Routing [COMMUNITY-RE].** Port 0 base is 0x490028000. A RID-to-SID slot is a u32 at port + 0x3000 + 4 × slot. Bit 31 enables the slot, bits 19–16 encode the nonzero endpoint SID, bits 15–0 carry the PCI requester ID. RID is (bus × 256) + (device × 8) + function. The captured pair gives 0x0200 and 0x0201. The slot number is allocated separately. Maintain independent translations and buffer ownership even if two streams use the same numerical IOVA. An endpoint receives a mapped IOVA, never a CPU address. Preserve high address bits throughout negotiation.
- **Host integration.** The current board path allocates a DART per port and SIDs starting at 1 for functions it attaches. Today it skips WLAN, so BT can already own SID 1. Resolve ownership before attaching either function. Reprogramming a live BT slot, resetting the DART, or cycling the shared rail would invalidate the sibling's state. [Apple PCIe board integration](../../os/kernel/src/arch/arm64/board/apple/apple_pcie_hw.rs)
- **Interrupt route [DT-VERIFIED] [VERIFIED-HW].** `apcie/msi-parent-controller` resolves to the AIC. The controller advertises `msi-address=0xfffff000`, `msi-vector-offset=0x5e2` and 96 vectors. Port 0 has base 0 and 32 vectors. Both endpoints publish MSI capability offset 0x58, controller `ApplePCIEMSIController-apcie` and MSI mode. The WLAN interrupt specifier's first cell is **0x5e3**, BT's is **0x5e2**, consistent with port vectors 1 and 0 on this boot. Allocate per endpoint and discover the capability at enumeration. The platform WLAN GPIO interrupt is a separate route.
- **Port MSI registers [COMMUNITY-RE].** Port + 0x16c/0x170 hold the low/high doorbell address. Port + 0x3800 + 4 × vector holds the enable bit 31 and target vector in the low byte. Port + 0x124 bit 0 enables MSI. The board currently uses a polled MSI sink for BT. WLAN needs both a port route and a verified endpoint cause/ack protocol before enabling interrupt-driven ring handling. An AIC acknowledgement alone cannot clear a pending cause on the device.

## 2. Backplane, RAM and CPU control

`BAR0 + offset`, PCI config space, a chip backplane address, a BAR2 aperture offset and a host IOVA are five distinct address spaces. The captured PCI resources establish host reachability to the apertures. The capture contains no function-0 backplane register dump.

| Item | Established fact or first discriminating observation |
| --- | --- |
| Backplane window | [COMMUNITY-RE] Function 1 has a window selector at **PCI config** 0x80. [PROVISIONAL] For WLAN, capture the selector value, backplane page, BAR0 offset and ChipCommon ID/revision returned by an identified read. Check the window assignment on function 0 before changing it. Serialize a selector change and its dependent access. |
| Enumeration | [UNKNOWN] A function-0 ChipCommon base, chip-ID bit extraction and enumeration-ROM pointer have yet to be observed. An owned enumeration record must establish the interconnect type (AI/AXI or SSB), core IDs, revisions, register and wrapper bases, CPU type (CR4 or CA7 if present), PCIe2 instance and RAM banks. An offset alone, including the candidate values 0x83c and 0x840, does not identify a register, selected core or access type. |
| Chip RAM / TCM | [VERIFIED-HW] BAR2 exposes 16 MiB of address space. [UNKNOWN] The window's chip address origin, implemented banks, usable `rambase`, `ramsize`, save/restore reservation `srsize`, and any ROM or holes. Record the device's bank information and an in-range read at a documented address. Using the aperture length to calculate the upload address or last RAM word could reach a different region. |
| Halt, reset, release | [UNKNOWN] Record the WLAN CPU and wrapper revision, addresses, widths, clock/reset/halt masks, ready readbacks, reset-vector handling and order, including barriers and timeout observations. A read of the PCI identity after reset establishes config-space availability only. The BT BAR0 firmware doorbell and BAR2 bootstage sequence belong to its own ROM. |
| Firmware-ready publication | [PROVISIONAL] A candidate protocol places a u32 shared-info pointer in the last word of usable dongle RAM after boot. Obtain the actual RAM upper bound, pre-release word, post-release word, pointer address space, structure length/version and first device-written ring state. A changed word alone could still be a token, status or stale pointer. [UNKNOWN] WLAN `DMN`/PCIe2 boot request and completion, any magic value and the ROM authentication result. |

## 3. Resolve the firmware as one board-specific set

**Selection inputs.** [DT-VERIFIED] The platform supplies `4388`, `sakhalin` and antenna `X3`. [COMMUNITY-RE] The companion function's configured BAR0 exposes a 224-byte OTP region at 0x415c. Its bounded TLVs have one-byte type and length. Type 0x15, with little-endian u32 value 8 at payload offset 0, contains two NUL-terminated token strings starting at offset 4. The silicon string supplies `s`; the board string supplies `M`, `V` and `m`. Preserve the case distinction between module and version. Obtain the decoded tuple from the BT owner where available. Function-0 OTP placement is [UNKNOWN]. [Companion OTP format, §2.7](apple-m4-bcm4388-bt.md)

[VERIFIED-HW, file metadata] Within the host firmware directory, the matching directory for stepping `C2` is `C-4388__s-C2/`. For `M=WLMT`, `m=4.9`, use the **single-character** OTP `V` in the board text filename. Both vendors are present. The capture does not resolve the unit's vendor on its own. The current BT parser retains a normalized vendor and module but omits the lowercase `m` field. [OTP representation](../../os/drivers/net/wireless/src/bt/bcm_pcie_regs.rs)

| Role | Name for this board and SKU inside the C2 directory | Installed bytes |
| --- | --- | ---: |
| WLAN image | `sakhalin-X3.trx` → `sakhalin.trx` → `paradise.trx` | 1,840,579 |
| Associated signature | `sakhalin.sig` → `paradise.sig` | 204 |
| Manifest | `sakhalin-X3.man` (same installed file as `sakhalin.man`) | 136 |
| Regulatory / TX-cap / platform containers | `sakhalin-X3.clmb`, `sakhalin-X3.txcb`, `sakhalin-X3.pcfb`, each resolves to its unsuffixed Sakhalin name | 75,063 / 484 / 300 |
| Module settings for `V=a` (AMKOR) | `P-sakhalin-X3_M-WLMT_V-a__m-4.9.txt` | 24,920 |
| Module settings for `V=u` (USI) | `P-sakhalin-X3_M-WLMT_V-u__m-4.9.txt` | 24,963 |
| Additional board files | `sakhalin_gen.cal`, `sakhalin_gen.clmb` | 1,794 / 27,807 |

The X3 text names resolve to their respective unsuffixed Sakhalin vendor names. ID, X0 and X2 names also exist in this installation. The image alias accounts for the Paradise name. **Keep the Sakhalin companions**. For example, `paradise.clmb` is 74,771 bytes. The separate `sakhalin-PlatformConfig.plist` has `wlan.is.fdr.cal=true`. No per-unit calibration or rule for substituting generic calibration was identified. File sizes and aliases identify this release and can change. [VERIFIED-HW, file metadata]

### On-disk formats

- **Image.** [VERIFIED-HW, file metadata] At offset 0 the X3 image has no `HDR0` signature. Its final four bytes and final 4 KiB contain no uppercase `PCIE` marker. A `<FW-TAG>` starts 390 bytes before EOF and identifies `4388c2-roml`, version `23.10.1042.0.41.51.242`, FWID `01-9820ed4f`. Lowercase `pcie` occurs in build metadata. [UNKNOWN] Loadable segments, destination, entry point, signed extent, and whether the ROM expects a supplemental footer from the host. There is no basis here for stripping a legacy TRX header, appending `.sig` or copying the whole file to a guessed RAM base.
- **Signature and manifest.** [VERIFIED-HW, file metadata] The 136-byte manifest matches the first 136 bytes of the 204-byte signature file. At +0 and +2 the LE u16 pair is (3, 200). The LE u32 at +4 is 40, and at +12 is 0x004388c2. Within both files, (u16 tag, u16 following byte count) pairs occur at offsets 40 (4, 36), 80 (8, 4), 88 (5, 8), 100 (6, 32). In the signature file, offset 136 has (1, 64) and the value extends to EOF. The leading 200 counts bytes after the first four in the full signature. Reading 200 bytes after that header in the shorter manifest would overrun it. [UNKNOWN] Signed region, digest/key algorithms and ROM delivery contract.
- **BLOB envelope.** [VERIFIED-HW, file metadata] The observed CLMB, TXCB, PCFB and generic CAL files begin with ASCII `BLOB`. The header has LE u32 fields at +4 (header bytes), +8 (CRC-32, matching the standard reflected CRC-32 of bytes [12, header bytes)), +12 (value 1), +16 (entry count). Records start at +20 with a stride of 20 bytes. Record-relative +0 is a kind value, +4 a file-relative byte offset, +8 a byte length. The remaining two u32 fields have unestablished semantics. Header bytes equal 20 + 20 × count in each sample. Require each described extent to fit in the file, using checked arithmetic.
- **BLOB sections.** [VERIFIED-HW, file metadata] X3 CLMB describes (offset, bytes) (60, 74,999) and (75,059, 4). Its first section starts with `CLM DATA`. X3 TXCB describes (60, 420) and (480, 4). X3 PCFB describes (60, 236) and (296, 4), with kinds 2 and 1. The generic CAL header is 160 bytes for seven entries. The generic CLMB has a 60-byte header and a 27,743-byte first section. [UNKNOWN] Which sections or whole envelopes each running-firmware download operation consumes.
- **Board text and candidate RAM trailer.** [VERIFIED-HW, file metadata] The X3 vendor text files begin with LF-delimited `key=value` entries. The binary CAL, PCFB and manifest have distinct envelopes. [PROVISIONAL] For the proposed NVRAM RAM format, each entry ends in NUL, a further NUL ends the list, and zero padding rounds the byte length up to a multiple of four. The candidate final LE u32 has the padded **word count** in its low 16 bits and its 16-bit complement in the high half. If the confirmed writable end is E and the padded byte count is B, the token would occupy [E−4, E) and the entries [E−4−B, E−4). Confirm E, the terminators, the pre-release word and the count against an owned upload trace. [UNKNOWN] Any ADT/FDR overrides, ordering, signed-image reservations or coexistence with a shared pointer at E−4. The presence of companion files does not establish a concatenation or NVRAM synthesis rule.

## 4. FullMAC shared memory and MSGBUF

[PROVISIONAL] The requested model has host-to-device (H2D) submission rings and device-to-host (D2H) completion rings. The named clean-room inputs describe BT Converged IPC and Intel raw-frame transport. Neither contains a WLAN `pciedev_shared_t` image or a captured WLAN descriptor. **Ring roles below specify what to correlate in a WLAN trace. No numeric opcode, structure offset or item size is qualified for this firmware build.**

| Ring role | Producer → consumer | Correlation needed |
| --- | --- | --- |
| Control submission | Host → WLAN | Post response/event buffers, submit one tagged dcmd, request flow creation or deletion. |
| RX buffer submission | Host → WLAN | Post an identifiable mapped buffer, capacity and cookie. Enforce the verified `max_rxbufpost` credit. |
| Control completion | WLAN → host | Match dcmd completion and response buffer, flow status, or an unsolicited event to its own posted event buffer. |
| TX completion | WLAN → host | Match TX status to a live TX buffer on its flow before reuse. |
| RX completion | WLAN → host | Match the cookie to the posted RX buffer and check the returned offset and length before delivering Ethernet data. |
| Dynamic TX flow | Host → WLAN | Establish the flow's identifier, peer, interface and priority, and wait for creation success before posting. Drain outstanding completions across deletion. |

**Version and addresses [UNKNOWN].** Obtain the shared structure's device address, revision/flags encoding and length, `max_rxbufpost`, RX data offset, mailbox data pointers and ring-info pointer. Record the common and maximum flow-ring counts, descriptor base and stride, ring IDs, depth, item size and base-address halves. For **each direction and each index** establish the address, address space, width, endianness, stride, units and writer. `dma_h2d_ring_indices` and `dma_d2h_ring_indices` describe candidate negotiated index modes. A chip pointer reached through BAR2 and a host DART IOVA used by the endpoint require different translations. Derive wrap/full/empty rules and any phase or generation checks from a producer crossing the last slot. The platform plist's host queue sizes do not define a wire stride or ring depth.

**Doorbells and ordering [UNKNOWN].** Record the selected PCIe2 core/revision, register base and offset for the H2D notification, separating mailbox *data* from the register that triggers delivery. Identify the encoding of `H2D_MAILBOX`, `D2H_MAILBOX`, `PCIE2_MB_INTR_H2D_DB0` and `DB1`, interrupt status/mask bits, clear semantics and the routed vector with one controlled request and its completion. A status read and a second read following the documented acknowledgement distinguish a level cause from a consumed entry. [PROVISIONAL] Publish DMA data and descriptor before the producer index, and the index before the doorbell. On reception, order visibility of the producer index before reading the completed slot and buffer. Retain mappings until the endpoint returns ownership. Record which cache maintenance the target requires at each transfer.

### Message evidence needed for a byte layout

For each message capture one descriptor with a known request, the advertised item size and the matching completion. Vary one field at a time to establish byte offset, width and order. The names below come from the requested protocol. The opcodes, common header (interface, flags, request ID, epoch if present), padding, optional metadata and completion status layout are [UNKNOWN].

| Message | Fields or exchange to identify |
| --- | --- |
| `MSGBUF_TYPE_GEN_STATUS` | Status, originating request/ring, interface and any fatal vs recoverable indication. |
| `IOCTLRESP_BUF_POST` / `IOCTLPTR_REQ` / `IOCTL_CMPLT` | Distinguish the posted response cookie/IOVA/capacity from the request cookie, transaction ID, command number, input IOVA/length and maximum output length. Match the completion status, returned byte count and response buffer. Check whether there is an intermediate request acknowledgement. |
| `RXBUF_POST` / `RX_CMPLT` | Cookie, data/metadata IOVAs and capacities on posting. Interface, cookie, status, data offset and valid bytes on completion. Verify a frame fits entirely in the original allocation before recycling it. |
| `FLOW_RING_CREATE` / `FLOW_RING_DELETE` | Operation and completion opcode pairs, ring ID, interface, Ethernet peer addresses, traffic ID/priority, item count, item length, IOVA, returned status and deletion acknowledgement. |
| `TX_POST` / `TX_STATUS` | Flow, live cookie, Ethernet header placement, DMA payload address, lengths, segmentation/metadata flags and status. Determine whether the L2 header is inline or in the DMA buffer before choosing the transmitted span. |
| `WL_EVENT` | Event-buffer posting operation, event buffer ID and length, then event envelope, byte order, event number, status, reason, interface and payload extent. Match the buffer return independently of the scan/join operation. |

## 5. FullMAC control, association and Ethernet

The operations below specify observable control dependencies for W2 and W3. [PROVISIONAL] The spellings come from the requested FullMAC interface. The available capture has no dcmd number, iovar parameter layout, event mask or successful call transcript. Preserve firmware return codes and length bounds at every step. An unrecognized required regulatory or calibration operation blocks RF bring-up.

| Step | Request and evidence for success |
| --- | --- |
| Establish control | Post control-response and event buffers and establish RX credits. Issue `WLC_GET_VAR("ver")`, verify the returned length and identify the running firmware version. Query `cur_etheraddr` and compare the six bytes in network order to the ADT address. An ioctl submission acknowledgement alone does not return the value. |
| Apply board and regulatory data | Establish the accepted download format for `clmload` and, if required, `txcapload`. Record whole-file vs section, download version/type, chunk limit, byte count vs padded length, first/last flags, final status and country/locale readback. Apply required board calibration before RF. A successful intermediate chunk does not establish that the dataset was accepted. |
| Enable scanning | Set the authorized `country` and read it back. Check acceptance/order of the proposed `mpc=0` and interface `up` operation. Enable scan and link events. Start a **passive** `escan` in the allowed channels. Match `WLC_E_ESCAN_RESULT` to this scan, distinguish partial BSS results from terminal status and verify length-bounded SSID, BSSID and channel locally. Exact chanspec, scan argument version, sync-ID location and result record layout are [UNKNOWN]. |
| Associate | For the selected AP, negotiate WPA2-Personal with CCMP. Establish the accepted `wsec`, `wpa_auth`, `sup_wpa` and PMK-setting command (`set_pmk`) arguments and return status. Submit `join` with the SSID length/bytes, chosen BSSID and channel. Track both `WLC_E_SET_SSID` and `WLC_E_LINK`, including failure/disconnect status. Test key authorization separately from association. Keep credentials and key material out of diagnostics. |
| Exchange data | After authorization, establish a TX flow and send an Ethernet frame. Prove matching TX status, return of a posted RX buffer and delivery of a valid reply to the ordinary network stack. Correlate DHCPv4 and subsequent IP traffic in both directions. |

**Supplicant and stack boundary.** The existing `WifiRadio` exchanges raw 802.11 MPDUs. The board's `NetDevice` exchanges Ethernet frames. A FullMAC station that can complete the four-way exchange in firmware fits the latter directly and avoids a second association state machine. Firmware supplicant support on this build is [UNKNOWN]. If host authentication is needed, first establish bidirectional Ethernet EAPOL delivery before authorization and a proven pairwise/group key installation interface. Select one owner of the four-way exchange. The Intel transport supplies neither a Broadcom key ioctl nor an Ethernet-to-MPDU adapter. User-supplied files can enter through the existing firmware store. [Raw-radio interface](../../os/drivers/net/wireless/src/iwlwifi/mod.rs) · [Wireless probe](../../os/drivers/net/wireless/src/lib.rs) · [Firmware store](../../os/drivers/net/wireless/src/firmware.rs)

## 6. Owned-hardware verification gates

All five gates are pending on MakepadOS. Advance only on the stated evidence. A compact result records gate, firmware build, observed values or counts, pass/fail and first failing transaction. Keep raw captures, SSIDs, peer addresses, IPs and secrets local.

| Gate | Action and acceptance |
| --- | --- |
| **W0 · read-only identification** | With the port already enumerated and BARs assigned, read both IDs, sizes, RID/SID bindings and MSI routes. No sizing writes, reset, DMA, RAM pattern or firmware load. Record an identified fn-0 ChipCommon ID/revision and an in-range TCM read using a **known existing window**. If the window needs programming, record the missing selector evidence and end the read-only run there. An unknown or faulting MMIO address is not a probe target. |
| **W1 · boot and rings** | On an exclusively owned WLAN function, establish the RAM bounds, reset and authentication contract above. Record selected filenames, region lengths, NVRAM boundary/token, CPU release, ROM acknowledgement and pointer transition. Pass on an in-bounds versioned shared structure, valid common rings and a demonstrated two-way producer/consumer exchange with no DART fault. |
| **W2 · control and passive scan** | Require version response, MAC match, accepted CLM and any required TX-cap/calibration, and successful passive scan termination. Locally verify that partial events describe the visible SSIDs. Record only result count, event status and any failing command. |
| **W3 · WPA2 and IP** | On an authorized WPA2-PSK AP, establish association and key authorization, receive a DHCPv4 lease, exchange an ICMP echo and transfer data over TCP with WLAN as the active path. Prove TX completions and RX buffer returns during traffic. |
| **W4 · BT coexistence and reboot** | With fn 1 HID active, associate and transfer on fn 0. Confirm HID reports continue during WLAN attach, traffic and WLAN-only stop. Stop new submissions, drain or reclaim each flow and all outstanding DMA using the verified WLAN quiesce protocol, mask its interrupts, disable bus mastering and release only its route/mappings after DMA stops. On a timeout retain ownership and report it. Perform port-wide shutdown only after both owners are quiet. Pass on fault-free handoff and a subsequent boot with both functions usable. |

**Evidence that would unblock W1–W3.** A version-matched vendor interface description or an owned function-0 boot trace must tie image placement, reset and shared pointer publication to the same chip and build. For the transport, pair a shared/ring-info snapshot with one control, flow, TX, RX and event exchange including index and interrupt changes. These observations can establish numeric layouts without exposing executable bytes, opaque calibration tables or network identity.
