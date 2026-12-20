# Apple Silicon M4 (`apple,t8132`) EL2 Virtualization, GXF/SPRR & SPTM/TXM Interface Specification

- **Target ID / Silicon:** Apple M4 (`apple,t8132`, `Donan-E` / `Donan-P`; 16 KiB architectural pages), with M1–M3 (`t8103`/`t600x`/`t8112`/`t602x`/`t8122`/`t603x`) and M4–M5 (`t604x`/`t8140`/`t8142`/`t605x`) architectural deltas noted where required for portability.
- **Policy:** Clean-room Stage-A factual hardware and ABI specification per [PROVENANCE-AND-CLEAN-ROOM.md](../legal/PROVENANCE-AND-CLEAN-ROOM.md).
- **Permitted Sources:** ARM Architecture Reference Manual (ARMv8.4-A / ARMv9.2-A, VHE, Stage-2 translation, ECV, FGT, SME/SME2), public community Apple Silicon hardware and ABI documentation, live ADT and hardware probes on owned M4 (`t8132`) silicon, and existing MakepadOS specifications ([`apple-m4-t8132.md`](apple-m4-t8132.md), [`apple-m4-agx-g16g.md`](apple-m4-agx-g16g.md), [`os/docs/hw/apple/`](../../os/docs/hw/apple/README.md)).
- **Confidence Tags:** Every subsection and table is tagged `[SPEC]` (ARM/industry architecture), `[VERIFIED-HW]` (measured on owned M4 hardware), `[DT-VERIFIED]` (extracted from live owned M4 `t8132` ADT), `[COMMUNITY-RE]` (public community hardware/ABI fact), `[PROVISIONAL]` (untested on target macOS build), or `[UNKNOWN]` (requires live probe on target hardware/OS).

---

## 1. Zero Vendor Firmware Redistribution Boundary

This specification documents unprotectable hardware register encodings, architectural state machines, memory layouts, and ABI wire contracts only:

- No Apple binaries (`iBoot`/`mBoot`, `SPTM`, `TXM`, `CL4`, `XNU` kernelcache, `StaticTrustCache`, `SEPFW`, `LocalPolicy`, or coprocessor firmwares) and no machine-specific Apple Device Trees (`ADT`) are bundled, embedded, or committed to the repository.
- Any Stage-B hypervisor implementation consumes the live firmware-supplied `AppleBootArgs` and `ADT` in RAM at boot and loads owner-supplied guest payloads exclusively from the owner's machine at runtime.

---

## 2. EL2 Entry State, Silicon Feature/Lockdown Matrix & Stage-2 MMU

### 2.1 Apple Silicon MIDR Part IDs & EL2 Capability Matrix `[COMMUNITY-RE]` `[DT-VERIFIED]`

`MIDR_EL1` encodes `PartNum` in bits `[15:4]`, `Revision` in `[3:0]`, and `Variant` in `[23:20]`. Core-class bits used in platform detection: P-core indicator `bit 16`, M-core indicator `bit 18` (M5 families).

| SoC Family | E-Core / P-Core (M-Core) `MIDR_EL1[15:4]` | Unlocked Apple Sysregs at EL2 | Fast IPI | HW `SPRR` / `GXF` at EL2 | `SIQ_CFG` | Arch `ACTLR_EL12` | Counter Redirect | `SME`/`SME2` | `SAPT` Table | Deep Sleep | `RVBAR` |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| M1 (`t8103`, `t6000/1`) | `0x22/0x23`, `0x24/0x25`, `0x28/0x29` | Yes | Yes | Yes | Yes | No (`S3_6_C15_C14_6`) | No | No | No | Global | Writable |
| M2 (`t8112`, `t6020/1`) | `0x32/0x33`, `0x34/0x35`, `0x38/0x39` | Yes | Yes | Yes | Yes | Yes (`S3_5_C1_C0_1`) | No | No | No | Global | Writable |
| M3 (`t8122`, `t6030/1`) | `0x42/0x43`, `0x44/0x45`, `0x48/0x49` | Yes | Yes | Yes | Yes | Yes | Yes | No | No | Global | Writable |
| **M4 (`t8132`, `t6040/1`)** | **`0x52/0x53`, `0x54/0x55`, `0x58/0x59`** | **No (Locked)** | **Yes** | **No (Locked)** | **Yes** | **Yes** | **No** | **Yes** | **Yes** | **None (`wfe` only)** | **Locked (`bit 0 = 1`)** |
| A18 Pro (`t8140`) | `0x60/0x61` | No (Locked) | Yes | No (Locked) | Yes | Yes | No | Yes | Yes | None | Locked |
| M5 (`t8142`, `t6050/1`) | `0x62/0x63`, `0x64/0x65`, `0x68/0x69` | No (Locked) | Yes | No (Locked) | Yes | Yes | No | Yes | Yes | None | Locked |

### 2.2 Locked-EL2 Boot Invariants on M4 (`t8132`) `[COMMUNITY-RE]` `[DT-VERIFIED]` `[VERIFIED-HW]`

When `mBoot` (`iBoot` Stage-2) launches a `kernel-only` Mach-O/raw Stage-1 payload at EL2 on `t8132` (`CurrentEL == 0b10`), Apple firmware locks privileged Apple implementation-defined extensions before handoff. An EL2 hypervisor MUST observe six hardware invariants during early bring-up:

1. **SAPT (Secondary/System Address Protection Table) Zeroing:** `[COMMUNITY-RE]` `[DT-VERIFIED]`
   - Node `/arm-io/sapt` exposes `table-address` (`u64` physical address) and `n-entries` (`u64` count, equal to `mem_size_actual / 0x4000`, e.g., `0x100000` for 16 GiB).
   - Format: 2 bits per 16 KiB physical page (4 entries per byte; total `(n_entries + 3) / 4` bytes, `0x40000` bytes for 16 GiB).
   - Early EL2 initialization must zero the entire SAPT bitmap and execute `dsb sy` before enabling guest DMA or secondary CPUs.
2. **CTRR & TrustCache Hardware Write Protection:** `[COMMUNITY-RE]` `[DT-VERIFIED]`
   - `SYS_IMP_APL_CTRR_LOWER_EL1` (`S3_0_C11_C0_0`) and `SYS_IMP_APL_CTRR_UPPER_EL1` (`S3_0_C11_C0_1`) define the hardware read-only text range (`[lower, upper + 0x1000)` on `mBoot`, at least 48 KiB). `/chosen/memory-map/TrustCache` is similarly write-protected on secondary cores.
   - EL2 Stage-1 direct/identity mappings below the hypervisor image base MUST use 16 KiB L3 pages (never 32 MiB L2 blocks that straddle CTRR boundaries), and both spans must remain reserved from EL2 and guest allocators.
3. **Locked Apple System Registers at EL2:** `[COMMUNITY-RE]`
   - On locked M4+, direct EL2 access to `SPRR_*`, `GXF_*`, `AMX_CTL_EL2`, `APVMKEYLO/HI_EL2`, `APSTS_EL12`, `CYC_OVRD`, `ACC_CFG`, `HID*`, `CLPC_*`, and writes to `KERNEL_CNTV_CTL/TVAL_EL0` trap as synchronous exceptions.
   - `HCR_EL2.TIDCP` (bit 20) MUST be set on locked M4+ so guest EL1 accesses to implementation-defined `S3_*_C15_*` registers trap cleanly to EL2 for emulation/shadowing instead of faulting unhandled in EL1.
4. **Locked `RVBAR` on Secondary CPUs:** `[COMMUNITY-RE]` `[DT-VERIFIED]`
   - Each CPU's `cpu-impl-reg[0]` (`RVBAR` register, address in bits `[47:12]`) has lock bit `0` (`RVBAR_LOCK`) set by firmware prior to EL2 handoff, pointing permanently at the initial Stage-1 vector/entry physical address. Subsequent writes to `cpu-impl-reg[0]` are ignored by hardware (see Section 4.3).
5. **EL2 `SME` / `SME2`, `SIQ_CFG_EL1`, and `VMPIDR_EL2` Setup:** `[SPEC]` `[COMMUNITY-RE]` `[VERIFIED-HW]`
   - Enable FP/SIMD, SVE, and SME/SME2 in EL2 before entering a guest:
     - `CPTR_EL2` (`S3_4_C1_C1_2`): set `SMEN[25:24] = 0b11`, `FPEN[21:20] = 0b11`, `ZEN[17:16] = 0b11` (disable traps).
     - `SMCR_EL2` (`S3_4_C1_C2_6`): set `EZT0` (bit 30) and `LEN[3:0] = 0xf` (allows maximum streaming vector length; measured SVL on M4 is 64 bytes).
     - If `ID_AA64MMFR0_EL1.FGT[59:56] != 0`: set `nTPIDR2_EL0` (bit 55) and `nSMPRI_EL1` (bit 54) in both `HFGRTR_EL2` (`S3_4_C1_C1_4`) and `HFGWTR_EL2` (`S3_4_C1_C1_5`).
     - Write `SMPRIMAP_EL2` (`S3_4_C1_C2_5`) = `0`.
   - Write `SIQ_CFG_EL1` (`S3_4_C15_C10_4`) = `2` followed by `isb` on primary and every secondary core (value `0` produces pathological EL1 interrupt behavior).
   - Copy `MPIDR_EL1` to `VMPIDR_EL2` (`S3_4_C0_C0_5`) on primary and every secondary core before entering the guest to clear stale firmware state.
6. **Idle Discipline (`wfe` Only):** `[COMMUNITY-RE]` `[VERIFIED-HW]`
   - On M4, deep `wfi`/`wfit` power-down drops architectural CPU state without firmware resume support. Hypervisor wait loops must use `wfe`, and Linux/XNU guests must not rely on deep WFI retention (or must have `CYC_OVRD` retention disabled/guarded).

### 2.3 Standard ARM64 EL2 System Register Encodings & Hypervisor Init Values `[SPEC]` `[COMMUNITY-RE]`

| Register | Encoding (`S3_op1_CRn_CRm_op2`) | Hypervisor Bit Configuration / Semantics |
| --- | --- | --- |
| `HCR_EL2` | `S3_4_C1_C1_0` | Base init: `API[41] \| APK[40] \| TEA[37] \| E2H[34] \| RW[31] \| AMO[5] \| VM[0]` (`0x0000_0324_8000_0021`). Add `TIDCP[20]` (`0x10_0000`) on locked M4+. `IMO[4] = 0` (IRQs go directly to EL1 guest). `FMO[3]` (`0x8`) is set when intercepting guest FIQs (timers/IPI/PMU) and injecting virtual FIQs via `VF[6]` (`0x40`); note that under `E2H=1`, EL2's own `CNTP_EL0` (`CNTHP_EL2`) always delivers FIQ to EL2 regardless of `FMO`. |
| `VTCR_EL2` | `S3_4_C2_C1_2` | `PS[18:16] = ID_AA64MMFR0_EL1.PARange`, `TG0[15:14] = 0b10` (16 KiB), `SH0[13:12] = 0b11` (IS), `ORGN0[11:10] = 0b01` (WBWA), `IRGN0[9:8] = 0b01` (WBWA), `SL0[7:6] = 0b10` (L1 start for `ipa_bits > 36`) or `0b01` (L2 start for `ipa_bits <= 36`), `T0SZ[5:0] = 64 - ipa_bits`. |
| `VTTBR_EL2` | `S3_4_C2_C1_0` | `BADDR[47:1]` = 16 KiB-aligned PA of Stage-2 root table (`VMID[63:48] = 0`). |
| `CNTHCTL_EL2` | `S3_4_C14_C1_0` | If `ID_AA64MMFR0_EL1.ECV[63:60] != 0`: set `EL1NVVCT[16] \| EL1NVPCT[15] \| EL1TVT[13] \| EL1PCTEN[10]` (traps guest virtual timer ops to EL2 for time-stealing/ECV). Without ECV: `EL1PTEN[11] \| EL1PCTEN[10]`. |
| `CNTKCTL_EL12` | `S3_5_C14_C1_0` | Guest EL0 timer/event-stream control (`EL0PCTEN[0]`, `EL0VCTEN[1]`, `EVNTEN[2]`, `EVNTDIR[3]`, `EVNTI[7:4]`). Updated when emulating `KERNEL_CNTKCTL_EL1`. |
| `CNTVOFF_EL2` | `S3_4_C14_C0_3` | Accumulated EL2/proxy stolen time subtracted from guest `CNTVCT_EL0`. |
| `CPTR_EL2` | `S3_4_C1_C1_2` | Under `E2H=1`: `SMEN[25:24]=0b11`, `FPEN[21:20]=0b11`, `ZEN[17:16]=0b11` (no FP/SVE/SME traps). |
| `SMCR_EL2` | `S3_4_C1_C2_6` | `EZT0[30]=1 \| LEN[3:0]=0xf` (on SME-capable silicon). |
| `SMPRIMAP_EL2` | `S3_4_C1_C2_5` | `0` (identity SME priority map). |
| `HFGRTR_EL2` / `HFGWTR_EL2` | `S3_4_C1_C1_4` / `S3_4_C1_C1_5` | Set `nTPIDR2_EL0[55] \| nSMPRI_EL1[54]` when `ID_AA64MMFR0_EL1.FGT != 0`. |
| `MDCR_EL2` | `S3_4_C1_C1_1` | Inherit/propagate to secondaries (`TDOSA[10]`, `TDA[9]`, `TDE[8]` clear unless trapping guest debug). |
| `ACTLR_EL2` / `ACTLR_EL12` | `S3_4_C1_C0_1` / `S3_5_C1_C0_1` | Propagate `ACTLR_EL2` to secondaries; on unlocked M2/M3 map guest `ACTLR_EL1` (`S3_0_C1_C0_1`) to `ACTLR_EL12` (M1 uses `S3_6_C15_C14_6`). |
| `ESR_EL2` / `FAR_EL2` / `ELR_EL2` / `SPSR_EL2` | `S3_4_C5_C2_0` / `S3_4_C6_C0_0` / `S3_4_C4_C0_1` / `S3_4_C4_C0_0` | Standard EL2 exception state (replaced by `*_GL1` when executing in hardware GL2). |
| `AFSR1_EL2` | `S3_4_C5_C1_1` | Delivers standard MSR ISS payload when Apple IMPDEF MSR trap raises `ESR_EL2.EC = 0x3f, ISS = 0x20`. |
| `HPFAR_EL2` | `S3_4_C6_C0_4` | `FIPA[43:4]` = IPA bits `[51:12]` on Stage-2 faults; combine with `FAR_EL2[11:0]` or resolve via `AT S1E{0,1}{R,W}` + `PAR_EL1` (`S3_0_C7_C4_0`). |
| `VMPIDR_EL2` | `S3_4_C0_C0_5` | Copy from `MPIDR_EL1` on every CPU before entering guest. |
| `TTBR0/1_EL12`, `TCR_EL12`, `MAIR_EL12`, `SCTLR_EL12`, `VBAR_EL12`, `CNTP/V_*_EL02` | `S3_5_C2_C0_{0,1}`, `S3_5_C2_C0_2`, `S3_5_C10_C2_0`, `S3_5_C1_C0_0`, `S3_5_C12_C0_0`, `S3_5_C14_C{2,3}_{0,1,2}` | VHE (`E2H=1`) guest EL1 register aliases; captured from primary and restored on secondaries on locked M4+. |

### 2.4 Apple Implementation-Defined System Register Table `[COMMUNITY-RE]`

All encodings below have `op0 = 3` (`S3_<op1>_C<CRn>_C<CRm>_<op2>`).

| Name | Encoding | Key Bitfields | Locked M4 (`t8132`) Behavior |
| --- | --- | --- | --- |
| `ACTLR_EL12` (M1 only) | `S3_6_C15_C14_6` | Same layout as `ACTLR_EL1` | N/A (M4 uses arch `S3_5_C1_C0_1`) |
| `AHCR_EL2` | `S3_4_C15_C12_1` | Apple hypervisor control | Locked |
| `VM_TMR_FIQ_ENA_EL2` | `S3_5_C15_C1_3` | `ENA_V[0]` (vtimer FIQ), `ENA_P[1]` (ptimer FIQ) | Accessible at EL2; gate clears bit when timer pending to prevent EL2 FIQ storm |
| `SIQ_CFG_EL1` | `S3_4_C15_C10_4` | `2` = normal EL1 IRQ delivery | EL2 writes `2` at init; guest traps shadowed per-CPU |
| `IPI_RR_LOCAL_EL1` | `S3_5_C15_C0_0` | Target `Aff0[7:0]` in local cluster (WO) | EL2 traps/forwards; sets target `ipi_queued` |
| `IPI_RR_GLOBAL_EL1` | `S3_5_C15_C0_1` | `Aff0[7:0]`, `Aff1[23:16]` (WO) | EL2 traps/forwards; sets target `ipi_queued` |
| `IPI_SR_EL1` | `S3_5_C15_C1_1` | `PENDING[0]` (W1C) | EL2 reads/clears real reg in FIQ handler; guest reads/clears per-CPU `ipi_pending` |
| `IPI_CR_EL1` | `S3_5_C15_C3_1` | IPI control | Passthrough |
| `CNTVCT_ALIAS_EL0` | `S3_4_C15_C10_6` | 24 MHz Apple monotonic counter (RO) | Readable at EL2; base for soft `KERNEL_CNTV` timer |
| `KERNEL_CNTV_CTL_EL0` | `S3_1_C15_C0_5` | `ENABLE[0]`, `IMASK[1]`, `ISTATUS[2]` | Readable at EL2, **write-locked** -> software-modeled per-CPU deadline |
| `KERNEL_CNTV_TVAL_EL0` | `S3_1_C15_C15_4` | Signed 32-bit 24 MHz countdown | Readable at EL2, **write-locked** -> software-modeled per-CPU deadline |
| `KERNEL_CNTVCT_EL0` | `S3_4_C15_C11_7` | 24 MHz kernel virtual count | Passthrough |
| `KERNEL_CNTKCTL_EL1` | `S3_4_C15_C9_6` | `EL0PCTEN[0]`, `EL0VCTEN[1]`, `EVNTEN[2]`, `EVNTDIR[3]`, `EVNTI[7:4]` | Shadowed + event bit rescaled from 24 MHz to `CNTFRQ_EL0` into `CNTKCTL_EL12` |
| `AGTCNTRDIR_EL1` / `EL12` | `S3_1_C15_C1_5` / `S3_4_C15_C14_6` | Counter redirect (M3) | Per-CPU shadow on locked M4+ |
| `SPRR_CONFIG_EL1` | `S3_6_C15_C1_0` | `EN[0]`, `LOCK_CONFIG[1]`, `LOCK_PERM[4]`, `LOCK_KERNEL_PERM[5]` | Locked at EL2 (no HW SPRR) |
| `SPRR_PERM_EL0` / `EL1` | `S3_6_C15_C1_5` / `S3_6_C15_C1_6` | 16 x 4-bit permission nibbles (Section 5.1) | Faults at EL2 -> soft-cached globally (`0x2010_0020_3010_0000` / `0x2020_a506_f020_f0e0`) |
| `SPRR_PERM_EL02` / `EL12` | `S3_4_C15_C5_2` / `S3_6_C15_C15_7` | EL2 aliases of guest `SPRR_PERM_EL0/1` | Faults at EL2 on locked M4+ |
| `SPRR_UMPRR_EL1` | `S3_6_C15_C3_0` | 32-bit user memory permission mask (`& 0xffffffff`) | Soft-cached globally (initial `0`) |
| `GXF_CONFIG_EL1` / `EL12` | `S3_6_C15_C1_2` / `S3_6_C15_C15_1` | `EN[0]` | Per-CPU shadow on locked M4+ |
| `GXF_STATUS_EL1` | `S3_6_C15_C8_0` | `GUARDED[0]` | RO returns `0` on locked M4+ |
| `GXF_ENTER_EL1` / `EL12` | `S3_6_C15_C8_1` / `S3_6_C15_C15_2` | GL1/GL2 `genter` entry PC | Per-CPU shadow on locked M4+ |
| `GXF_ABORT_EL1` / `EL12` | `S3_6_C15_C8_2` / `S3_6_C15_C15_3` | GL1/GL2 abort entry PC | Per-CPU shadow on locked M4+ |
| `TPIDR_GL1` | `S3_6_C15_C10_1` | Guarded EL1/EL2 thread ID | Per-CPU shadow on locked M4+ |
| `VBAR/SPSR/ASPSR/ESR/ELR/FAR_GL1` | `S3_6_C15_C10_{2,3,4,5,6,7}` | Active GL1/GL2 exception regs | Per-CPU shadow on locked M4+ (shared with `*_GL12`) |
| `VBAR/SPSR/ASPSR/ESR/ELR/FAR_GL12` | `S3_6_C15_C9_{2,3,4,5,6,7}` | Guest GL1 exception regs (VHE) | Per-CPU shadow on locked M4+ |
| `AFSR1_GL1` / `AFSR1_GL12` | `S3_6_C15_C0_1` / `S3_6_C15_C0_3` | Guarded IMPDEF fault syndrome | Per-CPU shadow on locked M4+ |
| `SP_GL12` | `S3_6_C15_C10_0` | Guest GL1 stack pointer | Per-CPU shadow on locked M4+ |
| `AMXIDR_EL1` | `S3_6_C15_C2_7` | AMX capability ID (RO) | Returns `BIT(5)` (`0x20`, AMX v6) at boot; AMX disabled to userspace via commpage |
| `AMX_CTX_EL1` / `AMX_STATE_T` / `AMX_CTL_EL1` | `S3_4_C15_C5_0` / `S3_4_C15_C1_3` / `S3_4_C15_C1_4` | AMX context/state/control | Per-CPU shadow on locked M4+ |
| `AMX_CTL_EL12` / `AMX_CTL_EL2` | `S3_4_C15_C4_6` / `S3_4_C15_C4_7` | EL2 AMX control | Faults at EL2 on locked M4+ |
| `APCTL_EL1` / `EL2` / `EL12` | `S3_4_C15_C0_4` / `S3_6_C15_C12_2` / `S3_6_C15_C15_0` | Apple PAuth controls | Map `APCTL_EL1` <-> `APCTL_EL12` (where unlocked) |
| `APVMKEYLO/HI_EL2`, `APSTS_EL12` | `S3_6_C15_C14_{4,5,7}` | Apple PAuth VM keys/status | Faults at EL2 on locked M4+ |
| `SPR_LOCKDOWN_EL2` / `EL1` | `S3_4_C15_C0_5` / `S3_4_C15_C0_6` | Register lockdown status | Locked |
| `CTRR_LOWER_EL1` / `CTRR_UPPER_EL1` | `S3_0_C11_C0_0` / `S3_0_C11_C0_1` | Firmware read-only text bounds | Readable at EL2 |
| `CYC_OVRD` / `ACC_CFG` / `ACC_OVRD` | `S3_5_C15_C5_0` / `S3_5_C15_C4_0` / `S3_5_C15_C6_0` | `CYC_OVRD`: `WFI_MODE[25:24]`, `FIQ_MODE[21:20]`, `DISABLE_WFI_RET[0]` | Locked on M4+; on unlocked M1–M3 block writes setting `DISABLE_WFI_RET` or `FIQ_MODE` |
| `PMCR0` | `S3_1_C15_C0_0` | `CNT_MASK[7:0] \| [33:32]` (+ PMI `[19:12] \| [45:44]`), `IMODE[10:8]` (`0b100`=FIQ, `0b010`=AIC), `IACT[11]` | Accessible; EL2 disables `CNT_MASK` while in HV, shadows `IMODE`/`IACT` for virtual FIQ |
| `PMCR1..4`, `PMESR0..1`, `PMSR` | `S3_1_C15_C{1..4,5,6,13}_0` | Core PMU control & status | Passthrough |
| `PMC0..9` | `S3_2_C15_C{0..7,9,10}_0` | Core PMU counters | Passthrough |
| `UPMCR0` / `UPMSR` | `S3_7_C15_C0_4` / `S3_7_C15_C6_4` | Uncore PMU (`IMODE[18:16]=4` FIQ, `IACT[0]`) | Mask on FIQ and forward |
| `CLPC_CORE_PERF0..7` | `S3_7_C15_C{0,2,4,6,8,10,12,14}_3` | CLPC per-core perf counters | Faults at EL2 -> per-CPU monotonic synthetic counter (`CNTPCT_EL0 + ch*0x1000000 + bias`) |
| `CLPC_CORE_PERF_ENABLE0..7` | `S3_7_C15_C{1,3,5,7,9,11,13,15}_3` | CLPC perf channel enables | Faults at EL2 -> per-CPU shadow |
| `CLPC_CORE_PERF_CTRL2` | `S3_7_C15_C5_0` | CLPC control | Faults at EL2 -> per-CPU shadow |
| `CLPC_CORE_ACC0..4` | `S3_1_C15_C{8..12}_3` | CLPC energy/perf accumulators | Faults at EL2 -> same synthetic counter model (`ch 0..4`) |
| `CLPC_MEM_STALL_CFG0..2` | `S3_1_C15_C{0..2}_3` | CoreMemStallSampler config | Faults at EL2 -> per-CPU shadow |
| `CORE_NRG_ACC_DAT` / `CORE_SRM_NRG_ACC_DAT` | `S3_7_C15_C1_1` / `S3_7_C15_C3_1` | Energy accumulators | Passthrough |
| `JCTL_EL0`, `WATCHDOGDIAG0` | `S3_4_C15_C15_6`, `S3_5_C15_C2_6` | Misc Apple diagnostics | Per-CPU shadow |
| `S3_1_C15_C13_3` | `S3_1_C15_C13_3` | PPM telemetry register (RO) | Read-only hardware passthrough |
| `S3_1_C15_C13_4`, `S3_6_C15_C0_{4,5}`, `S3_4_C15_C12_0` | as named | Guarded IMPDEF controls (`C0_{4,5}` ObjC BP regs) | Per-CPU shadow (and HVC fast-path for `C0_{4,5}`) |
| `S3_5_C15_C10_1` | `S3_5_C15_C10_1` | Cross-process covert channel register | RAZ/WI (returns `0`, ignores writes) |
| `L2C_ERR_STS/ADR/INF` | `S3_3_C15_C{8,9,10}_0` | L2 cache error registers | Diagnostic read on SError |

### 2.5 16 KiB Stage-2 MMU Architecture & M4 IPA Width Invariant `[SPEC]` `[DT-VERIFIED]` `[COMMUNITY-RE]`

> **CRITICAL M4 (`t8132`) IPA WIDTH CONSTRAINT:** On `t8132`, `/chosen/dram-base` is **`0x100_0000_0000`** (`1 TiB`, bit 40 set). A 40-bit IPA (`VTCR_EL2.T0SZ = 24`) or a Level-2 starting walk (`SL0 = 0b01`, max 36-bit / 64 GiB) **CANNOT** address M4 DRAM!

1. **Dynamic IPA Width & `VTCR_EL2` Derivation:**
   - Decode `pa_range = ID_AA64MMFR0_EL1.PARange[3:0]` using table `{0:32, 1:36, 2:40, 3:42, 4:44, 5:48, 6:52}`.
   - Set `ipa_bits = min(44, pa_bits[pa_range])` (on M4 `t8132`, `PARange >= 3` gives `ipa_bits = 42` or `44`, covering `0x000_0000_0000 .. 0x3ff_ffff_ffff` / `0xfff_ffff_ffff`).
   - Set `VTCR_EL2`:
     - `PS[18:16] = pa_range`
     - `TG0[15:14] = 0b10` (16 KiB granule)
     - `SH0[13:12] = 0b11` (Inner Shareable)
     - `ORGN0[11:10] = 0b01`, `IRGN0[9:8] = 0b01` (Normal WBWA)
     - `SL0[7:6] = 0b10` (Start at **Level 1**) whenever `ipa_bits > 36`; `0b01` (Start at Level 2) ONLY when `ipa_bits <= 36`
     - `T0SZ[5:0] = 64 - ipa_bits` (e.g., `22` for 42-bit IPA, `20` for 44-bit IPA).
2. **16 KiB 3-Level Hardware + Optional L4 Software Address Split:**
   - `L1` index: bits `[ipa_bits-1 : 36]` (up to 8 bits = 256 entries for 44-bit IPA; each entry covers `64 GiB`; **table descriptors only** — no L1 blocks).
   - `L2` index: bits `[35:25]` (11 bits = 2,048 entries, 16 KiB table; each entry covers `32 MiB`; hardware block OR table descriptor).
   - `L3` index: bits `[24:14]` (11 bits = 2,048 entries, 16 KiB table; each entry covers `16 KiB`; hardware page OR software L4 pointer).
   - `L4` (software-only sub-page table for MMIO word hooks): bits `[13:2]` (12 bits = 4,096 entries, 32 KiB table; 4-byte word granularity).
3. **Stage-2 Descriptor Bitfields:**

| Bit(s) | Hardware Valid PTE (`bit 0 = 1`) | Software Trap/Hook PTE (`bit 0 = 0`, non-zero) |
| --- | --- | --- |
| `[0]` | `VALID = 1` | `VALID = 0` (always faults to EL2 `EC=0x24`) |
| `[1]` | `TYPE`: `0` = L2 32 MiB block; `1` = L1/L2 table OR L3 16 KiB page | `0` = SW block/page/word mapping or hook; `1` = L3 -> L4 table pointer |
| `[5:2]` | `MemAttr = 0b1111` (Normal WB pass-through so guest Stage-1 selects Device vs Normal!) | Reserved / `0` |
| `[7:6]` | `S2AP`: `0b11` = RW, `0b01` = RO | Reserved / `0` |
| `[9:8]` | `SH = 0b11` (Inner Shareable) | Reserved / `0` |
| `[10]` | `AF = 1` (Access Flag pre-set) | `0` |
| `[49:14]` (L3) / `[49:2]` (L4) | Target PA (L1/L2 table, L2 32 MiB block, or L3 16 KiB page) | Target PA (for `SPTE_MAP` / `SPTE_PROXY_*`) or hook descriptor pointer (for `SPTE_HOOK`) |
| `[52:50]` | `0` | `SPTE_TYPE`: `0=MAP`, `1=HOOK`, `2=PROXY_R`, `3=PROXY_W`, `4=PROXY_RW` |
| `[63:61]` | `0` | `TRACE_READ[63]`, `TRACE_WRITE[62]`, `TRACE_UNBUF[61]` |

4. **Stage-2 TLB Invalidation Sequences `[SPEC]`:**
   - Single IPA update: `dsb ishst; tlbi ipas2e1is, <ipa >> 12>; dsb ish; isb` (note: ARM `TLBI IPAS2E1IS` operand is always shifted right by **12**, even under 16 KiB granule!).
   - Full Stage-1 + Stage-2 invalidation: `dsb ishst; tlbi vmalls12e1is; dsb ish; isb`.
   - Initial EL2 bring-up: `dsb ishst; tlbi alle1is; dsb ish; isb`.

---

## 3. MMIO Trap, System Register, Exception & Virtual Timer Emulation Contract

### 3.1 Synchronous Exception Dispatch (`ESR_EL2.EC[31:26]`) `[SPEC]` `[COMMUNITY-RE]`

| `EC` | Cause | `ELR_EL2` Advance on Handled | Handling Contract |
| --- | --- | --- | --- |
| `0x01` | Trapped `WFI` / `WFE` | `+4` | Only raised if `HCR_EL2.TWI/TWE` set; M4 hypervisor leaves untrapped or advances. |
| `0x16` | `HVC` from AArch64 | **`+0` (Hardware already saves `PC + 4`!)** | `imm16 = ISS[15:0]`. Dispatches SPTM/TXM/shadow hypercalls on locked M4 (Section 5.3). |
| `0x17` | `SMC` from AArch64 | `+4` | Only if `HCR_EL2.TSC` set; XNU uses HVC/GXF rather than SMC. |
| `0x18` | Trapped `MSR` / `MRS` / `SYS` | `+4` | Decode `ISS`: `op0[21:20]`, `op2[19:17]`, `op1[16:14]`, `CRn[13:10]`, `Rt[9:5]`, `CRm[4:1]`, `Dir[0]` (`1=MRS`, `0=MSR`). Note `Rt == 31` is `XZR` (read `0`, discard write). |
| `0x24` | Data Abort from Lower EL | `+4` (emulated) | Stage-2 MMIO trap / trace / hook / write-guard emulation (Section 3.2). |
| `0x2f` | `SError` | N/A | Log `ESR_EL2`, `L2C_ERR_STS/ADR/INF`; halt or forward to debug proxy. |
| **`0x3f`** | **Apple IMPDEF Synchronous Trap** | `+4` | **Apple Quirk:** When `ISS == 0x20`, the trapped Apple IMPDEF `MSR`/`MRS` encoding (identical bit layout to `EC=0x18` `ISS`) is delivered in **`AFSR1_EL2`** (or `AFSR1_GL1` in GL2)! |

**Lock-Free Fast Path:** Per-CPU sysreg traps (`CLPC` HVCs `0x400..0xa3f`, timer aliases, shadows, PMU passthroughs, Outer-Shareable TLBI passthroughs `TLBI VMALLE1OS [1,0,8,1,0]`, `VAE1OS [1,0,8,1,1]`, `ASIDE1OS [1,0,8,1,2]`, `RVAE1OS [1,0,8,5,1]`) should execute without acquiring any global hypervisor lock.

### 3.2 Stage-2 Data Abort (`EC = 0x24`) & Full `ISV = 0` Instruction Decoder `[SPEC]` `[COMMUNITY-RE]`

1. **VA-to-IPA Translation:**
   - Do not rely solely on `HPFAR_EL2` when crossing 16 KiB pages or checking Stage-1 permissions.
   - Execute `AT S1E1R`/`AT S1E1W` (if fault came from EL1) or `AT S1E0R`/`AT S1E0W` (if EL0) on `FAR_EL2`, `isb`, read `PAR_EL1` (`S3_0_C7_C4_0`). If `PAR_EL1[0] == 1`, Stage-1 translation faulted (inject/abort); otherwise `IPA = (PAR_EL1 & 0x0000_ffff_ffff_f000) | (FAR_EL2 & 0xfff)`.
   - Fetch the faulting guest instruction from `ELR_EL2` via `AT S1E{0,1}R` + Stage-2 lookup whenever `ISV == 0`.
2. **`ISV = 1` Fast Path (`ESR_EL2[24] == 1`):**
   - `width = 1 << SAS[23:22]` (1, 2, 4, or 8 bytes), `sign_ext = SSE[21]`, `rt = SRT[20:16]`, `sf = SF[15]` (64-bit sign-extend vs 32-bit), `is_write = WNR[6]`, `acquire_release = AR[14]`.
3. **`ISV = 0` Required Opcode Coverage (AArch64 MMIO Instructions):**
   - `ISV = 0` occurs on every pre-index, post-index, load/store-pair, SIMD/FP, `LDAR`/`STLR`, and `DC ZVA` access to MMIO! An EL2 tracer MUST decode all of the following (writeback updates `Xn` when pre/post-indexed; `Rt2` handled for pairs; 128-bit/256-bit SIMD accesses guest `Q[0..31]`):

| Category | Mask | Match | Semantics |
| --- | --- | --- | --- |
| `LDRx` (pre/post-index) | `0x3fe0_0400` | `0x3840_0400` | Scalar load 1/2/4/8 B (`size=[31:30]`), imm9 `[20:12]`, WB `Rn[9:5]` |
| `LDRx` (unsigned imm) | `0x3fc0_0000` | `0x3940_0000` | Scalar load 1/2/4/8 B |
| `LDRx` (register offset) | `0x3fe0_4c00` | `0x3860_4800` | Scalar load 1/2/4/8 B |
| `LDURx` (unscaled) | `0x3fe0_0c00` | `0x3840_0000` | Scalar load 1/2/4/8 B |
| `LDRSx` / `LDURSx` | `0x3fa0_0400` / `0x3f80_0000` / `0x3fa0_4c00` / `0x3fa0_0c00` | `0x3880_0400` / `0x3980_0000` / `0x38a0_4800` / `0x3880_0000` | Sign-extending loads (`opc[23:22]`: `10`->64-bit, `11`->32-bit; `size=[31:30]`) |
| `LD[N]P` (32-bit / 64-bit / 64-bit WB) | `0xfec0_0000` | `0x2840_0000` / `0xa840_0000` / `0xa8c0_0000` | Load pair `Rt[4:0]`, `Rt2[14:10]`, optional WB `Rn[9:5]` (`imm7[21:15] << shift`) |
| `LD[N]P` (128-bit SIMD) | `0xfec0_0000` | `0xac40_0000` | Load pair of `Q` regs (2 x 16 B), optional WB if bit 23 set |
| SIMD `LDR`/`LDUR` (8..64-bit) | `0x3fe0_0400` / `0x3fc0_0000` / `0x3fe0_4c00` / `0x3fe0_0c00` | `0x3c40_0400` / `0x3d40_0000` / `0x3c60_4800` / `0x3c40_0000` | FP/SIMD scalar load into `Q[rt]` (zero-extended) |
| SIMD `LDR`/`LDUR` (128-bit) | `0xffe0_0400` / `0xffc0_0000` / `0xffe0_4c00` / `0xffe0_0c00` | `0x3cc0_0400` / `0x3dc0_0000` / `0x3ce0_4800` / `0x3cc0_0000` | 128-bit `Q[rt]` load |
| `LD1` (single 64-bit lane) | `0xbfff_fc00` | `0x0d40_8400` | 64-bit SIMD vector single-element load |
| `LDAR` / `LDARB` / `LDARH` | `0x3fff_fc00` | `0x08df_fc00` | Load-acquire (`size=[31:30]`) + `dmb ish` |
| `STRx` (pre/post, unsigned, reg) / `STURx` | `0x3fe0_0400` / `0x3fc0_0000` / `0x3fe0_4c00` / `0x3fe0_0c00` | `0x3800_0400` / `0x3900_0000` / `0x3820_4800` / `0x3800_0000` | Scalar store 1/2/4/8 B, optional WB |
| `ST[N]P` (32-bit / 64-bit / 64-bit WB) | `0xfec0_0000` | `0x2800_0000` / `0xa800_0000` / `0xa880_0000` | Store pair `Rt`, `Rt2`, optional WB |
| `ST[N]P` (128-bit SIMD) | `0xfec0_0000` | `0xac00_0000` | Store pair of `Q` regs (2 x 16 B) |
| SIMD `STR`/`STUR` (8..64-bit & 128-bit) | same as SIMD load with `opc` bit 22 = `0` | `0x3c00_0400`, `0x3d00_0000`, `0x3c20_4800`, `0x3c00_0000`; 128b: `0x3c80_0400`, `0x3d80_0000`, `0x3ca0_4800`, `0x3c80_0000` | FP/SIMD stores from `Q[rt]` |
| `STLR` / `STLRB` / `STLRH` | `0x3fff_fc00` | `0x089f_fc00` | `dmb ish` + store-release (`size=[31:30]`) |
| `DC ZVA` | `0xffff_ffe0` | `0xd50b_7420` | Zero 64-byte cache line aligned at `Xn & ~63` |

