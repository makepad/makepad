//! Clean-room Apple Silicon `AVD` (Apple Video Decoder) driver foundation (`M1..M5`).
//!
//! Written strictly against the factual Stage-A hardware specification in
//! `docs/hw-specs/apple-m4-ave-avd.md`:
//! - [`regs`]: PMGR `AVD_SYS` power-domain bring-up, `ARST` hard reset (`function-avd_reset`),
//!   FPAG clock-protection slice, and `dart-avd` multi-SID (`0=main`, `1=piodma`, `2=adsbuf`) setup;
//! - [`decoder`]: H.264 / HEVC / AV1 capability probing (`avd-version >= 4` -> AV1), fixed 16-slot
//!   DPB manager, PIODMA command ring buffer, and [`AvdDriver`] lifecycle;
//! - [`output`]: pictures from decode order to output order.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(any(test, feature = "avd-selftest"))]
pub mod bprobe;
pub mod decoder;
pub mod direct;
pub mod h264;
pub mod output;
pub mod protocol;
pub mod regs;

pub use decoder::{
    AvdCaps, AvdCodec, AvdDecodeJob, AvdDpbPool, AvdDriver, AvdDriverState, AvdPixelFormat,
    AvdSurface, MAX_DPB_SLOTS,
};
pub use direct::{
    build_h264_cmdbuf, direct_drain_axi, direct_idle, direct_init_avd_v4, direct_submit_words, direct_was_reset,
    AvdDirectResult, AvdDpbSlotDvas, AvdH264BufferLayout, AvdH264PicParams, AvdH264RefEntry,
    AvdH264ScalingLists, AvdH264SliceParams, AvdH264SliceType, AvdH264WeightEntry,
    AVD_CAPS_T8132, AVD_CH_AVP0, AVD_CH_HVP0, AVD_CH_OVP0, AVD_MCTL_RESET,
    AVD_VERSION_V4_T8132, AVD_VP_FIFO_BYTES,
};
pub use h264::{
    split_annex_b_nals, split_avcc_nals, AvdH264Parser, AvdH264Pps, AvdH264Sps,
    AvdSessionAddresses, NalSlice, ParsedSlice, PreparedH264Picture,
};
pub use output::AvdOutputQueue;
pub use protocol::{
    avd_hw_codec_id, avd_m3_job_cmd, init_avd_v4_hw, submit_avd_m3_job, write_avd_cmdlist,
    AVD_CMDLIST_MAGIC, AVD_M3_DMEM_QUEUE_BASE, AVD_M3_JOB_SLOT_STRIDE,
};
pub use regs::{
    init_avd_dart, init_avd_dart_direct, power_down_avd, power_up_and_reset_avd, AvdError,
    AvdStreamRole,
};
