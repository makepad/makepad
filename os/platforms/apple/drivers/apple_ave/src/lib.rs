//! Clean-room Apple Silicon `AVE` (Apple Video Encoder) driver foundation (`M1..M5`).
//!
//! Written strictly against the factual Stage-A hardware specification in
//! `docs/hw-specs/apple-m4-ave-avd.md`:
//! - [`regs`]: PMGR power-domain chain bring-up (`VENC_SYS -> VENC_DMA -> VENC_PIPE* -> VENC_ME*`),
//!   FPAG clock-protection slices, `dart-ave` SID/bypass/remap & pre-loaded `__TEXT`/`__DATA`
//!   firmware segment mapping, and 128-bit ASCv4/v6 mailbox I/O;
//! - [`rtkit`]: RTKit v12 boot handshake (`HELLO`, `EPMAP`, `STARTEP`, `IOP_PWR_STATE`,
//!   system buffer endpoints) plus a [`AveRtkitTransport`] trait so the kernel can bind its
//!   shared `apple_rtkit` driver;
//! - [`encoder`]: H.264 / H.265 session configuration (including low-latency DeskLink CBR mode),
//!   NV12 / P010 surface validation, and [`AveDriver`] bring-up state machine.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod encoder;
pub mod hevc;
pub mod protocol;
pub mod regs;
pub mod rtkit;

pub use encoder::{
    AveCodec, AveColorInfo, AveDriver, AveDriverState, AveEncodeJob, AvePixelFormat,
    AveRateControl, AveSessionConfig, AveSurface, AveThroughputMode,
};
pub use hevc::{
    ave_hevc_level, write_ave_hevc_vps_sps_pps_annexb, write_ave_process_hevc,
    write_ave_start_hevc, AveHevcParamSets, AveStartHevcLayout, HevcPictureOrder, AVE_CMD_PROCESS_HEVC_BYTES,
    AVE_CMD_PROCESS_HEVC_ZERO_BYTES, AVE_CMD_START_HEVC_BYTES, AVE_HEVC_BLOCK2_SHIFT,
    AVE_HEVC_LOG2_MAX_POC_LSB_MINUS4, AVE_HEVC_PPS_OFF, AVE_HEVC_RPS_EXT_OFF,
    AVE_HEVC_SLICE_HDR_BUF_BYTES, AVE_HEVC_SLICE_HDR_OFF, AVE_HEVC_SLICE_HDR_SLOTS,
    AVE_HEVC_SLICE_HDR_SLOT_STRIDE, AVE_HEVC_SLICE_HDR_TABLE_OFF, AVE_HEVC_SPS_OFF,
    AVE_HEVC_VPS_OFF,
};
pub use protocol::{
    ave_h264_level, boot_ave_firmware, boot_ave_firmware_diag, init_ave_core_qos,
    init_ave_fabric_qos, init_ave_stage1_config, parse_coded_header, read_u64_le,
    shutdown_ave_firmware, submit_ave_doorbell_and_wait, write_ave_channel_header,
    write_ave_cmd_header, write_ave_complete_cmd, write_ave_config_cmd, write_ave_encode_cmd,
    write_ave_h264_sps_pps_annexb, write_ave_h264_sps_pps_annexb_for_fps, write_ave_halt_cmd,
    write_ave_process_avc, write_ave_slice_header_suffix, write_ave_start_avc, write_u64_le,
    AveBootDiag, AveCodedFrameInfo, AveFwBootReply, AveIpcChannel, AveIpcEngine, AveIpcRxMsg,
    AveSessionBuffers, AveStage1Config, AveStartAvcBuffers, AveStartAvcLayout, AVE_BOOT_MAGIC,
    AVE_BS_SLOT_BYTES, AVE_CHIP_ID_T8132, AVE_CMD_CLOSE, AVE_CMD_COMPLETE, AVE_CMD_CONFIG,
    AVE_CMD_CONFIG_BYTES, AVE_CMD_FLUSH, AVE_CMD_HALT, AVE_CMD_HEADER_BYTES, AVE_CMD_OPEN,
    AVE_CMD_PROCESS_AVC, AVE_CMD_PROCESS_AVC_BYTES, AVE_CMD_START_AVC, AVE_CMD_START_AVC_BYTES,
    AVE_CMD_STOP, AVE_CODED_HEADER_BYTES, AVE_CODED_HEADER_RC_OFF, AVE_FW_HEAP_DEFAULT_BYTES,
    AVE_FW_LOG_BYTES, AVE_HDR_SLOT_BYTES, AVE_MCC_DSID_T8132, AVE_RC_FEEDBACK_BYTES,
    AVE_RING_HEAP_BYTES, AVE_RING_SLOT_STRIDE, AVE_STAGE1_DEV_ID_T8132, AVE_TIMESCALE_HZ,
};
pub use regs::{
    init_ave_dart, power_down_ave, power_up_ave, AscMailbox, AveError, MboxMsg,
    ASC_CPU_CONTROL, ASC_CPU_CONTROL_RUN, ASC_CPU_STATUS,
};
pub use rtkit::{AscRtkitSession, AveRtkitTransport, RtkitBootInfo};