4. **Unaligned & Page-Straddling Accesses:** Split any access whose address is not aligned to its width into the largest aligned power-of-two sub-accesses (`64, 32, 16, 8, 4, 2, 1` bytes). When an access crosses a 16 KiB page boundary, perform two `AT S1E{0,1}{R,W}` walks and dispatch each page half independently.

### 3.3 Virtual Timers, Time Stealing, FIQ Injection, Watchdog & Virtual UART `[SPEC]` `[COMMUNITY-RE]`

1. **Dual-Domain Time Stealing:**
   - Pause/proxy stops accumulate two independent counters because ARM `CNTPCT_EL0` (`CNTFRQ_EL0`) and Apple `CNTVCT_ALIAS_EL0` (24 MHz) can run in distinct clock domains:
     - `stolen_time`: written into `CNTVOFF_EL2` on every guest entry.
     - `stolen_time_kernel_cntv`: subtracted from `CNTVCT_ALIAS_EL0` when evaluating the soft-emulated `KERNEL_CNTV` timer.
   - Before pausing for a synchronous host-proxy stop, rendezvous all active guest CPUs into EL2 via Fast IPI so every CPU resumes with an identical `CNTVOFF_EL2`.
2. **Locked-M4 Apple 24 MHz `KERNEL_CNTV` Timer Emulation:**
   - On first guest trap to `KERNEL_CNTV_CTL_EL0` (`S3_1_C15_C0_5`) or `KERNEL_CNTV_TVAL_EL0` (`S3_1_C15_C15_4`), read both hardware registers once at EL2 to seed `cval = (CNTVCT_ALIAS_EL0 - stolen_time_kernel_cntv) + (i32)tval` and `ctl = hw_ctl & 3`.
   - On guest write to `TVAL`: update `cval`; on write to `CTL`: update `ENABLE|IMASK`.
   - Convert positive remaining 24 MHz delta to architectural ticks (`ceil(apple_delta * CNTFRQ_EL0 / 24_000_000)`) and arm EL2's `CNTP_CVAL_EL0` if earlier than the current EL2 tick deadline.
   - On guest write to `KERNEL_CNTKCTL_EL1` (`S3_4_C15_C9_6`): if `EVNTEN[2]` is set, rescale the 24 MHz event-stream period `2^(EVNTI + 1)` to the nearest `CNTFRQ_EL0` power-of-two index `0..15` and write `CNTKCTL_EL12`.
3. **FIQ Aggregation & Virtual FIQ (`HCR_EL2.VF`) State Machine:**
   - On EL2 FIQ entry:
     1. Check EL2 tick timer (`CNTP_CTL_EL0 == 0b101`, i.e. `ISTATUS|ENABLE`): mask (`IMASK`), poll USB-C debug transport & vUART on the designated interruptible CPU, pet HV watchdog, re-arm tick.
     2. Check `PMCR0`: if `(PMCR0 & (IMODE_MASK | IACT)) == (IMODE_FIQ | IACT)`, clear `IACT|IMODE` in hardware and set per-CPU `pmc_pending = 1`.
     3. Check `UPMCR0`/`UPMSR`: if FIQ active, clear `UPMCR0.IMODE[18:16]`.
     4. Check `IPI_SR_EL1 & 1`: if per-CPU `ipi_queued == 1`, promote to `ipi_pending = 1` and clear `ipi_queued`; W1C `IPI_SR_EL1 = 1; isb`.
   - On every EL2-to-guest exit:
     - If `CNTP_CTL_EL02 == (ISTATUS | ENABLE)`: clear `VM_TMR_FIQ_ENA_EL2.ENA_P` (bit 1) and mark `fiq_pending = true`; else set `ENA_P`.
     - If `CNTV_CTL_EL02 == (ISTATUS | ENABLE)`: clear `VM_TMR_FIQ_ENA_EL2.ENA_V` (bit 0) and mark `fiq_pending = true`; else set `ENA_V`.
     - `fiq_pending |= ipi_pending || pmc_pending || kernel_cntv_pending`.
     - Execute `isb`, then set or clear `HCR_EL2.VF` (bit 6) to match `fiq_pending`.
4. **Virtual UART (`S5L` Subset) & Watchdog:**
   - Hooking a guest Samsung/Apple `uart0` 4 KiB page (`UCON=0x04`, `UTRSTAT=0x10`, `UFSTAT=0x18`, `UTXH=0x20`, `URXH=0x24`) relays guest `serial=3` / `kprintf` output over the EL2 USB-C CDC-ACM debug port and injects RX/TX interrupts via the AIC software-IRQ set/clear registers.
   - A dedicated spare secondary CPU (optional) can poll `CNTPCT_EL0 - last_heartbeat > 1s` and dump per-CPU 8-byte ASCII breadcrumb shift registers on EL2 deadlock.

---

## 4. Debug USB-C Port-0 Hiding, AIC2/AIC3 Routing & SMP Bring-Up

### 4.1 Complete M4 (`t8132`) Debug USB-C Port-0 Isolation Contract `[DT-VERIFIED]`

When EL2 owns USB-C Port 0 (`usb-drd0` + `dart-usb0` + `atc-phy0`) for live host-attached CDC-ACM console/trace streaming, the guest OS MUST NOT probe, power-gate, reset, remap DART tables for, or claim IRQs belonging to Port 0.

#### 4.1.1 Mandatory Guest ADT Pruning Set (`t8132`, RAM Copy Only) `[DT-VERIFIED]`

Live ADT phandle graph analysis on `t8132` shows **17 nodes** form a closed Port-0 dependency component (zero external nodes outside this set reference any phandle inside it):

| Group | Exact ADT Node Paths to Remove / Mark Disabled in Guest ADT |
| --- | --- |
| Core USB-C Port 0 | `/arm-io/usb-drd0` (incl. `usb-drd0-port-hs`, `usb-drd0-port-ss`), `/arm-io/dart-usb0` (incl. `mapper-usb0`), `/arm-io/atc-phy0` |
| Port-0 USB4 / CIO / Tunneling | `/arm-io/acio0`, `/arm-io/acio-cpu0` (incl. `iop-acio0-nub`), `/arm-io/dart-acio0` (incl. 24 `mapper-*` children) |
| Port-0 Tunneled PCIe | `/arm-io/apciec0` (incl. `pcic0-bridge`), `/arm-io/dart-apciec0` (incl. `mapper-apciec0`), `/arm-io/apciec0-piodma` |
| Port-0 DisplayPort Alt-Mode | `/arm-io/atc0-dpxbar`, `/arm-io/atc0-dpphy`, `/arm-io/atc0-dpin0`, `/arm-io/atc0-dpin1` |
| Port-0 USB-PD / Port Descriptor | `/arm-io/nub-spmi-a0/hpm0` (`port-number=1`), `/port-usb-c-1` (`port-number=1`) |

*(Note: Verify `port-number` and `usb-drdN` index from the live ADT at boot if the debug cable is attached to a different physical port; the closed subgraph rule is identical: prune the selected `usb-drdN`, `dart-usbN`, `atc-phyN`, `acioN`, `acio-cpuN`, `dart-acioN`, `apciecN`, `dart-apciecN`, `apciecN-piodma`, `atcN-dp*`, and the `hpm*` + `/port-usb-c-*` referencing `atc-phyN`.)*

#### 4.1.2 Stage-2 MMIO Unmapping, PMGR Protection, DART Exclusion & IRQ Shielding (`t8132`) `[DT-VERIFIED]`

| Protection Layer | Exact `t8132` Physical Resources to Protect from Guest |
| --- | --- |
| Stage-2 Unmap (or RAZ/WI) | `usb-drd0`: `0x4_0228_0000` (`0x10_0000`), `0x4_0200_0000` (`0x4000`), `0x4_0200_4000` (`0x4000`), `0x4_0210_0000` (`0x4000`); `dart-usb0`: `0x4_02f0_0000` (`0x4000`), `0x4_02f8_0000` (`0x4000`); `atc-phy0`: `0x4_02a9_0000`, `0x4_0280_0000`, `0x4_0300_0000`, `0x4_0000_0000` (plus `acio0`/`apciec0`/`atc0-dp*` apertures). |
| Stage-2 PMGR PS Write Filter | Hook PMGR pages containing Port-0 power-state registers and block/ignore guest power-down (`TARGET_STATE != 0xf`) or reset (`RESET = bit 31`): **`ATC0_COMMON`** (`0x3_8070_0378`, parent `AFISOCNI3`), **`ATC0_PCIE`** (`0x3_8070_03a0`), **`ATC0_CIO`** (`0x3_8070_03a8`), **`ATC0_CIO_PCIE`** (`0x3_8070_03b0`), **`ATC0_CIO_USB`** (`0x3_8070_0420`), **`ATC0_USB_AON`** (`0x3_8828_00b0`), **`ATC0_USB`** (`0x3_8828_00c0`). |
| SPTM DART Dispatch Exclusion | Reject or omit `dart-id = 0x0c` (`dart-usb0`, FPAG slices `[12,13]` at `0x3_8079_c000` & `[5,6]` at `0x3_882a_4000`), `0x02` (`dart-apciec0`), and `0x03` (`dart-acio0`) from guest SPTM DART table `3`/`4`. |
| AIC3 IRQ Shielding | Keep Port-0 HW IRQs `0x4ff..0x502` (`usb-drd0`) and `0x503` (`dart-usb0`) masked in AIC3 for the guest (EL2 polls DWC3 in its tick handler). |
| CPU / CPM Power Register Guard (`T8132`, `T8140`, `T6040/1`) | `[COMMUNITY-RE]` Install Stage-2 shadow hooks (16 KiB each) at `cpu-impl-reg + 0x8000` for every CPU and `cpm-impl-reg + 0x4000` & `+ 0x8000` for every cluster. Guest writes are stored in a shadow word (NOT written to hardware); guest reads return the shadowed value if previously written, else passthrough read from hardware. Prevents XNU CPU/cluster power-state writes from collapsing EL2-active cores. |

### 4.2 AIC2 / AIC3 Interrupt Routing & IRQ Snooping `[DT-VERIFIED]` `[COMMUNITY-RE]`

- **M4 (`t8132`) AIC3 MMIO (`/arm-io/aic`):** `[DT-VERIFIED]`
  - `reg[0]` (`core`): PA `0x3_8100_0000`, size `0x1cc000`.
  - `aic-iack-offset`: `0x40000` (IACK/EVENT register at `0x3_8104_0000`, 32-bit read returns `DIE[31:24]`, `TYPE[23:16]` where `1=HW`, `NUM[15:0]`).
  - `cap0-offset`: `0x4`, `maxnumirq-offset`: `0xc`, `extint-baseaddress`: `0x10000`, `extintrcfg-stride = intmaskset-stride = intmaskclear-stride = 0x4a00`.
- **Virtualization Model:**
  - Leave `HCR_EL2.IMO = 0`: external hardware IRQs route directly to the guest's EL1 IRQ vector with zero EL2 latency.
  - Set `HCR_EL2.FMO = 1` (when virtualizing timers/IPI/PMU) and inject virtual FIQs via `HCR_EL2.VF` (Section 3.3).
  - **Optional IRQ Snooping:** To trace selected hardware IRQs without taking EL2 IRQ traps, install a Stage-2 hook on the AIC `reg[0]` aperture (or just the 16 KiB `EVENT` page at `0x3_8104_0000`), execute the real 32-bit MMIO read, decode `(die, type, num)`, and emit a trace record when `type == 1` and `num` is in the watched bitmap.

### 4.3 SMP Topology, Secondary Start Interception & M4 Locked-`RVBAR` Constraint `[DT-VERIFIED]` `[COMMUNITY-RE]`

#### 4.3.1 Live M4 (`t8132`) 10-Core Topology `[DT-VERIFIED]`

| CPU Node | Cluster / Type | `reg` (`MPIDR` `Aff1:Aff0`) | `cpu-impl-reg` (PA, `0x9010` B) | `cpm-impl-reg` (PA, `0xc010` B) | PMGR Start Mask | Boot Role |
| --- | --- | --- | --- | --- | --- | --- |
| `cpu0..cpu5` | Cluster 0 (E-cores, `Donan-E`) | `0x000..0x005` | `0x2_1005_0000 + i*0x10_0000` | `0x2_10e4_0000` | `1 << i` (bits `0..5`) | Secondary |
| `cpu6..cpu9` | Cluster 1 (P-cores, `Donan-P`) | `0x100..0x103` | `0x2_1105_0000 + (i-6)*0x10_0000` | `0x2_11e4_0000` | `1 << (6 + core)` (bits `6..9`) | **`cpu6` is Boot CPU (`state=running`)** |

#### 4.3.2 PMGR Secondary CPU Start Registers Across M1–M5 `[COMMUNITY-RE]` `[DT-VERIFIED]`

The PMGR `CPU_START` register block sits at `pmgr_reg0 + cpu_start_offset + die * 0x20_0000_0000`:

| SoC Family | `cpu_start_offset` | Live `t8132` Base PA |
| --- | --- | --- |
| `T8103`, `T6000`, `T6001`, `T6002` (M1) | `0x54000` | — |
| `T6020`, `T6021`, `T6022` (M2 Pro/Max/Ultra) | `0x28000` | — |
| **`T8112`, `T8122`, `T8132`, `T8140`, `T8142`, `T6030`** | **`0x34000`** | **`0x3_8073_4000`** (`pmgr_reg0 = 0x3_8070_0000`) |
| `T6031`, `T6034`, `T6040`, `T6041`, `T6050`, `T6051` | `0x88000` | — |

- Within `cpu_start_base`: `+0x0` = cluster/core start enable (`CLUSTER_START` / `CORE_START` bitmask per cluster/core; exact per-cluster offsets follow ADT `/arm-io/pmgr` `ps-regs` and `/cpus/cpuN` `cluster-id`/`cpu-id`).
- **Guest Secondary Bring-Up Interception:**
  1. EL2 starts ALL physical secondary CPUs into its own EL2 spin-loop *before* entering the guest, parking each secondary on a per-CPU `wfe` mailbox `(fn_ptr, args[4])`.
  2. EL2 places Stage-2 hooks on every CPU's `cpu-impl-reg + 0x0` (`RVBAR` write capture — records the guest's requested reset vector PA) AND on the PMGR `CPU_START` page (`0x3_8073_4000`).
  3. When the guest writes a secondary's `RVBAR` and triggers PMGR `CPU_START` (or cluster-start) for CPU `N`, EL2 intercepts the write (does NOT re-trigger hardware reset!), captures the guest's `EL12` state (on locked M4+), initializes CPU `N`'s EL2 registers (`VMPIDR_EL2`, `HCR_EL2`, `VTCR_EL2`, `VTTBR_EL2`, `CNTHCTL_EL2`, `SME`, `EL12` state, `VBAR_EL2`), and launches CPU `N` into the guest at its captured entry PC (or SPTM secondary entry `x0 = 1, x1 = bootargs_va, x2 = bootstrap_va, x3 = 0`).

#### 4.3.3 M4 Locked-`RVBAR` Architectural Constraint `[COMMUNITY-RE]` `[VERIFIED-HW]`

- On `t8132`, firmware sets `RVBAR_LOCK` (bit 0 of `cpu-impl-reg[0]`) to `1`, freezing the hardware reset vector of all 10 CPUs to the physical address of **Stage-1's `_vectors_start`**.
- **Consequence for Stage-1 + Chainloaded Hypervisor:** A chainloaded EL2 binary loaded at a *different* physical address CANNOT rewrite hardware `RVBAR` to point to itself! There are only two valid architectures on M4:
  1. **Integrated / In-Place EL2 Hypervisor:** Run `apple_hv` as the Stage-1 image itself (or chainload in-place at Stage-1's exact `_base`/`_vectors_start` physical address before starting secondaries).
  2. **Stage-1 EL2 Secondary Trampoline:** Keep Stage-1's `_vectors_start` page permanently resident in RAM with an EL2 secondary spin-table/trampoline pointer written by the chainloaded hypervisor before pulsing PMGR `CPU_START`.

---

## 5. Hardware GXF/SPRR (M1–M3) & Locked-M4 In-EL2 `SPTM`/`TXM` Emulation

### 5.1 Hardware GXF & SPRR Architecture (M1–M3 Unlocked EL2) `[COMMUNITY-RE]`

On M1–M3 where EL2 retains access to `GXF`/`SPRR`:

- **GXF Instructions (exact AArch64 32-bit encodings):**
  - `genter`: **`0x0020_1420`** (enters Guarded Execution Mode GL1/GL2 at `GXF_ENTER_EL1`).
  - `gexit`: **`0x0020_1400`** (exits Guarded Execution Mode back to EL1/EL2).
- **4-Bit SPRR PTE Permission Index:** Extracted from each ARMv8 Stage-1 leaf PTE as `idx = (AP[2] << 3) | (AP[1] << 2) | (UXN << 1) | PXN` (PTE bits `{7, 6, 54, 53}`).
- **4-Bit Nibble Mapping (`SPRR_PERM_EL0` / `SPRR_PERM_EL1`, nibble `[4*idx+3 : 4*idx]`):**

| Nibble | Normal EL (`EL0`/`EL1`) | Guarded GL (`GL0`/`GL1`) | Nibble | Normal EL | Guarded GL |
| --- | --- | --- | --- | --- | --- |
| `0x0` | `--` | `--` | `0x8` | `--` | `r-` |
| `0x1` | `rx` | `--` | `0x9` | `--x` | `r-` |
| `0x2` | `r-` | `--` | `0xa` | `r-` | `r-` |
| `0x3` | `rw` | `--` | `0xb` | `rw` | `r-` |
| `0x4` | `--` | `rx` | `0xc` | `--` | `rw` |
| `0x5` | `rx` | `rx` | `0xd` | `rx` | `rw` |
| `0x6` | `r-` | `rx` | `0xe` | `r-` | `rw` |
| `0x7` | `--` | `rx` (W^X alt) | `0xf` | `rw` | `rw` |

- **Locked-M4 Soft-Cached Defaults:** `SPRR_PERM_EL0 = 0x2010_0020_3010_0000`, `SPRR_PERM_EL1 = 0x2020_a506_f020_f0e0`, `SPRR_UMPRR_EL1 = 0` (masked to 32 bits).

### 5.2 Architectural Paradigm Shift on Locked M4 (`t8132`): In-EL2 `SPTM`/`TXM` Emulation `[COMMUNITY-RE]`

Because `mBoot` locks hardware `GXF`/`SPRR` before handing EL2 to a custom Stage-1 image on M4 (`t8132`), EL2 **cannot** virtualize Apple's binary `SPTM`/`TXM` inside hardware GL2. Instead:

1. **EL2 itself implements the `SPTM` + `TXM` monitor ABI** and boots the macOS `XNU` kernelcache directly in EL1 with Stage-1 MMU already enabled.
2. **Mandatory Guest Binary Patching (RAM Copy Only):**
   - Executing `genter` (`0x0020_1420`) while hardware GXF is disabled raises `ESR_EL1.EC = 0x00` (UNDEF) to **EL1** (panicking XNU) rather than trapping to EL2.
   - Before launching the guest XNU image in RAM, the host loader patches every XNU `genter` callsite to **`hvc #0`** (normal SPTM/TXM dispatch) or **`hvc #4`** (`XNU_PANIC_BEGIN`), and patches hot locked-sysreg accesses (`SPRR_PERM_*`, `PMCR0`, `CLPC_*`, `S3_6_C15_C0_{4,5}`) to dedicated **`hvc #<imm>`** opcodes so they trap directly to EL2 (`EC = 0x16`).

### 5.3 HVC Immediate Allocation Map `[COMMUNITY-RE]`

| HVC `imm16` Range | Lock Path | Semantics & Decoding |
| --- | --- | --- |
| `0x0000` | Global `service_lock` | SPTM / TXM ABI dispatch keyed by `x16`: `domain = x16[55:48]`, `table = x16[39:32]`, `endpoint = x16[31:0]`. Reject if `x16 & 0xff00_ff00_0000_0000 != 0`. |
| `0x0004` | Atomic / Global | `XNU_PANIC_BEGIN`: CAS `u16` at `panic_state_pa + 8` from `0xffff` to logical CPU ID; first winner writes `domain = 1` at `+12`, sets irreversible latch `1` at `+0`, and traps to debug console/proxy. |
| `0x01c0..0x027f` | Global | SPRR shadow: `op = (imm - 0x1c0) >> 5`, `rt = imm & 0x1f`, `idx = op >> 1` (`0:PERM_EL0, 1:PERM_EL1, 2:UMPRR_EL1`), `is_write = op & 1`. |
| `0x0380..0x039f` / `0x03c0..0x03df` | Global | `PMCR0` write (`0x380+rt`) / read (`0x3c0+rt`). |
| `0x0400..0x0a3f` | **Lock-free per-CPU** | CLPC shadows/counters: `op = (imm - 0x400) >> 5`, `rt = imm & 0x1f`, `is_read = op & 1`, `reg = op >> 1` (`0..15`: interleaved `PERF[reg>>1]` / `ENABLE[reg>>1]`, `16`: `CTRL2`, `17..21`: `ACC0..4`, `22..24`: `MEM_STALL_CFG0..2`). |
| `0x0a40..0x0abf` | Global | `S3_6_C15_C0_4` (`op 0..1`) / `S3_6_C15_C0_5` (`op 2..3`) per-CPU shadow (`op = (imm - 0xa40) >> 5`, `rt = imm & 0x1f`, `is_read = op & 1`). |

### 5.4 SPTM / TXM Dispatch Domains & Endpoints (`hvc #0`) `[COMMUNITY-RE]`

#### 5.4.1 `domain = 0, table = 0` — XNU Bootstrap & Stage-1 Pmap (`ep 0..49`)

- **Return Status Codes (`x0`):** `0 = SUCCESS`, `1 = MAP_VALID`, `5 = UPDATE_DELAYED_TLBI`, `6 = MAP_PADDR_CONFLICT`, `7 = TABLE_NOT_PRESENT`, `8 = TABLE_PRESENT`.
- **16-Byte Frame Table Entry (`frame_table_pa + ((pa - managed_start) >> 14) * 16`):** `+0x02`: `u8 type`, `+0x04`: `u8 table_level`, `+0x08`: `u16 valid_count`, `+0x0a`: `u16 asid`, `+0x0c`: `u8 attr_index`.
- **Frame Types:** `6=KERNEL_CODE`, `8=KERNEL_ROOT`, `9=PAGE_TABLE`, `11=DEFAULT`, `12=RO`, `18=USER_ROOT`, `19=SHARED_ROOT`, `20=XNU_ROOT`, `21=SHARED_PT`, `22=ROZONE_PT`, `23=COMMPAGE_PT`, `24=XNU_IOMMU`, `26=XNU_IO`, `27=PROTECTED_IO`, `28=COPROCESSOR_RO_IO`, `29=XNU_COMMPAGE_RW`, `33=STAGE2_ROOT`, `34=STAGE2_PT`, `38=RESTRICTED_IO`, `39=RESTRICTED_IO_TELEMETRY`, `40=SUBPAGE`, `65=SK_IO`.
- **Endpoint Summary:**
  - **No-op Success (`x0 = 0`):** `0` `LOCKDOWN`, `12` `CONFIGURE_ROOT`, `15` `FIXUPS_COMPLETE`, `18` `REGISTER_EXC_RETURN`, `20` `SLIDE_REGION`, `23` `REG_WRITE`, `28` `GUEST_EXIT`, `29` `MAP_SK_DOMAIN`, `30..32` `HIB_*`, `37` `SPTM_SYSCTL`, `38` `DISABLE_KERNEL_MODE_CPA2`, `39` `SET_SHARED_REGION`, `48` `PROGRAM_IRGKEY`, `49` `REG_SNAPSHOT`.
  - **`1` `RETYPE`:** Updates frame type/level/ASID/attr; **critical cacheability invariant:** transitioning into or out of `24 (XNU_IOMMU)` MUST perform break-before-make Normal-WB <-> Normal-NC + `dc civac` on both EL2's direct aliases and XNU's physmap alias (plus an Outer-Shareable `TLBI VMALLE1OS` if `issue-gmmu-tlbis-at-retype` is set), preventing CPU/IOMMU cache-coherency corruption.
  - **`2..8` `MAP_PAGE`, `MAP_TABLE`, `UNMAP_TABLE`, `UPDATE_REGION`, `UPDATE_DISJOINT`, `UNMAP_REGION`, `UNMAP_DISJOINT`:** Maintain guest Stage-1 16 KiB/4 KiB page tables and frame `valid_count`. `UPDATE_MASK` flags: `bit0->pte[58]`, `bit1->AP[7:6]|PXN[53]|UXN[54]|pte[59]`, `bit2->nG[11]`, `bit3->AF[10]`, `bit4->SH[9:8]`, `bit5->AttrIdx[4:2]`, `bit8=deferred TLBI`, `bit9=SKIP_PAPT`.
  - **`9..11` `CONFIGURE_SHAREDREGION`, `NEST_REGION`, `UNNEST_REGION`:** Copy/clear L2 entries; on first `NEST_REGION`, patch `XNU_COMMPAGE_RW` frames to clear AMX capability bits (`3 << 28` at `+0x10` and `+0x20`) and zero `USER_TIMEBASE (+0x90)`, `CONT_HWCLOCK (+0x91)`, and `HW_TPRO (+0x10c)`.
  - **`13` `SWITCH_ROOT`:** Writes `TTBR1_EL12` for `KERNEL_ROOT` or `TTBR0_EL12 = root | (asid << 48)` for user/SURT roots + `isb` + Stage-1 publish.
  - **`14` `REGISTER_CPU` / `19` `CPU_ID`:** Maps ADT physical CPU `reg` to logical ID `0..cpu_count-1`.
  - **`16` / `17` `SIGN/AUTH_USER_POINTER`:** Passthrough (leave `x0` unchanged); **`40` `BATCH_SIGN_USER_POINTER`:** copies 8-byte pointers from stride-24 input ops into per-CPU scratch page.
  - **`21` `UPDATE_DISJOINT_MULTIPAGE`:** Processes 24-byte operation streams; mirrors `MAIR_IDX=1` (RT/WCOMB) pages to Normal-NC in EL2 and restores WB on subsequent TLBI.
  - **`22` `REG_READ` (`0`), `24` `GUEST_VA_TO_IPA` (`~0ULL`), `25` `GUEST_STAGE1_TLBOP`, `26` `GUEST_STAGE2_TLBOP` (`tlbi vmalls12e1is`).**
  - **`41` / `42` `SURT_ALLOC` / `SURT_FREE`:** Tracks up to 128 subpage roots (128-byte aligned within `SUBPAGE` frames).
  - **`43` / `44` `CONDEMN` / `UNCONDEMN_LEAF_TABLE`:** Sets/clears bit `2` on L2 table descriptor.
  - **`45` / `46` `SPTM_SERIAL_PUTC` / `DISABLE`:** Line-buffered EL2 console output.

#### 5.4.2 `domain = 2, table = 0` — TXM Code-Signing Monitor (`ep 0..51`)

- Response record written to the physical address of `(x0 + 0x3c00)` (converting physmap VA to PA if `x0` falls in `[physmap_base, physmap_end)`, size `0x58` bytes), followed by `dc civac` + `dsb sy`, returning `x0 = 0`:
  - `+0x08`: `u64 status` (`0=SUCCESS`, `1=GENERIC`, `8=NOT_FOUND`, `38=NOT_PERMITTED`, `41=NOT_SUPPORTED`).
  - `+0x18`: `u64 word_count` (`0..6`), `+0x20..+0x4f`: `u64 words[word_count]`.
- Key endpoints: `ep=0` -> `1 (GENERIC)`; `ep=2` -> `word_count=6`, `words[0]=txm_info_va`, `words[1]=txm_info_va + 0x318`, `words[5]=txm_info_va` (where `txm_info_va + 0x190 = txm_info_va` and `u8` at `+0x318 = 1` enables developer/unsigned mode); `ep=12,35` -> `words[0]=1`; `ep=14,16,30,44` -> `8 (NOT_FOUND)`; `ep=7,11,17,22,24,34,38,41` -> `41 (NOT_SUPPORTED)`; `ep=46..51` -> `38 (NOT_PERMITTED)`; others -> `0 (SUCCESS)` with `word_count` `0..4`.

#### 5.4.3 `domain = 0, table = 3` (`ep 0..16`) & `table = 4` (`ep 0..3`) — DART IOMMU

- `x0 = dart_id`, `x1 = sid`. Endpoints: `0=MAP_TABLE` (`x2=dva, x3=level, x4=table_pa`), `1=UNMAP_TABLE`, `2=MAP_PAGE` (`x2=dva, x3=targets_va_or_pa, x4=size, x5=options[bit0=RDPROT, bit1=WRPROT, bit2=UNCACHABLE]`), `3=UNMAP_PAGE`, `4=POWERDOWN`, `5=POWERUP`, `6=INIT`, `7=DISABLE_TRANSLATION`, `8=ENABLE_TRANSLATION`, `9..16=no-op`.
- **Hardware Registers (`t8110`/`t8132` DART):** `PARAMS_8 (+0x008)` (`major=[15:8], minor=[7:0]`), `PARAMS_C (+0x00c)`, `TLB_OP (+0x080, BUSY=bit31, FLUSH_SID=bit8)`, `ERROR (+0x100, SECONDARY=bit19)`, `IRQ_STATUS (+0x164` on DART >= 2.2 else `+0x160)`, `REG_PROTECT (+0x200, bit0=firmware-locked TTBR/TCR)`, `TLIMIT (+0x228)`, `TEQRESERVE (+0x22c)`, `ENABLE_STREAMS (+0xc00)`, `DISABLE_STREAMS (+0xc20)`, `TCR (+0x1000, TRANSLATE=bit0, BYPASS=bit1, APF_BYPASS=bit2, L0_WALK=bit3, REMAP=bit7|dst<<8)`, `TTBR (+0x1400, (pa>>12)&~3 | 1)`, `SID_EXCEPTIONS (+0x4000` on DART >= 2.2, W1C). Unavailable/powered-off reads return `0xabad1dea` or `0xffff_ffff`.
- **PTE Format:** `desc(pa) = (((pa >> 14) & 0x0fff_ffff) << 10) | 1`; leaf adds `(0xfff << 40)` (full 16 KiB subpage range) + `RDPROT[3]`/`WRPROT[2]`/`UNCACHABLE[1]`. **All live DART table accesses MUST use a Normal-NC EL2 alias.**
- **FPAG Clock Protection & DAPF:** On `POWERUP`/`POWERDOWN`, toggle `bit 4` at `fpag_base + 0x140 + (slice - 1) * 0x40` (shared refcount required for `dart-ungang-shared-ps`, e.g., `apcie0`/`apcie2` on `t8132`). Program DAPF entries from ADT `dapf-instance-N` (stride 52/55/56 B: `+0x04=r4`, `+0x08=start`, `+0x10=end`, `+0x00=control`, `+0x20=r20`) and ADT `dart-tunables-instance-N`.

#### 5.4.4 `domain = 0, table = 5` (`ep 0..2`) — SART (`sart-ans`)

- `0=INIT`, `1=MAP` (`x0=pa, x1=size, x2=perm, x3=guard`), `2=UNMAP` (`x0=pa, x1=size`).
- 16 hardware slots at `sart_base`: flags at `+0x00 + i*4` (`0xff` if `perm != 0` else `0xea`), PA `>> 12` at `+0x40 + i*4`, page count (`pages` if `exclusive-bounds` else `pages - 1`) at `+0x80 + i*4`. Slots already non-zero at boot are firmware-protected and never modified. First guarded map writes `0xabfedeed` to `sart_canary`.

#### 5.4.5 `domain = 0, table = 6` (`ep 0..8`) — ANS3 NVMe

- `NVMMU = main_bar + 0x28000` (`QUEUE_COUNT=+0x100`, `ADMIN_TCB_BASE=+0x108`, `IO_TCB_BASE=+0x110`, `TCB_INVALIDATE=+0x118`, `TCB_STATUS=+0x1120` 4x5-bit packed).
- `queue_bar`: `main_bar + 0x4000` if `nvme-secure-reg-layout`; else `ans reg[9]` (`0x4_c5cc_0000` on `t8132`) if `/defaults/nvme-iboot-sptm-security` and `ans/nvme-secure-bar`; else `main_bar` (`0x4_85cc_0000` on `t8132`). Registers: `AQA=+0x24`, `ASQ=+0x28`, `ACQ=+0x30`, `IOSQ=+0x1200`, `IOCQ=+0x1208`, `IOQA=+0x1210`.
- `ep 0`: configure NVMMU TCB bases & `63` (64 tags); `ep 1`: `MAP_PAGES` (`x0=qid, x1=cid, x2=tcb_template[128 B], x3=pa_list, x4=count`, fills `PRP1 (+0x18)`, `PRP2 (+0x20)` using 2 KiB per-CID PRP slot, copies TCB, `dma_flags = template[0x01]`); `ep 2`: `UNMAP_PAGES` (zero TCB, write `NVMMU_TCB_INVALIDATE`, check `TCB_STATUS`, optional TL/VDMA/PRP-flush workarounds, return `1` done or `0` retry); `ep 4..7`: Admin/IO queue base/attr programming; `ep 8`: optional SHA register write.

#### 5.4.6 `domain = 0, table = 7` (`ep 0..12`) — AGX UAT & `table = 9` (`ep 0..12`) — Exclave Stub

- UAT endpoints: `0=INIT_STATE`, `1=DESTROY_STATE`, `2=MAP_TABLE`, `3=UNMAP_TABLE`, `4/5=MAP_BEGIN/CONT`, `6/7=PREPARE_UNMAP_BEGIN/CONT`, `8/9=UNMAP_BEGIN/CONT`, `10=SET_CONTEXT` (writes `TTBR0/1 = (root & PA_MASK) | (ctx_id << 48) | 1` at `gpu-region-base + ctx_id * 16`), `11=REMOVE_CONTEXT` (clears valid bit + `sys #0, c8, c1, #2` Outer-Shareable `TLBI ASIDE1OS`), `12=GET_INFO(0..9)`.
- UAT state page layout: `+0x00 type` (`1=SINGLE_ROOT, 2=GLOBAL_M0, 4=DUAL_ROOT, 8=GLOBAL_M1`), `+0x08 ROOT0`, `+0x10 ROOT1`, `+0x18 u16 CONTEXT_ID`, `+0x1a u8 GUARD` (`2=IDLE, 3=MAP, 4=PREPARE_UNMAP, 5=UNMAP`), `+0x20..+0x38 CURSOR0..3`, `+0x40 OPTIONS`, `+0x48 MAP_SEGMENTS[]`, `+0x250 UNMAP_SEGMENTS[]` (`16 B` `{first, count}`).
- `GFXHandoff` page (`gfx-handoff-base`): `+0x000 MAGIC_AP = 0x4b1d0000_00000002`, `+0x008 MAGIC_FW`, `+0x018 u32 CURRENT_CTX` (init `0xffff_ffff`), `+0x020 + slot*0x18` (`65` slots, slot `0x40` = global shared): `{+0x00 STATE, +0x08 ADDR (or 0xdead0000_00000000 | va), +0x10 SIZE}`.
- Global L2 slot 2: `uat_global_root[2] = gfx_shared_l2_pa | 3`. All UAT table updates use Normal-NC alias + `dsb oshst` and `sys #0, c8, c1, #0, xzr` (`TLBI VMALLE1OS`).
- `domain = 0, table = 9` (`ep 0..12`): Exclave/misc stub returning `0`.

### 5.5 XNU Cold-Boot Handoff, `boot_args`, Pre-Enabled Stage-1 MMU & `bootstrap` Struct `[COMMUNITY-RE]`

1. **`boot_args` Layout:** `revision (u16)`, `version (u16)`, `virt_base (u64)`, `phys_base (u64)`, `mem_size (u64)`, `top_of_kernel_data (u64)`, `video {base, display, stride, width, height, depth}` (`6 x u64`), `machine_type (u32)`, `devtree (u64 VA)`, `devtree_size (u32)`, `cmdline` (`256` B rv1 / `608` B rv2 / `1024` B rv3), `boot_flags (u64)`, `mem_size_actual (u64)`.
2. **Mach-O 64-Bit Kernelcache (`magic = 0xfeedfacf`):** Parse `LC_SEGMENT_64 (0x19)` for `[kernel_vmin, kernel_vmax]` and per-page initial frame types (`EXEC -> KERNEL_CODE`, `WRITE -> DEFAULT`, else `RO`) and `LC_UNIXTHREAD (0x05)` for `kernel_entry`.
3. **Pre-Enabled Guest Stage-1 MMU Registers (Written to `*_EL12` before `eret`):**
   - `TCR_EL12 = 0x0108_0033_6511_a511` (`T0SZ=T1SZ=17` [47-bit VA], `TG0=TG1=16K`, `SH0=SH1=Outer`, `IRGN=ORGN=WBWA`, `IPS=4TB`, `AS=16-bit`, `TBI0=1`, `TBID0=1`, `E0PD1=1`).
   - `MAIR_EL12 = 0x0c0d_00ff_01a0_40ff` (`Attr0=0xff`, `Attr1=0x40`, `Attr2=0xa0`, `Attr3=0x01`, `Attr4=0xff`, `Attr5=0x00`, `Attr6=0x0d`, `Attr7=0x0c`).
   - `SCTLR_EL12 = 0x1000_1010_3414_593d`, `AMAIR_EL12 = 0`, `CONTEXTIDR_EL12 = 0`, `VBAR_EL12 = 0`.
   - Leaf attributes: code `0x603`; data `0x0060_0000_0000_0603` (**Outer-Shareable**, required for cross-cluster stability on locked M4+) or `0x0060_0000_0000_0703` (unlocked); Normal-NC `0x0060_0000_0000_0407`.
   - Map `EXTRADATA` (`ADT` + `TrustCache`) immediately below `kernel_vmin`, update `bootargs->devtree` to its VA, preallocate dynamic L3s above `physmap_end` and the topmost 32 MiB L3 ending at `0xffff_fecf_ffff_ffff + 1`, and map `gfx-shared-l2-region-base` as Normal-NC at `uat_l2_va`. **CRITICAL (`kmem_init` L1 Slot-0 Invariant, §9.6.7):** `physmap_base..physmap_end`, `dynamic_l3_start..dynamic_l3_end`, and `uat_l2_va` MUST all fit strictly inside **`[0xffff_fe00_0000_0000, 0xffff_fe10_0000_0000)`** (64 GiB static reservation; `Zone map` KASLR starts at `0xffff_fe10_0000_0000`!). Advance `bootargs->top_of_kernel_data` past all SPTM auxiliary allocations.
