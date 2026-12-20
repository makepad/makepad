//! Clean-room Apple M4 (`apple,t8132`) AGX G16G GPU core driver (`HAL 200`, `AGX3B` ISA).
//!
//! Written against the Stage-A hardware specification in `docs/hw-specs/apple-m4-agx-g16g.md` and
//! `docs/hw-specs/apple-m4-t8132.md`, with descriptors and ISA encodings verified against Mesa
//! `src/asahi/` (`SPDX-License-Identifier: MIT`):
//! - [`regs`]: `sgx@0`, `gfx-asc` (ASCv6 mailbox, `IORVBAR`), `SAPT`, `FNDR`, UAT, PMGR, carveouts, `perf-states`;
//! - [`uat`]: 42-bit-per-root 16 KiB 3-level UAT page-table manager, `GPTBAT`, TLB invalidation, `TtbatSnapshot`;
//! - [`fw`]: `gfx-asc` RTKit v12 boot, `InitData` (`HAL 200`) and its baseline sub-structures, doorbells, quiesce;
//! - [`ring`]: data-master/device-control rings, firmware channel table and messages, register lists, SKU streams;
//! - [`desc`]: tile math and Mesa-exact `PBE`/`ZLS`/`ISP`, `TEXTURE`/`SAMPLER`, `PPP`/`VDM`/`USC`/`CDM` encoders;
//! - [`isa`]: AGX2/AGX3B shader ISA emitter, operand codecs, and verified milestone shaders;
//! - [`payload`]: ready-to-submit offline payload builders for G1a (`CDM`), G1b (`3D` clear), and G2 (`TexturedQuad`).
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod wire;

pub mod apple9;
pub mod desc;
pub mod fw;
pub mod isa;
pub mod payload;
pub mod regs;
pub mod ring;
pub mod uat;

pub use apple9::{
    build_apple9_clear_3d_pass, build_apple9_clear_3d_pass_at, build_apple9_compute_fill_cdm,
    build_apple9_compute_fill_cdm_at, build_apple9_hal_draw_pass, build_apple9_textured_quad_pass,
    build_apple9_wm_scene_pass,
    build_apple9_wm_scene_pass_with_hal, Apple9CompiledShader, Apple9HalDraw, Apple9WmDrawOp,
    Apple9WmScenePayload, DRAW_COLOR_PREMUL, PANEL_STRAIGHT, SPLASH_BACKDROP, SPLASH_BUTTON,
    SPLASH_CARD, SPLASH_CURSOR, SPLASH_PLASMA, SPLASH_ROTARY, SPLASH_SCOPE, SPLASH_SLIDER,
    SPLASH_TEXT, SPLASH_TOGGLE, TEXTURE_REPLACE,
};

pub use desc::{
    encode_groups, pack_rgb10a2, usc_addr_offset, AddressMode, BorderColor, CdmBlockType,
    CdmLaunchDesc, CdmMode, CdmStreamBuilder, CfBinding, CfBindingHeader, ChannelSwizzle,
    ChannelsFormat, CoefficientSource, CompareFunc, CrIspZlsPixels, CrPppControl, DescError,
    FilterMode, ImageMode, IndexSize, IspBackgroundDesc, LinearSurfaceTarget, MipFilterMode,
    ObjectType, PassType, PbeClearDescriptor, PbeDescriptor, PbeProbeConfig, PixelFormat,
    PolygonMode, PppCull, PppCull2, PppDepthBiasScissor, PppFragmentControl, PppFragmentFace,
    PppFragmentFace2, PppFragmentShader, PppHeaderFlags, PppOutputSelect, PppRegionClip,
    PppStateRecord, PppVaryingCounts, PppViewport, PrimitiveTopology, RenderTargetGeometry,
    ResourceCounts, SamplerDesc, SamplerStatesCount, ScissorDesc, ShadeModel, SurfaceLayout,
    Texture2dDesc, TextureDimension, TextureLayoutKind, TextureType, TileDims, UscSharedLayout,
    UscStreamBuilder, VdmBlockType, VdmStateDesc, VdmStreamBuilder, VisibilityMode, Winding,
    ZlsControlDesc, ZlsFormat, ZlsLoadOp, ZlsStoreOp, ZlsTiling, AGX_ZERO_PAGE_ADDRESS,
};
pub use fw::{
    decode_buffer_mgr_ctl_table, encode_dm_kick, encode_init_msg, is_init_ack, m4_43bit_levels,
    AgxHwDataShared1, AgxSession, AgxSessionState, BufferMgrCtlEntry, DataMaster, FwError,
    FwStatusBaseline, GfxRtkitTransport, GpuQueueStats3d, GpuQueueStatsTa, InitDataHeader,
    QuiesceDrainTarget, RegionBBaseline, RegionCBaseline, SharedRegionLayout, UatLevelInfo,
};
pub use isa::{
    build_bg_clear_shader, build_compute_fill_shader, build_eot_store_shader, build_solid_color_fs,
    build_textured_quad_fs, build_textured_quad_vs, decode_float_immediate, encode_float_immediate,
    tile_data_format, AgxDataFormat, AgxOp, AgxProgram, AluDst, AluReg, AluSrc, AluWidth, BitopOp,
    BlockImageStoreOp, ChannelMask, ConvertMode, ConvertOp, DeviceMemOp, Ffma32, FloatBinaryOp,
    FloatCond, FloatSrc, HalfReg, IaddOp, IfIcmp, ImadOp, IntegerCond, IsaError,
    IterInterpolation, IterOp, JmpExec, JmpExecCondition, LodMode, MemBase, MemIndex, PopExec, Reg,
    RegCacheHint, RoundMode, ShiftBitfieldKind, ShiftBitfieldOp, SpecialReg, StVaryOp,
    TextureSampleOp, TileMemOp, UniformReg,
};
pub use payload::{
    build_clear_3d_pass, build_compute_fill_cdm, build_textured_quad_pass, Clear3dPayload,
    ComputeFillPattern, ComputeFillPayload, PayloadError, TexturedQuadPayload,
};
pub use regs::{
    overlaps_reserved_agx_span, AgxMemError, AgxMmio, GfxAscIorvbar, GfxAscMailbox, PerfState,
    ReservedSpan, SgxRegs, UatMemory, GFX_HANDOFF_MAGIC, RESERVED_PHYS_SPANS, T8132_PERF_STATES,
};
pub use ring::{
    decode_reg_list, decode_sku_stream, encode_reg_list, is_stamp_reached, ChannelInfo,
    ChannelStateFields, DataMasterEntry, DataMasterRing, DeviceControlEntry, DeviceControlRing,
    FaultMsg, FlagMsg, FwChannelId, FwChannelMsg, FwControlStateFields, FwLogMsg, RegWrite,
    RingChannel, RingError, RingScratchAddrs, RingStateFields, RunCmdQueueData, RunCmdQueueMsg,
    Sku3dCommand, SkuEvent, SkuFastBlit, SkuRecord, SkuStreamEncoder, SkuTaCommand, SkuTimeStamp,
    StampTracker, CHANNEL_NAMES,
};
pub use uat::{
    decode_ttbat_entry, decode_ttbat_entry_with_mode, encode_l3_pte,
    encode_legacy_gart_pte_flags, encode_pte_flags, encode_table_desc, encode_ttbat_entry,
    encode_ttbat_entry_48bit, encode_ttbat_entry_with_mode, va_indices, TranslatedPage,
    TtbatAddrMode, TtbatSnapshot, UatError, UatMapFlags, UatMemType, UatProt, UatTableManager,
    VaSpace,
};

#[cfg(test)]
mod bringup_tests;