4. **Cold-Boot & Secondary Entry Registers:**
   - `x0 = is_secondary` (`0` boot CPU, `1` secondary CPU), `x1 = bootargs_va`, `x2 = bootstrap_va`, `x3 = 0`, `SP_EL0 = 0`, `SP_EL1 = 0`, `SPSR_EL2 = 0x3c5` (`D|A|I|F|EL1h`), `ELR_EL2 = kernel_entry`.
5. **XNU `bootstrap` (`0x340` B) & Nested `libsptm` (`+0x1a0`) Record Layout `[COMMUNITY-RE]` `[PROVISIONAL]`:**

| Offset in `bootstrap` | Type | Contents | Offset in `libsptm` (`+0x1a0`) | Type | Contents |
| --- | --- | --- | --- | --- | --- |
| `+0x00` | `u64 VA` | Per-CPU scratch pages (`cpu_count * 16 KiB`) | `+0x00` | `u64` | ABI version (`10`) |
| `+0x08` / `+0x10` | `u64 VA` | `physmap_base` / `physmap_end` (strictly `< 0xffff_fe10_0000_0000`, §9.6.7) | `+0x08` / `+0x10` | `u64 VA` | `papt_count` (`3`) / `papt_ranges[3]` (`extradata`, `uat_l2`, `physmap`) |
| `+0x18` | `u64 PA` | `aux_end` (end of SPTM reserved RAM) | `+0x18` / `+0x20` | `u64 PA` | `managed_start` / `managed_end` |
| `+0x30` / `+0x38` | `u64 VA` / `u32` | TXM stack pointer array (`MAX_CPUS` slots) / `cpu_count` | `+0x28` / `+0x30` | `u64 VA` | `physmap_base` / `physmap_end` |
| `+0x40` / `+0x48` | `u64 VA` | Kernel boot stack window start / end (`+1 MiB`) | `+0x38` | `u64 PA` | `ttbr1_pa` |
| `+0x50` / `+0x58` | `u64 VA` | `kernel_vmin` / `kernel_vmax` | `+0x40` / `+0x48` | `u64 VA` | `frame_table` / `frame_params` (`256 * 0x90` B; `+1`: `2` table, `5` data) |
| `+0x60` / `+0x68` | `u64 VA` / `u32` | Debug header (`"DEBG"`, `2`, `3`, `3 x xnu_text` = embedded `com.apple.kernel` VA, NEVER outer `MH_FILESET` `kernel_vmin`! §9.6.7) / `pmap-max-asids` | `+0x50` | `u64 VA` | `pt_attrs[6]` (16K, 4K, 16K-kern, 16K-S2, 16K-36b-S2, 4K-S2) |
| `+0x6c` / `+0x74` | `8 B` / `256 B` | `"randseed"` / `/chosen/random-seed` | `+0x80` / `+0x88` | `u64 VA` | `panic_state + 8` (`0xffff`) / `trace_buffer` |
| `+0x178` / `+0x198` | `u64` / `u64 VA` | `0x108` / `panic_state` (`+8=0xffff`, `+12=0xff`) | `+0x90` / `+0x98` | `u64 VA` / `u64` | `dispatch_states` (`+0xa30=5, +0xa60=5`) / `cpu_count` |
| `+0x2e8` | `u64 VA` | `kernel_vmax` (no-AuxKC bound) | `+0xa0` / `+0xa8` | `u64 VA` / `u64` | `saved_states` / `8` |
| `+0x318` / `+0x320` | `u64 VA` / `u32` | Sorted `pmap-io-ranges` (`24 B` each) / count | `+0xc0` / `+0xc8` | `u64 VA` / `u64` | Sorted `pmap-io-ranges` / count |
| `+0x328` / `+0x330` / `+0x338` | `u64 VA` / `u32` / `u64` | Sorted `pmap-io-filters` (`8 B` each) / count / `0x10` | `+0xd0` / `+0xd8` | `u64 VA` / `u64 VA` | `panic_state + 12` / `event_counters` |

---

## 6. macOS / SEP / LocalPolicy / APFS Safety Invariants `[DT-VERIFIED]` `[COMMUNITY-RE]`

> **PRIME SAFETY DIRECTIVE:** Bringing up an EL2 hypervisor MUST NEVER modify, corrupt, de-sync, or trigger security lockout on the owner's primary `Macintosh HD` macOS installation, its `LocalPolicy`, `SEP` state, `NVRAM`, or `SPI-NOR` flash.

### 6.1 Interaction Between a Separate 4 GiB Stub `LocalPolicy` and `Macintosh HD` `[DT-VERIFIED]` `[COMMUNITY-RE]`

1. **Per-Volume `LocalPolicy` Isolation:**
   - Each bootable APFS volume group has its own SEP-signed `LocalPolicy` stored in `Preboot/<vgid>/` (`lpnh` 48-byte SHA-384 hash, bound to `ECID` and volume group UUID `vuid` in `/chosen/manifest-properties`).
   - Configuring a custom Stage-1 EL2 binary via `1TR` (`bputil` Permissive Security + `kmutil configure-boot`) on a separate 4 GiB stub volume modifies **only** the stub volume's `LocalPolicy`. **`Macintosh HD`'s `LocalPolicy`, Full Security status, and SSV seal remain 100% untouched on disk.**
2. **What Happens at Boot When Launching from the Stub:**
   - `mBoot` validates the stub's `LocalPolicy`, boots `SEP` (`/arm-io/sep`: `sepfw-loaded=1`, `sepfw-booted=1`) with the stub's policy measurements (`vuid = stub`, `non-apple-or-untrusted-code = 1`, `protected-data-access = 1`), populates `/chosen/boot-uuid` and `/chosen/apfs-preboot-uuid` with the stub's UUIDs, and hands off EL2 (`SPTM/TXM/CL4 = 0xffffffffffffffff`, `kernel-only = "true"`).
3. **Can a Stub-Booted EL2 Hypervisor Boot `Macintosh HD`'s Kernelcache Without Touching `Macintosh HD`'s `LocalPolicy`?**
   - **Yes, for RAM-only / strictly read-only execution**, by loading `Macintosh HD`'s XNU kernelcache (and matching `StaticTrustCache`, if desired) into RAM and rewriting `/chosen/boot-uuid`, `/chosen/apfs-preboot-uuid`, and `/chosen/root-snapshot-name` **only in the guest's RAM copy of the ADT**.
   - **HOWEVER, three hard security and integrity constraints apply:**
     1. **SEP Policy / FileVault / Keychain Binding:** Because `SEP` is already latched to the **stub's** `vuid` and Permissive Security measurement, `SEP` will NOT release Full-Security hardware-bound secrets (`FileVault` volume unlock keys, Keychain, Touch ID, `xART` anti-replay state) belonging to `Macintosh HD`'s `vuid`. Attempting repeated cryptographic unlocks or policy operations against a mismatched `vuid` risks triggering `SEP` retry backoff or anti-replay desync.
     2. **`StaticTrustCache` Mismatch:** The stub volume's `/chosen/memory-map/TrustCache` does not match `Macintosh HD`'s macOS `26.7.3` system binaries. The guest requires either `Macintosh HD`'s `StaticTrustCache` mapped into guest `EXTRADATA` OR EL2 TXM developer/unsigned policy (`txm_info_va + 0x318 = 1`, Section 5.4.2).
     3. **APFS Read-Write Corruption & Live-Install Mutation Risk:** Never allow an in-development hypervisor to mount the primary `Macintosh HD` `Data` volume read-write! A guest panic, EL2 hang, or unexpected power cycle during an active APFS transaction risks dirty NVMe writes, and normal macOS daemons (`launchd`, `syspolicyd`, `securityd`, `nvram`, `kmutil`, `SoftwareUpdate`) mutate caches, system settings, and `NVRAM`.

### 6.2 Mandatory Hardware Write-Protection & Isolation Checklist (`apple_hv`) `[DT-VERIFIED]` `[COMMUNITY-RE]`

During bring-up and tracing, `apple_hv` MUST enforce the following hardware boundaries in Stage-2 and SPTM dispatch:

| Subsystem | `t8132` Physical Resource | Mandatory Safety Rule |
| --- | --- | --- |
| **QSPI / SPI-NOR Flash (`iBoot`, `anvram`, `syscfg`)** | `/arm-io/qspi` PA `0x3_ad11_8000` (`0x4000`), `0x3_ad11_8800` (`0x4000`); `/arm-io/spi3/usb3hub-flash` | **PERMANENTLY BLOCK ALL GUEST WRITES (or unmap/prune `/arm-io/qspi`).** Guest macOS reads NVRAM from RAM-only `/chosen/nvram-proxy-data` (`64 KiB`); blocking QSPI guarantees `iBoot`, `syscfg`, and persistent `NVRAM` (`boot-args`, `boot-device`) can NEVER be altered or bricked by a guest. |
| **Secure Enclave (`SEP` & `InvalidateHmac`)** | `/arm-io/sep` PA `0x3_aa60_0000` (`0x88000`), `0x3_aa05_0000` (`0x60000`); `InvalidateHmac` PA `0x3_882d_c000` (`0x18000`) | **Isolate/prune `/arm-io/sep` during bring-up** (Stage-2 unmap MMIO & omit from guest ADT) until explicitly audited. Prevents any `SEP` mailbox commands, failed unlock attempts, `xART` anti-replay mutations, or `InvalidateHmac` register writes. |
| **ANS3 NVMe & SART (Internal SSD)** | `/arm-io/ans` PA `0x4_85cc_0000` (`0x60000`), secure BAR `0x4_c5cc_0000` (`0x10000`); `/arm-io/sart-ans` PA `0x4_85c5_0000` (`0xc000`), canary `0x4_85d4_4000`; SPTM `table=6` & `table=5` | **Enforce a hard EL2 NVMe Read-Only Guard (`WRITE-BLOCK`) by default!** Because every NVMe command passes through EL2's `SPTM table=6, ep=1` (`MAP_PAGES`), EL2 inspects the 128-byte TCB (`dma_flags = template[0x01]`, `bit 0` = device-to-host read [`DMA_FROM_DEVICE`], `bit 1` = host-to-device write [`DMA_TO_DEVICE`]) AND the Submission Queue entry opcode before writing the TCB/doorbell: allow only Admin query/queue-setup commands and I/O `Read (0x02)`; **unconditionally reject** `Flush (0x00)`, `Write (0x01)`, `Write Uncorrectable (0x04)`, `Write Zeroes (0x08)`, `Dataset Management/TRIM (0x09)`, `Firmware Commit (0x10)`, and `Format NVM (0x80)` (or restrict writes strictly to a dedicated GPT partition's LBA range `[first_lba, last_lba]`). |
| **APFS Shared-Container LBA Caveat** | GPT partition table vs APFS container superblock | **CRITICAL:** Two APFS volumes inside the *same* APFS container share a single container superblock, checkpoint map, and space manager (`spaceman`); LBA filtering **cannot** separate two volumes in the same container! True hardware LBA write isolation requires either: **(a) an external USB-C/Thunderbolt SSD on a non-debug port** (internal NVMe 100% write-blocked in EL2), OR **(b) a dedicated separate GPT partition / separate APFS container** with EL2 LBA write-allowlist locked strictly to that partition's GPT bounds. |
| **Single-User (`-s`) & SSV Read-Only Boot** | Guest `boot_args.cmdline` | For read-only kernel/driver bring-up, pass `-v -s debug=0x144` (or keep internal NVMe write-blocked). macOS's Signed System Volume (`SSV`) is an immutable sealed read-only APFS snapshot; under `-s`, the `Data` volume is not mounted writable unless `mount -uw` is explicitly executed. |

### 6.3 Established Safe Pattern for Full Multi-User macOS Virtualization `[COMMUNITY-RE]`

Community Apple Silicon hypervisors protect the owner's primary macOS installation via two layered rules:

1. **Never boot the owner's primary `Macintosh HD` read-write under an EL2 hypervisor.** Instead, create a **dedicated, disposable secondary macOS test installation** (no FileVault, no Apple ID, no personal data) either on a **separate GPT APFS container** or on an **external USB-C/Thunderbolt SSD**, and configure `bputil` Permissive Security + `kmutil configure-boot` *only* on that test volume (or boot that test volume's `boot-uuid` from the stub while keeping the primary container hardware-write-blocked in EL2).
2. **Staged Bring-Up Order:**
   - **Stage 0 (Zero Storage Exposure):** Prune `/arm-io/ans`, `/arm-io/sep`, `/arm-io/qspi`; prove XNU boots through `arm_init`, SMP secondary wake, `IODT`, `PMGR`, `AIC3`, `DART`, and driver probe up to root-mount with zero disk access possible.
   - **Stage 1 (Hardware Read-Only NVMe):** Expose `/arm-io/ans` with EL2 `WRITE-BLOCK` enforced on `SPTM table=6` + SQ opcodes; prove read-only SSV / `-s` single-user boot with zero writes reaching NAND.
   - **Stage 2 (Isolated Writable Test Target):** Enable writes *only* to the dedicated external SSD or dedicated GPT test-container LBA span (keeping primary `Macintosh HD`'s GPT LBA span, `QSPI/NOR`, and `SEP` permanently protected) to run full multi-user macOS Metal/VideoToolbox/CoreML workloads for hardware tracing.

---

## 7. DART & AGX UAT Snooping Hooks & Target Coprocessors (`t8132`) `[DT-VERIFIED]`

### 7.1 Zero-Trap IOMMU Snooping Advantage on Locked M4 `[COMMUNITY-RE]`

Unlike unlocked M1–M3 (where XNU writes DART/UAT page tables directly and EL2 must take Stage-2 faults on table pages to intercept mappings), on locked M4 (`t8132`) **every single DART mapping (`domain=0, table=3/4, ep=0..3`) and every single AGX UAT mapping/context switch (`domain=0, table=7, ep=0..11`) passes synchronously through EL2's SPTM dispatcher!**

An EL2 tracer can therefore maintain an exact shadow `(dart_id, sid, dva) -> pa` and `(uat_ctx_id, gpu_va) -> pa` table at **zero extra trap cost**, and pair it with targeted Stage-2 MMIO traps on only the coprocessor doorbell / RTKit mailbox / submission-cursor pages to snapshot command buffers in physical RAM at the instant of submission!

### 7.2 Live M4 (`t8132`) Target Coprocessor & DART Inventory `[DT-VERIFIED]`

| Subsystem | ADT Node | Main MMIO Apertures (PA, Size) | DART Node & `dart-id` | DART TRAD Base(s) (PA) | Active SIDs | Doorbell / Submission Hook Target |
| --- | --- | --- | --- | --- | --- | --- |
| **GPU (`AGX G16G`)** | `/arm-io/sgx`, `/arm-io/gfx-asc` | `sgx`: `0x3_0000_0000` (`0x200_0000`); `gfx-asc`: `0x3_0260_0000` (`0x88000`), `0x3_0205_0000` (`0x4000`) | UAT (SPTM `table=7`) | `gpu-region-base`, `gfx-handoff-base`, `gfx-shared-l2-region-base` | Per-context ASID (`0..63`) | `[VERIFIED-HW]` `gfx-asc` RTKit v12 mailbox `0x3_0260_8800`/`8808` (`ep=0x21` doorbell), `sgx` kick cursors `+0xd6_0000` / `+0xd6_4000` |
| **Internal Display (`DCP`)** | `/arm-io/dcp` | `0x3_0ae0_0000` (`0x88000`), `0x3_0a05_0000` (`0x4000`) | `dart-dcp` (`0x10`), `dart-disp0` (`0x11`) | `0x3_0a34_0000`, `0x3_0a30_0000` | `23` (`dcp`), `0, 16` (`disp0`) | `[VERIFIED-HW]` `dcp` RTKit v12 mailbox (`AFKEPV2` `ep=0x20..0x2d` & `DCPLink` `ep=0x37`) |
| **External Display (`DCPEXT0`)** | `/arm-io/dcpext0` | `0x2_86e0_0000` (`0x88000`), `0x2_8605_0000` (`0x4000`) | `dart-dcpext0` (`0x12`), `dart-dispext0` (`0x13`) | `0x2_8634_0000`, `0x2_8630_0000` | `23` (`dcpext0`), `0, 16` (`dispext0`) | `[VERIFIED-HW]` `dcpext0` RTKit v12 mailbox |
| **Video Decode (`AVD`)** | `/arm-io/avd` | `0x3_a000_0000` (`0x140_4000`) | `dart-avd` (`0x1a`) | `0x3_a102_0000` (`0x20000`) | `0, 1, 2` | `[UNKNOWN]` Internal AVD command-queue doorbell offset inside `0x3_a000_0000` (probe via Stage-2 MMIO trace) |
| **Video Encode (`AVE`)** | `/arm-io/ave` | `0x4_2110_0000`, `0x4_2180_0000`, `0x4_2105_0000`, `0x4_2000_0000` | `dart-ave` (`0x19`) | Dual TRAD: `0x4_2108_0000`, `0x4_210a_0000` | `0, 0xf` | `[UNKNOWN]` AVE ASC/RTKit mailbox or register doorbell offset (probe via Stage-2 MMIO trace) |
| **Neural Engine (`ANE`)** | `/arm-io/ane` | `0x5_0000_0000` (`0x200_0000`) | `dart-ane` (`0x1c`) | Triple TRAD: `0x5_0180_0000`, `0x5_0182_0000`, `0x5_0184_0000` | `0, 0xa, 0xb, 0xf` | `[UNKNOWN]` ANE TD/queue doorbell register offset inside `0x5_0000_0000` (probe via Stage-2 MMIO trace) |
| **Image Scaler (`SCALER0`)** | `/arm-io/scaler0` | `0x5_0500_0000`, `0x5_0521_0000`, `0x5_0520_4000`, `0x5_0400_0000` | `dart-scaler` (`0x16`) | `0x5_0526_0000` | `0, 1` | `[UNKNOWN]` Scaler submission doorbell offset (probe via Stage-2 MMIO trace) |
| **JPEG (`JPEG0`, `JPEG1`)** | `/arm-io/jpeg0`, `/arm-io/jpeg1` | `0x3_a500_0000`, `0x3_a506_0000` | `dart-jpeg0` (`0x17`), `dart-jpeg1` (`0x18`) | `0x3_a502_0000`, `0x3_a508_0000` | `0` | `[UNKNOWN]` JPEG command-submission doorbell offset (probe via Stage-2 MMIO trace) |
| **NVMe (`ANS3`)** | `/arm-io/ans` | `reg[3]=0x4_85cc_0000` (`NVMMU=+0x28000`), `reg[9]=0x4_c5cc_0000` (secure queue BAR) | `sart-ans` (SPTM `table=5`) | `0x4_85c5_0000` (canary `0x4_85d4_4000`) | 16 SART slots | `[COMMUNITY-RE]` SPTM `table=6` (`ep 1/2/4..7`) + SQ doorbell |

---

## 8. Gaps, Unknowns & Live Verification Items for M4 `t8132` macOS `26.7.3` `[UNKNOWN]` `[PROVISIONAL]`

The following items are **not** completely specified by existing M1–M4 public documentation and MUST be verified empirically against the owned M4 (`t8132`) macOS `26.7.3` kernelcache during Stage-B bring-up:

1. **XNU `26.7.3` Static Instruction-Patching Table:** `[UNKNOWN]`
   - The exact set of AArch64 `genter` (`0x0020_1420`) sites (normal `hvc #0` vs `XNU_PANIC_BEGIN` `hvc #4`) and locked-sysreg `mrs`/`msr` callsites (`SPRR_PERM_*`, `PMCR0`, `CLPC_*`, `S3_6_C15_C0_{4,5}`) to rewrite in RAM must be mechanically scanned from the owned macOS `26.7.3` Mach-O `__TEXT_EXEC` segments (host-side patcher script — not present in public bootloader C sources).
2. **XNU `26.7.3` `pt_attr` Anchor Offsets:** `[PROVISIONAL]`
   - Earlier macOS SPTM builds derive the six stripped `pt_attr` globals from two kernel symbols (`cons_ops + {0x338, 0x248, 0x2c0}` and `page_shift_const - {0xd18, 0xca0, 0xc28}`). These exact offsets are build-dependent and MUST be confirmed or structurally pattern-matched on the owned macOS `26.7.3` kernelcache.
3. **macOS `26.7.3` SPTM / TXM / `bootstrap` ABI Deltas:** `[PROVISIONAL]` `[UNKNOWN]`
   - Verify whether macOS `26.7.3` bumps `libsptm` ABI version (past `10`), adds fields to `bootstrap` (`0x340` B), introduces new `domain=0, table=0` endpoints (`> 49`), new `TXM` endpoints (`> 51`), new `Exclave` / `CL4` / `SKIO` endpoints (`table=9`), or new trapped Apple IMPDEF sysregs under `EC=0x18`/`0x3f`.
4. **Stage-1 Locked-`RVBAR` Secondary Integration:** `[VERIFIED-HW]`
   - Because `t8132` locks `RVBAR` to Stage-1's `_vectors_start`, Stage-B must either build `apple_hv` into Stage-1 (in-place) or add a permanent EL2 secondary spin-table trampoline in `apple_stage1` before chainloading `apple_hv`.
5. **Coprocessor Doorbell Offsets (`AVD`, `AVE`, `ANE`, `SCALER0`, `JPEG0/1`):** `[UNKNOWN]`
   - Internal register offsets for command submission and completion status inside the verified MMIO apertures in Section 7.2 are unknown and are the direct target of EL2 Stage-2 MMIO + SPTM DART tracing once guest macOS boots.
6. **Direct-Boot Guest Linux + macOS Kernelcache Coexistence:** `[PROVISIONAL]`
   - Verify clean Stage-2 teardown and warm reset between hypervisor sessions without losing USB-C Port-0 host CDC-ACM connectivity.

---

## 9. Exact Endpoint & Struct Reference Addendum (macOS 26 / `xnu-12377`)

This addendum records exact register arguments, struct layouts, return values, and state-machine invariants required for full Stage 0 -> Stage 1 -> Stage 2 macOS `26.7.3` (`xnu-12377`) bring-up on `t8132`, verified against public ABI contracts and owned `t8132` ADT + kernelcache metadata.

### 9.1 Exact SPTM `dom = 0, tbl = 0` (XNU Bootstrap & Stage-1 Pmap) Endpoint ABI `[COMMUNITY-RE]` `[VERIFIED-HW]`

#### Common Geometry, Walk & Scratch Conventions

- **Root Geometry Resolution:** First check the active `SURT` (subpage root) registry by exact `root_pa`; otherwise read `attr_index = frame_table[(root_pa - managed_start) >> 14][12]`.
  - If `attr_index` is `1` or `5` -> **4 KiB geometry**: `desc_mask = 0x0000_ffff_ffff_f000`, `entries_mask = 0x1ff`, `page_shift = 12`, `start_level = 0`, `shifts = [39, 30, 21, 12]`, `page_ratio = 4` (four 4 KiB tables packed per 16 KiB physical frame).
  - Otherwise -> **16 KiB geometry**: `desc_mask = 0x0000_ffff_ffff_c000`, `entries_mask = 0x7ff`, `page_shift = 14`, `start_level = 1`, `shifts = [0, 36, 25, 14]`, `page_ratio = 1`.
- **Table Walk Rule:** Starting at `level = start_level`, descend while `level < target_level`. If any intermediate descriptor has `bit 0 == 0` (invalid) **or `bit 2 == 1` (condemned)**, abort walk and return `0` (not present).
- **Pointer Translation:** Any pointer argument falling within `[physmap_base, physmap_end)` translates to `managed_start + (ptr - physmap_base)`; raw PAs pass through unchanged.
- **Per-CPU Scratch Page:** `scratch_pa + logical_cpu_id * 0x4000` (`u64[2048]`).
- **Stage-1 Publish Sequence:** `dsb sy; tlbi vmalle1is; dsb ish; isb`, followed immediately by restoring EL2 WB aliases for any pages queued during prior `ep=21` RT/WCOMB transitions.
- **Update Mask Function (`flags[5:0]`):** `bit 0 -> pte[58]`; `bit 1 -> AP[7:6] | PXN[53] | UXN[54] | pte[59]`; `bit 2 -> nG[11]`; `bit 3 -> AF[10]`; `bit 4 -> SH[9:8]`; `bit 5 -> AttrIdx[4:2]`. `flags[8]` = deferred TLBI; `flags[9]` = `SKIP_PAPT`.

#### Complete Non-Trivial Endpoint Register & Struct Table (`dom = 0, tbl = 0`)

| `ep` | Name | Inputs (`x0..x4`) | Outputs (`x0` & Scratch) | Exact State-Machine & TLBI Contract |
| --- | --- | --- | --- | --- |
| `1` | `RETYPE` | `x0=pa`, `x1=old_type`, `x2=new_type`, `x3=opts` | `x0=0` | Align `pa` to 16 KiB. Table types = `{8,9,18,19,20,21,22,23,33,34,40}`; Root types = `{8,18,19,20,33,40}`. On entering/leaving `24 (XNU_IOMMU)`: (1) invalidate kernel physmap L3 leaf + `tlbi vmalle1is`; (2) if entering `24`, switch EL2 alias to Normal-NC (`dc civac`), zero 16 KiB via NC alias + `dsb sy`; (3) reset `entry+8 (u16 valid_count) = 0` whenever old or new is a table type, write `entry[2] = new_type`; if new is a non-IOMMU table type, zero 16 KiB (**CRITICAL: NEVER zero non-table frames such as `11 (DEFAULT)`, `12 (RO)`, `6 (KERNEL_CODE)`, or `29 (XNU_COMMPAGE_RW)` on `RETYPE`, or live kernel heap/RO-zone objects will be wiped!**); if new is a root type, write `entry+10 (u16 asid) = (x3 >> 32) & 0xffff` and `entry+12 (u8 attr_index) = x3 & 0xff`; if new is `29 (XNU_COMMPAGE_RW)`, record PA (up to 2 slots); (4) publish Stage-1 TLBI if old/new is table type, IOMMU transition, or new in `{24,26,27,28,38,39,65}` (else `dsb ishst`); if IOMMU transition and `issue-gmmu-tlbis-at-retype`, execute `TLBI VMALLE1OS`; (5) if leaving `24`, restore EL2 WB alias; (6) restore physmap leaf (`Normal-NC/NS` for `24`, `Normal-WB/OS` on leave) + publish Stage-1. |
| `2` | `MAP_PAGE` | `x0=root_pa`, `x1=va`, `x2=pte` | `x0=0\|1\|6\|7`; `scratch[0]=old_pte`, `scratch[1]=physmap_va(slot_pa)` | Walk to L3; missing -> `7`. Record `old_pte` and slot physmap VA in scratch. If `(old & 1) && (old & desc_mask) != (pte & desc_mask)` -> `dsb sy`, return `6 (MAP_PADDR_CONFLICT)`. If `!(old & 1) && (pte & 1)` -> increment L3 frame `entry+8` (`+1`). Store `pte`. If `(old & 1) && old != pte` -> publish Stage-1, else `dsb sy`. Return `1 (MAP_VALID)` if `old & 1`, else `0`. |
| `3` | `MAP_TABLE` | `x0=root_pa`, `x1=va`, `x2=target_level`, `x3=tte` | `x0=0\|7\|8` | Walk to `target_level`; missing -> `7`. Align `slot` down to `page_ratio * 8` B. If any of the `page_ratio` slots has `bit 0 == 1` -> return `8 (TABLE_PRESENT)`. Write `page_ratio` descriptors `((child_pa + i * page_size) & desc_mask) | (tte & ~desc_mask)`, `dsb sy`, return `0`. |
| `4` | `UNMAP_TABLE` | `x0=root_pa`, `x1=va`, `x2=target_level` | `x0=0` | Walk to `target_level`, align `slot` down to `page_ratio * 8` B, zero `page_ratio` slots, publish Stage-1, return `0`. |
| `5` | `UPDATE_REGION` | `x0=root_pa`, `x1=start_va`, `x2=count`, `x3=templates_ptr`, `x4=flags` | `x0=0\|5`; `scratch[0..count-1]=old_ptes` | `templates_ptr` points to `u64[count]`. For `i in 0..count`: walk `(root, start + i*page_size, 3)`, save `old` to `scratch[i]`, write `(old & ~mask) | (templates[i] & mask)`. If `flags & BIT(8)`: `dsb sy`, return `5 (UPDATE_DELAYED_TLBI)`; else if `count > 0` publish Stage-1 and return `0`. |
| `6` | `UPDATE_DISJOINT` | `x0=unused`, `x1=ops_ptr`, `x2=count`, `x3=flags` | `x0=0\|5`; `scratch[0..count-1]=old_ptes` | **Note arg positions (`ops` in `x1`, `count` in `x2`, `flags` in `x3`)!** Each entry in `ops_ptr` is **24 bytes**: `{+0x00 u64 root_pa, +0x08 u64 va, +0x10 u64 pte_template}`. Apply `update_mask(flags)` to each entry, write `old` to `scratch[i]`. Finish with `deferred = (flags & BIT(8))` (`5` if deferred else `0`). |
| `7` | `UNMAP_REGION` | `x0=root_pa`, `x1=start_va`, `x2=count`, `x3=options` | `x0=0\|5`; `scratch[0..count-1]=old_ptes` | For `i in 0..count`: walk L3, write `scratch[i] = old`; if `old & 1`, decrement L3 frame `entry+8` (`-1`), write `0`, set `changed = true`. Deferred iff `changed && (options & BIT(8))` -> returns `5`; else if `changed` publish Stage-1 and return `0`. |
| `8` | `UNMAP_DISJOINT` | `x0=unused`, `x1=ops_ptr`, `x2=count` | `x0=0`; `scratch[0..count-1]=old_ptes` | Each entry in `ops_ptr` is **24 bytes**: `{+0x00 u64 root_pa, +0x08 u64 va, +0x10 u64 unused}`. Unmap each valid L3 leaf, decrement `entry+8`, save `old` to `scratch[i]`. If any entry was valid, publish Stage-1; never deferred, always returns `0`. |
| `9` | `CONFIGURE_SHAREDREGION` | `x0=root_pa` | `x0=0` | Set frame entry `+2 = 19 (SHARED_ROOT)`, `+10 = 0`, `+12 = 0`, `dsb ishst`, return `0`. |
| `10` / `11` | `NEST_REGION` / `UNNEST_REGION` | `x0=user_root_pa`, `x1=shared_root_pa`, `x2=start_va`, `x3=page_count` | `x0=0` | `l2_shift = (page_shift == 12) ? 21 : 25`; `bytes = page_count << page_shift`. Iterate `blk = (start >> l2_shift) ..= ((start + bytes - 1) >> l2_shift)`: walk `user_root` and `shared_root` to **level 2**, copy L2 descriptor (`ep=10`) or write `0` (`ep=11`). Publish Stage-1 if any slot changed. On **first `ep=10`**, patch every recorded `XNU_COMMPAGE_RW` frame: if first 15 bytes == `"commpage 64-bit"`, clear `3 << 28` in `u64` at `+0x10` and `u32` at `+0x20`; unconditionally write `0u8` to `+0x90`, `+0x91`, `+0x10c`, then `dsb sy`. |
| `13` | `SWITCH_ROOT` | `x0=root_pa` | `x0=0` | Mask `root = x0 & 0x0000_ffff_ffff_ffff`. Resolve `type` and `asid` from `SURT` registry or frame entry (`+2`, `+10`). If `type == 8 (KERNEL_ROOT)` -> `TTBR1_EL12 = root`; else `TTBR0_EL12 = root | (asid << 48)`. Publish Stage-1, return `0`. |
| `14` | `REGISTER_CPU` | `x0=phys_id` | `x0=0` | Idempotently map ADT CPU `reg` (`phys_id`) to next dense `logical_id` (`0..cpu_count-1`). |
| `16` / `17` | `SIGN` / `AUTH_USER_POINTER` | `x0=ptr` | `x0=ptr` (unchanged) | Pointer-valued passthrough; preserve `x0`. |
| `19` | `CPU_ID` | `x0=phys_id` | `x0=logical_id` | Return logical CPU index registered via `ep=14`. |
| `21` | `UPDATE_DISJOINT_MULTIPAGE` | `x0=stream_ptr`, `x1=total_24B_slots` | `x0=0\|5`; `scratch[0..total_inner-1]=old_ptes` | Variable-length stream of 24-byte slots grouped into `{Header, Op[0..inner_count-1]}`: **Header (24 B)**: `{+0x00 u64 paddr, +0x08 u64 papt_template, +0x10 u32 inner_count, +0x14 u32 options}`; **Op (24 B)**: `{+0x00 u64 root_pa, +0x08 u64 va, +0x10 u64 pte_template}`. (1) **Locked-M4 NC mirror pre-pass**: walk headers (`used += 1 + inner_count`); for managed `paddr` without `options & BIT(9)` (`SKIP_PAPT`), if `(papt_template & 0x1c) == 0x04` (`MAIR_IDX=1`, RT/WCOMB) cancel pending WB restore and switch EL2 alias to Normal-NC (last header per `paddr` wins), else queue `paddr` for WB restore on next Stage-1 TLBI. (2) **Apply pass**: for each header, `deferred |= (options & BIT(8))`; if not `SKIP_PAPT` and managed, update kernel physmap L3 PTE bits `[9:8] | [4:2]` (`0x31c`) from `papt_template`; apply `update_mask(options)` to each of the `inner_count` ops, appending displaced `old_pte` to `scratch[scratch_idx++]`. Publish Stage-1 unless `deferred` (`5` if deferred else `0`). |
| `22` / `24` | `REG_READ` / `GUEST_VA_TO_IPA` | — | `x0=0` / `x0=~0ULL` | Stubs. |
| `25` / `26` | `GUEST_STAGE1_TLBOP` / `GUEST_STAGE2_TLBOP` | — | `x0=0` | `ep=25`: full Stage-1 publish (`tlbi vmalle1is` + drain deferred WB restore queue!). `ep=26`: `dsb ishst; tlbi vmalls12e1is; dsb ish; isb`. |
| `40` | `BATCH_SIGN_USER_POINTER` | `x0=ops_ptr`, `x1=count` | `x0=0`; `scratch[0..count-1]=ptrs` | Copy `u64` at `ops_ptr + i * 24` into `scratch[i]` for `i in 0..count`. |
| `41` / `42` | `SURT_ALLOC` / `SURT_FREE` | `x0=frame_pa`, `x1=slot_idx`, `x2=attr_idx`, `x4=asid` (`ep=41`) | `x0=0` | `root = (x0 & ~0x3fff) + x1 * 128`. Register `(root, attr_idx, asid)` (`ep=41`) or remove (`ep=42`) in 128-entry SURT table, zero 128 bytes at `root`, `dsb sy`. |
| `43` / `44` | `CONDEMN` / `UNCONDEMN_LEAF_TABLE` | `x0=root_pa`, `x1=va` | `x0=0\|7` | Walk to **level 2**; if `!(val & 1)` -> `7`. If `ep=43` and `val & BIT(2)` already set -> `7`; if `ep=44` and `!(val & BIT(2))` -> `0` (idempotent). Else toggle `BIT(2)` in L2 slot, publish Stage-1, return `0`. |
| `45` / `46` | `SPTM_SERIAL_PUTC` / `DISABLE` | `x0=byte` (`ep=45`) | `x0=0` | `ep=45` emits early-boot console byte (line-buffered up to 511 B, flush on `\n`/`\r`/`\0`); `ep=46` flushes buffer when XNU hands console off to `serial_init`. |

### 9.2 Verified macOS `26.7.3` (`xnu-12377`) `bootstrap`, `libsptm`, `genter` & Extended Dispatch Tables `[VERIFIED-HW]`

Direct structural verification on the owned `t8132` macOS `26.7.3` (`xnu-12377`) kernelcache establishes:

1. **Exact Handoff Struct Sizes & ABI Version:**
   - `boot_args` copy size in `arm_init`: **`0x480` bytes** (`rv3`).
   - `bootstrap` copy size in `arm_init`: **exactly `0x340` bytes** (nested `libsptm` begins at **`+0x1a0`** and spans `0xe0` bytes through `+0x27f`).
   - `libsptm` ABI version (`libsptm + 0x00`): **`10`** (version gates checked in `libsptm_init`: `>3`, `>5`, `>6`, `>8`, `>9`, reading up to `libsptm + 0xd8`).
2. **Critical macOS `26.7.3` `bootstrap` Fields (`+0x190`, `+0x2d8..+0x317`) — MANDATORY TO POPULATE:**

| `bootstrap` Offset | Type | Semantics in `xnu-12377` (`26.7.3`) | Mandatory EL2 Boot Value |
| --- | --- | --- | --- |
| `+0x190` | `u32` | SPTM build / development-mode flags | **MUST be `0` on Release XNU** (non-zero panics with `"Development SPTM / Release XNU is not a supported configuration"`). |
| `+0x2d8` / `+0x2e0` / `+0x2e8` | `u64` x 3 | AuxKC `vmin`, AuxKC `vmax`, and combined kernelcache `vmax` | `0`, `0`, `kernel_vmax` (validated against `EXTRADATA` & `TrustCache` placement in `arm_init_sptm`). |
| `+0x2f0` / `+0x2f8` / `+0x300` | `u64` x 3 | Early boot timestamps (`load-kernel-start`, `debug-wait-start`, etc.) | `0`, `0`, `0`. |
| **`+0x308`** | **`u64 VA`** | **Secure Kernel / Exclaves (`sk_args`) descriptor pointer** | **CRITICAL: Unconditionally dereferenced WITHOUT a NULL check at 10+ sites (`ldrb +0x0` `sk_enabled`, plus `+0x180`, `+0x240`, `+0x248`, `+0x250`, `+0x258`, `+0x3e8`)! MUST point to a zeroed 16 KiB physmap page (NOT `0`) so byte `+0x0 == 0` disables Exclaves/SK cleanly even after `TTBR0_EL1` switches off the boot zero page!** |
| `+0x310` | `u64 VA` | Hibernate secure-HMAC descriptor pointer | `0` (or zeroed page when hibernate is inactive). |

3. **Complete `xnu-12377` (`26.7.3`) `genter` Dispatch Matrix (151 `genter #0` + 4 `genter #1..#4`):**
   - `0x0020_1420` (`genter #0` -> patch to `hvc #0`):
     - `dom=0, tbl=0`: `ep 0..49` (50 endpoints — XNU bootstrap & Stage-1 pmap, §9.1).
     - `dom=0, tbl=3`: **`ep 0..18`** (19 endpoints — Gen3 `t8110`/`t8132` DART; `ep 9..18` including new `17..18` return `0` as no-ops until audited).
     - `dom=0, tbl=5`: `ep 0..2` (3 endpoints — SART).
     - `dom=0, tbl=6`: `ep 0..8` (9 endpoints — ANS3 NVMe).
     - `dom=0, tbl=7`: `ep 0..12` (13 endpoints — AGX UAT).
     - `dom=0, tbl=9`: `ep 0..12` (13 endpoints — `AppleProcessorTrace` `sptm_cputrace_*`; stub returning `0`).
     - `dom=0, tbl=10`: **`ep 0..5`** (6 endpoints — Hibernate encryption; stub returning `0`).
     - `dom=0, tbl=11`: **`ep 0..18`** (19 endpoints — optional/unused on boot; stub returning `0`).
     - `dom=0, tbl=13`: **`ep 0..15`** (16 endpoints — legacy `t6000dart`, unused on `t8132`; stub returning `0`).
     - `dom=2, tbl=0` (1 dynamic stub): sets `x16 = (2 << 48) | w0`, loads `x0..x7` from 8-word array at `x1`, invokes `genter #0` -> **TXM (`ep 0..51`)**.
     - `dom=3, tbl=0` (1 dynamic stub): sets `x16 = (3 << 48) | w0`, loads `x0..x7` from `x1`, invokes `genter #0` -> **Exclaves / Secure Kernel (`cL4`)** (inactive when `[bootstrap+0x308]+0 == 0`).
   - `0x0020_1421..0x0020_1424` (`genter #1..#4`, 1 site each -> patch to `hvc #1..#4`): `hvc #4` = `XNU_PANIC_BEGIN`; `hvc #1..#3` = fatal/panic monitor traps.

### 9.3 Exact `tbl = 3/4` (DART), `tbl = 5` (SART), `tbl = 6` (ANS3 NVMe + `WRITE-BLOCK`), and `tbl = 7` (AGX UAT) Contracts `[COMMUNITY-RE]` `[DT-VERIFIED]`

#### 9.3.1 DART (`dom = 0, tbl = 3/4`) Exact Arguments, Walk & Power Lifecycle

- **3-Level Walk Shifts:** `shifts = [36, 25, 14]` (11-bit indices `(dva >> shift) & 0x7ff`, 2,048 8-byte entries per 16 KiB table). `root_level = 0` if ADT `vm-size-<sid>` (falling back to node `vm-size`) `> 64 GiB (1 << 36)`, else `root_level = 1` (sets `TCR bit 3 = 1` when `root_level == 0`). **All live table reads/writes MUST use EL2's Normal-NC alias.**
- **Endpoints (`x0 = dart_id`, `x1 = sid`):**
  - `ep=0` (`MAP_TABLE`) / `ep=1` (`UNMAP_TABLE`): `x2=dva`, `x3=level`, `x4=table_pa` (`ep=0`). If `level == root_level`, write `TTBR[sid] = ((table_pa >> 12) & 0xffff_fffc) | 1` (or `0` on unmap) to every TRAD instance whose `REG_PROTECT (+0x200) & 1 == 0`, and store `state.root`; else write `desc(table_pa) = (((table_pa >> 14) & 0x0fff_ffff) << 10) | 1` (or `0`) at `level - 1`. Flush `TLB_OP = (1 << 8) | sid` on every TRAD instance (poll `bit 31` busy).
  - `ep=2` (`MAP_PAGE`): `x2=dva`, `x3=targets_ptr` (array of `u64` PAs, one per 16 KiB page covering `[align_down(dva,16K), align_up(dva+size,16K))`), `x4=size_bytes`, `x5=options` (`bit 0=RDPROT[bit3]`, `bit 1=WRPROT[bit2]`, `bit 2=UNCACHABLE[bit1]`). Leaf PTE = `(0xfff << 40) | desc(target_pa) | flags`. `dsb sy`, flush SID if any PTE changed.
  - `ep=3` (`UNMAP_PAGE`): `x2=dva`, `x3=size_bytes`. Zero valid leaf PTEs across range, `dsb sy`, flush SID if changed.
  - `ep=6` (`INIT`): Read `PARAMS_8 (+0x008)` (`major=[15:8], minor=[7:0]`) and `PARAMS_C (+0x00c)`. Reject if `0xabad1dea` or `0xffff_ffff`. Compute `sid_exceptions = major > 2 || (major == 2 && minor >= 2)`, `sid_words = ((params_c & 0x1ff) + 31) / 32`, `irq_status_off = sid_exceptions ? 0x164 : 0x160`.
  - `ep=5` (`POWERUP`) ordered sequence: (1) set `FPAG` clock-protection `bit 4` at `fpag_base + 0x140 + (slice - 1) * 0x40` (use refcount across DARTs with `dart-ungang-shared-ps`, e.g., `apcie0`/`apcie2` on `t8132`); (2) mark `powered = true`; (3) apply ADT `dart-tunables-instance-N` (`{u32 off, u32 sz, u64 mask, u64 val}`); (4) program all known non-exclave SID `TTBR`/`TCR` on unlocked TRADs + `FLUSH_ALL (0)`; (5) capture once `TLIMIT (+0x228)` & `TEQRESERVE (+0x22c)`; (6) for each `FPAD` instance `0..fpad_count`, program ADT `dapf-instance-N` (`stride = 52|56|55` checking `52` first; exact record offsets `+0x00 u64 start`, `+0x08 u64 end`, **`+0x10 u32 r20`**, **`+0x18 u32 r4`**, `+0x31 u8 r0_hi`, `+0x32 u8 r0_lo`; write in order at `slot = fpad_base + idx*0x40`: `write32(+0x04, r4)`, `write64(+0x08, start)`, `write64(+0x10, end)`, `write32(+0x00, (r0_hi<<4)|r0_lo)`, `write32(+0x20, r20)` unconditionally, then `dsb sy`; see §9.6.9); (7) W1C errors (`SID_EXCEPTIONS +0x4000` on DART >= 2.2, else `ERROR +0x100` & `+0x1c0` secondary) + `0xffff_ffff` to `irq_status_off`; (8) restore saved `TEQRESERVE`/`TLIMIT` and `ENABLE_STREAMS` (or `boot_streams` on first power-up).
  - `ep=4` (`POWERDOWN`) ordered sequence: if `!powered` return `0`; save `ENABLE_STREAMS` words -> write translating SIDs to `DISABLE_STREAMS (+0xc20)` -> clear/release `FPAG` clock-protection `bit 4` -> `powered = false`.
  - `ep=7` / `ep=8` (`DISABLE` / `ENABLE_TRANSLATION`): for translating non-retention SIDs, write `1 << (sid % 32)` to `DISABLE_STREAMS`/`ENABLE_STREAMS` (or update `saved_streams` if powered down).

#### 9.3.2 SART (`dom = 0, tbl = 5`) Exact Arguments & Registers

- `ep=0`: `INIT` -> return `0`.
- `ep=1` (`MAP`): `x0=pa`, `x1=size`, `x2=permission` (`!=0 -> 0xff`, `0 -> 0xea`), `x3=guard`. Find first free slot `i in 0..15` not in `protected_mask` (slots already non-zero at boot) and with `read32(sart_base + i*4) & 0xff == 0`. If `guard` and first guarded entry, write `0xabfedeed` to `sart_canary`. Write `PA >> 12` to `+0x40 + i*4`, `encoded_pages` (`(size >> 12)` if ADT `exclusive-bounds` else `(size >> 12) - 1`) to `+0x80 + i*4`, flags to `+0x00 + i*4`, `dsb sy`.
- `ep=2` (`UNMAP`): `x0=pa`, `x1=size`. Match unprotected slot by `(pa, size)`, clear `+0x00`, `+0x80`, `+0x40` to `0`, `dsb sy`.

#### 9.3.3 ANS3 NVMe (`dom = 0, tbl = 6`) Exact TCB/PRP Layout & Hardware `WRITE-BLOCK` Checkpoints

- **Endpoints:**
  - `ep=0` (`INIT`): write `admin_tcbs` to `NVMMU+0x108` (`lo`, then `hi`), `io_tcbs` to `NVMMU+0x110`, `63` (64 hardware tags) to `NVMMU+0x100`.
  - `ep=1` (`MAP_PAGES`): `x0=qid` (`0`=Admin, `!=0`=I/O), `x1=cid` (`0..63`), `x2=tcb_template_ptr` (128 B), `x3=pa_list_ptr` (`u64[count]`), `x4=count` (`<= 0x101`).
    - **128-Byte TCB Offsets:** `+0x00 u8 opcode`, `+0x01 u8 dma_flags` (`bit 0 = device-to-host read [DMA_FROM_DEVICE]`, `bit 1 = host-to-device write [DMA_TO_DEVICE]`), `+0x02 u8 cid` (`+0x02..+0x03 u16 cid` matching `SQE DW0[31:16]`), `+0x04 u16 len`, `+0x18 u64 PRP1 = pa_list[0]`, `+0x20 u64 PRP2 = (count == 2) ? pa_list[1] : prp_scratch + cid * 0x800` (copy `pa_list[1..count]` into the 2 KiB per-CID slot). Copy 128 B into `(qid ? io_tcbs : admin_tcbs) + cid * 0x80` + `dsb sy`.
  - `ep=2` (`UNMAP_PAGES`): `x0=qid`, `x1=cid`, `x2=retry`. On `!retry`: zero TCB, `dsb sy`, write `cid` to `NVMMU+0x118`, check `((read32(NVMMU+0x1120 + (cid/4)*4) >> ((cid%4)*5)) & 0xf) == 0`; drain TL if `nvme-tl-wa` (return `x0=0` to retry, `x0=1` when complete and PRP slot cleared).
  - `ep=4`: Admin queues (`x0=ASQ_pa`, `x1=ASQ_size`, `x2=ACQ_pa`, `x3=ACQ_size` -> `queue_bar+0x24 = x1 | (x3<<16)`, `+0x28 = ASQ`, `+0x30 = ACQ`).
  - `ep=5/6/7`: I/O queues (`ep=5: +0x1210 = x0 | (x1<<16)`, `ep=6: +0x1200 = IOSQ_pa`, `ep=7: +0x1208 = IOCQ_pa`).
  - `ep=8`: Optional SHA (`sha_base+0 = x0 >> 14`, `sha_base+4 = x2`).
- **Exact EL2 Hardware `WRITE-BLOCK` Enforcement Points (Stage 1 Safety):**
  1. **DMA-Direction Gate (`ep=1`):** For `qid != 0`, inspect `tcb_template[0x01] & 2` (`bit 1` = host-to-device write [`DMA_TO_DEVICE`]) -> reject/trap immediately if write-blocked!
  2. **SQE Opcode & LBA Gate (`IOSQ` / `ASQ` recorded at `ep=4`/`ep=6`):** Inspect the 64-byte NVMe Submission Queue Entry (`byte 0` = opcode, `u64` at `+0x28` = SLBA, `u16` at `+0x30` = NLB) on submission/doorbell: allow only Admin read/queue commands and I/O `Read (0x02)`; unconditionally block `Flush (0x00)`, `Write (0x01)`, `Write Uncorrectable (0x04)`, `Write Zeroes (0x08)`, `Dataset Management/TRIM (0x09)`, `Firmware Commit (0x10)`, and `Format NVM (0x80)` (or allow writes strictly when `[SLBA, SLBA + NLB]` lies entirely within a dedicated non-primary GPT partition's verified LBA span).

#### 9.3.4 AGX UAT (`dom = 0, tbl = 7`) Exact State Machine, Leaf Matrix & `GET_INFO` Table

- **VA Normalization & Walk:** Mask `va &= (1 << uat_va_width) - 1` (`43` bits on `t8132`, `/defaults/uat-vaddr-size = 0x2b`). `l1_mask = (1 << max(uat_va_width - 37, 0)) - 1` (`0x3f` for 43-bit). Indices: `L1 = (va >> 36) & l1_mask`, `L2 = (va >> 25) & 0x7ff`, `L3 = (va >> 14) & 0x7ff`. Select `ROOT1` for global states (`type 2|8`) or dual-root (`type 4`) with `va[uat_va_width - 1] == 1`; else `ROOT0`.
- **Leaf Descriptor Encoding:**
  - `perm = permissions[options & 3][(options >> 8) & 3]` from 4x4 table (rows `options[1:0] = 0..3`, cols `options[9:8] = 0..3`; bits `[1:0]=AP`, `bit2=PXN`, `bit3=UXN`):
    - Row 0: `{0x0, 0x2, 0x6, 0xa}`; Row 1: `{0x1, 0x4, 0x0, 0x0}`; Row 2: `{0x5, 0x0, 0x8, 0x0}`; Row 3: `{0x9, 0xd, 0x0, 0xc}`.
  - `attr = (options & 4) ? 1 : (options & 8) ? 2 : 0`.
  - `leaf = (pa & PA_MASK_16K) | BIT(55)[OS] | BIT(10)[AF] | 3[PAGE] | (attr << 2) | ((perm & 3) << 6) | (per_ctx ? BIT(11)[nG] : 0) | ((perm & 4) ? BIT(53)[PXN] : 0) | ((perm & 8) ? BIT(54)[UXN] : 0)`.
- **Endpoints (`ep = 0..12`):**
  - `0` (`INIT_STATE`): `x0=state_pa, x1=root0, x2=root1`. Zero 16 KiB, `type = (root1 != 0xffff_ffff && root1 != ~0ULL) ? 4 : 1`, store roots, `ctx_id = 0xffff`, `guard = 2 (IDLE)`.
  - `1` (`DESTROY_STATE`): `x0=state_pa`. Zero 16 KiB, write sentinel `0xffff_ffff` to roots, `ctx_id = 0xffff`, `dsb osh`.
  - `2` / `3` (`MAP_TABLE` / `UNMAP_TABLE`): `x0=state_pa, x1=va, x2=level, x3=table_pa` (`ep=2`). Write `table_pa | 3` (`ep=2`) or `0` + `TLBI VMALLE1OS` (`ep=3`).
  - `4` / `5` (`MAP_BEGIN` / `MAP_CONT`): `ep=4` (`x0=state_pa, x1=va, x2=segs_pa, x3=seg_count, x4=options`) copies `seg_count` 16-byte `{u64 first_pa, u64 page_count}` segments to `state+0x48`, sets `CURSOR0=va, CURSOR1=seg_count, CURSOR2=0, CURSOR3=0, GUARD=3 (MAP)`, then runs `ep=5` (`budget = min(uat_mapping_limit, 256)` pages/call; writes leaf descriptors, issues `TLBI VMALLE1OS` if replacing valid PTE; returns `0` done [`GUARD=2`] or `1` continue [`GUARD=3`]).
  - `6` / `7` (`PREPARE_UNMAP_BEGIN` / `CONT`): `ep=6` (`x0=state_pa, x1=va, x2=page_count`) sets `GUARD=4`, `CURSOR3 = count ? (handoff_slot + 1) : 0`. `ep=7` sets `BIT(3)` (`FIRMWARE_OWNED`) on firmware-candidate leaves (`attr==0 && ((ap==0 && UXN) || (ap==1 && PXN && UXN))`); on completion posts `GFXHandoff` slot (`state=1` flush requested -> returns **`2`** if `MAGIC_FW == 0x4b1d0000_00000002` and slot active/shared; else `state=2` with `0xdead0000_00000000 | va` -> returns **`0`**; returns **`1`** while continuing).
  - `8` / `9` (`UNMAP_BEGIN` / `CONT`): `ep=8` (`x0=state_pa, x1=segs_pa, x2=seg_count`) copies `{u64 first_va, u64 page_count}` segments to `state+0x250`, sets `GUARD=5`. `ep=9` clears bits `[1:0]` on each L3 leaf (preserving payload), issues `TLBI VMALLE1OS`; when done clears owned `GFXHandoff` slots (`state=0`) and sets `GUARD=2`. Returns `0` done / `1` continue.
  - `10` / `11` (`SET_CONTEXT` / `REMOVE_CONTEXT`): `ep=10` (`x0=state_pa, x1=ctx_id`) writes `TTBR0/1 = (root & PA_MASK) | (ctx_id << 48) | 1` at `gpu-region-base + ctx_id * 16` (single-root inherits global `ROOT1`), sets `CONTEXT_ID = ctx_id`. `ep=11` (`x0=state_pa`) clears bit 0 on both TTBRs, issues `TLBI ASIDE1OS (ctx_id << 48)`, resets `CONTEXT_ID = 0xffff`.
  - `12` (`GET_INFO`, `x0 = key 0..9`):

| Key (`x0`) | Return Value (`x0`) | `t8132` Typical Value |
| --- | --- | --- |
| `0` | `uat_mode` (ADT `agx-address-space-mgmt-mode`, default `0`) | `0` |
| `1` | `uat_global_state_pa` if `uat_mode == 0` else `~0ULL` | Global state PA |
| `2` | `uat_global_state_pa` if `uat_mode == 1` else `~0ULL` | `~0ULL` |
| `3` | `uat_va_width - 1` | `42` (`uat-vaddr-size = 43`) |
| `4` | `((1 << max(uat_va_width - 37, 0)) - 1) << 36` | `0x0000_03f0_0000_0000` |
| `5` | `uat_segment_limit` (ADT `uat-segment-limit`, default `64`) | `64` |
| `6` | `0` | `0` |
| `7` | `1ULL << uat_va_width` | `0x0000_0800_0000_0000` |
| `8` | `0x250 + uat_segment_limit * 16` | `0x650` |
| `9` | `uat_shared_l2_va` (Normal-NC VA mapping `gfx-shared-l2-region-base`) | Dynamic VA above `dynamic_l3_end` |

### 9.4 Exact XNU Console Routing (`uart0` vs `dockchannel` vs `ep=45`) & M4 Secondary CPU Wake Handoff `[DT-VERIFIED]` `[COMMUNITY-RE]` `[VERIFIED-HW]`

#### 9.4.1 Making XNU Stream Full `-v` Console Logs on `t8132`

1. **Two-Phase Console Handoff in `arm_init`:**
   - **Phase A (Early Boot, before `serial_init`):** XNU prints via `SPTM_SERIAL_PUTC` (`dom=0, tbl=0, ep=45`), then calls `SPTM_SERIAL_DISABLE` (`ep=46`) immediately after `serial_init` succeeds.
   - **Phase B (Runtime `serial=3` / `-v` Console):** `serial_init` reads `/defaults/serial-device` (a 4-byte ADT phandle) and checks the target node's `compatible` string for either `'uart-1,samsung'` or `'aapl,dock-channels'`.
2. **Mandatory `t8132` Guest ADT Rewrite for S5L Virtual UART:**
   - Live `t8132` ADT sets `/defaults/serial-device = 0x000000fc` (**`/arm-io/dockchannel-uart`**, PA `0x3_8812_8000`/`0x3_8810_c000`, IRQ `0x1f0`).
   - **Phandle pitfall:** `/arm-io/uart0` has `AAPL,phandle = 0x000000fa` (carrying `compatible = "uart-1,samsung"` and `reg = (0x3_ad20_0000, 0x4000)`), whereas its child `/arm-io/uart0/debug-console` has `AAPL,phandle = 0x000000fb` and carries **neither** `compatible` nor `reg`. Writing `0xfb` causes `serial_init` to abort on missing `compatible` with zero UART output! Always look up `/arm-io/uart0`'s `AAPL,phandle` (`0xfa`) dynamically and write it to `/defaults/serial-device`, then install a Stage-2 hook on the 4 KiB page at `0x3_ad20_0000`:

| S5L UART Register | Offset | Exact Bitfields for Virtual UART Emulation |
| --- | --- | --- |
| `ULCON` | `0x000` | Line control (RAZ/WI or shadow) |
| `UCON` | `0x004` | `TXTHRESH_ENA[13]`, `RXTHRESH_ENA[12]`, `RXTO_ENA[9]`, `TXMODE[3:2]`, `RXMODE[1:0]` (`0=OFF, 1=IRQ`) |
| `UFCON` | `0x008` | FIFO control (RAZ/WI or shadow) |
| `UTRSTAT` | `0x010` | `RXTO[9]`, `TXTHRESH[5]`, `RXTHRESH[4]` (**W1C** on guest write); `TXE[2]`, `TXBE[1]` (always `1` ready); `RXD[0]` (`1` when host RX bytes queued). Assert AIC SW-IRQ (`0x416`) whenever `(UTRSTAT & (BIT(9)\|BIT(5)\|BIT(4))) != 0`. |
| `UFSTAT` | `0x018` | `TXFULL[9]=0`, `RXFULL[8]` (`1` if `rx_queued > 15`), `TXCNT[7:4]=0`, `RXCNT[3:0] = min(rx_queued, 15)` |
| `UTXH` / `URXH` | `0x020` / `0x024` | Guest byte write (`UTXH`) -> EL2 USB-C CDC-ACM TX stream; guest byte read (`URXH`) -> dequeue 1 byte from host RX ring (`0` if empty) |
| `UBRDIV` / `UFRACVAL` | `0x028` / `0x02c` | Baud divisors (RAZ/WI) |

3. **Recommended Guest `boot_args.cmdline` Flags:**
   - Stage 0 single-core bring-up: `-v serial=3 debug=0x14e keepsyms=1 cpus=1` (add `drain_uart_sync=1` for synchronous TX drain or `io=0xff` for IOKit probe logs; remove `cpus=1` once SMP interception is enabled; add `-s` for Stage 1 single-user read-only root).
   - Bit meanings: `serial=3` enables `SERIALMODE_OUTPUT` (`bit 0`, gated in `serial_init`) + `SERIALMODE_INPUT` (`bit 1`); `debug=0x144` enables panic/log printing without `DB_KPRT` (`0x08`), whereas `debug=0x14e` (or `0x14c`) includes `DB_KPRT` (`0x08`) so `kprintf` also streams over `uart0`.

#### 9.4.2 Exact M4 (`t8132`) Hardware Secondary Wake & Guest SMP Interception Sequence

1. **EL2 Hardware Wake of All 9 Secondary CPUs (Before Entering Guest):**
   - For each `/cpus/cpuN` (`N != boot_cpu_idx`, where `cpu6` is boot CPU on `t8132`):
     1. Parse `reg`: `core = reg[7:0]`, `cluster = reg[10:8]`, `die = reg[14:11]`.
     2. Parse `function-enable_core` (`{u32 phandle, char fourcc[4] == "eroC", u32 mask}`): verified `t8132` masks are `0x1, 0x2, 0x4, 0x8, 0x10, 0x20` (`cpu0..5`, cluster 0) and `0x40, 0x80, 0x100, 0x200` (`cpu6..9`, cluster 1).
     3. Allocate 16 KiB-aligned EL2 secondary stack, write `_reset_stack`, clean/invalidate `_reset_stack` (`dc civac` + `dsb sy`). On locked M4 (`RVBAR_LOCK == 1`), verify `(read64(cpu_impl_reg[0]) & 0x0000_ffff_ffff_f000) == _vectors_start`.
     4. Write `core_mask` to `cpu_start_base + die * 0x20_0000_0000 + 0x4` (`0x3_8073_4004` on `t8132`) — **required system-level core enable; omitting `+0x4` breaks IRQ delivery to that core!**
     5. Write `(1 << core)` to `cpu_start_base + die * 0x20_0000_0000 + 0x8 + 4 * cluster` (`0x3_8073_4008` cluster 0 / `0x3_8073_400c` cluster 1) and wait for `spin_table[N].flag != 0` (secondary records `MPIDR_EL1 & 0xffffff`, sets `TPIDR_EL2 = N`, signals `flag = 1`, and parks in `wfe`).
   - *(Hardware stop sequence if ever needed: write `core_mask` to `cpu_start_base + 0x0`, invoke CPU sleep, poll `!(read64(cpu_impl_reg[0] + 0x100) & 0xff)`.)*
2. **Guest Secondary Start Interception & SPTM `EL12` State Handoff:**
   - Hook `cpu_start_base` (`0x3_8073_4000`, 16 KiB) in Stage-2 and drop guest writes to `+0x0`, `+0x4`, `+0x8 + 4 * cluster` (do NOT re-pulse hardware reset on EL2-active cores!).
   - When the guest writes `(1 << core)` to `cpu_start_base + 0x8 + 4 * cluster`, resolve target CPU `N` by `(die, cluster, core)`:
     1. On the initiating CPU, snapshot the running guest's 9 VHE `EL12` registers: `TTBR0_EL12`, `TTBR1_EL12`, `TCR_EL12`, `MAIR_EL12`, `AMAIR_EL12`, `CONTEXTIDR_EL12`, `CPACR_EL12`, `VBAR_EL12`, `SCTLR_EL12` (plus EL2 `HCR_EL2`, `HACR_EL2`, `VTCR_EL2`, `VTTBR_EL2`, `MDCR_EL2`, `MDSCR_EL1`, `ACTLR_EL2`, `CNTHCTL_EL2`).
     2. Dispatch setup to CPU `N` via EL2's `wfe` mailbox (`sev`): enable EL2 MMU, copy `VMPIDR_EL2 = MPIDR_EL1`, set `SIQ_CFG_EL1 = 2; isb`, configure SME/SME2 (`CPTR_EL2`/`SMCR_EL2`/`HFG*TR_EL2`/`SMPRIMAP_EL2`), install EL2 vectors (`VBAR_EL1`), restore all EL2 registers, restore the 9 `EL12` registers (`isb` before and after `SCTLR_EL12`), arm secondary tick (`1 Hz` with ECV), apply `CNTVOFF_EL2`.
     3. Enter guest on CPU `N` with `ELR_EL2 = kernel_entry`, `SPSR_EL2 = 0x3c5`, **`x0 = 1` (`is_secondary`), `x1 = bootargs_va`, `x2 = bootstrap_va`, `x3 = 0`**, `SP_EL0 = SP_EL1 = 0`.

### 9.5 Remaining `kernel_bootstrap` -> Root-Mount Checklist (`t8132`, `xnu-12377`) `[VERIFIED-HW]` `[COMMUNITY-RE]` `[DT-VERIFIED]`

This checklist covers every hardware, system-register, timer/FIQ/IRQ, and `IOKit` requirement from the XNU scheduler (`kernel_bootstrap`, immediately after `txm_init`) through `IOKit` driver attach and APFS root-mount.

#### 9.5.1 Root Cause & Fix for `'Non-monotonic time'` in XNU Scheduler `[VERIFIED-HW]` `[COMMUNITY-RE]`

Direct static scan of the owned `t8132` `xnu-12377` kernelcache shows XNU does **not** read architectural `CNTVCT_EL0` (`S3_3_C14_C0_2`, `0` reads) or `CNTPCT_EL0` (`S3_3_C14_C0_1`, `0` reads) for its scheduler timebase. Instead it uses Apple's 24 MHz counters plus fixed-function PMU counters:

1. **Timebase Split (`S3_4_C15_C10_6` vs `S3_4_C15_C11_7`):**
   - `S3_4_C15_C10_6` (`CNTVCT_ALIAS_EL0`, **963 reads** in `xnu-12377`, including `sched` dispatch/runnable timestamps) is EL0-accessible and **does not trap** under `HCR_EL2.TIDCP = 1`; it returns real live 24 MHz hardware ticks (`> 0`).
   - `S3_4_C15_C11_7` (`KERNEL_CNTVCT_EL0`, **41 reads** in `xnu-12377`) **traps to EL2** under `HCR_EL2.TIDCP = 1`.
   - **Failure Mode:** If EL2 returns `0` (RAZ) for trapped `S3_4_C15_C11_7`, any timestamp read via `KERNEL_CNTVCT_EL0` returns `0` while earlier/later timestamps read via `CNTVCT_ALIAS_EL0` return live 24 MHz hardware ticks (`> 0`), immediately panicking with `'Non-monotonic time: dispatch at 0x%llx, runnable at 0x%llx'`.
   - **Mandatory Fix:** Execute real hardware passthrough **`MRS x, S3_4_C15_C11_7`** (and keep `CNTVOFF_EL2 = 0` / `stolen_time_kernel_cntv = 0` unless all CPUs are synchronized and `S3_4_C15_C10_6` is also offset-adjusted — both registers tick in the exact same 24 MHz hardware clock domain!).
2. **Scheduler `monotonic` Cycle/Instruction Counters (`PMC0` / `PMC1` / `PMCR0`):**
   - `S3_2_C15_C0_0` (`PMC0`, **30 reads**, fixed CPU cycle counter) and `S3_2_C15_C1_0` (`PMC1`, **28 reads**, fixed retired-instruction counter) are read on every thread dispatch by XNU's `monotonic` subsystem.
   - **Mandatory Fix:** Hardware-passthrough **`PMC0..PMC9`** (`S3_2_C15_C{0..7,9,10}_0`), **`PMCR1..4`** (`S3_1_C15_C{1..4}_0`), **`PMESR0..1`** (`S3_1_C15_C{5,6}_0`), **`PMSR`** (`S3_1_C15_C13_0`), and **`PMCR0`** (`S3_1_C15_C0_0`, preserving real hardware enable writes while shadowing `IMODE[10:8]` and `IACT[11]`, and pausing `CNT_MASK = 0x3_0000_00ff | (0x3_0000_00ff << 12)` during EL2 stops). Returning `0` or dropping `PMCR0` enable writes freezes or breaks `monotonic` accounting.

#### 9.5.2 Virtual Timer, FIQ & AIC3 IRQ Delivery Contract `[SPEC]` `[COMMUNITY-RE]` `[DT-VERIFIED]`

Apple Silicon has **no ARM GIC and no `ICH_*` virtualization registers**. External device interrupts and local CPU timers/IPIs/PMU use two strictly separate paths:

| Interrupt Class | EL2 Routing Bits | Delivery Mechanism to Guest EL1 | Critical Invariants |
| --- | --- | --- | --- |
| **External Device IRQs** (AIC3: `uart0`, `ANS3`, `DCP`, `AGX`, `SMC`, `AOP`, `USB`, `PCIe`, `I2C`, `SPMI`) | **`HCR_EL2.IMO = 0`**, **`HCR_EL2.VI = 0`** | Direct hardware delivery to guest `VBAR_EL1 + 0x280` (zero EL2 traps!). Guest reads `AIC3_EVENT` (`0x3_8104_0000`) directly. | Keep Port-0 debug IRQs (`0x4ff..0x503`) masked in AIC3 `MASK_SET`. For virtual `uart0` (`0x416`), assert/clear via AIC3 `SW_SET`/`SW_CLR` (`sw_set = extint_base + 4 * max_irq`, `sw_clr = sw_set + 4 * (max_irq >> 5)`, word `irq >> 5`, bit `irq & 31`). |
| **Scheduler Timer (`KERNEL_CNTV`), Arch Timers (`CNTV`/`CNTP`), Fast IPI & Core PMU** | **`HCR_EL2.FMO = 1`**, **`HCR_EL2.VF = fiq_pending`** | Physical FIQs trap to EL2 lower-EL FIQ vector (`+0x500`); EL2 injects a virtual FIQ to guest `VBAR_EL1 + 0x300` by setting `HCR_EL2.VF = 1` on `eret` whenever any guest FIQ source is pending and unmasked. | **Mandatory for XNU scheduler tick on locked M4:** XNU arms its local scheduler deadline via write-locked `KERNEL_CNTV_CTL_EL0` (`S3_1_C15_C0_5`) + `KERNEL_CNTV_TVAL_EL0` (`S3_1_C15_C15_4`), NOT architectural `CNTV_*`. EL2 MUST maintain per-CPU `(cval_24mhz, ctl)`, arm EL2's `CNTP_CVAL_EL0` (`CNTHP_EL2` under `E2H=1`) at `CNTPCT_EL0 + ceil(delta_24mhz * CNTFRQ_EL0 / 24_000_000)`, clear `VM_TMR_FIQ_ENA_EL2` (`S3_5_C15_C1_3`) bits `0`/`1` when architectural `CNTV/P_CTL_EL02` are pending, check `PMCR0` for `IMODE == (4 << 8)` & `IACT (bit 11)`, check `IPI_SR_EL1`, and update `HCR_EL2.VF` on **every** EL2-to-guest exit! Without `FMO=1` + `KERNEL_CNTV` + `VF`, XNU hangs at the first scheduler sleep! |

#### 9.5.3 Exhaustive `xnu-12377` Trapped Sysreg Classification (Must NOT Be RAZ/WI) `[VERIFIED-HW]` `[COMMUNITY-RE]`

Every `S3_*_C15_*`, `S3_0_C11_*`, `S3_*_C14_*`, and `ACTLR_EL1` encoding present in the owned `t8132` `26.7.3` kernelcache falls into one of four required behaviors:

| Bucket | Exact Encodings (`S3_op1_CRn_CRm_op2`) | Required EL2 Handling |
| --- | --- | --- |
| **A. Hardware Passthrough (NEVER RAZ/WI)** | `S3_4_C15_C11_7` (`KERNEL_CNTVCT_EL0`), `S3_4_C15_C10_6` (`CNTVCT_ALIAS_EL0`), `S3_2_C15_C{0..7,9,10}_0` (`PMC0..9`), `S3_1_C15_C{1..6,13}_0` (`PMCR1..4, PMESR0..1, PMSR`), `S3_1_C15_C{7..10}_0` & `S3_2_C15_C{12..15}_0` (P-core PMU), `S3_7_C15_C1_1` (`CORE_NRG_ACC_DAT`), `S3_7_C15_C3_1` (`CORE_SRM_NRG_ACC_DAT`), `S3_1_C15_C13_3` (RO PPM telemetry), `S3_5_C15_C3_1` (`IPI_CR_EL1`), `S3_0_C1_C0_1` (`ACTLR_EL1` <-> `ACTLR_EL12` `S3_5_C1_C0_1`), `CNTV/CNTP_*_EL0` <-> `*_EL02`, `TLBI {VMALLE1OS,VAE1OS,ASIDE1OS,RVAE1OS}` (`S1_0_C8_C{1,5}_{0,1,2}`). | Execute directly against hardware (or `*_EL12`/`*_EL02` alias). `S3_1_C15_C0_0` (`PMCR0`) passes through to hardware while shadowing `IMODE[10:8]` and `IACT[11]`. |
| **B. Active Software Model (NEVER RAZ/WI)** | `S3_1_C15_C0_5` (`KERNEL_CNTV_CTL_EL0`), `S3_1_C15_C15_4` (`KERNEL_CNTV_TVAL_EL0`), `S3_4_C15_C9_6` (`KERNEL_CNTKCTL_EL1` -> rescale `EVNTI[7:4]` to `CNTFRQ_EL0` into `CNTKCTL_EL12`), `S3_5_C15_C0_{0,1}` & `C1_1` (Fast IPI `RR_LOCAL/GLOBAL` + `SR`), `S3_6_C15_C2_7` (`AMXIDR_EL1` -> **RO returns `BIT(5)` = `0x20`**; XNU panics on `0`!), `S3_6_C15_C1_{5,6}` & `C3_0` (`SPRR_PERM_EL0/1` seeded `0x2010_0020_3010_0000` / `0x2020_a506_f020_f0e0`, `UMPRR_EL1` 32-bit), `CLPC_CORE_PERF0..7` (`S3_7_C15_C{0,2,4,6,8,10,12,14}_3`) & `CLPC_CORE_ACC0..4` (`S3_1_C15_C{8..12}_3`) -> **monotonic synthetic counter `CNTPCT_EL0 + ch*0x100_0000 + bias`** (also via lock-free HVC `0x400..0xa3f`). | Emulate per §§2.4, 3.3, 5.3, 9.5.1. |
| **C. Coherent Per-CPU R/W Shadow (NOT RAZ/WI)** | `CLPC_CORE_PERF_ENABLE0..7` (`S3_7_C15_C{1,3,5,7,9,11,13,15}_3`), `CLPC_CORE_PERF_CTRL2` (`S3_7_C15_C5_0`), `CLPC_MEM_STALL_CFG0..2` (`S3_1_C15_C{0..2}_3`), `AMX_CTX_EL1` (`S3_4_C15_C5_0`), `AMX_STATE_T` (`S3_4_C15_C1_3`), `AMX_CTL_EL1` (`S3_4_C15_C1_4`), `AGTCNTRDIR_EL1/12` (`S3_1_C15_C1_5`, `S3_4_C15_C14_6`), `SIQ_CFG_EL1` (`S3_4_C15_C10_4` — **NEVER forward guest `0` writes to hardware; keep HW `SIQ_CFG_EL1 = 2`!**), `JCTL_EL0` (`S3_4_C15_C15_6`), `WATCHDOGDIAG0` (`S3_5_C15_C2_6`), `S3_1_C15_C13_4`, `S3_1_C15_C7_2` (`cpc.c` PMU control paired with `PMCR1`/`PMCR0` — passthrough if accessible at EL2, else per-CPU shadow), `S3_6_C15_C0_{4,5}` (also HVC `0xa40..0xabf`), `S3_4_C15_C12_0`, `APCTL_EL1` (`S3_4_C15_C0_4` if locked), all `GXF_*` / `*_GL1(2)` regs (`GXF_STATUS_EL1` RO = `0`), and `UPMC*` (`S3_7_C15_C*_{4,5}`: passthrough where unlocked, shadow if locked). | Store written value per-CPU and return on subsequent read (drivers perform RMW sequences). |
| **D. Diagnostic / Kext-Only / Safe Default** | `S3_0_C11_*` (`CTRR` bounds `C0_{0,1}` readable at EL2; `C1_{2,3}` read as diagnostic `rorgn` bounds — passthrough read if non-faulting else `0`; `C0_{4..7}`, `C1_{6,7}`, `C3_*..C6_*` only in KTRR/lockdown/crash paths), `S3_0_C15_C1_{0,1,2}` (`HID1`/`EHID1`/`EHID20`), `S3_0_C15_C11_2` (`HID18`), `S3_5_C15_C{1,2,3}_*` (used only by `AppleProcessorTrace` kext), `S3_3_C15_C{0,2,8,9,10}_0` / `S3_4_C15_C0_{0..3}` / `S3_6_C15_C{0,2}_0` (ECC/bus error status), `S3_5_C15_C10_1` (M1RACLES: RAZ/WI `0`). | Passthrough read or per-CPU shadow if hit; RAZ/WI for `S3_5_C15_C10_1`. |

#### 9.5.4 Remaining `IOKit` -> Root-Mount MMIO, PMGR, DART, RTKit, ANS3 & TXM Traps (`t8132`) `[DT-VERIFIED]` `[COMMUNITY-RE]`

1. **CPU / CPM Power Register Guard (MUST be active before `AppleARMPE` / `ApplePMGR` attach):**
   - Stage-2 shadow hooks on all 10 `cpu-impl-reg + 0x8000` pages (`0x2_1005_8000..0x2_1055_8000`, `0x2_1105_8000..0x2_1135_8000`) and all 4 `cpm-impl-reg + 0x4000/+0x8000` pages (`0x2_10e4_4000`, `0x2_10e4_8000`, `0x2_11e4_4000`, `0x2_11e4_8000`). Without this guard, `ApplePMGR`/`CLPC` power-state writes collapse active EL2 cores.
2. **PMGR Port-0 PS Write Filter & `CPU_START` Hook:**
   - Guard the 7 Port-0 PS registers (`0x3_8070_0378`, `0x3_8070_03a0`, `0x3_8070_03a8`, `0x3_8070_03b0`, `0x3_8070_0420`, `0x3_8828_00b0`, `0x3_8828_00c0`) against `ApplePMGR` power-down/reset writes so EL2's USB-C debug link stays alive through `IOKit` probe.
   - Start Stage 0/1 with `cpus=1` in `boot_args.cmdline` to reach `IOKit` -> root-mount single-core; then hook `0x3_8073_4000` (§9.4.2) and remove `cpus=1`.
3. **DART (`dom=0, tbl=3`) `IOKit` Bring-Up Invariants:**
   - `AppleT8110DART` invokes `ep=6 (INIT)` -> `ep=5 (POWERUP)` -> `ep=8 (ENABLE_TRANSLATION)` -> `ep=0 (MAP_TABLE)` -> `ep=2 (MAP_PAGE)` for `dart-aop`, `dart-sio`, `dart-dcp`, `dart-disp0`, `dart-usb1/2/3`, `dart-apcie0/2`, etc.
   - **Two `t8132`-specific invariants:** (a) `/arm-io/dart-pmp` SID 0 (which carries firmware `pt-region-0`) MUST be marked enabled in `boot_streams`, and all firmware `pt-region-<sid>` pages MUST be switched to Normal-NC in EL2 at boot; (b) `dart-apcie0` and `dart-apcie2` (`dart-ungang-shared-ps`) share an FPAG clock-protection slice and require refcounted clock-protection acquire/release.
   - Ensure pruned Port-0 DARTs (`dart-id 0x0c, 0x02, 0x03`) are omitted from guest ADT and rejected by `tbl=3` dispatch.
4. **RTKit Coprocessors (`SMC`, `AOP`, `DCP`) & Quiesce Discipline:**
   - `SMC` (`0x3_8c60_0000`) and `AOP` operate over physical MMIO + AIC3 direct IRQs (`IMO=0`) + SPTM DART (`tbl=3`) with no extra EL2 emulation.
   - If EL2 brought up external `DCP` display before guest entry, quiesce `DCP` cleanly to match ADT boot state so guest `AppleMobileCLCD2`/`DCP` attaches without mailbox timeout.
5. **ANS3 NVMe (`tbl=6`) & SART (`tbl=5`) for Stage 1 Read-Only Root-Mount:**
   - Because `t8132` has BOTH `/defaults/nvme-iboot-sptm-security` and `/arm-io/ans/nvme-secure-bar`, **`queue_bar = ans reg[9] = 0x4_c5cc_0000`** (NOT `main_bar = 0x4_85cc_0000`!), while **`NVMMU = 0x4_85cc_0000 + 0x28000 = 0x4_85ce_8000`**.
   - Keep `/arm-io/qspi` (`0x3_ad11_8000`) and `/arm-io/sep` (`0x3_aa60_0000`, `InvalidateHmac` `0x3_882d_c000`) isolated and enforce the dual **NVMe `WRITE-BLOCK`** (§9.3.3) with `-s` single-user boot so `APFS` mounts SSV read-only with zero NAND writes.
6. **TXM (`dom=2, tbl=0`) Post-`txm_init` & `StaticTrustCache`:**
   - During `BSD` -> `launchd` -> `dyld`, XNU invokes `dom=2, tbl=0` across `ep=0..51` (exact status & `word_count` table in §5.4.2; every `0x58`-byte record at `pa(x0 + 0x3c00)` MUST be `dc civac` + `dsb sy` flushed).
   - Provide `txm_info_va + 0x190 = txm_info_va` and `u8` at `txm_info_va + 0x318 = 1` (developer/unsigned policy) AND map the target volume's `StaticTrustCache` in `EXTRADATA` so `AMFI`/`launchd` executes signed macOS system binaries cleanly.

### 9.6 Console Output Path (`serial_init` / `cons_ops` / `kprintf`) & `corecrypto` FIPS POST ABI (`t8132`, `xnu-12377`) `[VERIFIED-HW]` `[DT-VERIFIED]`

#### 9.6.1 RELEASE `xnu-12377` Serial Console vs `kprintf` vs `SPTM_SERIAL_PUTC` `[VERIFIED-HW]` `[DT-VERIFIED]`

Verified directly against the owned `t8132` macOS `26.7.3` (`xnu-12377`) RELEASE kernelcache and live ADT:

1. **Why `kprintf` (`debug=0x14e`) Emits Nothing on RELEASE Kernelcaches:**
   - `kprintf` checks **two** consecutive disable bytes: `disable_kprintf_output` (initialized to `1`, cleared only if `debug_boot_arg & 0x0a != 0`) **and** a second release-lock byte immediately following it (`+0x1`, also initialized to `1`, with **zero writers** anywhere in the RELEASE kernelcache).
   - In addition, live `t8132` ADT `/chosen/debug-enabled` is `0` (`u32 LE`), which forces `PE_i_can_has_debugger()` to return `0` and mask `debug_boot_arg` to `0` unless `/chosen/debug-enabled` is patched to `1` in the guest ADT.
   - Consequently, `kprintf`-only log lines never reach UART on a RELEASE kernelcache; all live kernel console output comes from `printf()` / `IOLog()` / `panic()` through `cnputc()` -> `console_write()` -> `cons_ops[cons_ops_index]`.
2. **Why `SPTM_SERIAL_PUTC` (`ep=45`) Count Is `0` on Normal Boot:**
   - `cnputc` falls back to `SPTM_SERIAL_PUTC` (`ep=45`) **only** when `cons_ops_index != 0` **and** `PE_kputc == NULL` (i.e., only for `printf()` calls before `kernel_startup_initialize_upto(4)` installs `PE_kputc` immediately after `serial_init()`). `arm_init` calls `SPTM_SERIAL_DISABLE` (`ep=46`) right afterward, so `ep=45` count `0` is normal.
3. **Exact `serial_init()` Selection Precedence & Guaranteed Hardware Probe:**
   - `arm_init` runs in strict order: `PE_init_platform(FALSE, boot_args)` (sets `DTInitialized = 1`) -> `serial_init()` -> `kernel_startup_initialize_upto(4)` (`PE_init_kprintf` sets `PE_kputc`) -> `SPTM_SERIAL_DISABLE` (`ep=46`) -> `PE_parse_boot_argn("serial", ...)`.
   - Inside `serial_init()`:
     1. Calls `pe_arm_get_soc_base_phys()`, reading `/arm-io` `ranges` second `u64` (`0x2_0000_0000` on `t8132`). If `0` (e.g., `DTInitialized == 0` or missing `/arm-io`), it sets `serial_inited = 1` and returns `0` permanently — subsequent `serial_init()` calls short-circuit and return `0`.
     2. Reads `/defaults/serial-device` (`u32` phandle; `0xfc` = `dockchannel-uart` in stock `t8132` ADT).
     3. Checks boot-arg **`serial-device=<phandle>`** (`u32`, overrides `/defaults/serial-device`).
     4. Checks boot-arg **`serial-device-name=<node-name>`** (up to 32-byte ASCII string, e.g., **`serial-device-name=uart0`**, overrides both `/defaults/serial-device` and `serial-device`).
     5. Looks up the ADT node matching `AAPL,phandle` (`0xfa` for `/arm-io/uart0`, `compatible = "uart-1,samsung"`, `reg = [0x1_ad20_0000, 0x4000]`).
     6. Maps PA `0x2_0000_0000 + 0x1_ad20_0000 = 0x3_ad20_0000` (`size = 0x4000`, not listed in `/defaults/pmap-io-ranges`) via `ml_io_map` -> `SPTM_MAP_PAGE`, links the `s5l` serial ops, sets `serial_active = 1`, and **immediately executes `s5l_init()`**, which **unconditionally** issues 32-bit MMIO writes `*(u32*)(VA + 0x04) = 0x405` (`UCON`) and `*(u32*)(VA + 0x00) = 0x3` (`ULCON`) to IPA `0x3_ad20_0004` and `0x3_ad20_0000`, then returns `1`.
   - Back in `arm_init`, if `(serialmode & 1) != 0` (`serial=3` or `serial=7`; bit 2 forces synchronous `drain_uart_sync`) **and** `serial_init()` returned non-zero, XNU switches `cons_ops_index` from `1` (`vcputc` video console) to **`0`** (`serial_putc` -> `s5l_putc` -> `0x3_ad20_0000`) and clears `disable_console_output`.
   - **Diagnostic Invariant:** Because `s5l_init()` unconditionally writes `0x3_ad20_0004` and `0x3_ad20_0000`, observing zero Stage-2 traps on `0x3_ad20_0000` after `arm_init` proves either (a) Stage-2 left `0x3_ad20_0000` mapped pass-through (e.g., an unsplit 32 MiB L2 block covering `0x3_ac00_0000..0x3_ae00_0000`, hook overwritten by a later MMIO map, wrong IPA, or missing `tlbi vmalls12e1is`), or (b) the guest ADT copy still had `/defaults/serial-device = 0xfc` (`dockchannel-uart`, `0x3_8812_8000`) without `serial-device-name=uart0` on `CommandLine`.
4. **`XNU_PANIC_BEGIN` (`hvc #4`) Behavior:**
   - The `genter #4` (`0x00201424`) wrapper is followed immediately by `ret` — it is a notification hook invoked by `panic()` *before* formatting and printing the panic message to `cons_ops[0]`. Halting at `hvc #4` suppresses XNU's formatted panic output; returning `0` allows XNU to emit the formatted panic string (including vararg `%d` values). Alternatively, `panic()` saves its caller's `va_list` (`corecrypto_kext_start`'s `sp`, where `*(i32*)sp` is the first vararg) one frame above `panic_with_options`.

#### 9.6.2 `com.apple.kec.corecrypto` FIPS Kernel POST ABI & EL2 Invariants `[VERIFIED-HW]`

Verified directly against `com.apple.kec.corecrypto` in the owned `t8132` `xnu-12377` kernelcache:

1. **Initialization Sequence (`corecrypto_kext_start`):**
   - Probes CPU crypto/speculation features directly via `MRS ID_AA64ISAR0_EL1` (`S3_0_C0_C6_0`: tests `SHA3` bits `[35:32]` and `SHA2` bits `[15:13]`) and `MRS ID_AA64PFR0_EL1` (`S3_0_C0_C4_0`: tests `DIT` bits `[51:48]`).
   - Parses `fips_mode` (`u32`) directly from `boot_args.CommandLine` via `PE_parse_boot_argn("fips_mode", ...)` (**not** gated by `/chosen/debug-enabled`).
   - Calls `fipspost_post(fips_mode, kmod_info->address)` (where `kmod_info` offset `+0x9c` holds the unslid fileset Mach-O header VA of `com.apple.kec.corecrypto`). Any non-zero return panics with `'"FIPS Kernel POST Failed (%d)!" @corecrypto_kext.c:356'` passing the negative return code as vararg #0 (`[caller_sp + 0]`).
2. **`fips_mode` Boot-Arg Bitmask:**
   - Bit 2 (`0x004`): skips all POST tests and returns `0` immediately.
   - Bit 5 (`0x020`): intentionally flips bit 0 of the computed integrity HMAC (negative self-test).
   - Bit 6 (`0x040`): skips **only** `fipspost_post_integrity` (A/B isolates integrity failure vs crypto KAT / CPU-state failure).
   - Bit 8 (`0x100`): executes all POST tests to completion, then returns `0` (non-fatal).
3. **`fipspost_post` Return-Code Encoding (Identifies the First Failing Sub-Test):**
   - `-72` (`-0x48`): `kmod_info->address == 0` (unable to acquire Mach-O header).
   - `-1000 + err`: `fipspost_post_hmac`
   - `-2000 + err`: `fipspost_post_integrity` (`-2072` = header/section parse failure, `-2073` = bad Mach-O magic, `-2074` = HMAC mismatch).
   - `-3000 + err` through `-18000 + err` (in `-1000` increments): `indicator` (`-3000`), `aes_ecb` (`-4000`), `aes_cbc` (`-5000`), `rsa_sig` (`-6000`), `ecdsa` (`-7000`), `ecdh` (`-8000`), `aes_ccm` (`-9000`), `aes_gcm` (`-10000`), `aes_cmac` (`-11000`), `hkdf` (`-12000`), `pbkdf` (`-13000`), `drbg_hmac` (`-14000`), `kdf_ctr` (`-15000`), `kdf_ctr_cmac` (`-16000`), `aes_xts` (`-17000`), `drbg_ctr` (`-18000`).
4. **Integrity Check Algorithm & Zero-Patch Invariant:**
   - `fipspost_post_integrity` validates `*(u32*)kmod_info->address == 0xfeedfacf`, walks `LC_SEGMENT_64` load commands to locate `__TEXT` (`vmaddr`) and `__TEXT_EXEC,__text` (`addr`, `size`), computes `slide = kmod_info->address - __TEXT.vmaddr`, calculates **HMAC-SHA256 with a 32-byte all-zero key** over `[addr + slide .. addr + slide + size]`, and compares against the 32-byte digest in `__TEXT,__fips_hmacs`.
   - `com.apple.kec.corecrypto`'s `__TEXT_EXEC,__text` contains **zero** `genter` instructions and **zero** `S3_*_C15_*` Apple IMPDEF system-register instructions (only `10 × MRS DIT (S3_3_C4_C2_5)`, `1 × MRS ID_AA64ISAR0_EL1`, `1 × MRS ID_AA64PFR0_EL1`). EL2 kernelcache patching MUST NOT alter any byte inside `corecrypto`'s `__TEXT_EXEC,__text`.
5. **EL2 FP/SIMD/Crypto State Preservation Invariant (Critical During POST):**
   - `corecrypto` POST executes sustained NEON, `SHA1`, `SHA256`, `SHA512`, `SHA3`, `PMULL`, `DIT`, and FP timing (`ucvtf`/`fmul`/`fdiv`) workloads while virtual timer FIQs and EL2 traps are active.
   - EL2 MUST (a) leave `CPTR_EL2` with `FPEN = 0b11`, `ZEN = 0b11`, `SMEN = 0b11` (with M4 `SMCR_EL2` / `HFGxTR_EL2` configured per §2.1), (b) pass through/preserve real `ID_AA64ISAR0_EL1`, `ID_AA64PFR0_EL1`, and `DIT` (`S3_3_C4_C2_5`), and (c) **never clobber guest `q0..q31` / `FPCR` / `FPSR` across any EL2 exception entry/exit** (either save/restore full `q0..q31` + `FPCR` + `FPSR` in the EL2 exception frame, or compile EL2 Rust/C without FP/NEON register usage). Even a single untracked `q0..q31` clobber during a timer FIQ or HVC silently corrupts active SHA/AES/PMULL state and fails `fipspost_post`.

#### 9.6.3 Stage-2 MMIO Hook Invariants (`VALID=0` vs `S2AP=0b00`), `t8132` Shielded `reg` Map & `IOKit` -> Userspace Gotchas `[SPEC]` `[DT-VERIFIED]` `[COMMUNITY-RE]`

1. **CRITICAL ARMv8 / M4 Stage-2 `HPFAR_EL2` Invariant (`VALID=0` vs `VALID=1, S2AP=0b00`):**
   - Per ARMv8 Architecture Reference Manual (`HPFAR_EL2`, D13.2.55), hardware is **only** required to write the faulting IPA `[47:12]` into `HPFAR_EL2` on Stage-2 **Translation Faults** (`VALID = 0`, `DFSC = 0x04..0x07`), **Access Flag Faults** (`AF = 0`, `DFSC = 0x08..0x0b`), and Stage-1 page-table-walk faults (`S1PTW = 1`).
   - On a Stage-2 **Permission Fault** (`VALID = 1, S2AP = 0b00`, `DFSC = 0x0c..0x0f`) with `S1PTW = 0`, **`HPFAR_EL2` is architecturally `UNKNOWN`** (retains stale garbage or `0`). Any EL2 abort handler that computes IPA from `HPFAR_EL2` on an `S2AP = 0b00` permission fault will look up the **wrong IPA** and miss MMIO hooks (e.g., `VUART_S5L` at `0x3_ad20_0000`)!
   - **Mandatory Fix:** Encode Stage-2 MMIO hook and shield L3 entries with **`VALID = 0`** (invalid L3 PTE -> Level-3 Stage-2 Translation Fault `DFSC = 0x07`), which guarantees `HPFAR_EL2` holds the exact faulting IPA — and/or resolve the faulting VA -> IPA via `AT S1E1R` / `AT S1E1W` (or `S1E0R`/`S1E0W` for EL0) and `PAR_EL1` (saving/restoring guest `PAR_EL1`).
   - Also verify `VTCR_EL2` has `S2PIE = 0` (upper bits zero), `SL0 = 2` (3-level L1->L2->L3 for 16 KiB granule when `PARange > 36` bits), `T0SZ = 64 - vaddr_bits`, `TG0 = 0b10` (16 KiB), `PS = ID_AA64MMFR0_EL1.PARange`, and execute `dsb ishst; tlbi vmalls12e1is; dsb ish; isb` **after** writing `VTTBR_EL2`, `VTCR_EL2`, and `HCR_EL2.VM = 1`.
2. **Exact Translated `reg` Tuples (`arm-io ranges = 0x2_0000_0000`) for `t8132` Security & Port-0 Nodes (Verified Zero Overlap with `uart0`):**
   - `/arm-io/uart0`: `reg[0] = 0x3_ad20_0000..0x3_ad20_4000` (`0x4000`). Nearest ADT neighbors are `/arm-io/qspi` below and `/arm-io/sio reg[1]` (`0x3_ad85_0000..0x3_ad85_4000`) above; **no other ADT node overlaps `0x3_ad20_0000`**.
   - `/arm-io/qspi`: `reg[0] = 0x3_ad11_8000..0x3_ad11_c000` (`0x4000`), `reg[1] = 0x3_ad11_8800..0x3_ad11_c800` (`0x4000`, spans into `0x3_ad11_c000`).
   - `/arm-io/sep`: `reg[0] = 0x3_aa60_0000..0x3_aa68_8000` (`0x88000`), `reg[1] = 0x3_aa05_0000..0x3_aa0b_0000` (`0x60000`); `/arm-io/dart-sep`: `reg[0] = 0x3_a8c8_0000..0x3_a8ca_0000` (`0x20000`), `reg[1] = 0x3_8079_c000..0x3_807a_0000` (shared clock/FPAG page — do NOT blind-shield!).
   - `/arm-io/aes`: `reg[0] = 0x3_ad00_c000..0x3_ad01_0000` (`0x4000`), `reg[1] = 0x3_882d_c000..0x3_882e_4000` (`0x8000`, **overlaps `/arm-io/pmgr reg[1]` and `/arm-io/event-log-handler reg[1]` (`0x3_8828_0000..0x3_8830_0000`)** — do NOT blind-shield the entire 32 KiB window `RAZ_WI`! Sub-register offsets inside `0x3_882d_c000`: `+0x00` `sioaesdisable`, **`+0x3c` (`0x3_882d_c03c`, `mask = 0x1`) `InvalidateHmac` (`sio-hmac1-offset`)**, `+0x40` `sioaesdisableuid1`, `+0x44` `sioaesdisablegid0`, `+0x48` `sioaesdisablegid1`; pass reads through and write-block only `+0x3c` and key-disable offsets), `reg[2] = 0x3_8807_8000..0x3_8807_c000` (`0x4000`).
   - `/arm-io/usb-drd0`: `reg[0] = 0x6_0228_0000` (`0x11800`), `reg[1] = 0x6_0220_0000` (`0x4000`), `reg[2] = 0x6_0228_c000` (`0x5800`), `reg[3] = 0x6_02a8_4000` (`0x4000`), `reg[4] = 0x6_0280_0000` (`0x4000`), `reg[5] = 0x6_02a8_0000` (`0x4000`), `reg[6] = 0x6_0208_0000` (`0x4000`), `reg[7] = 0x6_0228_d000` (`0x4000`), `reg[8] = 0x6_0298_0000` (`0x4000`).
   - `/arm-io/dart-usb0`: `reg[0] = 0x6_02f0_0000` (`0xc000`), `reg[1] = 0x6_02f8_0000` (`0xc000`), `reg[2] = 0x3_8079_c000` (`0x4000`, **shared PMGR/FPAG0 page — do NOT blind-shield!**), `reg[3] = 0x3_882a_4000` (`0x4000`, **shared PMGR/FPAG1 page — do NOT blind-shield!**).
   - `/arm-io/atc-phy0`: `reg[0] = 0x6_02a9_0000` (`0x4000`), `reg[1] = 0x6_0280_0000` (`0x4000`), `reg[2] = 0x6_0300_0000` (`0x58000`), `reg[3] = 0x6_0000_0000` (`0x100_0000`).
3. **Stage 0 `IOService` -> `Still waiting for root device` & Stage 1 Userspace Gotchas:**
   - **Shared PMGR/FPAG pages:** Never `RAZ_WI`-shield `dart-usb0 reg[2]` (`0x3_8079_c000`), `dart-usb0 reg[3]` (`0x3_882a_4000`), `dart-sep reg[1]` (`0x3_8079_c000`), or the entire `aes reg[1]` (`0x3_882d_c000..0x3_882e_4000`); active DARTs and `ApplePMGR` share those PMGR pages! Only shield Port-0's private `0x6_02xx_xxxx` ranges, the 7 exact Port-0 PS register offsets (§4.3), and write-block `0x3_882d_c03c` (`InvalidateHmac`).
   - **`ApplePMGR::enableCPUComplex(cluster, FALSE)` & CPU/CPM Shadow Contract:**
     - In `t8132` `xnu-12377`, `enableCPUComplex(cluster, FALSE)` is **never** called during normal boot — its only callers are `AppleT8132PMGR::quiesceHW()` (`enableCPUComplex(0, FALSE); enableCPUComplex(1, FALSE)`), invoked exclusively via `IOPlatformQuiesceAction` or `IOPlatformHaltRestartAction` (system halt/reboot/panic-restart). Hitting `REQUIRE failed: cpuComplex->powerState == kPSLevelPowerOff` is therefore a **secondary panic** caused by an earlier panic or `PE_halt_restart` invoking `IOPlatformHaltRestartAction` while the active boot cluster (`cpu6`, Cluster 1, `powerState = 0xf`) is still online.
     - For the 14 CPU/CPM power-guard pages (§9.5.4 #1), the shadow hook MUST **read-through to real hardware PA on cache miss** (store `(ipa, width) -> value` on guest write without forwarding to hardware; return shadowed value on matching read, or forward the read to real hardware PA if unwritten — never return `0`/RAZ on unwritten reads!).
   - **SPTM DART (`tbl=3`) `IOKit` bring-up:** `AppleT8110DART` will invoke `INIT` (`ep=6`) -> `POWERUP` (`ep=5`) -> `ENABLE_TRANSLATION` (`ep=8`) -> `MAP_TABLE`/`MAP_PAGE` (`ep=0/2`) for `dart-aop`, `dart-sio`, `dart-dcp`, `dart-disp0`, `dart-usb1/2/3`, `dart-apcie0/2`, `dart-ane`, etc. Ensure `ep=5 (POWERUP)` checks live DART registers (`!= 0xabad1dea` and `!= 0xffff_ffff`), refcounts shared `dart-apcie0`/`dart-apcie2` FPAG clock-protection (**`BIT(4)` = `0x10` at `fpag_base + 0x140 + (slice - 1) * 0x40`**), applies tunables + DAPF, programs `TTBR`/`TCR` across **all unlocked `TRAD*` instances** (§9.6.6), and clears SID/error/IRQ status.
   - **PMGR CPU/CPM guards & AIC3 IRQs:** Keep `HCR_EL2.IMO = 0` so `SMC`/`AOP`/`DCP`/`USB`/`PCIe` IRQs reach guest `AIC3_EVENT` directly, and expect `IOKit` to print `Still waiting for root device` once `ANS3` is intentionally isolated in Stage 0.
   - **Stage 1 Commpage Fallback Policy (`RETYPE` type `29` + `NEST_REGION` `ep=10`):** When XNU retypes `SPTM_FRAME_XNU_COMMPAGE_RW` (`type = 29`, up to 2 pages) and calls `NEST_REGION` (`ep=10`), patch the commpage frame(s) once before userspace (`launchd`) starts: if the page begins with `"commpage 64-bit"`, clear `AMX` capability bits `3 << 28` in `u64` at `+0x10` (`CPU_CAPS64`) and `u32` at `+0x20` (`CPU_CAPS32`); on every `XNU_COMMPAGE_RW` page write `0` to `u8` at `+0x90` (`USER_TIMEBASE`), `+0x91` (`CONT_HWCLOCK`), and `+0x10c` (`HW_TPRO`), followed by `dsb sy`. Without this, userspace processes fault on locked `AMX`/`TPRO`/timebase fast paths.

#### 9.6.4 `t8132` Dual-Cluster `AppleT8132PMGR` Requirement, `cpus=`/`cpumask=` Topology & `RVBAR_LOCK` SMP Bring-Up `[VERIFIED-HW]` `[DT-VERIFIED]` `[COMMUNITY-RE]`

Verified directly against the owned `t8132` macOS `26.7.3` (`xnu-12377`) kernelcache and live ADT:

1. **Exact Root Cause of `ApplePMGR::enableCPUComplex:4834 REQUIRE failed: complex < _cpuComplexCount` Under `cpus=1`:**
   - In live `t8132` ADT `/cpus`, Cluster 0 (`E`) holds `cpu0..cpu5` (`reg = 0x0..0x5`, `state = "waiting"`, `function-enable_core` masks `0x1..0x20`, `cpu-impl-reg = 0x2_1005_0000..0x2_1055_0000`, `cpm-impl-reg = 0x2_10e4_0000`) and Cluster 1 (`P`) holds `cpu6..cpu9` (`reg = 0x100..0x103`, **`cpu6` is `state = "running"` boot CPU**, `function-enable_core` masks `0x40..0x200`, `cpu-impl-reg = 0x2_1105_0000..0x2_1135_0000`, `cpm-impl-reg = 0x2_11e4_0000`).
   - `ml_parse_cpu_topology` parses `cpus=` (default `10`) and `cpumask=` (default `-1`, mutually exclusive with `cpus=`; the boot CPU bit `1 << 6 = 0x40` MUST be set). With **`cpus=1`**, only boot CPU `cpu6` is kept, producing `topology_info->num_cpus = 1` and **`topology_info->num_clusters = 1`**.
   - During `ApplePMGR::start()`, `ApplePMGR` clamps `_cpuComplexCount` (`this + 0x3f158`) to `ml_get_topology_info()->num_clusters` (`== 1`).
   - `AppleT8132PMGR::initHW()` then **unconditionally** executes `enableCPUComplex(0, true)` followed immediately by `enableCPUComplex(1, true)` (no cluster-count guard and no boot-arg bypass). Complex `0` succeeds (`0 < 1`); Complex `1` panics with `REQUIRE failed: complex < _cpuComplexCount` (`@ApplePMGR.cpp:4834`). `AppleT8132PMGR::quiesceHW()` likewise hardcodes both complexes (`0` and `1`), and `ApplePMGR`/`AppleCLPC` enforce `cluster_id < _cpuComplexCount`, `cpu_or_cluster < _cpuComplexCount`, and `cluster < _accTopology->num_clusters` against `t8132`'s dual-cluster ADT tables.
   - **Minimal 2-Cluster Bring-Up Boot-Args:** Both **`cpus=2`** and **`cpumask=0x41`** select exactly **2 CPUs across both clusters** (`cpu0` in Cluster 0 + boot `cpu6` in Cluster 1 -> `num_clusters = 2` -> `_cpuComplexCount = 2`), because `ml_parse_cpu_topology` scans `/cpus` in order `cpu0..cpu9`, accepts `cpu0`, reserves the last slot for the `state == "running"` boot CPU (`cpu6`), skips `cpu1..cpu5`, and stops after `cpu6`.
2. **Why Dropping `CPU_START` Without Waking Secondaries Panics XNU:**
   - Immediately after `AppleT8132PMGR::start()` publishes `IOPMGR`, XNU's `cpu_boot_thread` registers every CPU in `ml_get_topology_info()` and invokes `processor_start(cpu)` for every `cpu_id != boot_cpu` (no boot-arg skip exists).
   - `processor_wait_for_transition` waits with a finite timeout and unconditionally panics (`"cpu %d failed to %s, waited %d seconds\n @processor.c:1081"`), before `IOKit` reaches `Still waiting for root device`. Therefore, **at least one Cluster-0 secondary (`cpu0` under `cpus=2` / `cpumask=0x41`) MUST actually enter guest EL1**.
3. **`RVBAR_LOCK == 1`, Secondary Reset Hardware State & Chainloading Constraint on M4 (`t8132`):**
   - Each core's `RVBAR` MMIO register sits at `cpu-impl-reg[0]` (`0x2_1005_0000` for `cpu0`, `0x2_1105_0000` for `cpu6`), with `bit 0 = RVBAR_LOCK` and `bits [47:12] = reset_entry_pa`.
   - On stock M4 (`apple_sysregs_unlocked == false`), `mBoot` sets **every** core's `RVBAR` (`cpu0..cpu9`, not only boot `cpu6`) and hardware-locks `RVBAR_LOCK = 1` pointing to Stage-1's loaded physical base (`_base + 0x0000`, inside CTRR-protected text). `mBoot` enters the boot CPU at Stage-1's entry point (`_base + 0x800` for `--entry-point 2048` or Mach-O `LC_UNIXTHREAD.pc`), whereas pulsing PMGR `CPU_START` always starts a secondary core in EL2 directly at locked `RVBAR` (`_base + 0x0000`).
   - **Freshly Woken Secondary Hardware State at `RVBAR`:**
     - `CurrentEL = EL2`, `DAIF = 0x3c0` (masked), **`SCTLR_EL2` at reset default -> MMU = OFF, D-cache = OFF, I-cache = OFF** (all loads and instruction fetches go directly to Point of Coherency / DRAM).
     - **`x0..x30` and `SP` are architecturally `UNKNOWN`** — **never** rely on `x0 == 0` to distinguish secondary wake from cold boot! Use distinct entry offsets (`_base + 0x0000` vs `_base + 0x800`) and/or compare `MPIDR_EL1` against a PoC-cleaned `BOOT_MPIDR` saved by the boot CPU.
     - **Mandatory PoC Cache Clean Before `CPU_START`:** Because the secondary core reads trampoline variables and executes instructions with D-cache/I-cache/MMU OFF, the boot CPU MUST execute `dc civac` + `dsb sy` over any writable Stage-1 trampoline statics (`SECONDARY_ENTRY_PA`, `BOOT_MPIDR`, placed in writable `.data`/`.bss` outside CTRR `__TEXT`), the secondary stack pointer / spin-table mailbox, and Stage-2's executable code pages before writing `0x3_8073_4008 + 4 * cluster`.
   - Three valid clean-room chainloading/EL2 designs satisfy `RVBAR_LOCK == 1`:
     1. **Same-base overlay:** Stage-1 copies the Stage-2 EL2 image onto the exact locked `_base` PA (`_vectors_start` at `+0x0000` branching to the secondary EL2 reset entry; main entry at `+0x800`), so Stage-2 directly owns the locked `RVBAR` entry.
     2. **Stage-1 `RVBAR` trampoline (minimal):** Stage-1's `_base + 0x0000` uses PC-relative `adrp + ldr` (valid with MMU OFF) to load a writable `.data` `SECONDARY_ENTRY_PA` (zero at cold boot; cleaned to PoC by Stage-2 before pulsing `CPU_START`), parking in `wfe` if `0` and executing `br xN` to Stage-2's EL2 secondary reset entry if non-zero.
     3. **Stage-1 pre-wake & mailbox handoff:** Stage-1 wakes secondaries via PMGR `CPU_START` before chainloading and parks them in an EL2 spin-table whose PA is passed to Stage-2.
4. **Exact Hardware Wake + Guest `CPU_START` Interception + Secondary Entry Sequence (`t8132`):**
   - **Pre-guest EL2 hardware wake (for every enabled secondary `cpu_id != boot_cpu`):**
     - `cpu_start_base = pmgr_reg[0] + 0x34000 = 0x3_8073_4000`.
     - Allocate a 16 KiB-aligned EL2 stack per secondary, publish its top pointer (`dc civac` + `dsb sy`), then write:
       1. `*(u32*)(0x3_8073_4000 + 0x04) = core_mask` (from ADT `function-enable_core` `+8`: `1 << cpu_id`, e.g., `0x1` for `cpu0`; **mandatory for IRQ delivery on that core**).
       2. `*(u32*)(0x3_8073_4000 + 0x08 + 4 * cluster) = 1 << core` (`+0x08` Cluster 0, `+0x0c` Cluster 1).
     - Secondary wakes in EL2 at locked `RVBAR`, sets `SP` and `TPIDR_EL2 = cpu_id`, enables the shared EL2 MMU/caches, records its `MPIDR_EL1 & 0xffffff`, sets `alive = 1` (`dmb sy`), and parks in a `WFE` spin-table waiting for `(fn, arg0..3)`.
   - **Guest `CPU_START` Stage-2 hook (`IPA 0x3_8073_4000`, `size = 0x4000`, `VALID = 0` L3 PTE):**
     - Verified zero overlap in `t8132` ADT `ps-regs`, `events`, and `pwrgate-regs` with `0x3_8073_4000..0x3_8073_8000`; still pass through reads/writes at offsets `>= +0x18` to physical hardware.
     - `+0x00` (`CPU_STOP`, `u32`): swallow (never power down an EL2-owned core).
     - `+0x04` (`CPU_START_MASK`, `u32`): swallow (already written during EL2 pre-wake).
     - `+0x08 + 4 * cluster` (`+0x08` Cluster 0 `cpu0..5`, `+0x0c` Cluster 1 `cpu6..9`): do **not** forward to hardware. For each set bit `core`, resolve ADT `cpu_id` (`cluster == 0 ? core : 6 + core`; skip boot CPU or already-started CPUs), capture the boot CPU's live guest `EL12` state (`TTBR0_EL12`, `TTBR1_EL12`, `TCR_EL12`, `MAIR_EL12`, `AMAIR_EL12`, `CONTEXTIDR_EL12`, `CPACR_EL12`, `VBAR_EL12`, `SCTLR_EL12`), and wake the parked EL2 secondary via spin-table (`dsb sy; sev`) to perform:
       1. `VMPIDR_EL2 = MPIDR_EL1` (gives guest the real hardware cluster/core identity, e.g., `0x8100_0000` for `cpu0`).
       2. `VBAR_EL2 = _hv_vectors_start`, plus identical EL2 config as boot CPU (`HCR_EL2`, `HACR_EL2`, `VTCR_EL2`, `VTTBR_EL2`, `MDCR_EL2`, `MDSCR_EL1`, `ACTLR_EL2`, `CNTHCTL_EL2`, `CPTR_EL2`/`SMCR_EL2`/`HFGRTR_EL2`/`HFGWTR_EL2`/`SMPRIMAP_EL2`, `AGTCNTRDIR_EL1`/`EL12`, and the **exact same `CNTVOFF_EL2`** so cross-CPU time remains monotonic).
       3. Restore captured `EL12` state (`TTBR0..VBAR`, `isb`, `SCTLR_EL12`, `isb`), execute `dsb ishst; tlbi vmalls12e1is; dsb ish; isb`, and arm the core's EL2/virtual timer.
       4. `eret` into guest EL1h (`SPSR_EL2 = 0x3c5`, `ELR_EL2 = kernel_entry`) with **`x0 = 1, x1 = bootargs_va, x2 = bootstrap_va, x3 = 0`**.
5. **Cross-Cluster SMP Concurrency, Shareability & Fast-IPI Virtualization Invariants (`t8132`):**
   - **Outer-Shareable Stage-1 Data Aliases (`SH = 0b10`):** On locked `t8132`, seed Stage-1 normal-data boot mappings (physmap, `EXTRADATA`, `TTBR0` zero page) with **`SH = 0b10` (Outer-Shareable, `0x6000_0000_0006_03` vs Inner-Shareable `0x703`)** for cross-cluster E<->P coherency.
   - **SPTM/TXM Serialization & Per-CPU Scratch:** Guard shared SPTM/TXM tables (frame table, DART/UAT/NVMe state, `cpus[]`, `surt_roots[]`, `uart0` ring) with an EL2 spinlock. `SPTM_PMAP_REGISTER_CPU` (`ep=14`) assigns sequential `logical_id` (`0` for boot `cpu6` `phys_id=0x100`, `1` for `cpu0` `phys_id=0x0`, ...); `sptm_scratch_pa` MUST index by the calling core's `logical_id` (`scratch_pa + logical_id * 0x4000`), resolved via `TPIDR_EL2` (`cpu_id`) -> ADT `reg` (`phys_id`) -> `logical_id`.
   - **Fast-IPI Virtualization (MANDATORY Under `HCR_EL2.FMO = 1` + `TIDCP = 1`):** Because Apple Fast IPIs deliver as FIQs (trapped to EL2 when `FMO = 1`), SMP hangs or storms in EL2 unless all four Fast-IPI sysregs and the EL2 FIQ handler are wired:
     - `IPI_RR_LOCAL_EL1` (`S3_5_C15_C0_0`, write): compute `target_mpidr = (val & 0xff) | (MPIDR_EL1 & 0xffff00)`, find matching `cpu_id`, set `pcpu[target].ipi_queued = true` (release), then forward `msr S3_5_C15_C0_0, val`.
     - `IPI_RR_GLOBAL_EL1` (`S3_5_C15_C0_1`, write): compute `target_mpidr = (val & 0xff) | ((val & 0xff0000) >> 8)`, match `mpidr & 0xffff`, set `pcpu[target].ipi_queued = true` (release), then forward `msr S3_5_C15_C0_1, val`.
     - `IPI_CR_EL1` (`S3_5_C15_C3_1`, R/W): pass through directly.
     - **EL2 FIQ handler (on every core):** if `mrs(S3_5_C15_C1_1) & 1` (`IPI_SR_EL1.PENDING`), latch `if pcpu[me].ipi_queued { pcpu[me].ipi_pending = true; pcpu[me].ipi_queued = false; }`, clear hardware pending via `msr S3_5_C15_C1_1, #1; isb`, and include `pcpu[me].ipi_pending` in the `HCR_EL2.VF` OR-term on exception exit.
     - `IPI_SR_EL1` (`S3_5_C15_C1_1`, R/W): guest read returns `pcpu[me].ipi_pending ? 1 : 0`; guest write with bit `0` set clears `pcpu[me].ipi_pending = false` (clearing `HCR_EL2.VF` on exit if no timer/PMC FIQ remains pending).

#### 9.6.5 Secondary XNU Entry (`xnu-12377`) Register State, `REGISTER_CPU`/`CPU_ID` Ordering & Post-PMGR Stage 0 Checklist `[VERIFIED-HW]` `[DT-VERIFIED]`

Verified directly against the owned `t8132` `xnu-12377` kernelcache:

1. **Exact `REGISTER_CPU` (`ep=14`) & `CPU_ID` (`ep=19`) Argument & Ordering Contract:**
   - Both `ep=14` and `ep=19` take **`x0 = phys_id`** (the ADT `/cpus/cpu*/reg` value = `MPIDR_EL1 & 0xffff`: `0x0..0x5` for `cpu0..5`, `0x100..0x103` for `cpu6..9`) — **NOT** the sequential ADT `cpu-id` (`0..9`).
   - `xnu-12377` calls `SPTM_PMAP_REGISTER_CPU` (`ep=14`) on the boot CPU during `ml_parse_cpu_topology` in **ADT `/cpus` iteration order**, and assigns sequential `logical_id = 0, 1, ...` in that registration order.
   - **Critical `cpus=2` / `cpumask=0x41` Subtlety:** Because `/cpus` lists `cpu0` before boot `cpu6`, **`cpu0` (`phys_id = 0x0`) registers first and receives `logical_id = 0`, while boot `cpu6` (`phys_id = 0x100`) registers second and receives `logical_id = 1`!** Under all 10 CPUs, `cpu0..5` receive `0..5` and `cpu6..9` receive `6..9`.
   - `SPTM_PMAP_CPU_ID` (`ep=19`) takes `x0 = phys_id` and returns `logical_id` (`0, 1, ...`). EL2 MUST **never** assume `boot_cpu -> logical_id == 0`; always resolve `sptm_scratch_pa` via calling core `TPIDR_EL2` (`adt_cpu_id`) -> `hv_phys_ids[adt_cpu_id]` (`phys_id`) -> `logical_id` -> `scratch_pa + logical_id * 0x4000`.
2. **Exact Secondary Entry Register Requirements Before `eret` (`xnu_start_entry`, `x0 = 1`):**
   - Secondary entry (`x0 = 1, x1 = bootargs_va, x2 = bootstrap_va, x3 = 0`) executes directly at virtual `kernel_entry` (`EL1` MMU already ON):
     - Zeros `TPIDR_EL0`, `TPIDR_EL1`, `TPIDRRO_EL0` itself.
     - Matches `MPIDR_EL1 & 0xffff` against `CpuDataEntries[0..9]` (`cpu_data->cpu_phys_id` at `+0x1c8`; spins forever with `x0 = 0xdeadb002` on mismatch, or spins on `cpu_data == NULL`).
     - Loads its own **`SP_EL1`** (`[cpu_data + 0x28]`) and **`SP_EL0`** (`[cpu_data + 0x18]`), then branches directly to `arm_init_cpu(cpu_data, x3)` which installs `TPIDR_EL1`.
     - **CRITICAL `VBAR_EL1` Invariant:** Unlike the primary path (`x0 == 0`), **neither the secondary entry stub nor `arm_init_cpu` writes `VBAR_EL1`!**
   - **Mandatory pre-`eret` secondary state:** `VMPIDR_EL2 = MPIDR_EL1`, identical `CNTVOFF_EL2` as boot CPU, and the boot CPU's live `EL12` state (**`VBAR_EL12`**, **`SCTLR_EL12`** with MMU ON, **`TTBR0_EL12`**, **`TTBR1_EL12`**, **`TCR_EL12`**, **`MAIR_EL12`**, **`AMAIR_EL12`**, **`CONTEXTIDR_EL12`**, **`CPACR_EL12`**), followed by `dsb ishst; tlbi vmalls12e1is; dsb ish; isb`. `SP_EL1`, `SP_EL0`, and `TPIDR_EL1` do **not** need pre-seeding.
   - Note: `arm_init_cpu` executes `msr S3_1_C15_C1_5, xzr`, `msr S3_4_C15_C14_6, #3`, `msr S3_4_C15_C1_4, #0x100`, `msr S3_4_C15_C10_4, xzr` (`SIQ_CFG_EL1` — keep HW `SIQ_CFG_EL1 = 2`, shadow only!), and (only when `SME` EL2 flag is set) `SMCR_EL1`/`SMPRI_EL1`/`TPIDR2_EL0` (ensure SME `CPTR_EL2`/`SMCR_EL2`/`HFGxTR_EL2`/`SMPRIMAP_EL2` are configured identically on every secondary core!).
3. **Remaining `t8132` Stage 0 Checklist (`AppleT8132PMGR::initHW` -> `Still waiting for root device`):**
   - **`AppleCLPC` sysregs:** Ensure all `CLPC_CORE_PERF0..7` / `CLPC_CORE_ACC0..4` return monotonic synthetic counters (`CNTPCT_EL0 + ch*0x100_0000 + bias`) and `CLPC_CORE_PERF_ENABLE0..7`, `CLPC_CORE_PERF_CTRL2`, `CLPC_MEM_STALL_CFG0..2` use per-CPU coherent R/W shadows (never live EL2 pass-through or RAZ/WI).
   - **DART quirks:** Mark `/arm-io/dart-pmp` SID `0` enabled in `boot_streams` and switch all firmware `pt-region-*` pages to Normal-NC in EL2; refcount shared FPAG clock-protection on `dart-apcie0`/`dart-apcie2`; handle per-SID `vm-size-<sid>` (falling back to `vm-size`) `> 64 GiB` (`root_level = 0`, 3-level `L0 -> L1 -> L2` walk, `DART_TCR` bit `3` set) vs `<= 64 GiB` (`root_level = 1`, 2-level `L1 -> L2` walk, `DART_TCR = 0x1`) — see §9.6.8.
   - **Interrupts & isolation:** Keep `HCR_EL2.IMO = 0` so `AppleInterruptControllerV3` delivers `AppleSMC`, `AppleAOP`, `DCP`, `SCALER0`, `USB`, and `PCIe` IRQs directly; keep `ANS3` isolated in Stage 0 so `IOKit` settles cleanly at `Still waiting for root device`.

#### 9.6.6 Multi-Instance DART (`AppleT8110DART.cpp:3301`), `TRAD*` Prefix Matching & `t8132` DART Capacity Bounds `[VERIFIED-HW]` `[DT-VERIFIED]` `[COMMUNITY-RE]`

Verified directly against the owned `t8132` (`xnu-12377`) kernelcache and live ADT:

1. **Exact Assertion at `AppleT8110DART::_recoverFromPowerDown` (`AppleT8110DART.cpp:3301`):**
   - Immediately after `SPTM_DART_POWERUP` (`dom=0, tbl=3, ep=5`), for any DART node with `instance_count >= 2` (on `t8132`: `dart-ane`, `dart-ave`, `dart-usb0..3`), `AppleT8110DART::_recoverFromPowerDown` iterates `inst = 1..instance_count-1` and `sid = 0..sid_count-1` (over active/known non-bypass SIDs), reads `*(u32*)(instance[inst] + 0x1400 + sid * 4)` (`DART_TTBR[sid]`), and asserts **`DART_TTBR[instance 0][sid] == DART_TTBR[instance i][sid]`**. Any mismatch triggers `panic("(dart-*) /AppleT8110DART.cpp:3301: VERIFY failed")`.
2. **Mandatory 4-Byte Prefix Match on ADT `instance` Property (`b"TRAD"`, `b"FPAG"`, `b"FPAD"`):**
   - Each 16-byte entry in a DART node's `instance` property consists of an 8-byte tag followed by an 8-byte name, where multi-instance blocks encode the **instance index in byte 4** (`0x00`, `0x01`, `0x02` — e.g., `b"TRAD\0\0\0\0"`, `b"TRAD\x01\0\0\0"`, `b"TRAD\x02\0\0\0"`, `b"FPAG\x01\0\0\0"`, `b"FPAD\x01\0\0\0"`).
   - EL2's ADT parser MUST classify entries by **4-byte prefix** (`tag[0..4] == b"TRAD"`, `b"FPAG"`, or `b"FPAD"`), never by exact NUL-terminated string equality! Matching exact `"TRAD\0"` silently drops `TRAD\x01`/`TRAD\x02` (`instance[1..]` never get `TTBR`/`TCR`/tunables/TLB-flush) and `FPAG\x01`/`FPAD\x01`!
3. **Mandatory Multi-Instance `TTBR`/`TCR`/Flush Synchronization:**
   - On `ep=5 (POWERUP)`: for every known non-exclave `sid`, compute `ttbr = ((tcr & DART_TCR_TRANSLATE) && root != 0) ? (((root >> 12) & 0xffff_fffc) | 1) : 0`, write `DART_TTBR[sid]` (`+0x1400 + sid*4`) and `DART_TCR[sid]` (`+0x1000 + sid*4`) to **every** unlocked `TRAD*` instance (`(read32(base + 0x200) & 1) == 0` — explicitly writing `ttbr = 0` when `root == 0` to wipe stale reset state!), then execute `FLUSH_ALL` (`DART_TLB_OP +0x80 = 0`, poll `bit 31`) across **all** `TRAD*` instances.
   - On `ep=0/1 (MAP_TABLE / UNMAP_TABLE)` when `level == root_level`: write `DART_TTBR[sid]` to **every** unlocked `TRAD*` instance and issue `TLB_OP = (1 << 8) | sid` on **every** `TRAD*` instance.
   - On `ep=5` clock-protection: compute `clock_count = min(num_slices, fpag_count * trad_count)`, mapping slice `index` to `fpag[index / trad_count] + 0x140 + (slices[index] - 1) * 0x40` and setting/clearing **`BIT(4)` (`0x10`)** (`FPAG_CLOCK_PROTECTION`).
4. **Multi-Instance `t8132` DART Inventory & Exact Hardware Capacity Bounds (All 29 `dart,t8110` Nodes):**
   - `/arm-io/dart-ane` (`dart-id = 0x1c`): **3 `TRAD`** (`0x5_0180_0000` `DARTLLT`, `0x5_0182_0000` `DARTBRD`, `0x5_0184_0000` `DARTBWR`), 1 `FPAD` (`0x5_0181_0000` `DAPFLLT`, 5 entries of 52 B in `dapf-instance-0`), 1 `FPAG` (`0x3_8079_c000`), 3 clock slices (`37, 36, 35`), **50 tunables** across `dart-tunables-instance-0/1/2` (`6 + 22 + 22`), `vm-base = 0x100_0000_0000`, `vm-size = 0x300_0000_0000` (`root_level = 0`, `TCR = 0x9`), `sid = [0, 10, 11, 15]` (`bypass-10` -> `TCR = 0x2`).
   - `/arm-io/dart-ave` (`dart-id = 0x19`): 2 `TRAD`, 1 `FPAG`, 1 `FPAD` (`FPAD\x01`), 2 slices (`10, 11`), 29 tunables (`23 + 6`).
   - `/arm-io/dart-usb0..3` (`dart-id = 0xc..0xf`): 2 `TRAD` (`TRAD\0`, `TRAD\x01`), **2 `FPAG`** (`0x3_8079_c000` `FPAG\0`, `0x3_882a_4000` `FPAG\x01`), 4 slices each, 12 tunables (`6 + 6`).
   - **Verified `t8132` per-DART maximums across all 29 `dart,t8110` nodes:** `max_darts = 29`, `max_trad = 3` (`dart-ane`), `max_fpag = 2` (`dart-usb0..3`), `max_fpad = 1`, `max_tunables = 50` (`dart-ane`), `max_dapf = 16` (`dart-aop`), `max_clocks = 4` (`dart-usb0..3`), `max_sid = 256` (`dart-apciec0/1/3`; `dart-dcp*`/`dart-disp*` = 32, `dart-acio*` = 28, `dart-apcie0/2` = 19). Ensure static EL2 DART tables accommodate at least these capacities (e.g., `>= 32` DARTs, `>= 4` TRADs, `>= 64` tunables, `>= 16` DAPF entries, `>= 4` clock slices, `>= 256` SIDs).

#### 9.6.7 `xnu-12377` 47-Bit VA Map (`kmem_init` L1 Slot-0 `physmap` Invariant) & `debug_header` `xnu_text` (`far = 0x12`) Contract `[VERIFIED-HW]` `[COMMUNITY-RE]`

Verified directly against the owned `t8132` (`xnu-12377`) kernelcache:

1. **Exact `kmem_init` 47-Bit `TTBR1_EL1` (`T1SZ = 17`, 16 KiB Granule) Virtual Address Layout:**
   - `kmem_init` creates `kernel_map` spanning **`[0xffff_fe00_0000_0000, 0xffff_fed0_0000_0000)`** (`VM_MIN_KERNEL_ADDRESS .. VM_MAX_KERNEL_ADDRESS + 1`, 832 GiB) and reserves **only two hardcoded ranges** before placing randomized `Zone map` and `kmem` submaps:
     1. **Low 64 GiB static window (`TTBR1` L1 slot 0):** **`[0xffff_fe00_0000_0000, 0xffff_fe10_0000_0000)`** (`size = 0x10_0000_0000`).
     2. **High 3 MiB debug/copy window:** **`[0xffff_fecf_ffcf_c000, 0xffff_fecf_ffff_c000)`** (`size = 0x30_0000`, inside the topmost preallocated 32 MiB L3 at `0xffff_fece_0000_0000..0xffff_fed0_0000_0000`).
   - **CRITICAL:** `kmem_init` does **NOT** consult `bootstrap->physmap_base/end` or `libsptm->papt_ranges` to reserve `physmap`! `Zone map` KASLR starts immediately at **`0xffff_fe10_0000_0000 + random_offset`** (can roll as low as `0xffff_fe10_0000_0000..0xffff_fe10_0600_0000`), while `arm_vm_init` also enforces `physmap_end < 0xffff_fed0_0000_0000`.
   - **Mandatory Safe Placement (Inside L1 Slot 0, Zero `MAP_PADDR_CONFLICT` on Any KASLR Roll):**
     - `EXTRADATA` (ADT + TrustCache): `[ALIGN_DOWN(kernel_vmin - extradata_size, 16 KiB), kernel_vmin)` (`~0xffff_fe00_06f8_0000 .. 0xffff_fe00_0700_4000`).
     - Kernelcache: `[kernel_vmin, kernel_vmax)` = `0xffff_fe00_0700_4000 .. 0xffff_fe00_0e2f_8000` (~115 MiB).
     - **`physmap_base` (`bootargs->virt_base`):** Place strictly above `kernel_vmax` and strictly inside L1 slot 0 — e.g. **`0xffff_fe01_0000_0000`** (or `0xffff_fe00_2000_0000`), such that `physmap_end = physmap_base + mem_size`, `dynamic_l3_start = ALIGN_UP(physmap_end, 32 MiB)`, `dynamic_l3_end` (`arm_vm_init` exact formula: `ALIGN_DOWN(dynamic_l3_start + ALIGN_UP(fb_stride * fb_height, 16 KiB) + ((mem_size + 0xfff_ffff) >> 28) * 10 MiB + 0x9fc000, 8 MiB)`, L3s preallocated through `ALIGN_UP(dynamic_l3_end, 32 MiB)`), and **`uat_l2_va = ALIGN_UP(dynamic_l3_end, 32 MiB)`** all satisfy **`uat_l2_va + 0x4000 <= 0xffff_fe10_0000_0000`**.
     - Example for 4 GiB guest DRAM (`mem_size = 0x1_0000_0000`) with `physmap_base = 0xffff_fe01_0000_0000`: `physmap = 0xffff_fe01_0000_0000..0xffff_fe02_0000_0000`, `dynamic_l3 = 0xffff_fe02_0000_0000..0xffff_fe02_1000_0000` (or `..0x02_8000_0000`), `uat_l2_va = 0xffff_fe02_1000_0000` (55+ GiB below `0xffff_fe10_0000_0000`).
     - Propagate the identical `physmap_base`/`physmap_end` to `bootargs->virt_base`, `bootstrap + 0x08/+0x10`, `libsptm + 0x28/+0x30`, and `papt[2]`.
2. **Exact Root Cause & 1-Line Fix for `OSKext` Tag Lookup NULL-Deref (`pc = 0xfffffe000bedc26c`, `far = 0x12`, NOT a `Zone map` Casualty):**
   - `arm_vm_init` reads `bootstrap + 0x60` (`debug_header`: magic `0x47424544` `"DEBG"`, `version = 2`, `count = 3`, followed by 3 `u64` Mach-O header VAs at `+0x10` [SPTM], `+0x18` [kernelcache], `+0x20` [TXM]) and scans each header's `LC_SEGMENT_64` for `"__TEXT_EXEC"`. `OSKext` subsequently creates synthetic pseudo-kext entries **`com.apple.sptm`** and **`com.apple.txm`** (whose `OSKext` alloc-site pointer at offset `+0xb0` is **`NULL`**!) and inserts all loaded kexts into the sorted 24-byte `{start, end, kext->site}` table searched by `vm_tag_bt()` on every tagged kext `kalloc`.
   - If `debug_header + 0x10/+0x18/+0x20` holds the **outer fileset kernelcache header** (`kernel_vmin = 0xffff_fe00_0700_4000`, `filetype = 12 = MH_FILESET`, `flags = 0x0` with `MH_DYLIB_IN_CACHE` bit 31 clear), `OSKext`'s range builder falls back to the entire fileset span **`[0xffff_fe00_0700_4000, 0xffff_fe00_0e2f_8000)`** (`ptr = NULL`), overlapping **every kext in the kernelcache** (`0xffff_fe00_0894_a880..0xffff_fe00_0b73_c000`). The first tagged kext allocation (e.g., `com.apple.AGXG16G`) binary-searches into that `NULL` entry and faults on `ldrh w8, [x19, #0x12]` (`far = 0x12`).
   - **Mandatory Fix:** Parse the outer `MH_FILESET` kernelcache's **`LC_FILESET_ENTRY` (`0x8000_0035`)** load commands to locate **`entry_id == "com.apple.kernel"`** -> its embedded `MH_EXECUTE` Mach-O header VA **`xnu_text`** (`0xffff_fe00_0700_c000` on `t8132` `26.7.3`, `filetype = 2`, `flags = 0x80200001` with `bit 31 = MH_DYLIB_IN_CACHE` set, `__TEXT_EXEC = 0xffff_fe00_0b73_c000..0xffff_fe00_0c0a_4000`), and write **`xnu_text`** (NEVER `kernel_vmin = 0xffff_fe00_0700_4000`) to **`debug_header + 0x10`, `+0x18`, `+0x20`**. With `xnu_text`, `com.apple.sptm` and `com.apple.txm` map strictly to XNU's own `__TEXT_EXEC` (`[0xffff_fe00_0b73_c000, 0xffff_fe00_0c0a_4000)`), which `vm_tag_bt()` skips unconditionally before consulting the kext tag table and which is completely disjoint from every kext.

#### 9.6.8 Apple Silicon `CTRR` L2 Block-Crossing Fault (`ESR_EL2 = 0x92000002`, `DFSC = 0x02`) & Complete `t8132` `AppleT8110DART` Fault-Prevention Contract `[VERIFIED-HW]` `[DT-VERIFIED]` `[COMMUNITY-RE]`

1. **Exact Root Cause of `ESR_EL2 = 0x92000002` (`EC = 0x24`, `DFSC = 0x02`) on `sio.segment-ranges[0]` (`PA = 0x100_00d2_0020`, `region-id-26`):**
   - **Apple Silicon `CTRR` Hardware Quirk (NOT `SAPT`, NOT `AMC`/`TZ`, NOT `HCR_EL2.TEA`):** `mBoot` locks hardware **CTRR** (Configurable Text Read-only Region, readable via `CTRR_LOWER_EL1` `S3_0_C11_C0_0` / `CTRR_UPPER_EL1` `S3_0_C11_C0_1`) over the low RAM firmware/Stage-1 region near `ram_base` (`0x100_0000_0000`). **Apple Silicon CPU MMUs forbid any 32 MiB Level-2 Block descriptor (in EL2 Stage-1 OR Stage-2) that crosses a `CTRR` boundary!**
   - Mapping `0x100_0000_0000..0x100_0200_0000` (which straddles `region-id-26` `0x100_0000_4000..0x100_00d7_8000` and `CTRR` bounds) as a 32 MiB Stage-2 L2 block causes hardware to immediately raise **`ESR_EL2 = 0x92000002` (`DFSC = 0x02`)** when `RTBuddy(SIO)` reads `sio.segment-ranges[0]` (`0x100_00d2_0020`). Note: `region-id-26` is normal readable DRAM (only `region-id-2` `0x103_e6da_4000` and `region-id-4` `0x103_e08d_4000` are MCC/TZ-blocked carveouts on `t8132`).
   - **Mandatory Fix:** In BOTH EL2 Stage-1 and Stage-2 page tables, **never use 32 MiB L2 block descriptors below `ALIGN_UP(max(stage1_end, ctrr_end), 32 MiB)`** (nor across any 32 MiB slot overlapping `[CTRR_LOWER_EL1, CTRR_UPPER_EL1]`). Map all of `ram_base .. ALIGN_UP(max(stage1_end, ctrr_end), 32 MiB)` (e.g., `0x100_0000_0000..0x100_0400_0000` — just 2 L3 tables = 32 KiB) strictly with **16 KiB L3 page descriptors**!
2. **Complete `t8132` `AppleT8110DART` (`dom=0, tbl=3`) Fault-Prevention Checklist (`AppleT8110DART::handleInterrupt` Line 2390):**
   - `AppleT8110DART::handleInterrupt` formats `"%s (%p): %s(%s) error: SID %u %s exception%s on %s of DVA %#llx (%sSEG %#x PTE %#x) ERROR_SID_SUMMARY 0x%08x TIME %#llx TTE %#llx AXI_ID %#x"` and panics at line 2390 whenever a DMA master triggers a DART translation, subpage, or permission fault IRQ. Verify ALL seven `t8132` hardware invariants:
     1. **Non-Coherent DART Table Walks (EL2 Normal-NC / PoC Clean):** Hardware DART page-table walkers bypass AP WB caches. On `RETYPE -> SPTM_FRAME_XNU_IOMMU (24)` AND for all firmware `pt-region-*` pages (which bypass `RETYPE`: `dart-pmp` SID 0, `dart-dcp*` SID 23, `dart-disp*` SIDs 0/16), EL2 MUST retire WB aliases / use a Normal-NC alias (or `dc civac` + `dsb sy` every written DART L0/L1/L2 entry) **before** issuing `DART_TLB_OP`.
     2. **Mandatory Leaf Subpage End Field `0xfffULL << 40` & Exact Descriptor Shifts:**
        - `DART_TTBR[sid]` (`+0x1400 + sid*4`): **`((table_pa >> 12) & 0xffff_fffc) | 1`** (`PFN_16K << 2 | VALID`).
        - Table descriptor (`L0->L1`, `L1->L2`): **`(((table_pa >> 14) & 0x0fff_ffff) << 10) | 1`** (NO `0xfff << 40`).
        - Leaf PTE (`L2`): **`(0xfffULL << 40) | (((pa >> 14) & 0x0fff_ffff) << 10) | 1 | (opt&1 ? 8 : 0) | (opt&2 ? 4 : 0) | (opt&4 ? 2 : 0)`**. Omitting `0xfffULL << 40` restricts DMA to `[0..3]` bytes per page and faults any offset `>= 4`!
     3. **3-Level (`L0[36]->L1[25]->L2[14]`) vs 2-Level (`L1[25]->L2[14]`) Per-SID `vm-size-<sid>` Override:**
        - `shifts = [36, 25, 14]`; `root_level = 0` (`DART_TCR = 0x9 = BIT(0) | BIT(3)`) **ONLY IF** per-SID `vm-size-<sid>` (falling back to node `vm-size`) is strictly `> 64 GiB (1 << 36)`; else `root_level = 1` (`DART_TCR = 0x1`).
        - **Critical `t8132` Trap:** `dart-dcp` (`id=16`), `dart-disp0` (`id=17`), and `dart-dcpext0/1` (`id=18/20`) have node `vm-size = 3 TiB` **BUT per-SID `vm-size-23 = 64 GiB` / `vm-size-0 = 64 GiB` / `vm-size-16 = 64 GiB` (`== 1 << 36`, NOT `>`)** -> MUST use **`root_level = 1` (`TCR = 0x1`)**! Likewise `dart-aop` (`vm-size-9/11 = 4 GiB` -> `root_level = 1`, `vm-size-1 = 128 GiB` -> `root_level = 0`).
     4. **ADT `remap` Entries (`DART_TCR = (1 << 7) | (dst_sid << 8)`):** Each `u32` has `src = val & 0xff`, `dst = (val >> 8) & 0xff`. Required on `t8132` for: **`dart-usb0..3`** (`0x100`: SID `0 -> 1`, `TCR[0] = 0x180` — critical for `AppleT8132USBXHCI`!), **`dart-dcp`/`dart-dcpext0/1`** (`0x171b`: SID `27 -> 23`, `TCR[27] = 0x1780`), **`dart-disp0`/`dart-dispext0/1`** (`1,2,5..10 -> 0`, `18 -> 16`), **`dart-ave`** (`1 -> 0`).
     5. **Dynamic SIDs (`dart-options & 0x10`), Child Mapper `reg` SIDs & `bypass-*` Stream Enables:** Mark a SID translating if present in node `sid`, any child node `reg`, `pt-region-<sid>`, OR `(dart-options & 0x10) != 0 && sid != 0` (`dart-apcie0/2`, `dart-apciec0/1/3` have `dart-options = 0x37`!). For `bypass-<sid>` (`TCR = 0x2`) and `apf-bypass-<sid>` (`TCR = 0x4`), set `boot_streams[sid/32] |= 1 << (sid%32)` so `POWERUP` enables them in `DART_ENABLE_STREAMS (+0xc00)`.
     6. **Firmware Prebuilt Roots (`pt-region-<sid>` / `l2-tt-<sid>`):** Seed `state.root = l2-tt-<sid>` (first `u64`, fallback `pt_start`) for `dart-pmp` (SID `0`, also set `boot_streams` bit `0`), `dart-dcp*` (SID `23`), `dart-disp*` (SIDs `0, 16`) so `POWERUP` preserves firmware's live TTBR instead of zeroing it.
     7. **`MAP_PAGE` (`ep=2`) `targets_ptr` Translation:** Translate `x3` via `physmap -> pa` when `x3 in [physmap_base, physmap_end)`, cover `[align_down(dva, 16K), align_up(dva + size, 16K))`, `dsb sy` (+ PoC clean if WB) before `DART_TLB_OP = (1 << 8) | sid`.

#### 9.6.9 `dart,t8110` DAPF/BPF Exact 52-Byte Record Offsets (`+0x10 r20` vs `+0x18 r4`) & `fpad_count == 0` Rule (`dart-aop` `BPF reject`) `[VERIFIED-HW]` `[DT-VERIFIED]` `[COMMUNITY-RE]`

1. **Exact Binary Layout of `dapf-instance-N` Records (`dart,t8110`):**
   - Select record stride by testing **`size % 52 == 0` first**, then `size % 56 == 0`, else `55` (testing `52` before `56` is mandatory because `lcm(52, 56) = 728`, which occurs in live `t8132` ADT nodes).
   - **CRITICAL — `+0x10` is `r20` (SID allow mask) and `+0x18` is `r4` (NOT reversed!):** Swapping `+0x10` and `+0x18` leaves `slot + 0x20 = 0` (zero SIDs allowed), causing hardware to immediately raise `"DART(DART) error: SID 0 BPF reject exception"` (e.g., `dart-aop` reading `0x3_8828_4038` covered by entry `[4]` `[0x3_8828_4000..0x3_8828_416b]`).

| ADT Record Offset | Type | Field | Hardware MMIO Destination (`slot = fpad_base + idx * 0x40`) | Observed `t8132` (`dart-aop` / `dart-ane`) |
| :--- | :--- | :--- | :--- | :--- |
| `+0x00` (`0`) | `u64 LE` | `start` | `write64(slot + 0x08, start)` (inclusive window start PA) | e.g., `dart-aop[4] = 0x3_8828_4000` |
| `+0x08` (`8`) | `u64 LE` | `end` | `write64(slot + 0x10, end)` (inclusive window end PA) | e.g., `dart-aop[4] = 0x3_8828_416b` |
| **`+0x10` (`16`)** | **`u32 LE`** | **`r20`** | **`write32(slot + 0x20, r20)`** (SID allow bitmask; **write unconditionally!**) | **`0x1` (`BIT(0)` = SID `0`) on all entries** |
| `+0x14` (`20`) | `u32 LE` | `reserved0` | Not written | `0x0` |
| **`+0x18` (`24`)** | **`u32 LE`** | **`r4`** | **`write32(slot + 0x04, r4)`** | **`0x0` on all entries** |
| `+0x1c..+0x2f` (`28..47`) | `5 × u32 LE` | `reserved1` | Not written | `0x0` |
| `+0x30` (`48`) | `u8` | `reserved2` | Not written | `0x00` |
| `+0x31` (`49`) | `u8` | `r0_hi` | `(r0_hi << 4) | r0_lo` -> `write32(slot + 0x00, ctrl)` (R/W perms `[5:4]`) | `0x03` |
| `+0x32` (`50`) | `u8` | `r0_lo` | `(r0_hi << 4) | r0_lo` -> `write32(slot + 0x00, ctrl)` (enable/mode `[3:0]`) | `0x01` (`ctrl = 0x31`) |
| `+0x33` (`51`) | `u8` | `reserved3` | Not written (`+0x34..` trailing 3/4 pad bytes in 55/56-byte variants) | `0x00` |

2. **Exact MMIO Write Order, Widths, Global Enable & Timing:**
   - For each slot `idx` (`slot = fpad_base[instance] + idx * 0x40`), emit the five writes in exact order and width:
     1. `write32(slot + 0x04, r4)`
     2. `write64(slot + 0x08, start)`
     3. `write64(slot + 0x10, end)`
     4. `write32(slot + 0x00, ((e[49] as u32) << 4) | (e[50] as u32))`
     5. `write32(slot + 0x20, r20)` (**unconditional** — never skip when `0` or non-zero!)
   - Execute `dsb sy` after programming all slots.
   - **No separate global `FPAD` enable/lock register is written:** per-entry `slot + 0x00` (`ctrl = 0x31`) and `slot + 0x20` (`r20`) activate each filter window; on translating SIDs `DART_TCR` keeps `APF_BYPASS (BIT(2)) = 0`.
   - **Timing:** DAPF windows are programmed inside **`SPTM_DART_POWERUP (ep=5)`** (step 6: after FPAG clock-protection, tunables, and SID `TTBR`/`TCR` programming, and BEFORE W1C error clears and restoring `ENABLE_STREAMS`), NOT in `INIT (ep=6)`.
3. **`fpad_count == 0` Rule (`dart-pmp`, `dart-dcp`, `dart-dcpext0`, `dart-dcpext1`):**
   - Only iterate `instance in 0..fpad_count` (where `fpad_count` counts `instance` entries starting with 4-byte prefix `"FPAD"`).
   - On `t8132`, ONLY **`dart-aop`** (`reg[1] = 0x3_90f1_0000`, `FPAD\0`, `16 × 52 = 832 B`) and **`dart-ane`** (`reg[3] = 0x5_0181_0000`, `FPAD\0`, `5 × 52 = 260 B`) have both an `"FPAD"` aperture and `dapf-instance-0` (`dart-ave` has `FPAD\x01` at `reg[3] = 0x4_210b_0000` with zero `dapf-instance-*` properties).
   - `dart-pmp` (`29 × 52`), `dart-dcp` (`14 × 52`), `dart-dcpext0` (`6 × 52`), and `dart-dcpext1` (`6 × 52`) expose only `[TRAD, FPAG]` (`fpad_count == 0`) with no `"FPAD"` MMIO window; EL2 SPTM intentionally skips their `dapf-instance-0` properties (their filters are firmware-owned / pre-configured by boot firmware).

### 9.7 Phase 2 Target Hardware Map (`t8132`): `AVE`, `AVD`, `SCALER0` & `JPEG0/1` `[DT-VERIFIED]`

Verified directly from the live `t8132` (`26.7.3`) ADT (`arm-io ranges = 0x2_0000_0000`). Note: `t8132` has **no ProRes hardware node** in ADT (ProRes blocks are present on `t6040`/`t6041` higher-tier SoCs only).

#### 9.7.1 Engine MMIO, Interrupts & Architecture Summary

| Engine | ADT Path & `compatible` | Translated Physical `reg[]` Windows | AIC3 IRQs | Firmware / Coprocessor |
| :--- | :--- | :--- | :--- | :--- |
| **`AVE`** (H.264/H.265 encoder) | `/arm-io/ave`<br>`"ave2"` | `reg[0] = 0x4_2110_0000` (`0x45c000`)<br>`reg[1] = 0x4_2180_0000` (`0x800000`)<br>`reg[2] = 0x4_2105_0000` (`0x4000`, ASC/mailbox)<br>`reg[3] = 0x3_8070_8000` (`0x4000`, PMGR `VENC_*` PS regs)<br>`reg[4] = 0x4_2000_0000` (`0x100_0000`) | `0x3ca`, `0x3c4`, `0x3c3`, `0x3c6`, `0x3c5` | **ASC/RTKit firmware (`pre-loaded = 1`)**; `segment-names = "__TEXT;__DATA"`: 2 × 32-byte `segment-ranges` entries (`phys, iova, remap, size, flags`): `__TEXT` (`iova=0x0`, `remap=0x100_0000_0000`, `size=0x148000`, `flags=1`), `__DATA` (`iova=0x148000`, `remap=0x100_0014_8000`, `size=0x12c000`, `flags=0`; live `phys` read from ADT per boot). |
| **`AVD`** (H.264/H.265/AV1 decoder) | `/arm-io/avd`<br>`"avd,t8103"` (`avd-version = 4`, `ads-present = 1`, `avd-ads-keytype-version = 2`) | `reg[0] = 0x3_a000_0000` (`0x140_4000`) | `0x3b4`, `0x3b5` | **Direct MMIO + PIODMA engine** (no RTKit/ASC firmware; reset via `function-avd_reset` -> PMGR `AVD_SYS` `0x9d`). |
| **`SCALER0`** (M2ScalerCSC) | `/arm-io/scaler0`<br>`"scaler,t8101"`, `"scaler,s5l8960x"` (`hardware-version = 0x14`) | `reg[0] = 0x5_0500_0000` (`0x38000`)<br>`reg[1] = 0x5_0521_0000` (`0x4000`)<br>`reg[2] = 0x5_0520_4000` (`0x4000`)<br>`reg[3] = 0x5_0400_0000` (`0x8000`) | `0x410`, `0x412` | **Direct MMIO + PIODMA engine** (no RTKit/ASC firmware; reset via `function-device_reset` -> PMGR `MSR` `0x99`). |
| **`JPEG0`** | `/arm-io/jpeg0`<br>`"jpeg,t8101"` | `reg[0] = 0x3_a500_0000` (`0x4000`) | `0x3fb` | Direct MMIO engine (no firmware). |
| **`JPEG1`** | `/arm-io/jpeg1`<br>`"jpeg,t8101"` | `reg[0] = 0x3_a506_0000` (`0x4000`) | `0x3fe` | Direct MMIO engine (no firmware). |

#### 9.7.2 Media DART Instances, SIDs & 3-Level (`3 TiB`) DVA Geometry

All five media DARTs share `compatible = "dart,t8110"`, `page-size = 0x4000`, `flush-by-dva = 1`, `vm-base = 0x100_0000_0000` (`1 TiB`), and **`vm-size = 0x300_0000_0000` (`3 TiB > 64 GiB` -> 3-level `L0 [36] -> L1 [25] -> L2 [14]` walk, `DART_TCR` bit `3` set)**. Every media DART's final `reg[]` entry is the shared PMGR FPAG page **`0x3_8079_c000`** (`0x4000`, never blind-shield!).

| DART Node | `dart-id` | Translated `reg[]` Windows & Roles | AIC3 IRQ | `sid` / Mappers & Policy | FPAG Slice(s) |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `/arm-io/dart-ave` | `0x19` | `reg[0] = 0x4_2108_0000` (`0xc000`, `TRAD/DART`)<br>`reg[1] = 0x4_210a_0000` (`0xc000`, `TRAD1/CPUDART`)<br>`reg[2] = 0x4_2109_4000` (`0x4000`, `UMMS/SMMU`)<br>`reg[3] = 0x4_210b_0000` (`0x4000`, `FPAD1/CPU_DAPF`; no static M4 filter entries)<br>`reg[4] = 0x3_8079_c000` (`0x4000`, `FPAG/PS_PROT`) | `0x3c7` | `sid-count = 16`, `sid = [0, 15]`, `mapper-ave` (SID `0`), **`bypass-15`** (SID `15` bypass), `remap = 1` | `10`, `11` |
| `/arm-io/dart-avd` | `0x1a` | `reg[0] = 0x3_a102_0000` (`0x20000`, `TRAD/DART`)<br>`reg[1] = 0x3_8079_c000` (`0x4000`, `FPAG/PS_PROT`) | `0x3bb` | `sid-count = 16`, `sid = [0, 1, 2]`: `mapper-avd` (SID `0`), `mapper-avd-piodma` (SID `1`), `mapper-avd-adsbuf` (SID `2`); `ignore-secondary` present | `40` |
| `/arm-io/dart-scaler` | `0x16` | `reg[0] = 0x5_0526_0000` (`0x20000`, `TRAD/DART`)<br>`reg[1] = 0x3_8079_c000` (`0x4000`, `FPAG/PS_PROT`) | `0x411` | `sid-count = 16`, `sid = [0, 1]`: `mapper-scaler` (SID `0`), `mapper-scaler-piodma` (SID `1`); `manual-availability = 1` | `34` |
| `/arm-io/dart-jpeg0` | `0x17` | `reg[0] = 0x3_a502_0000` (`0xc000`, `TRAD/DART`)<br>`reg[1] = 0x3_8079_c000` (`0x4000`, `FPAG/PS_PROT`) | `0x3fc` | `sid-count = 1`, `mapper-jpeg0` (SID `0`) | `38` |
| `/arm-io/dart-jpeg1` | `0x18` | `reg[0] = 0x3_a508_0000` (`0xc000`, `TRAD/DART`)<br>`reg[1] = 0x3_8079_c000` (`0x4000`, `FPAG/PS_PROT`) | `0x3ff` | `sid-count = 1`, `mapper-jpeg1` (SID `0`) | `39` |

#### 9.7.3 Exact Physical PMGR Power-State (PS) Registers (`t8132`)

Resolved from `/arm-io/pmgr` `ps-regs` + `devices` (virtual gates like `VENC-SYS-V`, `AVD-SYS-V`, `MSR-V`, `*-VNOM/VMAX` have no direct MMIO register and delegate to their physical parent domains below):

| Engine | Physical PMGR Domain(s) (Parent -> Leaf) | PMGR ID | Exact Physical PS Register PA | Notes |
| :--- | :--- | :--- | :--- | :--- |
| **`AVE`** | `VENC_SYS` -> `VENC_DMA` -> `VENC_PIPE4`, `VENC_PIPE5`, `VENC_ME0` -> `VENC_ME1` | `0x4e`, `0xac`, `0xad`, `0xae`, `0xaf`, `0xb0` | `0x3_8070_0308` (`VENC_SYS`),<br>`0x3_8070_8000` (`VENC_DMA`), `0x3_8070_8008` (`VENC_PIPE4`), `0x3_8070_8010` (`VENC_PIPE5`), `0x3_8070_8018` (`VENC_ME0`), `0x3_8070_8020` (`VENC_ME1`) | `0x3_8070_8000` is also mapped directly as `/arm-io/ave reg[3]` (`ps_reg[8]`). |
| **`AVD`** | `AVD_SYS` | `0x9d` | `0x3_8070_0580` | `ps_reg[5] + 0x80`; also targeted by `function-avd_reset`. |
| **`SCALER0`** | `MSR` -> `MSR_ASE_CORE` | `0x99`, `0x9a` | `0x3_8070_0560` (`MSR`), `0x3_8070_0568` (`MSR_ASE_CORE`) | `ps_reg[5] + 0x60 / +0x68`; `MSR` targeted by `function-device_reset`. |
| **`JPEG0/1`** | `JPG` (shared physical domain for `JPG0-V` & `JPG1-V`) | `0x9c` | `0x3_8070_0578` | `ps_reg[5] + 0x78`. |

#### 9.7.4 `AVD v4` (`t8132`) Cortex-M3 Firmware Boot, `ADS_STATUS` (`+0x1002014`) & Tracing Split `[VERIFIED-HW]`

Verified against the `t8132` `AVD v4` (`avd-version = 4`, `ads-present = 1`) bring-up sequence (`avd[0] = 0x3_a000_0000`, size `0x140_4000`):

- **Key `AVD v4` Wrapper, Cortex-M3 & ADS Register Offsets (Relative to `0x3_a000_0000`):**
  - `+0x1400014` (`0x3_a140_0014`): Wrapper idle control (`write32 = 1` exits idle); `+0x1400018`: wrapper clock-gate enable; `+0x140004c`: ADS/KPS clock-gate enable.
  - `+0x10a8008` (`0x3_a10a_8008`): M3 reset control (**`0xe` = hold M3 in reset**, **`0x0` = release reset / start M3**).
  - `+0x10a8098` (`0x3_a10a_8098`): M3 clock/boot control (`1` during reset hold); `+0x10a8010` / `+0x10a8048`: M3 ctrl/IRQ clear (`0`) prior to IMEM upload.
  - `+0x1080000..`: M3 instruction SRAM (`IMEM`, Thumb-2 vector table + firmware image uploaded word-by-word while `+0x10a8008 == 0xe`).
  - `+0x1094000..+0x109a168`: M3 data SRAM (`DMEM`) context window (`+0x109508c/+0x1095090` = Decode Queue R/W pointers; `+0x1096894/+0x1096898` = Output Queue R/W pointers), saved by host on power-down to idle.
  - **`+0x1002014` (`0x3_a100_2014`): `ADS_STATUS`** (Apple DRM Security sideband, paired with 64-bit `ADS_RTC` at `+0x1002044`/`+0x1002048`) — **NOT M3 boot ready!**
    - `bit 22` = `time` valid, `bit 21` = `chipID` valid, `bit 20` = `boardID` valid, `bit 19` = `ecID` valid.
    - The host polls `+0x1002014` for up to 500 × 10 ms = 5.0 s waiting for SEP-provisioned DRM bits (`bits [22:19]`). Without SEP/userspace provisioning (e.g., Stage 0), `+0x1002014` reads `0` and times out non-fatally; `ADS` is only required for FairPlay DRM content, not clear H.264/H.265/AV1 decode.
- **EL2 Tracing Split Rule:** Never arm `DOORBELL_DUMP` across the whole `avd[0]` window (`0x3_a000_0000 + 0x140_4000`):
  1. Bulk 4-byte writes to `IMEM` (`+0x1080000..+0x1094000`) and reads of `DMEM` (`+0x1094000..+0x10a0000`) flood trace rings and drop post-upload reset-release events (`+0x10a8008 = 0`).
  2. `dart-avd` (`0x3_a102_0000..0x3_a104_0000`) lies **inside** `avd[0]`; exclude `+0x1020000..+0x1040000` and bulk `IMEM`/`DMEM` from `DOORBELL_DUMP` watches so control-register transitions (`+0x10a8000..`, `+0x1070000..` PIODMA, `+0x1100000..`) capture losslessly.

### 9.8 Airtight Stage 1 Read-Only NVMe (`ANS3`) & `-s` SSV Root-Mount Contract (`t8132`, `xnu-12377`) `[VERIFIED-HW]` `[DT-VERIFIED]`

Verified directly against `IONVMeFamily` (`AppleANS3NVMeController`, `AppleEmbeddedNVMeController`, `AppleNVMeRequest`), `apfs.kext`, `xnu-12377`, and the live `t8132` ADT:

#### 9.8.1 ANS3 Linear Doorbell Mechanics & Why `SPTM table=6 ep=1` Alone Is Insufficient

1. **Exact BARs & Doorbell Offsets on `t8132` (`/arm-io/ans`):**
   - `reg[3]` (`main_bar`) = **`0x4_85cc_0000`** (`size = 0x60000`):
     - `+0x1000` (`0x4_85cc_1000`): standard legacy `ASQ` tail doorbell; `+0x1004`: `ACQ` head doorbell; `+0x1008`: legacy `IOSQ` tail doorbell; `+0x100c`: `IOCQ` head doorbell.
     - `+0x24908` (`0x4_85ce_4908`): `LINEAR_SQ_CTRL` (`bit 0 = 1` enables linear SQ mode; alternate `+0x2813c` is unused on `t8132`).
     - **`+0x2490c` (`0x4_85ce_490c`): `LINEAR_ASQ_DB`** (Admin SQ, `qid == 0`) — 32-bit write value = **`cid`** (`0..63`), indexing `ASQ_PA + cid * 64` (captured from `SPTM table=6 ep=4`).
     - **`+0x24910` (`0x4_85ce_4910`): `LINEAR_IOSQ_DB`** (I/O SQ, `qid != 0`) — 32-bit write value = **`cid`** (`0..63`), indexing `IOSQ_PA + cid * 64` (captured from `SPTM table=6 ep=6`).
     - `+0x28000` (`0x4_85ce_8000`): `NVMMU` (`+0x100` queue count, `+0x108` Admin TCB base, `+0x110` I/O TCB base, `+0x118` TCB invalidate, `+0x1120` TCB status).
   - `reg[9]` (`nvme-secure-bar` / `queue_bar`) = **`0x4_c5cc_0000`** (`size = 0x10000`, covers `+0x0000..+0xffff` only):
     - Holds `AQA (+0x24)`, `ASQ (+0x28)`, `ACQ (+0x30)`, `IOSQ (+0x1200)`, `IOCQ (+0x1208)`, `IOQA (+0x1210)` (written via `SPTM table=6 ep=4..7`), plus standard doorbells `+0x1000..+0x100c`.
   - **Stage-2 Hook Scope:** Hook **`0x4_85ce_4000`** (`0x4000`, `VALID = 0` L3 PTE) to intercept `LINEAR_SQ_CTRL` (`+0x908`), `LINEAR_ASQ_DB` (`+0x90c`), and `LINEAR_IOSQ_DB` (`+0x910`). Also guard legacy `+0x1000` (`ASQ_DB`) and `+0x1008` (`IOSQ_DB`) on both `0x4_85cc_0000` and `0x4_c5cc_0000` (passing through `+0x1004` `ACQ_HEAD` and `+0x100c` `IOCQ_HEAD`, and preventing writes that clear `LINEAR_SQ_CTRL` bit `0`).
2. **Three Verified Reasons `SPTM table=6 ep=1` Alone Cannot Guarantee Read-Only Safety:**
   - **Zero-DMA commands bypass `ep=1`:** `AppleANS3NVMeController::SubmitCommand` writes the 64-byte SQE directly to `ASQ_PA`/`IOSQ_PA` and rings `0x4_85ce_490c`/`0x4_85ce_4910` without calling `SPTM table=6 ep=1 (MAP_PAGES)` for zero-DMA commands (`Flush`, `Unmap`, `Format NVM`, `SecureErase`, `Neuralize`, `RollbackFWNamespace`, `DeleteFirmwareSlot`, etc.).
   - **`xnu-12377` ignores `ep=1`'s return code:** The kernel wrapper calling `SPTM table=6 ep=1` discards `x0` and unconditionally returns success (`0`) to `IONVMeFamily`, which immediately rings `LINEAR_IOSQ_DB` anyway.
   - **Software write-protection is bypassed on embedded ANS:** `AppleEmbeddedNVMeController::CheckWriteProtection()` overrides `IONVMeController::CheckWriteProtection()` to unconditionally clear the write-protected flag and return `0`.
   - **All 3 NAND Namespaces Must Be Guarded:** `/arm-io/ans/namespaces` exposes `nsid = 1` (user APFS container), `nsid = 2` (`AppleEmbeddedNVMeNVRAM` / `EAN` NVRAM shadow), and `nsid = 3` (`AppleNVMeFWNamespaceDevice` / FW shadow). The EL2 hardware doorbell filter MUST enforce read-only policy across **all** `nsid` values.

#### 9.8.2 Verified Strict Opcode Allowlist (`t8132` `IONVMeFamily`)

Apple's `IONVMeFamily` defines proprietary non-standard mutating opcodes (including I/O `0x80` `Unmap` and Admin `0xce` `SecureErase`, `0xd0` `Neuralize`, `0xe1` `WriteDescriptorTable`, `0xe2` `RollbackFWNamespace`), so EL2 MUST use a **strict allowlist** (not a denylist):

| Queue | Strictly Allowed Opcodes | Explicitly Blocked / Mutating Opcodes (Non-Exhaustive — Block Everything Else!) |
| :--- | :--- | :--- |
| **I/O SQ (`qid != 0`, `0x4_85ce_4910`)** | **`0x02` (`Read`) ONLY**. In `SPTM table=6 ep=1 (MAP_PAGES)`, APFS cache buffers often use bidirectional `kIODirectionOutIn` descriptors (`tcb[0x01] == 0x03 = DMA_FROM_DEVICE \| DMA_TO_DEVICE`) for genuine `Read (0x02)` commands! For `tcb[0x00] == 0x02` with `(tcb[0x01] & 1) != 0`, **clamp `tcb[0x01] = 0x01` (`DMA_FROM_DEVICE` ONLY, clearing `BIT(1)`)** instead of zeroing the TCB — hardware NVMMU still physically forbids `DMA_TO_DEVICE` (`H2F`) while `F2H` reads succeed cleanly. Reject/defang any non-`0x02` opcode or `tcb[0x01] == 0x02`. | `0x00` (`Flush`), `0x01` (`Write`), `0x04` (`Write Uncorrectable`), `0x05` (`Compare`), `0x08` (`Write Zeroes`), `0x09` (`Deallocate`/TRIM), **`0x80` (`Unmap`)**, `0x81` (`Reprioritize`), and all other opcodes. |
| **Admin SQ (`qid == 0`, `0x4_85ce_490c`)** | Standard read-only / queue setup: `0x00` (`Delete I/O SQ`), `0x01` (`Create I/O SQ`), `0x02` (`Get Log Page`), `0x04` (`Delete I/O CQ`), `0x05` (`Create I/O CQ`), `0x06` (`Identify`), `0x08` (`Abort`), `0x09` (`Set Features` **only when `CDW10` bit `31` `SV == 0`**, non-persistent volatile config), `0x0a` (`Get Features`), `0x0c` (`Async Event Request`).<br>Benign Apple vendor (allow only if observed & verified non-mutating): `0xc0` (`SetTime`), `0xc4` (`GetFEParams`), `0xc5` (`ReadDebugLog`/`V2`), `0xc8` (`IdentifyStorageDevice`), `0xe0` (`FreezeSQs`). | `0x10` (`Firmware Activate`), `0x11` (`Firmware/BFH Image Download`), `0x80` (`Format NVM`), `0x81` (`Security Send`), `0x84` (`Sanitize`), `0xc1` (`DeleteFirmwareSlot`), `0xc2` (`DebugServiceRead/Write` — shared opcode!), `0xc3` (`SetFEParams`), `0xc6` (`CreateNamespaces`), `0xc7` (`WriteDebugLog`/`V2`), `0xc9` (`BonfireTest`), `0xca` (`LoggerConfig*`), `0xcb` (`SetHostFWSize`), `0xcc` (`PrepareForShutdown` — log/gate), `0xcd` (`ScheduleBGTask`), **`0xce` (`SecureErase`)**, **`0xd0` (`Neuralize`)**, `0xd1` (`UpdateBFHParams`), `0xd8` (`Tunnel`), **`0xe1` (`WriteDescriptorTable`)**, **`0xe2` (`RollbackFWNamespace`)**, and any unknown opcode. |

#### 9.8.3 Zero-Desync Blocking Mechanism (Do NOT Synthesize CQEs Directly Into `IOCQ`/`ACQ`)

- **Why direct CQE synthesis fails:** Hardware ANS3 maintains an internal hidden `cq_tail` / `cq_phase` pointer. Writing a synthetic CQE directly into `IOCQ`/`ACQ` without hardware advancing its pointer causes the next real `Read` completion to overwrite or phase-desynchronize the CQ ring; conversely, swallowing the doorbell without any completion causes a 30–60 s driver timeout and controller reset.
- **Clean Zero-Desync In-Place SQE Defang:** When a doorbell write (`0x4_85ce_4910` or `0x4_85ce_490c`) references a disallowed `SQE[cid]`:
  1. Zero all 128 bytes of `TCB[cid]`, **then write a valid zero-DMA header matching the rewritten SQE** (`tcb[0x00] = rewritten_opcode`, `tcb[0x01] = 0x00` [both `DMA_FROM_DEVICE` bit 0 and `DMA_TO_DEVICE` bit 1 clear], **`tcb[0x02] = cid as u8`**, **`tcb[0x03] = (cid >> 8) as u8`**, `len = 0`, `prp1 = 0`, `prp2 = 0`, `dc civac` + `dsb sy`). **CRITICAL (ANS3 CoastGuard v2):** Leaving `TCB[cid]` all-zero wipes `tcb[0x02] = cid` to `0`, causing ANS3 hardware to post a CQE with **`cid = 0x0`** (`Illegal CID/index. (cid=0x0 index=0x0)`)!
  2. Rewrite `SQE[cid]` in DRAM (`dc civac` + `dsb sy`) BEFORE forwarding `cid` to the hardware doorbell:
     - **Default (all blocked writes/unmaps/destructive Admin):** Rewrite to a spec-defined, zero-DMA, non-mutating rejected command — **`Read (0x02)` with `nsid = 0` (`prp1 = 0, prp2 = 0, cdw10..15 = 0`, preserving `SQE[2..4] = cid`)** on I/O SQ, or **`Get Features (0x0a)` with invalid `fid = 0xfe`** on Admin SQ — then forward `cid` to the real hardware doorbell. Hardware ANS3 immediately returns a genuine NVMe error CQE for the exact `cid` (`Invalid Namespace or Format` `0x000b` / `Invalid Field in Command` `0x0002`, `DNR = 1`), advances its own `cq_tail`/`cq_phase`, and fires the real NVMe IRQ with **zero NAND mutation, zero DMA, and zero CQ desync**.
     - **Optional `Flush (0x00)` fallback:** Default to the same `nsid = 0` error rewrite first (`AppleEmbeddedNVMeController` logs `"Flush failed"` without hanging read-only mounts). Only if an `APFS` path strictly requires `Flush` to return `Success (0x00)`, rewrite `Flush` to a 1-block `Read (0x02)` of LBA `0` on `nsid = 1` into a dedicated EL2 discard 4 KiB page (`TCB[cid]` `tcb[0x00] = 0x02`, `tcb[0x01] = 0x01` `DMA_FROM_DEVICE`, `tcb[0x02] = cid`) so hardware returns `Success` with zero NAND write.
  3. **Admin `0xd8` (`Tunnel`) Subcommand Filtering & Zero-Touch Hardware-Success Defang (Required for `disk0` Attach!):**
     - `op = 0xd8` encodes `cdw10 = 1`, **`buf1_pa = ((u64)cdw12 << 32) | cdw11`** (4 KiB SART-mapped parameter block in DRAM, so `TCB.dma_flags == 0`), `buf2_pa = ((u64)cdw14 << 32) | cdw13`, `buf2_len = cdw15`. The 32-bit tunnel subcommand sits at **`*(u32*)(buf1_pa + 0x0c)`** (response status is checked by the host at **`*(u32*)(buf1_pa + 0x4c) == 0`**).
     - **Verified Boot Sequence & Policy (`buf1_pa` must lie inside valid guest DRAM):**
       - **Allow strictly read-only hardware queries:** **`0x38` (`GET_NAND_ID`, fatal if failed)**, **`0xba` (`NAND geom v2`, fatal if failed)**, and **`0x37` (`GET_NAND_GEOM`)**.
       - **Defang-to-Success (`Get Features (0x0a)` with standard mandatory `fid = 0x07` `Number of Queues`, zero-DMA, 100% read-only) for boot-asserted write-only telemetry/time subcommands:**
         - Immediately after `IdentifyNamespaces()`, `InitializeController()` asserts `kIOReturnSuccess` on **`0x06` (`SET_TIME`, `buf2 == NULL`)** before creating namespaces (and post-attach telemetry may issue `0x120` `SET_OS_BUILD_STR` / `0x121`, also `buf2 == NULL`).
         - Rewriting `SQE[cid]` to **`Get Features (0x0a)` with `cdw10 = 0x07`, `nsid = 0`, `prp1 = 0`, `prp2 = 0`, `cdw11..15 = 0`** (preserving `SQE[2..4] = cid`), setting valid zero-DMA `TCB[cid]` (`tcb[0x00] = 0x0a`, `tcb[0x01] = 0x00`, `tcb[0x02..0x03] = cid`), and clearing `*(u32*)(buf1_pa + 0x4c) = 0` (`dc civac` + `dsb sy`) causes ANS3 hardware to return a genuine **`Success (0x00)` CQE for `cid`** with **zero CQ desync and without ANS ever receiving `0x06`/`0x120`/`0x121`**.
       - **Defang-to-Error (`Get Features (0x0a)` with invalid `fid = 0xfe`) for all other/unknown `0xd8` subcommands** (e.g., `0x03`, `0x07`, `0x22`, `0x52`, `0x97`, or any unknown subcommand).
  4. Log every blocked/virtualized `(qid, cid, opcode, nsid, cdw10..12)` (and `0xd8` subcommand) to UART for full auditability.

#### 9.8.4 Stage 1 Read-Only `-s` Single-User SSV Root-Mount ADT & `EXTRADATA` Contract (`t8132`, `xnu-12377`)

When booting `Macintosh HD`'s `xnu-12377` from a separate stub volume's LocalPolicy under `-v -s`:

1. **`EXTRADATA` & `/chosen/memory-map/TrustCache`:**
   - `xnu-12377` panics if `/chosen/memory-map/TrustCache` is missing, has size != `16` bytes (`2 × u64 LE`), or sits outside the `EXTRADATA` range immediately below `kernel_vmin`.
   - Load `Macintosh HD`'s `StaticTrustCache` (raw `trst` blob extracted from its `im4p` in `Macintosh HD`'s Preboot volume) alongside the guest ADT inside `EXTRADATA` (covered by `papt[0]`), and update `/chosen/memory-map/TrustCache = [trustcache_pa, trustcache_size]`.
2. **Guest `/chosen` ADT Properties (Patch Only the In-RAM Guest Copy — Never NAND/NVRAM):**
   - Because `mBoot` booted from the stub volume, live `/chosen` carries the stub's UUIDs instead of `Macintosh HD`'s. Populate in the guest ADT copy:
     - `/chosen/boot-uuid`: 37-byte NUL-terminated ASCII UUID of `Macintosh HD`'s APFS System volume (also accepted via `boot-args` `rd=uuid boot-uuid=<UUID>`).
     - `/chosen/apfs-preboot-uuid`: 37-byte NUL-terminated ASCII UUID of `Macintosh HD`'s APFS Volume Group / Preboot directory.
     - `/chosen/root-snapshot-name`: NUL-terminated ASCII snapshot name (`com.apple.os.update-<64-hex>`, 85 bytes) of `Macintosh HD`'s sealed SSV snapshot (`apfs.kext` RELEASE refuses to boot the live writable filesystem of a sealed volume: `"Rooting from the live fs of a sealed volume is not allowed on a RELEASE build"`).
     - `/chosen/system-volume-auth-blob`: **208-byte (`0xd0`) SSV root-hash struct — STRICTLY REQUIRED on RELEASE `xnu-12377`!** `apfs.kext` panics during sealed root snapshot mount if absent or if `len != 208`. It contains **zero per-boot nonce, ECID, or signature** (100% static across boots of the same macOS build) and can be captured once read-only from a normal macOS boot's `IODeviceTree:/chosen`:
       - `+0x00` (`u32 LE`): `version` (`2`) — matched against APFS integrity metadata version
       - `+0x04` (`u32 LE`): `flags` (`0`)
       - `+0x08` (`u32 LE`): `hash_alg` (`1` = SHA-256) — matched against APFS integrity hash type
       - `+0x0c` (`u32 LE`): `digest_len` (`0x20` = 32 bytes)
       - `+0x10..+0x4f` (`64 B`): 4 KiB-block SHA-256 root hash (32 B matching `root-snapshot-name` hex, zero-padded to 64 B)
       - `+0x50..+0x8f` (`64 B`): 8 KiB-block SHA-256 root hash (selected when volume block-size flag `== 0x2000`, zero-padded to 64 B)
       - `+0x90..+0xcf` (`64 B`): 16 KiB-block SHA-256 root hash (selected when volume block-size flag `== 0x4000`, zero-padded to 64 B)
   - Leave `/chosen/root-matching` absent so `IOBSD` matches `boot-uuid-media` via `/chosen/boot-uuid`.
3. **Single-User Boot-Args & `serial=3` vs `serial=7` (`xnu-12377`):**
   - Verified `serial=` bitmask in `xnu-12377`: `bit 0 (1)` = serial output (`SERIALMODE_OUTPUT`), `bit 1 (2)` = serial input (`SERIALMODE_INPUT`), `bit 2 (4)` = synchronous UART drain (`drain_uart_sync`, logs a performance warning), `bit 3 (8)` = alternate serial mode (keep `0`).
   - XNU attaches `/dev/console` (interactive `-s` `/bin/sh` stdin/stdout) to the serial UART whenever `(serial & 3) == 3`. Use **`-v -s serial=3 serial-device-name=uart0`** (plus `cpus=2` during initial SMP bring-up) for clean interactive `/bin/sh` over `uart0` (or `serial=7` only when debugging an early crash where async UART buffering could drop trailing lines). Ensure guest `uart0` RX path (FIFO read / IRQ or `cngetc` poll) is plumbed for interactive shell input. `-s` stops in single-user `/bin/sh` with **only** the cryptographically sealed read-only SSV mounted on `/`, before `Data` volume mount, `launchd` daemons, or FileVault/SEP unlock — combining OS-level read-only SSV semantics with EL2 hardware `WRITE-BLOCK` across all 3 NAND namespaces.

#### 9.8.5 `rorgn` / `CTRR` (`S3_0_C11_C1_2`, `S3_0_C11_C1_3`) & `pid 1: init` -> `-s` `/bin/sh` Userspace Exec Contract (`t8132`, `xnu-12377`)

Verified directly against `xnu-12377`, the live `t8132` ADT, and ARMv9 SME/FGT architecture rules:

1. **`rorgn` / `CTRR` (`zalloc_ro_mut` `const memory` check in `pid 1: init`):**
   - **Exact Sysreg Formula in `xnu-12377`:** During boot (`rorgn range is %p-%p`), `xnu-12377` populates its `rorgn_begin` and `rorgn_end` globals from exactly two CTRR range registers (the only two CTRR-range sysreg reads in the entire kernelcache):
     - **`S3_0_C11_C1_2`** (`op0=3, op1=0, CRn=11, CRm=1, op2=2`) -> stored directly as **`rorgn_begin`** (physical start address).
     - **`S3_0_C11_C1_3`** (`op0=3, op1=0, CRn=11, CRm=1, op2=3`) -> XNU adds **`+ 0xfff`** (4 KiB minus 1) and stores as **`rorgn_end`** (inclusive physical byte end: `rorgn_end = S3_0_C11_C1_3 + 0xfff`).
   - **Why `zalloc_ro_mut` Panics Under EL2 on `t8132`:** `S3_0_C11_C1_2` and `S3_0_C11_C1_3` are **not trapped by `HCR_EL2.TIDCP` on M4 (`t8132`)** — EL1 `MRS` reads the **host firmware's** CTRR-locked physical bounds (the EL2 hypervisor stub's own iBoot-locked range, not the guest kernelcache's physical range). Inside `pid 1: init`, `zalloc_ro_mut` checks that any source pointer outside the RO zone map and current kernel stack satisfies `pa >= rorgn_begin && (pa + size) <= rorgn_end + 1`; a constant struct inside the guest kernelcache (`__PRELINK_TEXT` / `__DATA_CONST`) sits at a guest physical address outside the host stub's CTRR window and panics.
   - **Clean Architectural Fix (Zero Kernelcache Patching):** Patch **`/chosen/kernel-ctrr-to-be-enabled`** in the in-RAM guest ADT copy from its boot default `u32(1)` (`01 00 00 00`) to **`u32(0)`** (`00 00 00 00`, **exact 4-byte `u32 LE` length required**).
     - Verified behavior in `xnu-12377`: when `/chosen/kernel-ctrr-to-be-enabled` exists with `len == 4` and value `== 0`, XNU sets its internal `ctrr_disabled` flag (`bit 0 = 1`), which:
       1. Skips reading `S3_0_C11_C1_2` and `S3_0_C11_C1_3` completely (leaving `rorgn_begin = 0, rorgn_end = 0`), and
       2. Cleanly bypasses the `rorgn` physical-range check in `zalloc_ro_mut` and both `rorgn_contains` helpers (all remaining readers of the flag only gate optional DTrace SDT/FBT code-patching checks; zero negative side effects).
     - (Reference for hypothetical sysreg emulation or binary patching: `zalloc_ro_mut` also bypasses when `(rorgn_begin | rorgn_end) == 0`; otherwise valid guest values are `S3_0_C11_C1_2 = guest_ro_start_pa` covering `__TEXT`/`__PRELINK_TEXT`..`__TEXT_BOOT_EXEC` and `S3_0_C11_C1_3 = guest_ro_end_pa - 0x1000` so `+ 0xfff` produces inclusive `guest_ro_end_pa - 1`. Patching `/chosen/kernel-ctrr-to-be-enabled = u32(0)` is strictly preferred because it requires zero guest code modification.)

2. **Commpage Userspace Fallback Policy (CRITICAL — Verified Exact Offsets in `xnu-12377`):**
   - Track up to **2** physical frames retyped to **`SPTM_FRAME_XNU_COMMPAGE_RW` (`type = 29`)** during `SPTM dom=0 tbl=0 ep=1 (RETYPE)` (both the RO header commpage and the RW data commpage pass through type `29` before XNU populates them).
   - On the **first `SPTM dom=0 tbl=0 ep=10 (NEST_REGION)`** call (once XNU has populated the commpages and begins mapping the shared region for `pid 1`), apply the locked-M4 userspace policy once across all recorded type-`29` frames followed by `dsb sy`:
     - On the frame starting with the 15-byte ASCII magic `"commpage 64-bit"` (RO/header commpage):
       - **`+0x10`** (`u64`, `CPU_CAPS64`): clear bits `[29:28]` (`&= !(3u64 << 28)`) — disables EL0 AMX dispatch (`vDSP`/Accelerate would otherwise `SIGILL` on locked-out AMX).
       - **`+0x20`** (`u32`, `CPU_CAPS32`): clear bits `[29:28]` (`&= !(3u32 << 28)`).
       - **`+0xfe1`** (`u8`, RO mirror of `USER_TIMEBASE` in `xnu-12377`): write **`0`**.
     - On every recorded type-`29` frame (specifically `commpage_rw`):
       - **`+0x90`** (`u8`, `USER_TIMEBASE`): write **`0`** (XNU seeds `3`).
       - **`+0x91`** (`u8`, `CONT_HWCLOCK`): write **`0`** (XNU seeds `1`).
       - **`+0x10c`** (`u8`, `HW_TPRO`): write **`0`** (**CRITICAL!** XNU seeds `3` on `t8132`, instructing `dyld`/`libmalloc`/`libsystem_platform` to execute `MSR S3_6_C15_C1_5` [`SPRR_PERM_EL0`] directly from EL0; clearing `+0x10c` to `0` keeps EL0 on the standard non-TPRO path).

3. **ARMv9 SME / SME2 EL2 Un-Trapping (`t8132` M4 Only — Primary & All Secondary CPUs):**
   - M4 (`t8132`) advertises ARMv9 SME/SME2 (`ID_AA64PFR1_EL1.SME != 0`). Unless EL2 explicitly enables SME/ZA/`TPIDR2_EL0`/`SMPRI_EL1` for EL1/EL0 on every core, userspace (`dyld`/libc/Accelerate) traps to EL2 (`EC=0x1d` or `EC=0x18`):
     - **`CPTR_EL2`** (VHE `E2H=1` layout): set **`SMEN = 0b11`** (`bits [25:24]`), **`FPEN = 0b11`** (`bits [21:20]`), **`ZEN = 0b11`** (`bits [17:16]`).
     - **`SMCR_EL2`** (`S3_4_C1_C2_6`): set **`EZT0`** (`BIT(30)`) and **`LEN = 0xf`** (`bits [3:0]`).
     - **`HFGRTR_EL2`** (`S3_4_C1_C1_4`) and **`HFGWTR_EL2`** (`S3_4_C1_C1_5`) (when `ID_AA64MMFR0_EL1.FGT != 0`): set active-low trap-disable bits **`nTPIDR2_EL0`** (`BIT(55)`) and **`nSMPRI_EL1`** (`BIT(54)`) to **`1`**.
     - **`SMPRIMAP_EL2`** (`S3_4_C1_C2_5`): write **`0`**.

4. **First-Time Userspace `SPTM` (`dom=0 tbl=0`), `TXM` (`dom=2 tbl=0`) & EL0 Sysreg Checklist (`pid 1` -> `/sbin/launchd` -> `-s` `/bin/sh`):**
   - **`SURT` & `SWITCH_ROOT`:** `ep=41` (`SURT_ALLOC`) / `ep=42` (`SURT_FREE`) manage 128-byte subpage user roots inside `SPTM_FRAME_SUBPAGE (40)` frames (`root = (x0 & ~0x3fff) + x1 * 128`, `attr_index = x2`, `asid = x4`, zero 128 B + `dsb sy`). `ep=13` (`SWITCH_ROOT`) MUST resolve SURT roots before the frame table and write `TTBR0_EL12 = root | (asid << 48)` (or `TTBR1_EL12 = root` for `KERNEL_ROOT`), followed by `dsb sy; tlbi vmalle1is; dsb ish; isb`.
   - **`NEST_REGION` / `UNNEST_REGION` (`ep=10/11`) & `CONDEMN` (`ep=43/44`):** `ep=10` copies whole L2 entries (`l2_shift = 25` for 16 KiB, `21` for 4 KiB) from `shared_root` (`x1`) into `user_root` (`x0`) across `[start, start + (count << page_shift))` and fires the one-shot commpage policy patch; `ep=43/44` toggles `BIT(2)` on the L2 descriptor (and page-table walks MUST refuse to descend into entries with `BIT(2)` set).
   - **Pointer Signing (`ep=16/17/40`):** `ep=16/17` (`SIGN`/`AUTH_USER_POINTER`) return `x0` unmodified; `ep=40` (`BATCH_SIGN_USER_POINTER`) copies `x1` `u64` pointers from `pa(x0) + idx * 24` into `per_cpu_scratch[idx]` and returns `0`.
   - **`TXM` (`dom=2 tbl=0`) Policy Page & Return Matrix:** Ensure `txm_info_pa + 0x190 = txm_info_va` and **`txm_info_pa + 0x318 = 1`** (disables monitor code signing / enables developer mode), `TXM ep=2` returns `words[0]=txm_info_va, words[1]=txm_info_va+0x318, words[5]=txm_info_va` (`word_count=6`), `ep=12/35` returns `words[0]=1` (`word_count=1`), `ep=14/16/30/44` returns `code=8 (NOT_FOUND)`, `ep=7/11/17/22/24/34/38/41` returns `code=41 (NOT_SUPPORTED)`, `ep=46..51` returns `code=38 (NOT_PERMITTED)`, and every response record at `pa(x0 + 0x3c00)` (`0x58` B) is flushed via `dc civac` + `dsb sy`.
   - **EL0/EL1 Shadowed Impdef Sysregs (`EC=0x18` or `EC=0x3f -> AFSR1_EL2`):**
     - `S3_6_C15_C1_5` (`SPRR_PERM_EL0`, seed `0x2010_0020_3010_0000`), `S3_6_C15_C1_6` (`SPRR_PERM_EL1`, seed `0x2020_a506_f020_f0e0`), `S3_6_C15_C2_0` (`SPRR_UMPRR_EL1`, masked `& 0xffff_ffff`, seed `0`).
     - `S3_6_C15_C0_4` and `S3_6_C15_C0_5` (per-thread EL0-accessible impdef registers, 6 MSR + 1 MRS sites each in `xnu-12377`): per-CPU R/W shadow.
     - `S3_4_C15_C15_6` (`JCTL_EL0`), `S3_4_C15_C12_0`, `S3_1_C15_C13_4`: per-CPU R/W shadow; `S3_1_C15_C13_3`: read-only pass-through.
     - `S3_6_C15_C2_7` (`AMXIDR_EL1` -> RO `BIT(5)`), `S3_4_C15_C5_0` (`AMX_CTX_EL1`), `S3_4_C15_C1_4` (`AMX_CTL_EL1`), `S3_4_C15_C1_3` (`AMX_STATE_T`): per-CPU R/W shadow.
   - **Interactive `uart0` (`0x3_ad20_0000`) RX Plumbing for `-s` `/bin/sh`:** To accept interactive keyboard/host input into `/dev/console` (`# `), populate `URXH` (`+0x24`), set `UTRSTAT` (`+0x10`) `RXD` (`BIT(0)`) and `RXTO` (`BIT(9)` when `UCON` `RXMODE == IRQ` and `RXTO_ENA` is enabled), populate `UFSTAT` (`+0x18`) `RXCNT` (`bits [3:0]`, plus `RXFULL` `BIT(8)` when queued `> 15`), and drive the `uart0` AIC SW IRQ while `UTRSTAT & (TXTHRESH | RXTHRESH | RXTO) != 0` (handling W1C clears on `UTRSTAT` writes).

#### 9.8.6 AMFI, TXM TrustCache (`dom=2 tbl=0 ep=14`) & In-RAM SIP (`lp-sip0`) Contract (`t8132`, `xnu-12377`)

Verified directly against `AppleMobileFileIntegrity` (`AMFI`), `libTXM`, `csr_init`/`csr_check`, and `xnu-12377`:

1. **Why AMFI Rejects `/sbin/launchd` & `/usr/lib/dyld` Even With `/chosen/memory-map/TrustCache` Present:**
   - On TXM-enabled Apple Silicon (`t8132`, `xnu-12377`), XNU's in-kernel `static_trust_cache_runtime` pointer is `NULL`, so XNU's in-kernel static trustcache loader returns immediately without scanning `/chosen/memory-map/TrustCache`. Replacing `/chosen/memory-map/TrustCache` alone does **not** satisfy AMFI while TXM is stubbed.
   - Instead, AMFI validates platform binaries by invoking **`TXM dom=2 tbl=0 ep=14`** (`query_trust_cache`):
     - Input: `2` argument words (`type`, `cdhash_ptr`) in the TXM call frame; output: `2` response words (`words[0]`, `words[1]`) copied into a 16-byte `TrustCacheQueryToken_t` when `code == 0 (SUCCESS)`.
     - **CRITICAL `TrustCacheQueryToken_t` Pointer Contract:** `words[0]` is **not** an opaque handle — immediately after `ep=14` returns `code == 0`, AMFI dereferences **`*(u64*)(words[0] + 0x18)`** as a kernel-VA pointer to a parsed `TrustCache_t` module header (version `0..3`) and inspects entry flags/hash-type via `words[1]`. Returning fake `SUCCESS` with `words[0] = 0` from `ep=14` immediately panics with a kernel NULL dereference inside AMFI.
     - Therefore, an EL2 TXM stub without a full kernel-VA `TrustCache_t` runtime MUST keep **`ep=14`, `ep=16` (`unload_trust_cache`), `ep=30`, and `ep=44`** returning **`code = 8 (NOT_FOUND)`** (matching `§9.2`), and satisfy AMFI via the architectural SIP + `boot-args` path below.

2. **Exact `csr_init` / `csr_check(0x08)` Gate for `amfi_get_out_of_my_way=1` (`xnu-12377`):**
   - `AMFI` reads `amfi_get_out_of_my_way=1` (or `amfi=0x80`, which sets both `amfi_allow_any_signature = 1` and `amfi_get_out_of_my_way = 1`), `amfi_allow_any_signature=1` (`amfi=0x02`), and `cs_enforcement_disable=1` directly from `boot_args->CommandLine` (not filtered by `/chosen/allowed-boot-args` in XNU), **ONLY IF `csr_check(0x08)` returns `0` (`ALLOWED`)**:
     - `csr_check(mask)` reads `csr_active_config`: if `(csr_active_config & 0x11) != 0` (bit `0` `CSR_ALLOW_UNTRUSTED_KEXTS` or bit `4` `CSR_ALLOW_APPLE_INTERNAL`), it automatically grants bit `3` (`0x08` `CSR_ALLOW_KERNEL_DEBUGGER`); it returns `0` iff `(mask & ~effective_csr) == 0`.
     - When `amfi_get_out_of_my_way == 1` and `csr_check(0x08) == 0`, AMFI takes its early-accept fast path **before** `TXM ep=14` trustcache lookup (allowing `/sbin/launchd`, `/usr/lib/dyld`, `/bin/sh`, and all system dylibs with `CS_VALID`) **and** bypasses the `hook..execve()` kill for unsigned/ad-hoc binaries (so test tools under `/tmp` also run cleanly).
   - **Why `amfi_get_out_of_my_way=1` Alone Is Ignored on Stub Boots:** XNU's `csr_init` initializes `csr_active_config = 0` and populates it solely from:
     1. **`/chosen/asmb/lp-sip0`** — an **exact 8-byte (`u64 LE`)** property under the already-existing `/chosen/asmb` ADT node (XNU panics if `lp-sip0` exists with `len != 8`!). Its low 32 bits become `csr_active_config`. On a stub boot without SIP disabled in the stub's LocalPolicy, `lp-sip0` is absent so `csr_active_config` stays `0`.
     2. **`/chosen/internal-use-only-unit`** (4-byte `u32 LE` in `/chosen`, boot default `0`) and `/chosen/manifest-properties/iuos`: if `0` (or absent), `csr_init` clears bit `4` (`0x10`) of `csr_active_config`; if `!= 0` (and `lp-sip0` was absent), it sets bit `4` (`0x10`).
   - **Recommended Clean In-RAM Guest Configuration (Zero NAND / LocalPolicy / NVRAM Writes):**
     - **Guest ADT (in-RAM copy only):** Add **`/chosen/asmb/lp-sip0`** (`8` bytes `u64 LE` = **`0x0000_0000_0000_006f`** or **`0x0000_0000_0000_007f`** — standard `csrutil disable` bitmask; note `csr_init` clears bit `4` (`0x10`) unless `internal-use-only-unit != 0`, leaving `0x6f` which has both bit `0` (`0x01`) and bit `3` (`0x08`) set so `csr_check(0x08) == 0`!).
       - *(Zero-node-resize alternative: patching the already-present 4-byte `/chosen/internal-use-only-unit` from `u32(0)` to `u32(1)` in-place also sets bit `4` (`0x10`) and satisfies `csr_check(0x08) == 0`, though `/chosen/asmb/lp-sip0 = u64(0x6f)` is cleaner because it avoids flipping internal-unit checks elsewhere.)*
     - **Guest `boot-args`:** Append **`amfi_get_out_of_my_way=1 cs_enforcement_disable=1`** (plus **`aprr_jit=0`** — see `§9.8.7` below!).
     - Note: in `§9.8.5` commpage patching, verify both type-`29` frames (`commpage_ro` and `commpage_rw`) get `+0x90 = 0`, `+0x91 = 0`, `+0x10c = 0` (`HW_TPRO = 0`) and `+0x10`/`+0x20` AMX mask cleared whenever `"commpage 64-bit"` is present at offset `0`.

#### 9.8.7 `dyld` Hardware TPRO Contradiction (`brk #1` / `aprr_jit=0`), `MAP_PADDR_CONFLICT`, & EL0 PAC (`t8132`, `xnu-12377`)

Verified directly against `xnu-12377` and `arm64e` `/usr/lib/dyld`:

1. **Exact Root Cause of `dyld` `brk #1` (`esr1 = 0xf2000001`, `exit reason namespace 2 subcode 0x5`) After Commpage Patching:**
   - `xnu-12377` allocates and retypes **exactly 2** `SPTM_FRAME_XNU_COMMPAGE_RW` (`type = 29`) frames (`commpage_rw` mapped at `0x0000_000f_ffff_c000` and `commpage_ro` mapped at `0x0000_7fff_ffe0_0000`; both start with ASCII `"commpage 64-bit"`, while the other 2 commpage frames use types `30` and `31`). Tracking 2 type-`29` frames does **not** miss any commpage.
   - However, `xnu-12377` also keeps an internal `hw_tpro_enabled` global (default `= 1`), initialized via `PE_parse_boot_argn("aprr_jit", ...)`.
   - When `aprr_jit` remains `1` (its default) while EL2 patches `commpage_rw + 0x10c` (`0x0000_000f_ffff_c10c`) to `0`:
     1. `execve` sees `hw_tpro_enabled == 1`, sets `proc->p_tpro` / `pmap->tpro`, and passes **`dyld_hw_tpro=1`** in the `apple[]` auxiliary vector on `pid 1`'s stack.
     2. `/usr/lib/dyld` rebases its 5 writable segments (`__DATA_CONST`, 2× `__AUTH_CONST`, `__DATA`, `__DATA_DIRTY`), then enters `lsl::MemoryManager::MemoryManager()`, parses `dyld_hw_tpro` from `apple[]`, and sets `_tproEnabled = 1`.
     3. Immediately inside `lsl::MemoryManager::init()`, `dyld` reads `*(u8*)0x0000_000f_ffff_c10c` (`commpage_rw + 0x10c`). Seeing `0` when `_tproEnabled == 1` triggers an immediate invariant trap: **`brk #1` (`0xd4200020`, `esr1 = 0xf2000001`)**.
   - **Exact 1-Arg Architectural Fix:** Pass **`aprr_jit=0`** in guest **`boot-args`**.
     - Verified across all 12 readers in `xnu-12377`: `aprr_jit=0` sets `hw_tpro_enabled = 0` at boot, which simultaneously:
       1. Makes `commpage_populate` write `0` to `commpage_rw + 0x10c` (`HW_TPRO`), `+0xd0`, `+0xd8`, `+0x110`, `+0x118`;
       2. Prevents `execve` from setting `p_tpro` / `pmap->tpro` or passing `dyld_hw_tpro=1` in `apple[]`; and
       3. Keeps `dyld`, `libmalloc`, and `libsystem_platform` cleanly on the standard non-TPRO path with zero `brk #1` contradiction and zero EL0 `MSR S3_6_C15_C1_5` (`SPRR_PERM_EL0`) thrashing.
     - (Keep the `§9.8.5` commpage patch active as well so `CPU_CAPS64`/`CPU_CAPS32` AMX bits `[29:28]`, `USER_TIMEBASE` `+0x90`/`+0xfe1`, and `CONT_HWCLOCK` `+0x91` are still cleared.)

2. **`SPTM_MAP_PAGE` (`ep=2`) `MAP_PADDR_CONFLICT (6)` on COW Pages:**
   - Returning **`x0 = 6` (`SPTM_STATUS_MAP_PADDR_CONFLICT`)** without overwriting `slot` when `(old & 1) != 0` and `(old & desc_pa_mask) != (pte & desc_pa_mask)` is **100% expected and normal** during userspace COW (e.g., `dyld` rebasing its 5 read-only file-backed data pages into private writable copies).
   - **Required scratch contract before returning `6`:** `ep=2` MUST write **`scratch[0] = old_pte`** and **`scratch[1] = physmap_va(slot)`** followed by `dsb sy` before returning `6`, so XNU's `pmap` inspects the displaced PTE cleanly and issues the follow-up unmap/remap sequence.

3. **EL0 `arm64e` PAC & `SPTM` `ep=16/17/40` (`SIGN`/`AUTH`/`BATCH_SIGN_USER_POINTER`):**
   - Returning pointers **unmodified** (no-op signing) in `ep=16`, `ep=17`, and `ep=40` (copying each `u64` at `pa(x0) + idx * 24` unchanged into `per_cpu_scratch[idx]`) matches the working EL2 SPTM contract. Ensure `HCR_EL2.API = 1` and `HCR_EL2.APK = 1` remain set on all cores so hardware EL0/EL1 `PAC*`/`AUT*` instructions and `AP*Key_EL1` registers execute natively without trapping.

#### 9.8.8 `libignition` Cryptex1 Graft (`graftdmg: 80`) & Zero-TRIM NVMe `ONCS` Contract (`t8132`, `xnu-12377`)

Verified directly against `xnu-12377` (`com.apple.kernel`, `AppleImage4`, `apfs`, `IONVMeFamily`) and `arm64e` `/usr/lib/dyld` (`libignition`):

1. **Why `os.dmg` Must Graft Before `-s` `/bin/sh` Runs & Why `/dev/console` Echoed Input Without Executing:**
   - On macOS 26 (`xnu-12377`), `/System/Library/dyld/` does **not** exist on the sealed SSV (`Macintosh HD`); `dyld_shared_cache_arm64e` resides **exclusively** inside the `os.dmg` boot cryptex grafted at `/System/Volumes/Preboot/Cryptexes/OS` (firmlinked to `/System/Cryptexes/OS/System/Library/dyld/`). Both `/sbin/launchd` and `/bin/sh` dynamically link `/usr/lib/libSystem.B.dylib` from that shared cache.
   - `libignition` executes **inside `/usr/lib/dyld`** during `pid 1` startup *before* `launchd`'s `main()` runs. When `graftdmg` returns `80` (`EAUTH`), `libignition`'s fatal handler (when `initproc == 1`):
     1. Opens `/dev/console` (`O_WRONLY`), activating the kernel TTY canonical + `ECHO` line discipline;
     2. Attempts to record the ignition failure blob (`security.mac.img4.ignition_blob`); and
     3. Invokes `SYS_reboot` (`#0x37`, `howto = 0` `RB_AUTOBOOT`), triggering `kIOMessageSystemWillRestart` (`0xe0034150`) to `AppleANS2NVMeController` without ever mapping `dyld_shared_cache_arm64e`, entering `launchd::main()`, or spawning `/bin/sh`. Incoming UART bytes are therefore echoed verbatim by the kernel TTY line discipline while the system is stalled in restart/shutdown.

2. **Exact Fix for `graftdmg: 80` (`EAUTH`) with Zero NAND Writes — Two Verified Mechanisms:**
   - **Mechanism A (Recommended — Build-Agnostic, Zero Disk Reads / Zero Hardcoded Hashes, Pure In-RAM ADT):**
     - In `apfs.kext`, `handle_fsioc_graft` treats `AppleImage4`'s `ENOENT (2)` manifest-validation failure as **non-fatal** and continues into `apfs_graft` -> `authenticate_root_hash(vol_type = 4)` (RSR / Cryptex1 Graft).
     - `is_root_hash_authentication_required_osx(vol_type = 4)` calls **`csr_check(0x10)`** (`CSR_ALLOW_APPLE_INTERNAL`, bit 4). When `csr_check(0x10) == 0`, it logs `"RSR Graft, root hash authentication will be skipped"` and returns `false`, causing `authenticate_root_hash` to return **`0` (`SUCCESS`)** instead of `0x50` (`80 = EAUTH`).
     - **CRITICAL `csr_init` Invariant:** Setting bit 4 (`0x10`) in `/chosen/asmb/lp-sip0` alone is **not** sufficient because `csr_init` subsequently checks **`/chosen/internal-use-only-unit`** (4-byte `u32 LE` != 0) **OR** **`/chosen/manifest-properties/iuos`** (4-byte `u32 LE` != 0), and forcibly clears bit 4 (`csr_active_config &= ~0x10`) if **neither** is nonzero! (Likewise, `csr_init` drives bit 11 `0x800` `CSR_ALLOW_UNAUTHENTICATED_ROOT` solely from 4-byte `/chosen/asmb/lp-sip1 != 0`.)
     - Full kernelcache cross-reference confirms **`/chosen/manifest-properties/iuos`** is read **only** by `csr_init` (zero references in `AppleImage4` or any other kext; prefer it over `/chosen/internal-use-only-unit`, which `AppleImage4` also inspects).
     - **Required in-RAM guest ADT properties (zero NAND/LocalPolicy writes):**
       | ADT Path | Exact Size | Value (LE) | Effect |
       |---|---|---|---|
       | `/chosen/asmb/lp-sip0` | `8` bytes (`u64`) | `0x7f` | Sets `CSR_ALLOW_APPLE_INTERNAL` (`0x10`) alongside `0x6f` |
       | `/chosen/manifest-properties/iuos` | `4` bytes (`u32`) | `1` | Tells `csr_init` to **preserve** bit `0x10` in `csr_active_config` (`/chosen/manifest-properties` already exists in the ADT) |
       | `/chosen/asmb/lp-sip1` *(optional)* | `4` bytes (`u32`) | `1` | Also sets `CSR_ALLOW_UNAUTHENTICATED_ROOT` (`0x800`); not required for `vol_type=4` |
     - Result: `apfs_graft` succeeds with `0`, `os.dmg` grafts onto `/System/Volumes/Preboot/Cryptexes/OS` (`/System/Cryptexes/OS`), `dyld` maps `dyld_shared_cache_arm64e`, `libignition` finishes (`ignition sequence complete`), and `launchd` enters single-user mode (`Entering single-user mode.`) and spawns `/bin/sh`.
   - **Mechanism B (Cryptographic `AppleImage4` Chain Verification — Alternative):**
     - `AppleImage4` (`img4_expert_copy_data`, property ID `0x19` = `"cryptex1 manifest hash"`) reads **`/chosen/asmb/lp-spih`** (exact **48-byte** raw **`SHA-384`** digest of the selected `apticket.*.im4m` DER file: `apticket.<target>.im4m` in Reduced Security `lp-smb0 == 2`, or `apticket.<target>.<ECID>.im4m` in Full Security `lp-smb0 == 1`). `CHIP_CRYPTEX1_BOOT_AP_REDUCED` validates `CHAIN` against `lp-spih` with no SEP nonce required. Mechanism A is preferred for clean-room EL2 bring-up because it requires no pre-boot APFS/Preboot parsing or per-build digest updates.

3. **Zero-TRIM Suppression of the APFS `spaceman_scan_free_blocks` `op=0x9` Storm (Zero NAND Writes, Zero Extra Traps):**
   - Full `PE_parse_boot_argn` audit of `apfs.kext` (42 calls) and `IONVMeFamily` (31 calls) confirms **no `boot-arg` disables TRIM/Unmap**.
   - **Exact NVMe Capability Path (`IONVMeFamily`):**
     1. During controller probe, `IONVMeController::IssueSyncIdentify` executes NVMe Admin command **`Identify Controller`** (`qid = 0`, `op = 0x06`, `nsid = 0`, `cdw10 = 0x01` [`CNS = 1`], 4 KiB DMA `dir = 1` device->host) synchronously:
        - Maps the 4 KiB guest DMA page via **`SPTM tbl=6 ep=6`** (`NVME_MAP_PAGES_IN_TCB`, `qid = 0`),
        - Submits the Admin SQE via **`SPTM tbl=6 ep=8`** (`NVME_SET_SQ_ENTRY`, `qid = 0`),
        - Waits for ANS3 CQE completion, and
        - Calls **`SPTM tbl=6 ep=7`** (`NVME_UNMAP_PAGES_FROM_TCB`, `qid = 0`) **before returning**.
     2. Strictly **after** `IssueSyncIdentify` returns (i.e., strictly *after* `ep=7`), `IONVMeController::ProcessIdentifyController(buf)` (`vtable[+0xa10]`) loads the 16-bit little-endian **`ONCS`** (Optional NVM Command Support) field at **`buf + 0x208`** (byte offset `520`) and tests **bit 2 (`0x0004`, Dataset Management / TRIM)**:
        - If `(ONCS & 0x0004) != 0`, sets `this->fDatasetManagementSupported = 1` (`[this + 0x268]`).
        - If `(ONCS & 0x0004) == 0`, leaves `this->fDatasetManagementSupported = 0`.
     3. `IONVMeBlockStorageDevice::start()` calls `fProvider->IsDatasetManagementSupported()` (`vtable[+0x918]`, returning `[this + 0x268] & 1`). When `0`, it publishes **`"Unmap" = kOSBooleanFalse`** inside `"IOStorageFeatures"`, so **APFS never emits any `DKIOCUNMAP` / NVMe `op=0x9` TRIM commands** (dropping `434` TRIMs / `~5,200` error lines to **`0`** with zero trace-ring drops).
   - **Exact EL2 Implementation in `SPTM tbl=6` (Zero Extra Traps, Zero NAND Writes):**
     1. Maintain a small per-Admin-`cid` tracker (`qid == 0`): record the 4 KiB DMA page guest PA from `ep=6` (`NVME_MAP_PAGES_IN_TCB`, `qid == 0`, `dma == 1`, `cnt == 1`), and mark `is_identify_ctrl[cid] = true` when `ep=8` (`NVME_SET_SQ_ENTRY`, `qid == 0`, `op == 0x06`, `(cdw10 & 0xff) == 0x01`, `nsid == 0`) matches (check `ep=6` TCB opcode `0x06` as well so ordering between `ep=6` and `ep=8` never matters).
     2. Inside **`ep=7` (`NVME_UNMAP_PAGES_FROM_TCB`)** for that `qid == 0, cid` (after ANS3 DMA has populated the 4 KiB buffer and before `ProcessIdentifyController` executes): clear **bit 2** of the little-endian `u16` at **`buf_pa + 0x208`** (`*(u16*)(buf_pa + 0x208) &= !0x0004u16`), followed by `dsb sy`, and clear the tracker entry.
     3. **Belt-and-Suspenders Hardware Invariant:** Keep the existing hardware `NVME_RO_GUARD` 100% armed on all non-read I/O commands (`op != 0x02`, including `op = 0x09` if any caller ever bypasses `IOStorageFeatures`). Note that across an entire single-user boot through `Preboot` RW mount + `libignition`, `NVME_RO_GUARD` observed **0** NVMe `Write` (`op = 0x01`) commands (only `434` `op = 0x09` TRIMs and `2` harmless Admin vendor `op = 0xc2` commands).

4. **Single-User (`-s`) In-Process `VideoToolbox` Hardware `AVE` / `AVD` Execution Without `launchd` XPC:**
   - In `-s` single-user mode, `/System/Library/xpc/launchd.plist` is not loaded, so default out-of-process `VideoToolbox` XPC lookups (`com.apple.coremedia.videoencoder` and `com.apple.coremedia.videodecoder`) fail with `ESRCH (3)` / `-12903`.
   - **Zero-XPC / Zero-Entitlement In-Process ABI:** `VideoToolbox.framework` exports **`extern OSStatus VTApplyRestrictions(uint32_t mask);`** (no entitlements, no `launchd`, no `cfprefsd`):
     - **Bit `0` (`0x01`):** Sets the internal decoder in-process flag (`VTAreVideoDecodersRunningInProcess() == 1`), causing `VTDecompressionSessionCreate` to instantiate hardware `AVD` **in-process** (`UsingHardwareAcceleratedVideoDecoder = 1`, `UsingSandboxedVideoDecoder = 0`) without touching `com.apple.coremedia.videodecoder`.
     - **Bit `4` (`0x10`):** Sets the internal encoder in-process flag, causing `VTCompressionSessionCreate` to instantiate hardware `AVE` **in-process** (`UsingHardwareAcceleratedVideoEncoder = 1`) without touching `com.apple.coremedia.videoencoder`.
     - **Strict call-order invariant:** `VTApplyRestrictions(0x11)` **must** be invoked **before** any other `VideoToolbox` API (`VTCopyVideoEncoderList`, `VTIsHardwareDecodeSupported`, `VTCompressionSessionCreate`, `VTDecompressionSessionCreate`), because it rejects calls once the internal encoder or decoder registry has initialized.
     - Verified live with `task_set_bootstrap_port(mach_task_self(), MACH_PORT_NULL)` (zero `launchd` / zero XPC / zero entitlements): `VTApplyRestrictions(0x11)` returns `0` and both hardware H.264/HEVC `AVE` encode and H.264/HEVC/AV1 `AVD` decode execute 100% in-process directly against `AppleAVE2Driver` / `AppleAVD` IOKit user clients.
   - *(Secondary `CFPreferences` alternative: domain `com.apple.coremedia`, keys `VTEncodeServer = "never"` and `VTDecodeServer = "never"`; `VTApplyRestrictions(0x11)` is strictly preferred in `-s` mode because it requires no `cfprefsd`.)*

#### 9.8.9 Bare-Metal M4 (`t8132`) ANS3 NVMe Direct Bring-Up Contract (`[DT-VERIFIED]` `[COMMUNITY-RE]`)

Verified against live `t8132` ADT (`/arm-io/ans`, `/arm-io/sart-ans`, `/arm-io/pmgr`) and bare-metal ANS3 hardware contracts for direct OS bring-up without SPTM:

1. **128-Byte NVMMU TCB Layout (`0x80` bytes/tag, 64 tags `0..63`, 4 KiB-aligned — 16 KiB-aligned recommended):**
   - `+0x00` (`u8`): `opcode` — NVMe SQE opcode byte (`SQE byte 0`; `0` is also accepted on minimal polling paths, matching `SQE.opcode` is canonical).
   - `+0x01` (`u8`): `dma_flags` — **identical bit polarity on both ANS2 and ANS3**:
     - `bit 0` (`0x01`) = **`DMA_FROM_DEVICE`** (device-to-host Read / `Identify` / F2H),
     - `bit 1` (`0x02`) = **`DMA_TO_DEVICE`** (host-to-device Write / H2F),
     - `0x00` = zero-DMA command (`prp1 == 0`).
   - `+0x02` (`u8`, or `u16 LE` at `+0x02..+0x03`): `command_id` / `slot_id` = hardware tag (`0..63`, matching `SQE DW0[31:16]`). **Mandatory even for zero-DMA commands** (otherwise firmware posts completions with `cid = 0`).
   - `+0x04` (`u16 LE`, with `+0x06..+0x07` zero, i.e. zero-extended `u32` at `+0x04..+0x07`): `length` = **`SQE CDW12[15:0]`**:
     - For I/O `Read` / `Write`: **zero-based LBA block count (`nlb - 1`)** (`0` for a 1-block 4 KiB transfer, `31` for a 32-block 128 KiB transfer) — **NOT a byte count**.
     - For Admin commands (including 4 KiB `Identify`, `Create I/O CQ/SQ`, `Delete I/O CQ/SQ`): **`0`** (`cdw12 == 0`).
   - `+0x18` (`u64 LE`): `prp1` — first 4 KiB-aligned physical page address (or `0` for zero-DMA).
   - `+0x20` (`u64 LE`): `prp2` — `0` for 1-page transfer; 2nd page PA for 2-page transfer; 4 KiB-aligned PA of PRP list of remaining page PAs for `>= 3` pages.
   - `+0x08..+0x17`, `+0x28..+0x37`, `+0x38..+0x3f` (`aes_iv[8]`), `+0x40..+0x7f`: all zero for unencrypted transfers. Clean/sync TCB, SQE, and PRP list (`dc civac` + `dsb sy`) before ringing `LINEAR_ASQ_DB` / `LINEAR_IOSQ_DB`.

2. **Two NVMe BARs, `IOQA (+0x1210)` Encoding & Exact `t8132` Init Sequence:**
   - **BAR split on `t8132` (`/arm-io/ans` has `nvme-secure-bar`):**
     - `main_bar` = `reg[3]` = **`0x4_85cc_0000`** (`size = 0x60000`): `CC (+0x14)`, `CSTS (+0x1c)`, `ACQ/IOCQ` head doorbells (`+0x1004`/`+0x100c`), `BOOT_STATUS (+0x1300)`, `LINEAR_SQ_CTRL (+0x24908)`, `LINEAR_ASQ_DB (+0x2490c)`, `LINEAR_IOSQ_DB (+0x24910)`, and `NVMMU` (`+0x28100..+0x2915f`).
     - `queue_bar` = `reg[9]` = **`0x4_c5cc_0000`** (ADT `size = 0x10000`; hardware mirrors `+0x00000..+0x5ffff`, while queue base/attribute writes **must** target `reg[9]`): `AQA (+0x24)`, `ASQ (+0x28)`, `ACQ (+0x30)`, `IOSQ (+0x1200)`, `IOCQ (+0x1208)`, `IOQA (+0x1210)`.
     - Program all 64-bit base registers (`ASQ`, `ACQ`, `IOSQ`, `IOCQ`, `NVMMU_ASQ_TCB_BASE`, `NVMMU_IOSQ_TCB_BASE`) as `write32` low word (`+0`), then high word (`+4`), followed by `dsb sy`.
   - **`IOQA / MAX_PEND_CMDS_CTRL` (`queue_bar + 0x1210`) encoding:** **Zero-based** `((depth - 1) << 16) | (depth - 1)` = **`0x003f_003f`** for `depth = 64` (identical to `AQA`, not one-based `0x0040_0040`).
   - **Exact initialization order on `t8132` ANS3:**
     1. Boot ANS RTKit (`reg[0]`) with `sart-ans` configured; poll `main_bar + 0x1300` (`BOOT_STATUS`) == `0xde71_ce55`.
     2. Configure linear SQ & NVMMU **before** controller reset/enable:
        - `main_bar + 0x24908` (`LINEAR_SQ_CTRL`): read first; write `|= 1` **only if bit 0 is clear** (`[VERIFIED-HW]`: live `t8132` boots with `LINEAR_SQ_CTRL == 1` already set, and writing `1` again while bit 0 is set raises an async SError `ISR_EL1.A`!)
        - `queue_bar + 0x1210` (`IOQA`) = `((64 - 1) << 16) | (64 - 1)` (`0x003f_003f`)
        - `main_bar + 0x28100` (`NVMMU_NUM`) = `63` (`depth - 1`)
        - `main_bar + 0x28108` (`NVMMU_ASQ_TCB_BASE`) = `admin_tcb_pa` (`lo`, then `hi`)
        - `main_bar + 0x28110` (`NVMMU_IOSQ_TCB_BASE`) = `io_tcb_pa` (`lo`, then `hi`)
     3. Disable controller: clear `CC.EN` (`main_bar + 0x14`), poll `CSTS.RDY` (`main_bar + 0x1c` bit 0) == `0` (polling RTKit syslog during waits).
     4. Program Admin queues via `queue_bar` (`reg[9]`):
        - `queue_bar + 0x24` (`AQA`) = `0x003f_003f`
        - `queue_bar + 0x28` (`ASQ`) = `admin_sq_pa` (`lo`, then `hi`)
        - `queue_bar + 0x30` (`ACQ`) = `admin_cq_pa` (`lo`, then `hi`)
     5. Enable controller: write `CC` (`EN=1 | SHN=0 | MPS=0 | IOSQES=6 | IOCQES=4`, i.e. `0x0046_0001`), poll `CSTS.RDY == 1` (polling RTKit syslog during waits).
     6. **Issue standard NVMe Admin `Create I/O CQ (0x05)` + `Create I/O SQ (0x01)`** (still **required** on `t8132`):
        - `Create I/O CQ (0x05)`: `SQE.prp1 = io_cq_pa`, `cdw10 = ((64 - 1) << 16) | 1`, `cdw11 = 1` (contiguous).
        - `Create I/O SQ (0x01)`: `SQE.prp1 = io_sq_pa`, `cdw10 = ((64 - 1) << 16) | 1`, `cdw11 = (1 << 16) | 1` (`cqid = 1`, contiguous).
     7. **Mandatory `t8132` post-Create register mirror (before the first I/O command):** write `IOCQ` and `IOSQ` bases to `queue_bar` (`reg[9]`):
        - `queue_bar + 0x1208` (`IOCQ`) = `io_cq_pa` (`lo`, then `hi`)
        - `queue_bar + 0x1200` (`IOSQ`) = `io_sq_pa` (`lo`, then `hi`)
        - *(Skipping step 7 causes ANS3 firmware to fault on the first I/O command with `I/O SQ: 0x0 / I/O CQ: 0x0`.)*

3. **ANS3 Init, `UNKNOWN_CTRL`, `nvme-tl-wa` & `TCB_STAT` Retirement Quirks (`t8132`):**
   - `BOOT_STATUS` (`main_bar + 0x1300`) == `0xde71_ce55` is unchanged on `t8132`.
   - `UNKNOWN_CTRL` (`+0x24008`, `PRP_NULL_CHECK` bit 11): **not required on `t8132` ANS3** (1-page 4 KiB commands with `prp2 == 0` work without touching `+0x24008`; clear bit 11 only on M1–M3 ANS2).
   - **`nvme-tl-wa` is ABSENT on `t8132`:** verified live `/arm-io/ans` properties present are `nvme-linear-sq`, `nvme-secure-bar`, `nvme-queue-entries = 64`, `nvme-num-sl = 3`, `nvme-interrupt-idx = 4`; absent are `nvme-tl-wa`, `nvme-vdma-wa`, `nvme-prp-flush-wa`, `nvme-secure-reg-layout`, `nvme-ans-sha-present`. (For any SoC that advertises `nvme-tl-wa`: using `reg[10]`=`tl_mask`, `reg[11]`=`tl_control`, `reg[12]`=`tl_status`, `slots = nvme-num-sl`, whenever `dir = dma_flags & 3 != 0`, write `mask = ((dir&1)?0x800000:0)|((dir&2)?0x80:0)` to `tl_mask+0x4/+0xc`, `ctrl = ((dir&1)?0x400000:0)|((dir&2)?0x40:0)` to `tl_control+0x4`, poll `tl_status + slot*0x10000` for every slot until `(!(dir&1) || (st & 0xff)==0xff) && (!(dir&2) || (st & 0x7f0000)==0x7f0000)`, then restore `0x800080` to `tl_mask+0x4/+0xc` and `0x400040` to `tl_control+0x4`.)
   - **Exact TCB Retirement Order & `TCB_STAT` (`main_bar + 0x29120`, NOT `+0x28120`):**
     1. Zero all 128 bytes of `TCB[cid]` in RAM, clean/invalidate cache line(s), and issue `dsb sy` **before** invalidating.
     2. Write `cid` (`0..63`) to `NVMMU_TCB_INVAL` (`main_bar + 0x28118`) + `dsb sy`.
     3. Read `u32` at `main_bar + 0x29120 + (cid / 4) * 4` (4 slots × 5 bits packed per word) and verify **`((word >> ((cid % 4) * 5)) & 0xf) == 0`** (0 = retired cleanly; non-zero = active/fault; no W1C clear write required).

4. **ANS3 RTKit Boot, SARTv3, Apertures & PMGR (`t8132`):**
   - **ASC Mailbox (`reg[0] = 0x4_8160_0000`, `size = 0x88000`):** `compatible = "iop,ascwrap-v6"` -> uses `AscV6` mailbox at `reg[0] + 0x8000` (`0x4_8160_8000`: `A2I_CONTROL +0x110`, `I2A_CONTROL +0x114`, `A2I_SEND0/1 +0x800/+0x808`, `I2A_RECV0/1 +0x830/+0x838`) and `CPU_CONTROL` at `reg[0] + 0x44` (`RUN = bit 4 = 0x10`). Enable outbox (`I2A_CONTROL |= 1`) and ensure `CPU_CONTROL |= 0x10`.
   - **RTKit Endpoints:** **Only standard RTKit system endpoints (`0=MGMT`, `1=CRASHLOG`, `2=SYSLOG`, `3=DEBUG`, `4=IOREPORT`, `8=OSLOG`)** are needed before `BOOT_STATUS == 0xde71_ce55` — **no non-system app endpoints (`>= 0x20`)** are required.
     - Answer `MSG_BUFFER_REQUEST` for `CRASHLOG`/`SYSLOG`/`IOREPORT` with 16 KiB-aligned RAM inside a SART-allowed region.
     - Echo `IOREPORT` (`type = 0x8`, `0xc`) and `SYSLOG` (`type = 0x5`) messages back as ACKs, and keep polling RTKit during `CSTS.RDY` waits and command loops so the I2A mailbox FIFO never backs up.
     - `iop-ans-nub` advertises `running = 1` / `pre-loaded = 1` / `quiesced = true`; drive the standard RTKit v11/v12 wake (`IOP_PWR_STATE(PWR_INIT = 0x220)` -> `HELLO` -> `EPMAP` -> start system EPs -> `IOP_PWR_STATE_ACK(ON = 0x20)` -> `AP_PWR_STATE(ON = 0x20)`).
   - **SARTv3 (`/arm-io/sart-ans`):**
     - `reg[0] = 0x4_85c5_0000` (`size = 0xc000`), `sart-version = 3`, **`exclusive-bounds` ABSENT**: preserve all boot-populated (non-zero) slots; write `PADDR(i) = +0x40 + 4*i = pa >> 12`, **`SIZE(i) = +0x80 + 4*i = (len >> 12) - 1`** (inclusive 4 KiB page count), `CONFIG(i) = +0x00 + 4*i = 0xff`, `dsb sy`.
     - `reg[1] = 0x4_85d4_4000` (`size = 0x4000`, `power-canary-offset = 0`): write `0xabfedeed` once to `reg[1] + 0` before enabling the first OS SART slot.
     - `reg[2] = 0x4_85cc_0000` (`sart-power-reg-offset = 0x13e8`): power-management status register (no OS write needed for active bring-up).
     - Both RTKit shared buffers and NVMe queues/TCBs/DMA buffers must be covered by SARTv3 (a single contiguous 16 KiB-aligned arena mapped in one SARTv3 slot avoids exhausting the 16 entries).
   - **Extra Apertures & PMGR Domains:**
     - No extra `reg` aperture beyond `reg[0]` (ASC), `reg[3]` (`main_bar`), `reg[9]` (`queue_bar`), and `sart-ans` `reg[0..1]` is required (`reg[1] = 0x4_8105_0000` ASC companion, `reg[4] = 0x4_8300_0000` optional auto-idle permission at `+0x108`, `reg[10..12]` TL drain unused on `t8132`).
     - **PMGR ADT Pitfall on `t8132`:** `/arm-io/ans` encodes `clock-gates` and `power-gates` as **0-byte booleans** (not `u32` PMGR device-ID arrays; `clock-ids` holds `0x15f, 0x15e, 0x160`). The actual `/arm-io/pmgr` domains are:
       - `ps_ans` (`id = 0x94`, **`0x3_8070_0538`**) — **ALWAYS-ON (`apple,always-on`) — NEVER power-gate off** (powering off `ps_ans` triggers a hardware watchdog reset after a few minutes).
       - `ps_apcie_st` (`id = 0x95`, **`0x3_8070_0540`**, parent `ps_ans`).
       - `ps_apcie_sys_st` (`id = 0x96`, **`0x3_8070_0548`**, parents `ps_ans`, `ps_apcie_st`).
     - Confirm all three domains are powered active (`0xf0`) before MMIO access; on clean shutdown, delete I/O queues + `CC.SHN = 1` + `CC.EN = 0` + `rtkit_sleep` + optional PMGR reset pulse on `ANS`, never power-off `ps_ans`.








