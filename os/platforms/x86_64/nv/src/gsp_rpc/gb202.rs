//! R570 shared queues (doc_id nvidia.gb202-gsp). The channel owns doorbell
//! notification and keeps the allocation alive through teardown.
#![forbid(unsafe_code)]

use super::{
    element_checksum, le32, le64, RingMem, GSP_MSG_ELEM_HEADER_LEN, QH_WRITE_PTR,
    GSP_MAX_RPC_PAYLOAD_BYTES, VRPC_HEADER_VERSION_V3, VRPC_SIGNATURE,
};
use crate::gsp_boot::{gb202::boot::DmaRegion, PAGE};
use crate::regs::{
    NV_VGPU_MSG_FUNCTION_R570_CONTINUATION_RECORD as CONTINUATION,
    NV_VGPU_MSG_FUNCTION_R570_GSP_SET_SYSTEM_INFO as SYSTEM_INFO,
    NV_VGPU_MSG_FUNCTION_R570_SET_REGISTRY as REGISTRY,
};
use crate::NvError;
use std::ops::Range;
use std::sync::atomic::{fence, Ordering};

pub mod mmu_v3;
pub mod startup;
pub(crate) mod wire;

/// R570.144 object and GPU mapping ownership (nvidia.gb202-gsp r19).
pub mod rm {
    use super::{le32, wire};
    pub use super::wire::{ChannelMemory, ChannelParent, FIRST_HW_CHID, SCHEDULE_ENABLE, SCHEDULE_DISABLE, work_submit_token};
    pub(crate) use super::wire::MemoryList;
    use crate::gsp_boot::gb202::boot::resources::is_pri_invalid;
    use crate::gsp_rpc::{put32, put64, GspRpcChannel, RpcTransport};
    use crate::regs::*;
    use crate::{DmaBuf, NvError, NvTransport};

    const FIFO_GET_DEVICE_INFO_TABLE: u32 = 0x2080_1112;
    const NV_CE_GRCE_MASK: u32 = 0x0010_40d8;
    const ENTRY_BYTES: usize = 100;
    const TABLE_BYTES: usize = 12 + 32 * ENTRY_BYTES;
    const COPY0: u32 = 9;

    /// Only runlist IDs are needed. Never follow firmware-provided PRI bases.
    #[derive(Default)]
    struct CopyTopology {
        graphics: Option<u32>,
        copies: [Option<u32>; 10],
    }

    impl CopyTopology {
        fn read_page(&mut self, base: u32, reply: &[u8]) -> Result<Option<u32>, NvError> {
            if reply.len() != TABLE_BYTES || le32(reply, 0) != base {
                return Err(NvError::FirmwareBad("invalid R570 FIFO table page"));
            }
            let count = le32(reply, 4);
            let more = reply[8] != 0;
            if count > 32 || (more && count == 0) {
                return Err(NvError::FirmwareBad("invalid R570 FIFO entry count"));
            }
            for entry in reply[12..].chunks_exact(ENTRY_BYTES).take(count as usize) {
                let engine = le32(entry, 8);
                let slot = match engine {
                    1 => &mut self.graphics,
                    COPY0..=0x12 => &mut self.copies[(engine - COPY0) as usize],
                    _ => continue,
                };
                let id = le32(entry, 12);
                if id > 0x3fff || slot.is_some_and(|prev| prev != id) {
                    return Err(NvError::FirmwareBad("invalid or conflicting R570 FIFO runlist"));
                }
                *slot = Some(id);
            }
            if !more { return Ok(None); }
            base.checked_add(count).map(Some).ok_or(NvError::FirmwareBad("R570 FIFO index overflow"))
        }

        fn select(&self, engines: &[u8], mask: u32) -> Result<(u32, u32), NvError> {
            // Validate GET_ENGINES_V2 before walking its counted entries.
            wire::copy_engine(engines)?;
            let mut paired = None;
            for i in 0..le32(engines, 0) as usize {
                let engine = le32(engines, 4 + 4 * i);
                let Some(inst) = engine.checked_sub(COPY0) else { continue };
                let Some(&Some(id)) = self.copies.get(inst as usize) else { continue };
                if !is_pri_invalid(mask) && mask & (1 << inst) == 0 {
                    return Ok((engine, id));
                }
                // With a masked register only a shared GR0 runlist is verifiable.
                if Some(id) == self.graphics { paired.get_or_insert((engine, id)); }
            }
            paired.ok_or(NvError::FirmwareBad("no usable R570 async copy engine"))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn pinned_channel_flags_and_work_submit_token() {
            for (admin, flags, internal) in [(false, 0x0020_0100, 0x14), (true, 0x0020_0120, 0x15)] {
                let channel = Allocation::Channel {
                    memory: ChannelMemory { instance: 0x1000, userd: 0x2000, methods: 0x3000, method_bytes: 0x4000 },
                    ring_va: 0x241000, parent: ChannelParent::Device { device: 1, vaspace: 3 },
                    engine_type: 9, admin,
                };
                let (_, class, params) = channel.encode();
                assert_eq!((class, params.len()), (0xca6f, 368));
                assert_eq!((le32(&params, 0x14), le32(&params, 0xf4)), (flags, internal));
            }
            assert_eq!(work_submit_token(0, FIRST_HW_CHID), 0x4000_0001);
            assert_eq!(work_submit_token(0xc042, 0x1_e123), 0x4042_e123);
            assert_eq!(work_submit_token(u32::MAX, u32::MAX), 0x7fff_ffff);
        }

        #[test]
        fn choose_active_dedicated_copy_over_paired_grce_across_pages() {
            let mut topology = CopyTopology::default();
            let mut page = [0; 3212];
            page[4] = 32;
            page[8] = 1;
            page[12 + 8] = 9;
            page[12 + 12] = 7;
            page[12 + 3100 + 8] = 18;
            page[12 + 3100 + 12] = 42;
            assert_eq!(topology.read_page(0, &page), Ok(Some(32)));
            page[0] = 32;
            page[4] = 1;
            page[8] = 0;
            page[12 + 8] = 1;
            page[12 + 100 + 8] = 10; // stale
            assert_eq!(topology.read_page(32, &page), Ok(None));
            let mut engines = [0; 340];
            engines[0] = 3;
            engines[4] = 9;
            engines[8] = 10;
            engines[12] = 18;
            assert_eq!(topology.select(&engines, 1), Ok((18, 42)));
            for mask in [0x201, 0xbadf_5040, u32::MAX] {
                assert_eq!(topology.select(&engines, mask), Ok((9, 7)));
            }
            engines[0] = 2;
            assert_eq!(topology.select(&engines, 1), Ok((9, 7)));
            topology.graphics = Some(8);
            assert!(topology.select(&engines, 1).is_err());
            assert_eq!(topology.select(&engines, 0), Ok((9, 7)));
        }

        #[test]
        fn reject_malformed_fifo_pages_and_ambiguous_runlists() {
            let mut topology = CopyTopology::default();
            let mut page = [0; 3212];
            assert!(topology.read_page(0, &page[..3211]).is_err());
            assert!(topology.read_page(1, &page).is_err());
            page[8] = 1;
            for count in [0, 33] {
                page[4] = count;
                assert!(topology.read_page(0, &page).is_err());
            }
            page[4] = 1;
            page[..4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(topology.read_page(u32::MAX, &page).is_err());
            page[..4].fill(0);
            page[20] = 9;
            page[25] = 0x40;
            assert!(topology.read_page(0, &page).is_err());
            page[25] = 0;
            page[4] = 2;
            page[120] = 9;
            page[124] = 1;
            assert!(topology.read_page(0, &page).is_err());
        }
    }

    pub enum Allocation {
        Device {
            id: u32, client_share: u32, target_client: u32, target_device: u32, flags: u32,
            va_size: u64, va_start_internal: u64, va_limit_internal: u64, va_mode: u32,
        },
        Subdevice,
        Usermode,
        VaSpace { size: u64, base: u64, flags: u32 },
        ChannelGroup { error: u32, ecc_error: u32, vaspace: u32, engine_type: u32 },
        ContextShare { vaspace: u32 },
        Channel { memory: ChannelMemory, ring_va: u64, parent: ChannelParent, engine_type: u32, admin: bool },
        ChannelPinned { memory: ChannelMemory, ring_va: u64, parent: ChannelParent, engine_type: u32, hw_chid: u32, admin: bool },
        CopyEngine { engine_type: u32 },
        Nvenc { instance: u32, send_params: bool },
        Compute,
        ThreeD,
        DisplayCommon,
        DisplayRoot,
        DisplaySw,
    }

    impl Allocation {
        fn encode(self) -> (&'static str, u32, Vec<u8>) {
            let mut p = Vec::new();
            let (step, class) = match self {
                Self::Device { id, client_share, target_client, target_device, flags, va_size,
                    va_start_internal, va_limit_internal, va_mode } => {
                    for v in [id, client_share, target_client, target_device, flags, 0] { put32(&mut p, v); }
                    for v in [va_size, va_start_internal, va_limit_internal] { put64(&mut p, v); }
                    put32(&mut p, va_mode);
                    put32(&mut p, 0);
                    ("alloc_dev", NV01_DEVICE_0)
                }
                Self::Subdevice => {
                    put32(&mut p, 0);
                    ("alloc_subdev", NV20_SUBDEVICE_0)
                }
                Self::Usermode => ("alloc_usermode", BLACKWELL_USERMODE_A),
                Self::VaSpace { size, base, flags } => {
                    p.extend_from_slice(&wire::vaspace(size, base, flags));
                    ("alloc_vaspace", FERMI_VASPACE_A)
                }
                Self::ChannelGroup { error, ecc_error, vaspace, engine_type } => {
                    // The bare-metal caller is outside the vGPU plugin. Zero
                    // the caller flag and the three trailing padding bytes.
                    for v in [error, ecc_error, vaspace, engine_type, 0] { put32(&mut p, v); }
                    ("alloc_tsg", KEPLER_CHANNEL_GROUP_A)
                }
                Self::ContextShare { vaspace } => {
                    p.extend_from_slice(&wire::context_share(vaspace));
                    ("alloc_ctxshare", FERMI_CONTEXT_SHARE_A)
                }
                Self::Channel { memory, ring_va, parent, engine_type, admin } => {
                    p.extend_from_slice(&wire::channel(memory, ring_va, parent, engine_type, admin));
                    ("alloc_ch", BLACKWELL_CHANNEL_GPFIFO_B)
                }
                Self::ChannelPinned { memory, ring_va, parent, engine_type, hw_chid, admin } => {
                    p.extend_from_slice(&wire::channel_with_chid(memory, ring_va, parent, engine_type, hw_chid, admin));
                    ("alloc_ch", BLACKWELL_CHANNEL_GPFIFO_B)
                }
                Self::CopyEngine { engine_type } => {
                    put32(&mut p, 1);
                    put32(&mut p, engine_type);
                    ("alloc_ce", BLACKWELL_DMA_COPY_B)
                }
                Self::Nvenc { instance, send_params } => {
                    if send_params || instance != 0 {
                        put32(&mut p, 12);
                        put32(&mut p, 0);
                        put32(&mut p, instance);
                    }
                    ("alloc_nvenc", NV_CFB7_VIDEO_ENCODER)
                }
                Self::Compute => ("alloc_compute", BLACKWELL_COMPUTE_B),
                Self::ThreeD => ("alloc_3d", BLACKWELL_B),
                Self::DisplayCommon => ("alloc_disp_common", NV04_DISPLAY_COMMON),
                Self::DisplayRoot => ("alloc_disp_root", NVCA70_DISPLAY),
                Self::DisplaySw => ("alloc_disp_sw", NVC372_DISPLAY_SW),
            };
            (step, class, p)
        }
    }

    impl ChannelParent {
        pub fn handle(self) -> u32 {
            match self {
                Self::Device { device, .. } => device,
                Self::Group { group, .. } => group,
            }
        }
    }

    enum Resource {
        Object { parent: u32, handle: u32, class: u32 },
        PageDirectory { device: u32, vaspace: u32 },
    }

    /// Persistent RM ownership state for long-lived GB202 sessions.
    pub(crate) struct OwnedRm {
        client: u32,
        live: Vec<Resource>,
        selected_copy: Option<(u32, u32)>,
        scheduled: Vec<(u32, u32)>,
        pending: bool,
    }

    impl OwnedRm {
        pub(crate) fn new(client: u32) -> Self {
            Self { client, live: Vec::new(), selected_copy: None, scheduled: Vec::new(), pending: false }
        }

        pub(crate) fn with_rpc<'r, 'a, T: NvTransport, R>(
            &mut self,
            rpc: &'r mut GspRpcChannel<'a, T>,
            run: impl FnOnce(&mut Objects<'r, 'a, T>) -> Result<R, NvError>,
        ) -> Result<R, NvError> {
            let mut objects = Objects {
                rpc,
                client: self.client,
                live: core::mem::take(&mut self.live),
                selected_copy: self.selected_copy,
                scheduled: core::mem::take(&mut self.scheduled),
                pending: self.pending,
            };
            let result = run(&mut objects);
            self.live = objects.live;
            self.selected_copy = objects.selected_copy;
            self.scheduled = objects.scheduled;
            self.pending = objects.pending;
            result
        }

        pub(crate) fn release<'a, T: NvTransport>(&mut self, rpc: &mut GspRpcChannel<'a, T>) -> Result<(), NvError> {
            self.with_rpc(rpc, |rm| rm.release())
        }
    }

    pub struct Objects<'r, 'a, T: NvTransport> {
        rpc: &'r mut GspRpcChannel<'a, T>,
        client: u32,
        live: Vec<Resource>,
        selected_copy: Option<(u32, u32)>,
        scheduled: Vec<(u32, u32)>,
        pending: bool,
    }

    impl<'r, 'a, T: NvTransport> Objects<'r, 'a, T> {
        /// Disable scheduled channels or groups before releasing children. Attempt the
        /// remaining cleanup on an RM status error, retaining the first error.
        pub fn with_client<R>(
            rpc: &'r mut GspRpcChannel<'a, T>, client: u32,
            run: impl FnOnce(&mut Self) -> Result<R, NvError>,
        ) -> Result<R, NvError> {
            if rpc.abi() != &ABI_PROFILE_R570_144 {
                return Err(NvError::InvalidArg("GB202 objects require R570.144"));
            }
            let mut objects = Self { rpc, client, live: Vec::new(), selected_copy: None, scheduled: Vec::new(), pending: false };
            let result = run(&mut objects);
            let cleanup = objects.release();
            if let Err(e) = &cleanup {
                if let Some(log) = objects.rpc.log_sink { log(&format!("[nv-m1d] RM teardown failed ({e})")); }
            }
            let value = result?;
            cleanup?;
            Ok(value)
        }

        fn release(&mut self) -> Result<(), NvError> {
            let post_rc = self.rpc.rc_faulted;
            let prev_drain = self.rpc.teardown_drain;
            if post_rc {
                self.rpc.teardown_drain = true;
            }
            let out = self.release_inner(post_rc);
            self.rpc.teardown_drain = prev_drain;
            out
        }

        fn release_inner(&mut self, post_rc: bool) -> Result<(), NvError> {
            let mut result = Ok(());
            // A lost fence requires an acknowledged disable before freeing
            // backing or unbinding the PDB. Otherwise leave it pinned for UNLOAD.
            if self.pending && self.scheduled.is_empty() && !post_rc {
                return Err(NvError::GspTimeout("GB202 CE drain before free"));
            }
            while let Some((target, cmd)) = self.scheduled.pop() {
                match self.rpc.rm_control(self.client, target, cmd, &SCHEDULE_DISABLE) {
                    Ok(_) => {
                        if let Some(log) = self.rpc.log_sink {
                            log(&format!("[nv-m1d] disable ok target={target:#x} cmd={cmd:#x}"));
                        }
                    }
                    Err(err @ NvError::GspRpc { .. }) if post_rc => {
                        // After an engine Xid/RC event, GSP has already preempted and
                        // error-removed the channel; continue bottom-up FREE so mthdbufMem
                        // is unmapped before UNLOADING_GUEST_DRIVER (gb202-gsp r20).
                        if let Some(log) = self.rpc.log_sink {
                            log(&format!("[nv-enc] post-RC disable ignored target={target:#x} ({err})"));
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            while let Some(resource) = self.live.pop() {
                match resource {
                    Resource::Object { parent, handle, .. } => {
                        result = result.and(self.rpc.rm_free(self.client, parent, handle));
                    }
                    Resource::PageDirectory { device, vaspace } => {
                        // Never FREE a VA space if its directory may still be bound.
                        self.rpc.rm_control(self.client, device, NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY,
                            &wire::unset_page_directory(vaspace))?;
                        if let Some(log) = self.rpc.log_sink { log("[nv-m1d] unset_pdb ok"); }
                    }
                }
            }
            result
        }

        pub(crate) fn set_pending(&mut self, pending: bool) { self.pending = pending; }

        pub(crate) fn alloc_root(&mut self) -> Result<(), NvError> {
            if !self.live.is_empty() { return Err(NvError::InvalidArg("R570 root must be first")); }
            self.rpc.rm_alloc_root(self.client)?;
            self.live.push(Resource::Object { parent: 0, handle: self.client, class: NV01_ROOT });
            if let Some(log) = self.rpc.log_sink { log(&format!("[nv-m1d] alloc_root ok class={NV01_ROOT:#06x}")); }
            Ok(())
        }

        fn check_new(&self, handle: u32) -> Result<(), NvError> {
            if handle == 0 || handle == self.client || self.live.iter().any(|r| matches!(r, Resource::Object { handle: h, .. } if *h == handle)) {
                return Err(NvError::InvalidArg("invalid or duplicate GB202 child handle"));
            }
            Ok(())
        }

        pub fn alloc(&mut self, parent: u32, handle: u32, object: Allocation) -> Result<Vec<u8>, NvError> {
            self.check_new(handle)?;
            if matches!(&object,
                Allocation::Channel { parent: owner, .. } | Allocation::ChannelPinned { parent: owner, .. }
                if owner.handle() != parent
            ) {
                return Err(NvError::InvalidArg("GB202 channel parent mismatch"));
            }
            let (step, class, params) = object.encode();
            if class == BLACKWELL_CHANNEL_GPFIFO_B {
                if let Some(log) = self.rpc.log_sink {
                    let path = if le32(&params, 0x18) == 0 { "direct" } else { "grouped" };
                    log(&format!("[nv-m1d] alloc_ch path={path} parent={parent:#x} flags={:#010x} internalFlags={:#x}",
                        le32(&params, 0x14), le32(&params, 0xf4)));
                }
            }
            let reply = self.rpc.rm_alloc_step(step, self.client, parent, handle, class, &params)?;
            self.live.push(Resource::Object { parent, handle, class });
            if let Some(log) = self.rpc.log_sink { log(&format!("[nv-m1d] {step} ok handle={handle:#x} class={class:#06x}")); }
            Ok(reply)
        }

        pub(crate) fn control(&mut self, handle: u32, cmd: u32, params: &[u8]) -> Result<Vec<u8>, NvError> {
            self.rpc.rm_control(self.client, handle, cmd, params)
        }

        /// Bind a display channel pushbuffer via 0x20800a58 and allocate the
        /// corresponding NvDisplay 5.0 channel under `root`, tracking it for
        /// bottom-up FREE.
        pub(crate) fn alloc_display_channel(
            &mut self, subdevice: u32, root: u32, handle: u32, binding: crate::disp_gb202::DispChannelPushbuffer,
        ) -> Result<Vec<u8>, NvError> {
            use crate::disp_gb202::{DispChannel, DispChannelDmaAllocParams, DispChannelPushbuffer, CHANNEL_PUSHBUFFER};
            self.check_new(handle)?;
            let bind = binding.encode()?;
            let mut pio = [0u8; 16];
            let dma;
            let params: &[u8] = if let DispChannel::CursorImmediate(head) = binding.channel {
                pio[..4].copy_from_slice(&head.to_le_bytes());
                &pio
            } else {
                dma = DispChannelDmaAllocParams {
                    channel: binding.channel, h_object_buffer: 0, h_object_notify: 0,
                    offset: 0, flags: 0, pb_size: binding.pb_size,
                }.encode()?;
                &dma
            };
            let bind_reply = self.rpc.rm_control(self.client, subdevice, CHANNEL_PUSHBUFFER, &bind)?;
            if DispChannelPushbuffer::parse(&bind_reply).ok() != Some(binding) {
                if let Some(log) = self.rpc.log_sink {
                    log(&format!("[nv-m2] 0x20800a58 reply len={} bytes={bind_reply:02x?}", bind_reply.len()));
                }
                return Err(NvError::FirmwareBad("display pushbuffer reply mismatch"));
            }
            let class = binding.channel.class();
            let reply = self.rpc.rm_alloc_step("alloc_disp_ch", self.client, root, handle, class, params)?;
            self.live.push(Resource::Object { parent: root, handle, class });
            if let Some(log) = self.rpc.log_sink {
                log(&format!("[nv-m2] alloc_disp_ch ok handle={handle:#x} class={class:#06x} pb={:#x}", binding.physical_addr));
            }
            Ok(reply)
        }

        pub(crate) fn copy_engine(&mut self, subdevice: u32) -> Result<u32, NvError> {
            let engines = self.rpc.rm_control(self.client, subdevice, NV2080_CTRL_CMD_GPU_GET_ENGINES_V2, &[0; wire::ENGINES_BYTES])?;
            let mut topology = CopyTopology::default();
            let deadline = self.rpc.tx.monotonic_ns().saturating_add(u64::from(self.rpc.timeout_ms) * 1_000_000);
            let mut next = Some(0u32);
            while let Some(base) = next {
                if base != 0 && self.rpc.tx.monotonic_ns() >= deadline {
                    return Err(NvError::GspTimeout("R570 FIFO device enumeration"));
                }
                let mut params = [0; TABLE_BYTES];
                params[..4].copy_from_slice(&base.to_le_bytes());
                let reply = self.rpc.rm_control(self.client, subdevice, FIFO_GET_DEVICE_INFO_TABLE, &params)?;
                next = topology.read_page(base, &reply)?;
            }
            let mask = self.rpc.tx.bar0_read32(NV_CE_GRCE_MASK);
            let (engine, id) = topology.select(&engines, mask)?;
            self.selected_copy = Some((engine, id));
            if let Some(log) = self.rpc.log_sink {
                log(&format!("[nv-m1d] get_engines copy={engine:#x} runlist_id={id:#06x} grce_mask={mask:#010x}"));
            }
            Ok(engine)
        }

        /// Discovered NVENC FIFO descriptor from 0x20800170 + 0x20801112 + 0x20800179.
        pub(crate) fn nvenc_engines(&mut self, subdevice: u32) -> Result<Vec<(crate::nvenc_gb202::NvencEngine, u32, [u32; 16])>, NvError> {
            let engines_reply = self.rpc.rm_control(self.client, subdevice, NV2080_CTRL_CMD_GPU_GET_ENGINES_V2, &[0; wire::ENGINES_BYTES])?;
            let nvencs = crate::nvenc_gb202::discover_engines(&engines_reply)?;
            if nvencs.is_empty() {
                return Err(NvError::FirmwareBad("GB202 GET_ENGINES_V2 reports no NVENC engines"));
            }
            let mut fifo_info: Vec<(u32, u32, [u32; 16], String)> = Vec::new();
            let deadline = self.rpc.tx.monotonic_ns().saturating_add(u64::from(self.rpc.timeout_ms) * 1_000_000);
            let mut next = Some(0u32);
            while let Some(base) = next {
                if base != 0 && self.rpc.tx.monotonic_ns() >= deadline {
                    return Err(NvError::GspTimeout("R570 FIFO NVENC enumeration"));
                }
                let mut params = [0; TABLE_BYTES];
                params[..4].copy_from_slice(&base.to_le_bytes());
                let reply = self.rpc.rm_control(self.client, subdevice, FIFO_GET_DEVICE_INFO_TABLE, &params)?;
                if reply.len() != TABLE_BYTES || le32(&reply, 0) != base {
                    return Err(NvError::FirmwareBad("invalid R570 FIFO table page"));
                }
                let count = le32(&reply, 4);
                let more = reply[8] != 0;
                if count > 32 || (more && count == 0) {
                    return Err(NvError::FirmwareBad("invalid R570 FIFO entry count"));
                }
                for entry in reply[12..].chunks_exact(ENTRY_BYTES).take(count as usize) {
                    let rm_eng = le32(entry, 8);
                    let rl = le32(entry, 12);
                    if nvencs.iter().any(|n| wire::rm_engine_type_for_nvenc(n.instance()) == Some(rm_eng))
                        && rl <= 0x3fff
                    {
                        let data: [u32; 16] = core::array::from_fn(|i| le32(entry, i * 4));
                        let name_bytes = &entry[0x54..0x64];
                        let nul = name_bytes.iter().position(|&b| b == 0).unwrap_or(name_bytes.len());
                        let name = String::from_utf8_lossy(&name_bytes[..nul]).into_owned();
                        fifo_info.push((rm_eng, rl, data, name));
                    }
                }
                next = if more { base.checked_add(count) } else { None };
            }
            let mut out = Vec::with_capacity(nvencs.len());
            for nv in nvencs {
                let rm_eng = wire::rm_engine_type_for_nvenc(nv.instance())
                    .ok_or(NvError::FirmwareBad("GB202 unsupported NVENC instance"))?;
                let qparams = wire::runlist_query(nv.engine_type());
                let qreply = self.rpc.rm_control(self.client, subdevice, wire::RUNLIST_QUERY, &qparams)?;
                let qid = wire::runlist_id(&qreply)?;
                if qid > 0x3fff {
                    return Err(NvError::FirmwareBad("GB202 NVENC runlist query returned invalid runlist ID"));
                }
                let (_, fid, data, name) = fifo_info
                    .iter()
                    .find(|(e, _, _, _)| *e == rm_eng)
                    .ok_or(NvError::FirmwareBad("GB202 FIFO table omits NVENC RM engine"))?;
                if *fid != qid {
                    return Err(NvError::FirmwareBad("GB202 NVENC FIFO table vs 0x20800179 runlist mismatch"));
                }
                if let Some(log) = self.rpc.log_sink {
                    log(&format!(
                        "[nv-enc] nvenc name={name} eng={:#x} rm={rm_eng:#x} inst={} rl={qid:#06x} data={data:#x?}",
                        nv.engine_type(), nv.instance()
                    ));
                }
                out.push((nv, qid, *data));
            }
            Ok(out)
        }

        pub(crate) fn constructed_falcons(&mut self, subdevice: u32) -> Result<Vec<wire::ConstructedFalconInfo>, NvError> {
            let reply = self.rpc.rm_control(
                self.client, subdevice, NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO,
                &[0; wire::CONSTRUCTED_FALCON_INFO_BYTES],
            )?;
            let table = wire::parse_constructed_falcons(&reply)?;
            if let Some(log) = self.rpc.log_sink {
                log(&format!("[nv-enc] constructed_falcons count={}", table.len()));
                for (i, f) in table.iter().enumerate() {
                    log(&format!(
                        "[nv-enc] falcon[{i:02}] eng_desc={:#010x} ctx_attr={:#x} ctx_bytes={:#x} addr_sp={:#x} reg={:#010x}",
                        f.eng_desc, f.ctx_attr, f.ctx_buffer_size, f.addr_space_list, f.register_base
                    ));
                }
            }
            Ok(table)
        }

        pub(crate) fn promote_ctx(
            &mut self, subdevice: u32, engine_type: u32, chid: u32, channel: u32, virt_address: u64, size: u64,
        ) -> Result<(), NvError> {
            if !self.owns(channel, BLACKWELL_CHANNEL_GPFIFO_B) {
                return Err(NvError::InvalidArg("unknown GB202 channel for promote_ctx"));
            }
            let params = wire::promote_ctx(engine_type, self.client, chid, channel, virt_address, size);
            self.rpc.rm_control(self.client, subdevice, NV2080_CTRL_CMD_GPU_PROMOTE_CTX, &params)?;
            if let Some(log) = self.rpc.log_sink {
                log(&format!(
                    "[nv-enc] promote_ctx ok engine={engine_type:#x} chid={chid} channel={channel:#x} va={virt_address:#x} size={size:#x}"
                ));
            }
            Ok(())
        }

        pub(crate) fn promote_ctx_multi(
            &mut self, subdevice: u32, engine_type: u32, chid: u32, channel: u32,
            entries: &[wire::PromoteCtxEntry],
        ) -> Result<(), NvError> {
            if !self.owns(channel, BLACKWELL_CHANNEL_GPFIFO_B) {
                return Err(NvError::InvalidArg("unknown GB202 channel for promote_ctx_multi"));
            }
            let params = wire::promote_ctx_entries(engine_type, self.client, chid, channel, entries)?;
            self.rpc.rm_control(self.client, subdevice, NV2080_CTRL_CMD_GPU_PROMOTE_CTX, &params)?;
            if let Some(log) = self.rpc.log_sink {
                log(&format!(
                    "[nv-gr] promote_ctx_multi ok engine={engine_type:#x} chid={chid} channel={channel:#x} entries={}",
                    entries.len()
                ));
            }
            Ok(())
        }

        pub(crate) fn gr_ctxbuf_info(&mut self, subdevice: u32) -> Result<Vec<wire::GrCtxBufSpec>, NvError> {
            let reply = self.rpc.rm_control(
                self.client, subdevice, NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO,
                &[0; wire::GR_CTXBUF_INFO_BYTES],
            )?;
            wire::parse_gr_ctxbuf_info(&reply)
        }

        pub(crate) fn gr_topology(&mut self, subdevice: u32) -> Result<(u32, u32, u32), NvError> {
            let gpc_reply = self.rpc.rm_control(
                self.client, subdevice, NV2080_CTRL_CMD_GPU_GET_FERMI_GPC_INFO, &[0; 4],
            )?;
            if gpc_reply.len() < 4 {
                return Err(NvError::FirmwareBad("invalid R570 GPC info reply"));
            }
            let gpc_mask = le32(&gpc_reply, 0);
            let mut tpc_count = 0u32;
            for gpc_id in 0..32u32 {
                if (gpc_mask >> gpc_id) & 1 == 0 { continue; }
                let req = wire::tpc_info_req(gpc_id);
                let reply = self.rpc.rm_control(
                    self.client, subdevice, NV2080_CTRL_CMD_GPU_GET_FERMI_TPC_INFO, &req,
                )?;
                if reply.len() < 8 {
                    return Err(NvError::FirmwareBad("invalid R570 TPC info reply"));
                }
                tpc_count += le32(&reply, 4).count_ones();
            }
            let gpc_count = gpc_mask.count_ones();
            Ok((gpc_count, tpc_count, tpc_count * 2))
        }

        pub(crate) fn gr_runlist_id(&mut self, subdevice: u32) -> Result<u32, NvError> {
            let mut topology = CopyTopology::default();
            let deadline = self.rpc.tx.monotonic_ns().saturating_add(u64::from(self.rpc.timeout_ms) * 1_000_000);
            let mut next = Some(0u32);
            while let Some(base) = next {
                if base != 0 && self.rpc.tx.monotonic_ns() >= deadline {
                    return Err(NvError::GspTimeout("R570 FIFO GR0 enumeration"));
                }
                let mut params = [0; TABLE_BYTES];
                params[..4].copy_from_slice(&base.to_le_bytes());
                let reply = self.rpc.rm_control(self.client, subdevice, FIFO_GET_DEVICE_INFO_TABLE, &params)?;
                next = topology.read_page(base, &reply)?;
            }
            let fid = topology.graphics.ok_or(NvError::FirmwareBad("R570 FIFO table omits GR0"))?;
            let qparams = wire::runlist_query(NV2080_ENGINE_TYPE_GR0);
            let qreply = self.rpc.rm_control(self.client, subdevice, wire::RUNLIST_QUERY, &qparams)?;
            let qid = wire::runlist_id(&qreply)?;
            if fid != qid {
                return Err(NvError::FirmwareBad("R570 GR0 FIFO table vs 0x20800179 runlist mismatch"));
            }
            Ok(qid)
        }

        pub(crate) fn fault_method_buffer_size(&mut self, subdevice: u32) -> Result<u32, NvError> {
            let reply = self.rpc.rm_control(self.client, subdevice, NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE, &[0; 4])?;
            let size = u32::from_le_bytes(reply.try_into().map_err(|_| NvError::FirmwareBad("invalid GB202 method size reply"))?);
            if let Some(log) = self.rpc.log_sink { log(&format!("[nv-m1d] mthdbuf_size={size:#x}")); }
            Ok(size)
        }

        /// Include the live RPC queues when validating late DMA allocations.
        pub(crate) fn shared_dma(&self) -> Result<&DmaBuf<'a, T>, NvError> {
            match &self.rpc.transport {
                RpcTransport::R570 { shared, .. } => Ok(shared),
                _ => Err(NvError::InvalidArg("missing R570 shared DMA")),
            }
        }

        fn request_memory(
            &mut self, step: &str, device: u32, handle: u32, list: MemoryList, phys: u64, len: usize,
        ) -> Result<(), NvError> {
            self.check_new(handle)?;
            let p = wire::alloc_memory(self.client, device, handle, list, phys, len)?;
            self.rpc.rm_rpc(step, NV_VGPU_MSG_FUNCTION_ALLOC_MEMORY, &p, None)?;
            Ok(())
        }

        pub(crate) fn register_memory(
            &mut self, device: u32, handle: u32, list: MemoryList, phys: u64, len: usize,
        ) -> Result<(), NvError> {
            let step = match list {
                MemoryList::Framebuffer => "alloc_vram",
                MemoryList::System => "alloc_sysmem",
                MemoryList::SystemUncached => return Err(NvError::InvalidArg("invalid primary GB202 memory list")),
            };
            // Only a completed rejection establishes that the handle is free
            // for reuse. Never replay a timed-out or malformed exchange.
            let (step, list) = match self.request_memory(step, device, handle, list, phys, len) {
                Ok(()) => (step, list),
                Err(NvError::GspRpc { function: NV_VGPU_MSG_FUNCTION_ALLOC_MEMORY, status })
                    if status != NV_OK && matches!(list, MemoryList::System) => {
                    let retry = MemoryList::SystemUncached;
                    self.request_memory("alloc_sysmem_uncached", device, handle, retry, phys, len)?;
                    ("alloc_sysmem_uncached", retry)
                }
                Err(err) => return Err(err),
            };
            let (class, flags, _) = list.fields();
            self.live.push(Resource::Object { parent: device, handle, class });
            if let Some(log) = self.rpc.log_sink {
                log(&format!("[nv-m1d] {step} ok handle={handle:#x} class={class:#06x} flags={flags:#010x} bytes={len}"));
            }
            Ok(())
        }

        pub(crate) fn bind_vaspace(
            &mut self, device: u32, vaspace: u32, pgd: u64, mut bounds: (u64, u64),
        ) -> Result<(), NvError> {
            const EXTERNALLY_OWNED: u32 = 8;
            const RM_DEFAULT: (u64, u64) = (0, 0);
            let params = wire::set_page_directory(pgd, vaspace);
            loop {
                let (base, size) = bounds;
                self.alloc(device, vaspace, Allocation::VaSpace { size, base, flags: EXTERNALLY_OWNED })?;
                if let Some(log) = self.rpc.log_sink {
                    log(&format!("[nv-m1d] vaspace ok flags={EXTERNALLY_OWNED:#x} base={base:#x} size={size:#x}"));
                }
                // Arm UNSET before SET so a lost reply cannot lead to a
                // premature FREE. Only a definite rejection permits a retry.
                self.live.push(Resource::PageDirectory { device, vaspace });
                match self.rpc.rm_control(self.client, device, NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY, &params) {
                    Ok(_) => {
                        if let Some(log) = self.rpc.log_sink {
                            log(&format!("[nv-m1d] set_pdb ok pgd={pgd:#x} flags={:#x} bytes={}", wire::PDB_SYSMEM_COH, params.len()));
                        }
                        return Ok(());
                    }
                    Err(err @ NvError::GspRpc { function: NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL, status }) if status != NV_OK => {
                        self.live.pop(); // rejected SET
                        if bounds == RM_DEFAULT { return Err(err); }
                        if let Some(log) = self.rpc.log_sink {
                            log(&format!("[nv-m1d] set_pdb rejected status={status:#010x}, retry with RM default VA bounds"));
                        }
                        self.live.pop(); // consume the VA space even if FREE loses its reply
                        self.rpc.rm_free(self.client, device, vaspace)?;
                        bounds = RM_DEFAULT;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        fn owns(&self, target: u32, class: u32) -> bool {
            self.live.iter().any(|resource| matches!(resource, Resource::Object { handle, class: c, .. }
                if *handle == target && *c == class))
        }

        pub(crate) fn bind_channel(&mut self, channel: u32, engine_type: u32) -> Result<(), NvError> {
            if !self.owns(channel, BLACKWELL_CHANNEL_GPFIFO_B) {
                return Err(NvError::InvalidArg("unknown GB202 channel"));
            }
            let cmd = NVA06F_CTRL_CMD_BIND;
            self.rpc.rm_control(self.client, channel, cmd, &wire::bind(engine_type))?;
            if let Some(log) = self.rpc.log_sink {
                log(&format!("[nv-m1d] bind ok engine={engine_type:#x} target={channel:#x} cmd={cmd:#010x}"));
            }
            Ok(())
        }

        pub(crate) fn schedule(&mut self, target: u32) -> Result<(), NvError> {
            let cmd = if self.owns(target, BLACKWELL_CHANNEL_GPFIFO_B) {
                NVA06F_CTRL_CMD_GPFIFO_SCHEDULE
            } else if self.owns(target, KEPLER_CHANNEL_GROUP_A) {
                NVA06C_CTRL_CMD_GPFIFO_SCHEDULE
            } else {
                return Err(NvError::InvalidArg("unknown GB202 schedule target"));
            };
            if self.scheduled.contains(&(target, cmd)) {
                return Err(NvError::InvalidArg("already scheduled GB202 target"));
            }
            // A lost reply can leave the target enabled. Arm disable before publication.
            self.scheduled.push((target, cmd));
            if let Err(err) = self.rpc.rm_control(self.client, target, cmd, &SCHEDULE_ENABLE) {
                if matches!(err, NvError::GspRpc { function: NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL, status } if status != NV_OK) {
                    self.scheduled.pop();
                }
                return Err(err);
            }
            if let Some(log) = self.rpc.log_sink {
                log(&format!("[nv-m1d] schedule ok target={target:#x} cmd={cmd:#x} bytes={}", SCHEDULE_ENABLE.len()));
            }
            Ok(())
        }

        /// Drain published events while the channel and its backing are still live.
        /// The R570 receiver logs and rejects RC and MMU faults before returning an event.
        pub(crate) fn check_channel_events(&mut self) -> Result<(), NvError> {
            for _ in 0..crate::gsp_rpc::GSP_MAX_BUFFERED_EVENTS {
                let Some((function, payload)) = self.rpc.poll_event(0)? else { return Ok(()) };
                if function == NV_VGPU_MSG_EVENT_R570_GSP_RUN_CPU_SEQUENCER {
                    self.rpc.run_cpu_sequencer(&payload)?;
                }
            }
            Err(NvError::FirmwareBad("GB202 channel event flood"))
        }

        /// Roll back an unscheduled branch in child-first order. A lost FREE
        /// reply aborts reuse, and must never lead to a duplicate FREE.
        pub(crate) fn free_last(&mut self, parent: u32, handle: u32) -> Result<(), NvError> {
            if self.pending || self.scheduled.iter().any(|&(t, _)| t == handle)
                || !matches!(self.live.last(), Some(Resource::Object { parent: p, handle: h, .. })
                    if (*p, *h) == (parent, handle))
            {
                return Err(NvError::InvalidArg("unexpected GB202 rollback order"));
            }
            self.live.pop();
            self.rpc.rm_free(self.client, parent, handle)
        }

        /// Free a tracked object anywhere in `live` (used to tear down display
        /// channels cleanly ahead of full device shutdown).
        pub(crate) fn free_handle(&mut self, handle: u32) -> Result<(), NvError> {
            if self.scheduled.iter().any(|&(t, _)| t == handle) {
                return Err(NvError::InvalidArg("cannot free scheduled GB202 handle"));
            }
            let pos = self.live.iter().rposition(|r| matches!(r, Resource::Object { handle: h, .. } if *h == handle))
                .ok_or(NvError::InvalidArg("unknown GB202 handle to free"))?;
            let Resource::Object { parent, handle, .. } = self.live.remove(pos) else { unreachable!() };
            self.rpc.rm_free(self.client, parent, handle)
        }

        /// Unbind the most recently bound page directory (used to retire the
        /// temporary golden GR0 VASpace before opening the user GR0 channel).
        pub(crate) fn unset_pdb_last(&mut self, device: u32, vaspace: u32) -> Result<(), NvError> {
            if self.pending
                || !matches!(self.live.last(), Some(Resource::PageDirectory { device: d, vaspace: v })
                    if (*d, *v) == (device, vaspace))
            {
                return Err(NvError::InvalidArg("unexpected GB202 PDB unset order"));
            }
            self.rpc.rm_control(
                self.client, device, NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY,
                &wire::unset_page_directory(vaspace),
            )?;
            self.live.pop();
            Ok(())
        }

        pub(crate) fn runlist_id(&mut self, subdevice: u32, engine_type: u32) -> Result<u32, NvError> {
            let params = wire::runlist_query(engine_type);
            let reply = self.rpc.rm_control(self.client, subdevice, wire::RUNLIST_QUERY, &params)?;
            let id = wire::runlist_id(&reply)?;
            if self.selected_copy != Some((engine_type, id)) {
                return Err(NvError::FirmwareBad("R570 FIFO runlist mismatch"));
            }
            Ok(id)
        }
    }
}

const QUEUE_BYTES: usize = 64 * PAGE;
const SLOTS: usize = QUEUE_BYTES / PAGE - 1;
const COMMAND: usize = PAGE;
const STATUS: usize = COMMAND + QUEUE_BYTES;
const READ_PTR: usize = 32;
pub const SHARED_BYTES: usize = STATUS + QUEUE_BYTES;
pub const SYSTEM_INFO_BYTES: usize = 928;
const RPC_HEADER: usize = 32;
const PAYLOAD: usize = GSP_MSG_ELEM_HEADER_LEN + RPC_HEADER;
const MAX_SLOTS: usize = 16;
pub const MAX_PAYLOAD: usize = MAX_SLOTS * PAGE - PAYLOAD;
const REGISTRY_HEADER: usize = 8;
const REGISTRY_ENTRY: usize = 16;
const REGISTRY_TOO_LONG: NvError = NvError::InvalidArg("R570 registry requires continuation records");
const HEADER: [u32; 8] = [0, QUEUE_BYTES as u32, PAGE as u32, SLOTS as u32, 0, 1, READ_PTR as u32, PAGE as u32];

/// The payload borrows a private snapshot, so releasing slots cannot change it.
#[derive(Debug)]
pub struct Status<'a> {
    pub queue_sequence: u32,
    pub function: u32,
    pub result: u32,
    pub private_result: u32,
    pub rpc_sequence: u32,
    pub context: u32,
    pub payload: &'a [u8],
}

pub struct Queues<'a, M> {
    mem: &'a mut M,
    pub(super) state: R570QueueState,
}

/// Separate from the allocation so the channel can own both without self-references.
pub(super) struct R570QueueState {
    address: u64,
    pub(super) context: Option<u32>,
    tx_queue_seq: u32,
    tx_rpc_seq: u32,
    next_status: Option<u32>,
    frame: Vec<u8>,
    partial: Vec<u8>,
}

fn read(mem: &impl RingMem, offset: usize, bytes: &mut [u8]) -> Result<(), NvError> {
    mem.sync_range(offset, bytes.len())?;
    mem.read(offset, bytes).then_some(()).ok_or(NvError::FirmwareBad("R570 queue read failed"))
}

fn write(mem: &impl RingMem, offset: usize, bytes: &[u8]) -> Result<(), NvError> {
    mem.write(offset, bytes).then_some(()).ok_or(NvError::FirmwareBad("R570 queue write failed"))
}

fn publish(mem: &impl RingMem, field: usize, next: usize) -> Result<(), NvError> {
    fence(Ordering::Release);
    write(mem, COMMAND + field, &(next as u32).to_le_bytes())?;
    mem.sync_range(COMMAND + field, 4)
}

/// At most two spans in the ring, excluding its header page.
fn transfer(start: usize, len: usize, mut copy: impl FnMut(usize, Range<usize>) -> Result<(), NvError>) -> Result<(), NvError> {
    let first = ((SLOTS - start) * PAGE).min(len);
    copy((start + 1) * PAGE, 0..first)?;
    if first < len {
        copy(PAGE, first..len)?;
    }
    Ok(())
}

fn cursors(mem: &impl RingMem, queue: usize, opposite: usize) -> Result<(usize, usize), NvError> {
    let mut header = [0; 32];
    let mut consumed = [0; 4];
    mem.sync_range(queue, header.len())?;
    let (before, rest) = header.split_at_mut(QH_WRITE_PTR);
    let (producer, after) = rest.split_at_mut(4);
    // Sample the changing cursor as one aligned dword before the immutable geometry.
    if !mem.read(queue + QH_WRITE_PTR, producer) || !mem.read(queue, before) || !mem.read(queue + QH_WRITE_PTR + 4, after) {
        return Err(NvError::FirmwareBad("R570 queue header read failed"));
    }
    read(mem, opposite + READ_PTR, &mut consumed)?;
    fence(Ordering::Acquire);
    let producer = le32(&header, QH_WRITE_PTR) as usize;
    let consumer = u32::from_le_bytes(consumed) as usize;
    // The host can check for status before firmware has initialized its header.
    if queue == STATUS && header == [0; 32] && consumer == 0 {
        return Ok((0, 0));
    }
    for (i, expected) in HEADER.into_iter().enumerate() {
        if i * 4 != QH_WRITE_PTR && le32(&header, i * 4) != expected {
            return Err(NvError::FirmwareBad("unexpected R570 queue geometry"));
        }
    }
    if producer >= SLOTS || consumer >= SLOTS {
        return Err(NvError::FirmwareBad("invalid R570 queue cursor"));
    }
    Ok((producer, consumer))
}

fn validate_registry(bytes: &[u8]) -> Result<(), NvError> {
    let bad = NvError::InvalidArg("invalid R570 registry payload");
    if bytes.len() > MAX_PAYLOAD {
        return Err(REGISTRY_TOO_LONG);
    }
    if bytes.len() < REGISTRY_HEADER || le32(bytes, 0) as usize != bytes.len() {
        return Err(bad);
    }
    let entries = le32(bytes, 4) as usize;
    if entries > (bytes.len() - REGISTRY_HEADER) / REGISTRY_ENTRY {
        return Err(bad);
    }
    let data = REGISTRY_HEADER + entries * REGISTRY_ENTRY;
    // Shared names and suffixes need only one search for the final terminator.
    let last_nul = bytes.iter().rposition(|&b| b == 0).unwrap_or(0);
    for entry in bytes[REGISTRY_HEADER..data].chunks_exact(REGISTRY_ENTRY) {
        let name = le32(entry, 0) as usize;
        if name < data || name >= last_nul || bytes[name] == 0 {
            return Err(bad);
        }
        let length = le32(entry, 12) as usize;
        match entry[4] {
            1 if length == 4 => {}
            2 | 3 => {
                let start = le32(entry, 8) as usize;
                if start < data || start >= bytes.len() || length > bytes.len() - start {
                    return Err(bad);
                }
                if entry[4] == 3 && bytes[start..start + length].last() != Some(&0) {
                    return Err(bad);
                }
            }
            _ => return Err(bad),
        }
    }
    Ok(())
}

impl<'a, M: RingMem> Queues<'a, M> {
    /// Initialize a fresh, unpublished contiguous allocation, including the
    /// self-referential address list. Firmware owns the status header after handoff.
    pub fn initialize(mem: &'a mut M, shared: DmaRegion) -> Result<Self, NvError> {
        if shared.address == 0 || shared.address % PAGE as u64 != 0
            || shared.capacity < SHARED_BYTES as u64 || shared.address.checked_add(shared.capacity).is_none()
        {
            return Err(NvError::InvalidArg("invalid R570 queue DMA region"));
        }
        let mut page = [0; PAGE];
        for i in 0..SHARED_BYTES / PAGE {
            let addr = shared.address + (i * PAGE) as u64;
            page[i * 8..i * 8 + 8].copy_from_slice(&addr.to_le_bytes());
        }
        write(mem, 0, &page)?;
        page.fill(0);
        for (i, value) in HEADER.into_iter().enumerate() {
            page[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        write(mem, COMMAND, &page)?;
        page.fill(0);
        for offset in (COMMAND + PAGE..SHARED_BYTES).step_by(PAGE) {
            write(mem, offset, &page)?;
        }
        fence(Ordering::Release);
        let state = R570QueueState {
            address: shared.address, context: None, tx_queue_seq: 0, tx_rpc_seq: 0,
            next_status: None, frame: Vec::new(), partial: Vec::new(),
        };
        Ok(Self { mem, state })
    }

    /// Cold start with a DMEM stack and no profiler or power transition.
    pub fn rmargs(&self, gpu_instance: u32) -> [u8; PAGE] {
        self.state.rmargs(gpu_instance)
    }

    /// Publish system information and registry together before FMC launch.
    /// Full queues return false without exposing either record. The caller must
    /// supply actual platform data, including the context and registry keys.
    /// See [startup::PlatformInfo::serialize] and [startup::encode_registry].
    pub fn try_startup(&mut self, system: &[u8; SYSTEM_INFO_BYTES], registry: &[u8], context: u32) -> Result<bool, NvError> {
        if self.state.context.is_some() {
            return Err(NvError::InvalidArg("R570 startup already published"));
        }
        startup::validate_system(system)?;
        validate_registry(registry)?;
        let (producer, consumer) = cursors(self.mem, COMMAND, STATUS)?;
        let needed = 1 + (PAYLOAD + registry.len()).div_ceil(PAGE);
        if needed > (consumer + SLOTS - producer - 1) % SLOTS {
            return Ok(false);
        }
        let mut cursor = producer;
        for (sequence, function, payload) in [(0, SYSTEM_INFO, &system[..]), (1, REGISTRY, registry)] {
            let frame = Request { function, length: (RPC_HEADER + payload.len()) as u32, rpc_seq: 0, context, payload };
            cursor = self.state.write_frame(self.mem, cursor, sequence, frame)?;
        }
        publish(self.mem, QH_WRITE_PTR, cursor)?;
        self.state.tx_queue_seq = 2;
        self.state.context = Some(context);
        Ok(true)
    }

    pub fn try_push_element(&mut self, function: u32, rpc_len_incl_hdr: u32, rpc_seq: u32, context: u32, payload: &[u8]) -> Result<bool, NvError> {
        self.state.try_push_element(self.mem, Request { function, length: rpc_len_incl_hdr, rpc_seq, context, payload })
    }

    /// The caller can ring the doorbell on backpressure and must enforce its wait deadline.
    pub fn push_rpc_elements(&mut self, function: u32, payload: &[u8], context: u32, on_wait: impl FnMut() -> Result<(), NvError>) -> Result<(), NvError> {
        self.state.push_rpc_elements(self.mem, function, payload, context, on_wait)
    }

    /// Accept only self-contained status elements, without consuming a fragment.
    pub fn try_status_raw(&mut self) -> Result<Option<Status<'_>>, NvError> {
        self.state.try_status(self.mem, false, None)
    }

    pub fn try_status_reassembled(&mut self) -> Result<Option<Status<'_>>, NvError> {
        self.state.try_status(self.mem, true, None)
    }

    pub fn try_status(&mut self) -> Result<Option<Status<'_>>, NvError> {
        self.try_status_reassembled()
    }
}

#[derive(Clone, Copy)]
struct Request<'a> {
    function: u32,
    length: u32,
    rpc_seq: u32,
    context: u32,
    payload: &'a [u8],
}

enum ReadProgress {
    Empty,
    Partial,
    Complete,
}

impl R570QueueState {
    pub(super) fn rmargs(&self, gpu_instance: u32) -> [u8; PAGE] {
        let mut page = [0; PAGE];
        page[0..8].copy_from_slice(&self.address.to_le_bytes());
        page[8..12].copy_from_slice(&((SHARED_BYTES / PAGE) as u32).to_le_bytes());
        page[16..24].copy_from_slice(&(COMMAND as u64).to_le_bytes());
        page[24..32].copy_from_slice(&(STATUS as u64).to_le_bytes());
        page[44..48].copy_from_slice(&gpu_instance.to_le_bytes());
        page[48] = 1;
        page
    }

    pub(super) fn geometry(&self) -> (u64, u32, u64, u32) {
        let bytes = (SLOTS * PAGE) as u32;
        (self.address + COMMAND as u64, bytes, self.address + STATUS as u64, bytes)
    }

    pub(super) fn confirm_idle(&self, mem: &impl RingMem) -> Result<(), NvError> {
        let (producer, consumer) = cursors(mem, STATUS, COMMAND)?;
        if producer != consumer || !self.partial.is_empty() {
            return Err(NvError::FirmwareBad("R570 status traffic after shutdown"));
        }
        Ok(())
    }

    fn write_frame(&mut self, mem: &impl RingMem, cursor: usize, sequence: u32, req: Request<'_>) -> Result<usize, NvError> {
        let extent = PAYLOAD + req.payload.len();
        let count = extent.div_ceil(PAGE);
        self.frame.clear();
        self.frame.resize(count * PAGE, 0);
        let words = [
            sequence, count as u32, 0, VRPC_HEADER_VERSION_V3, VRPC_SIGNATURE,
            req.length, req.function, u32::MAX, u32::MAX, req.rpc_seq, req.context,
        ];
        for (dst, value) in self.frame[36..PAYLOAD].chunks_exact_mut(4).zip(words) {
            dst.copy_from_slice(&value.to_le_bytes());
        }
        self.frame[PAYLOAD..extent].copy_from_slice(req.payload);
        let sum = element_checksum(&self.frame[..extent]);
        self.frame[32..36].copy_from_slice(&sum.to_le_bytes());
        transfer(cursor, self.frame.len(), |offset, range| {
            let bytes = &self.frame[range];
            write(mem, COMMAND + offset, bytes)?;
            mem.sync_range(COMMAND + offset, bytes.len())
        })?;
        Ok((cursor + count) % SLOTS)
    }

    fn try_push_element(&mut self, mem: &impl RingMem, req: Request<'_>) -> Result<bool, NvError> {
        let length = req.length as usize;
        if self.context.is_none()
            || !(RPC_HEADER..=RPC_HEADER + GSP_MAX_RPC_PAYLOAD_BYTES).contains(&length)
            || req.payload.len() != (length - RPC_HEADER).min(MAX_PAYLOAD)
            || (req.function == CONTINUATION && (req.payload.is_empty() || length > RPC_HEADER + MAX_PAYLOAD))
        {
            return Err(NvError::InvalidArg("invalid R570 post-boot element"));
        }
        let (producer, consumer) = cursors(mem, COMMAND, STATUS)?;
        if (PAYLOAD + req.payload.len()).div_ceil(PAGE) > (consumer + SLOTS - producer - 1) % SLOTS {
            return Ok(false);
        }
        let next = self.write_frame(mem, producer, self.tx_queue_seq, req)?;
        publish(mem, QH_WRITE_PTR, next)?;
        self.tx_queue_seq = self.tx_queue_seq.wrapping_add(1);
        self.tx_rpc_seq = req.rpc_seq;
        Ok(true)
    }

    pub(super) fn push_rpc_elements(&mut self, mem: &impl RingMem, function: u32, payload: &[u8], context: u32, mut on_wait: impl FnMut() -> Result<(), NvError>) -> Result<(), NvError> {
        if function == CONTINUATION || payload.len() > GSP_MAX_RPC_PAYLOAD_BYTES {
            return Err(NvError::InvalidArg("invalid R570 request"));
        }
        let rpc_seq = self.tx_rpc_seq.wrapping_add(1);
        let mut offset = 0;
        loop {
            let end = (offset + MAX_PAYLOAD).min(payload.len());
            let chunk = &payload[offset..end];
            let req = Request {
                function: if offset == 0 { function } else { CONTINUATION },
                length: (RPC_HEADER + if offset == 0 { payload.len() } else { chunk.len() }) as u32,
                rpc_seq, context, payload: chunk,
            };
            while !self.try_push_element(mem, req)? {
                on_wait()?;
            }
            if end == payload.len() {
                return Ok(());
            }
            offset = end;
        }
    }

    pub(super) fn try_status(
        &mut self, mem: &impl RingMem, reassemble: bool, log_sink: Option<fn(&str)>,
    ) -> Result<Option<Status<'_>>, NvError> {
        if !reassemble && !self.partial.is_empty() {
            return Err(NvError::InvalidArg("R570 status reassembly in progress"));
        }
        loop {
            match self.read_frame(mem, reassemble, log_sink) {
                Ok(ReadProgress::Empty) => return Ok(None),
                Ok(ReadProgress::Partial) => continue,
                Ok(ReadProgress::Complete) => break,
                Err(err) => {
                    self.partial.clear();
                    return Err(err);
                }
            }
        }
        let frame = &self.frame;
        Ok(Some(Status {
            queue_sequence: le32(frame, 36),
            function: le32(frame, 60),
            result: le32(frame, 64),
            private_result: le32(frame, 68),
            rpc_sequence: le32(frame, 72),
            context: le32(frame, 76),
            payload: &frame[PAYLOAD..],
        }))
    }

    /// Only release a frame after checking its full extent and its relationship
    /// to the current RPC. Each continuation must move towards the declared limit.
    fn read_frame(
        &mut self, mem: &impl RingMem, reassemble: bool, log_sink: Option<fn(&str)>,
    ) -> Result<ReadProgress, NvError> {
        let (producer, consumer) = cursors(mem, STATUS, COMMAND)?;
        if producer == consumer {
            return Ok(ReadProgress::Empty);
        }
        self.frame.resize(PAGE, 0);
        read(mem, STATUS + (consumer + 1) * PAGE, &mut self.frame)?;
        let count = le32(&self.frame, 40) as usize;
        let available = (producer + SLOTS - consumer) % SLOTS;
        let published = (1..=MAX_SLOTS).contains(&count) && count <= available;
        if published && count > 1 {
            self.frame.resize(count * PAGE, 0);
            let rest = &mut self.frame[PAGE..];
            transfer((consumer + 1) % SLOTS, rest.len(), |offset, range| read(mem, STATUS + offset, &mut rest[range]))?;
        }
        let frame = &self.frame;
        let length = le32(frame, 56) as usize;
        let sequence = le32(frame, 36);
        let limit = if reassemble { GSP_MAX_RPC_PAYLOAD_BYTES } else { MAX_PAYLOAD };
        // nvidia.gb202-gsp r6. The first fragment can declare the entire RPC.
        // Only bytes in this element participate in the XOR. A reused slot
        // can still contain an older payload beyond the last byte.
        let extent = GSP_MSG_ELEM_HEADER_LEN + length.min(RPC_HEADER + MAX_PAYLOAD);
        let sum_extent = frame.get(..extent).map(element_checksum);
        let reject = |reason| {
            if let Some(log) = log_sink {
                let expected = self.next_status.map_or_else(|| "any".to_owned(), |seq| seq.to_string());
                let sum = sum_extent.map_or_else(|| "unavailable".to_owned(), |s| format!("{s:#010x}"));
                log(&format!("[nv] {reason} seq={sequence} expected={expected} count={count} avail={available} len={length} extent={extent} \
                    ver={:#010x} sig={:#010x} func={:#x} res={:#010x} flags={:#x} sum_extent={sum}",
                    le32(frame, 48), le32(frame, 52), le32(frame, 60), le32(frame, 64), le32(frame, 44)));
            }
            NvError::FirmwareBad(reason)
        };
        if !published {
            return Err(reject("invalid or incomplete R570 status extent"));
        }
        if !(RPC_HEADER..=RPC_HEADER + limit).contains(&length)
            || extent.div_ceil(PAGE) != count
            || le32(frame, 48) != VRPC_HEADER_VERSION_V3 || le32(frame, 52) != VRPC_SIGNATURE
            || frame[..32] != [0; 32] || le32(frame, 44) != 0 || sum_extent != Some(0)
            || self.next_status.is_some_and(|expected| expected != sequence)
        {
            return Err(reject("invalid R570 status frame"));
        }
        let continuation = le32(frame, 60) == CONTINUATION;
        if continuation == self.partial.is_empty() {
            return Err(reject("unexpected R570 continuation or interrupted RPC"));
        }
        if continuation {
            let total = GSP_MSG_ELEM_HEADER_LEN + le32(&self.partial, 56) as usize;
            if length == RPC_HEADER || length > RPC_HEADER + MAX_PAYLOAD
                || self.partial.len() + length - RPC_HEADER > total
                || frame[72..80] != self.partial[72..80]
            {
                return Err(reject("invalid R570 continuation length, sequence or context"));
            }
        }
        publish(mem, READ_PTR, (consumer + count) % SLOTS)?;
        self.next_status = Some(sequence.wrapping_add(1));
        self.frame.truncate(extent);
        if continuation {
            self.partial.extend_from_slice(&self.frame[PAYLOAD..]);
            if self.partial.len() != GSP_MSG_ELEM_HEADER_LEN + le32(&self.partial, 56) as usize {
                return Ok(ReadProgress::Partial);
            }
            self.frame.clear();
            std::mem::swap(&mut self.partial, &mut self.frame);
        } else if length > RPC_HEADER + MAX_PAYLOAD {
            self.partial.reserve(GSP_MSG_ELEM_HEADER_LEN + length);
            self.partial.extend_from_slice(&self.frame);
            return Ok(ReadProgress::Partial);
        }
        Ok(ReadProgress::Complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{GspRpcChannel, RpcTransport};
    use crate::gsp_boot::gb202::boot::SystemMemory;
    use crate::transport::{DmaBuf, NvTransport, SimNvTransport};
    use crate::NvConfig;

    fn region(mem: &DmaBuf<'_, SimNvTransport>) -> DmaRegion {
        DmaRegion { address: mem.dma(), capacity: mem.len() as u64, memory: SystemMemory::Coherent }
    }

    fn ready<'a, 't>(mem: &'a mut DmaBuf<'t, SimNvTransport>) -> Queues<'a, DmaBuf<'t, SimNvTransport>> {
        let shared = region(mem);
        let mut queues = Queues::initialize(mem, shared).unwrap();
        let mut system = [0; SYSTEM_INFO_BYTES];
        system[88..92].copy_from_slice(&0x2b8510deu32.to_le_bytes());
        system[920..].copy_from_slice(&4096u64.to_le_bytes());
        assert!(queues.try_startup(&system, &8u64.to_le_bytes(), 42).unwrap());
        for (i, value) in HEADER.into_iter().enumerate() {
            queues.mem.wr32(STATUS + i * 4, value);
        }
        queues
    }

    #[test]
    fn continuations_wrap_and_keep_one_rpc_sequence() {
        let tx = SimNvTransport::default();
        let mut mem = DmaBuf::new(&tx, SHARED_BYTES, 0).unwrap();
        let mut q = ready(&mut mem);
        for at in [COMMAND + 16, STATUS + 32, STATUS + 16, COMMAND + 32] {
            q.mem.wr32(at, 62);
        }
        let payload: Vec<u8> = (0..2 * MAX_PAYLOAD + 7).map(|i| (i ^ (i >> 10)) as u8).collect();
        q.push_rpc_elements(65, &payload, 42, || panic!("room for three frames")).unwrap();
        assert_eq!(q.mem.rd32(COMMAND + 16), 32);
        for (slot, slots, seq, function, length) in [
            (62, 16, 2, 65, 32 + payload.len()), (15, 16, 3, 71, 32 + MAX_PAYLOAD), (31, 1, 4, 71, 32 + 7),
        ] {
            let mut frame = vec![0; slots * PAGE];
            transfer(slot, frame.len(), |offset, range| {
                q.mem.read(COMMAND + offset, &mut frame[range.clone()])?;
                q.mem.write(STATUS + offset, &frame[range])
            }).unwrap();
            let extent = (GSP_MSG_ELEM_HEADER_LEN + length).min(MAX_SLOTS * PAGE);
            assert_eq!(element_checksum(&frame[..extent]), 0);
            if extent < frame.len() {
                q.mem.write(STATUS + (slot + 1) * PAGE + extent, &[0x91]).unwrap();
            }
            assert_eq!((le32(&frame, 36), le32(&frame, 40)), (seq, slots as u32));
            assert_eq!((le32(&frame, 56), le32(&frame, 60)), (length as u32, function));
            assert_eq!((le32(&frame, 64), le32(&frame, 68)), (u32::MAX, u32::MAX));
            assert_eq!((le32(&frame, 72), le32(&frame, 76)), (1, 42));
        }
        q.mem.wr32(STATUS + 16, 15);
        assert!(q.try_status_raw().is_err());
        assert_eq!(q.mem.rd32(COMMAND + 32), 62);
        assert!(q.try_status_reassembled().unwrap().is_none());
        assert_eq!(q.mem.rd32(COMMAND + 32), 15);
        assert!(q.state.confirm_idle(q.mem).is_err());
        q.mem.wr32(STATUS + 16, 32);
        let status = q.try_status_reassembled().unwrap().unwrap();
        assert_eq!((status.queue_sequence, status.function, status.rpc_sequence, status.context), (2, 65, 1, 42));
        assert_eq!(status.payload, payload);
        assert_eq!(q.mem.rd32(COMMAND + 32), 32);
        q.state.confirm_idle(q.mem).unwrap();
        q.push_rpc_elements(47, &[0; 8], 42, || panic!()).unwrap();
        assert_eq!((q.mem.rd32(COMMAND + 33 * PAGE + 36), q.mem.rd32(COMMAND + 33 * PAGE + 72)), (5, 2));
    }

    #[test]
    fn malformed_continuations_cannot_advance_the_crossed_cursor_or_sequence() {
        let tx = SimNvTransport::default();
        let mut mem = DmaBuf::new(&tx, SHARED_BYTES, 0).unwrap();
        for (off, value) in [(56, 32), (56, 34), (60, 65), (72, 2), (76, 43), (36, 7), (32, 1)] {
            let mut q = ready(&mut mem);
            q.push_rpc_elements(65, &vec![7; MAX_PAYLOAD + 1], 42, || panic!()).unwrap();
            let mut frames = vec![0; 17 * PAGE];
            q.mem.read(COMMAND + 3 * PAGE, &mut frames).unwrap();
            let last = &mut frames[16 * PAGE..];
            last[32..36].fill(0);
            last[off..off + 4].copy_from_slice(&u32::to_le_bytes(value));
            let sum = element_checksum(&last[..PAYLOAD + 1]);
            last[32..36].copy_from_slice(&sum.to_le_bytes());
            q.mem.write(STATUS + PAGE, &frames).unwrap();
            q.mem.wr32(STATUS + 16, 17);
            assert!(q.try_status_reassembled().is_err(), "offset {off}");
            assert!(q.state.partial.is_empty());
            assert_eq!(q.mem.rd32(COMMAND + 32), 16);
            assert_eq!(q.state.next_status, Some(3));
        }
    }

    #[test]
    fn full_command_ring_preserves_sequence_and_propagates_timeout() {
        let tx = SimNvTransport::default();
        let mut mem = DmaBuf::new(&tx, SHARED_BYTES, 0).unwrap();
        let mut q = ready(&mut mem);
        q.mem.wr32(STATUS + 32, 3);
        let err = NvError::GspTimeout("command space");
        assert_eq!(q.push_rpc_elements(65, &[0; 4], 42, || Err(err.clone())), Err(err.clone()));
        assert_eq!((q.mem.rd32(COMMAND + 16), q.state.tx_queue_seq, q.state.tx_rpc_seq), (2, 2, 0));
        q.mem.wr32(STATUS + 32, 2);
        assert!(q.try_push_element(65, 32, 1, 42, &[0]).is_err());
        assert!(q.try_push_element(65, 36, 1, 42, &[0; 4]).unwrap());
        assert_eq!((q.mem.rd32(COMMAND + 16), q.state.tx_queue_seq, q.state.tx_rpc_seq), (3, 3, 1));
    }

    fn r570_channel<'a, T: NvTransport>(tx: &'a T, cfg: &NvConfig) -> GspRpcChannel<'a, T> {
        let mut pci = tx.pci_desc();
        pci.vendor_id = 0x10de;
        pci.device_id = 0x2b85;
        let info = startup::PlatformInfo::gb202_cold_boot(&pci, Default::default(), 0, true, 0);
        let registry = startup::gb202_baseline_registry().unwrap();
        let dma = DmaBuf::new(tx, SHARED_BYTES, 0).unwrap();
        let rpc = GspRpcChannel::new_r570(tx, dma, &info, &registry, cfg).unwrap();
        let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
        assert_eq!(shared.rd32(COMMAND + 16), 2);
        for (i, value) in HEADER.into_iter().enumerate() {
            shared.wr32(STATUS + i * 4, value);
        }
        rpc
    }

    fn stage_status(shared: &impl RingMem, sequence: usize, rpc_seq: u32, function: u32, body: &[u8]) {
        let mut page = [0; PAGE];
        for (off, value) in [
            (36, sequence as u32), (40, 1), (48, VRPC_HEADER_VERSION_V3), (52, VRPC_SIGNATURE),
            (56, (RPC_HEADER + body.len()) as u32), (60, function), (72, rpc_seq), (76, 0),
        ] {
            page[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }
        let extent = PAYLOAD + body.len();
        page[PAYLOAD..extent].copy_from_slice(body);
        let sum = element_checksum(&page[..extent]);
        page[32..36].copy_from_slice(&sum.to_le_bytes());
        assert!(shared.write(STATUS + (sequence % SLOTS + 1) * PAGE, &page[..extent]));
    }

    #[test]
    fn unanswered_alloc_memory_is_never_retried() {
        let tx = SimNvTransport::default();
        let cfg = NvConfig { rpc_timeout_ms: 1, ..NvConfig::bare_metal() };
        let mut rpc = r570_channel(&tx, &cfg);
        let result = rm::Objects::with_client(&mut rpc, 1, |objects| {
            objects.register_memory(2, 3, wire::MemoryList::System, 0x10000, PAGE)
        });
        assert_eq!(result, Err(NvError::GspTimeout("an RPC reply")));
        assert_eq!(rpc.stats.sent, 1);
        let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
        assert_eq!(shared.rd32(COMMAND + QH_WRITE_PTR), 3);
        assert_eq!(shared.rd32(COMMAND + 3 * PAGE + PAYLOAD + 16), 0x4000_1010);
    }

    #[test]
    fn alloc_memory_header_only_reply_reuses_slot_after_full_status_wrap() {
        let tx = SimNvTransport::default();
        let mut rpc = r570_channel(&tx, &NvConfig::bare_metal());
        for sequence in 0..SLOTS {
            let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
            stage_status(shared, sequence, 0, 0x100c, b"prior");
            shared.wr32(STATUS + QH_WRITE_PTR, ((sequence + 1) % SLOTS) as u32);
            assert_eq!(rpc.recv(0).unwrap().unwrap().2, b"prior");
        }
        let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
        assert_eq!(shared.rd32(COMMAND + READ_PTR), 0);
        stage_status(shared, SLOTS, 1, 4, &[]);
        assert_eq!(shared.rd32(STATUS + PAGE + 56), 32);
        assert_eq!(shared.rd32(STATUS + PAGE + PAYLOAD), u32::from_le_bytes(*b"prio"));
        shared.wr32(STATUS + QH_WRITE_PTR, 1);
        let request = wire::alloc_memory(1, 2, 3, wire::MemoryList::Framebuffer, 0x0200_0000, 65536).unwrap();
        assert!(rpc.rm_rpc("alloc_vram", 4, &request, None).unwrap().is_empty());
        rpc.confirm_idle().unwrap();
    }

    #[test]
    fn partial_checksum_lane_rejects_corruption_even_if_stale_bytes_cancel_it() {
        use std::sync::Mutex;
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let cfg = NvConfig { log_sink: Some(|s| LOG.lock().unwrap().push(s.to_owned())), ..NvConfig::bare_metal() };
        let tx = SimNvTransport::default();
        let mut rpc = r570_channel(&tx, &cfg);
        let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
        stage_status(shared, 0, 1, 65, b"abcde");
        shared.wr32(STATUS + QH_WRITE_PTR, 1);
        let last = STATUS + PAGE + PAYLOAD + 4;
        shared.write(last, &[b'e' ^ 1]).unwrap();
        shared.write(last + 4, &[1]).unwrap();
        let mut page = [0; PAGE];
        shared.read(STATUS + PAGE, &mut page).unwrap();
        assert_eq!(element_checksum(&page), 0);
        assert_eq!(element_checksum(&page[..85]), 1);
        assert_eq!(rpc.recv(0), Err(NvError::FirmwareBad("invalid R570 status frame")));
        let RpcTransport::R570 { shared, queues } = &rpc.transport else { panic!() };
        assert_eq!((shared.rd32(COMMAND + READ_PTR), queues.next_status), (0, None));
        shared.write(last, b"e").unwrap();
        assert_eq!(rpc.recv(0).unwrap().unwrap().2, b"abcde");
        let log = LOG.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert!(log[0].contains("seq=0 expected=any count=1 avail=1 len=37 extent=85"));
        assert!(log[0].contains("ver=0x03000000 sig=0x43505256 func=0x41 res=0x00000000 flags=0x0 sum_extent=0x00000001"));
    }

    #[test]
    fn unpublished_status_page_logs_header_without_consuming_or_checksumming_it() {
        use std::sync::Mutex;
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let tx = SimNvTransport::default();
        let mut mem = DmaBuf::new(&tx, SHARED_BYTES, 0).unwrap();
        let mut q = ready(&mut mem);
        stage_status(q.mem, 0, 1, 4, &[]);
        stage_status(q.mem, 1, 2, 65, &[]);
        q.mem.wr32(STATUS + 2 * PAGE + 40, 2);
        q.mem.wr32(STATUS + 2 * PAGE + 56, 4128);
        q.mem.wr32(STATUS + QH_WRITE_PTR, 2);
        assert!(q.try_status_raw().unwrap().unwrap().payload.is_empty());
        let err = q.state.try_status(q.mem, true, Some(|s| LOG.lock().unwrap().push(s.to_owned()))).unwrap_err();
        assert_eq!(err, NvError::FirmwareBad("invalid or incomplete R570 status extent"));
        assert_eq!((q.mem.rd32(COMMAND + READ_PTR), q.state.next_status), (1, Some(1)));
        let log = LOG.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert!(log[0].contains("seq=1 expected=1 count=2 avail=1 len=4128 extent=4176"));
        assert!(log[0].contains("sum_extent=unavailable"));
    }

    #[test]
    fn r570_synchronous_rpc_services_events_without_waiting_for_interrupts() {
        use super::super::encode_sequencer;
        use crate::regs::{ABI_PROFILE_R570_144, NV_PGSP_QUEUE_HEAD0};
        use crate::transport::tap::{TapEvent, TapTransport};
        use std::sync::Mutex;

        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let sim = SimNvTransport::default();
        let tx = TapTransport::new(&sim, false);
        assert!(GspRpcChannel::new_with_abi(&tx, PAGE, PAGE, 0, &ABI_PROFILE_R570_144).is_err());
        assert!(tx.take_events().is_empty());
        let cfg = NvConfig { log_sink: Some(|s| LOG.lock().unwrap().push(s.to_owned())), ..NvConfig::bare_metal() };
        let mut rpc = r570_channel(&tx, &cfg);
        assert!(matches!(tx.take_events().as_slice(), [TapEvent::DmaAlloc(_)]));
        let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
        let script = encode_sequencer(&[(3, &[17])]);
        let mut alloc_reply = [0; 35];
        alloc_reply[20] = 3;
        alloc_reply[32..].copy_from_slice(b"out");
        for (i, (function, body)) in [
            (0x100c, &b"firmware\x1btest"[..]), (0x1002, &script[..]), (65, b"data"), (103, &alloc_reply[..]),
        ].into_iter().enumerate() {
            stage_status(shared, i, i.saturating_sub(1) as u32, function, body);
        }
        shared.wr32(STATUS + 16, 3);
        let t = tx.monotonic_ns();
        assert_eq!(rpc.send_rpc(65, &[0; 2416]).unwrap(), b"data");
        assert_eq!(tx.monotonic_ns() - t, 17_000);
        assert_eq!(tx.take_events(), [TapEvent::Bar0Write(NV_PGSP_QUEUE_HEAD0, 0)]);
        assert_eq!((rpc.stats.events, rpc.stats.sequencer_ops), (2, 1));
        assert!(LOG.lock().unwrap().iter().any(|s| s.contains("LIBOS_PRINT firmware test")));
        let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
        assert_eq!((shared.rd32(COMMAND + 16), shared.rd32(COMMAND + 32)), (3, 3));
        shared.wr32(STATUS + 16, 4);
        assert!(rpc.confirm_idle().is_err());
        assert_eq!(rpc.rm_alloc(1, 2, 3, 4, b"in").unwrap(), b"out");
        assert_eq!(tx.take_events(), [TapEvent::Bar0Write(NV_PGSP_QUEUE_HEAD0, 0)]);
        let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
        let slot = COMMAND + 4 * PAGE;
        let words: [u32; 8] = core::array::from_fn(|i| shared.rd32(slot + 80 + i * 4));
        assert_eq!(words, [1, 2, 3, 4, 0, 2, 0, 0]);
        assert_eq!(shared.rd32(slot + 112), u32::from_le_bytes(*b"in\0\0"));
        assert_eq!((shared.rd32(slot + 36), shared.rd32(slot + 72)), (3, 2));
        assert_eq!(shared.rd32(slot + 76), 0);
        rpc.confirm_idle().unwrap();
        let t = tx.monotonic_ns();
        assert_eq!(rpc.poll_event(2).unwrap(), None);
        assert_eq!(tx.monotonic_ns() - t, 2_000_000);
        drop(rpc);
        assert_eq!(sim.live_dma_allocs(), 0);
    }

    #[test]
    fn r570_rm_alloc_control_free_wire_frames() {
        let tx = SimNvTransport::default();
        let mut rpc = r570_channel(&tx, &NvConfig::bare_metal());
        let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
        // Independent RM requests with synthetic handles, including an output-only token.
        let alloc = [1u32, 2, 3, 0x2080, 0, 4, 0, 0, 0];
        let control = [1u32, 5, 0xc36f0108, 0, 4, 0, 0];
        let free = [1u32, 2, 3, 0];
        let requests = [(103, &alloc[..]), (76, &control[..]), (10, &free[..])];
        let token = 0x1234_5678u32.to_le_bytes();
        for (i, (function, words)) in requests.into_iter().enumerate() {
            let mut reply: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            if function == 76 {
                reply[24..].copy_from_slice(&token);
            }
            stage_status(shared, i, i as u32 + 1, function, &reply);
        }
        shared.wr32(STATUS + 16, 3);
        assert_eq!(rpc.rm_alloc(1, 2, 3, 0x2080, &[0; 4]).unwrap(), [0; 4]);
        assert_eq!(rpc.rm_control(1, 5, 0xc36f0108, &[0; 4]).unwrap(), token);
        rpc.rm_free(1, 2, 3).unwrap();
        let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
        assert_eq!((shared.rd32(COMMAND + 16), shared.rd32(COMMAND + 32)), (5, 3));
        for (i, (function, words)) in requests.into_iter().enumerate() {
            let mut page = [0; PAGE];
            shared.read(COMMAND + (3 + i) * PAGE, &mut page).unwrap();
            assert_eq!(element_checksum(&page), 0);
            let header: [u32; 11] = core::array::from_fn(|j| le32(&page, 36 + j * 4));
            assert_eq!(header, [
                i as u32 + 2, 1, 0, 0x03000000, 0x43505256, 32 + 4 * words.len() as u32,
                function, u32::MAX, u32::MAX, i as u32 + 1, 0,
            ]);
            for (j, &word) in words.iter().enumerate() {
                assert_eq!(le32(&page, 80 + j * 4), word);
            }
            assert!(page[80 + 4 * words.len()..].iter().all(|&b| b == 0));
        }
        rpc.confirm_idle().unwrap();
    }

    #[test]
    fn display_channel_binds_on_subdevice_immediately_before_root_alloc() {
        use crate::disp_gb202::{AddrSpace, ChannelPbSize, DispChannel, DispChannelPushbuffer, PBTargetAperture};
        let tx = SimNvTransport::default();
        for (channel, class, instance) in [(DispChannel::Core, 0xca7d, 0), (DispChannel::Window(2), 0xca7e, 2)] {
            let pb = DispChannelPushbuffer {
                channel, address_space: AddrSpace::Fbmem, physical_addr: 0x1234_0000, limit: 0xffff,
                cache_snoop: false, target: PBTargetAperture::PhysNvm, pb_size: ChannelPbSize::KiB64,
            };
            let bind = [1u32, 3, 0x20800a58, 0, 56, 0, 2, 0, 0x12340000, 0, 0xffff, 0, 0, class, instance, 1, 1, 4, 1, 0];
            let alloc = [1u32, 4, 5, class, 0, 40, 0, 0, instance, 0, 0, 0, 0, 0, 0, 4, 1, 0];
            for reject in [false, true] {
                let mut rpc = r570_channel(&tx, &NvConfig::bare_metal());
                let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
                let requests = [(76, &bind[..]), (103, &alloc[..])];
                for (i, (function, words)) in requests.into_iter().take(if reject { 1 } else { 2 }).enumerate() {
                    let mut reply: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                    if reject { reply[12] = 1; }
                    stage_status(shared, i, i as u32 + 1, function, &reply);
                }
                shared.wr32(STATUS + 16, if reject { 1 } else { 2 });
                assert_eq!(pb.allocate(&mut rpc, 1, 3, 4, 5).is_err(), reject);
                assert_eq!(rpc.stats.sent, if reject { 1 } else { 2 });
                let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
                for (i, (function, words)) in requests.into_iter().take(rpc.stats.sent as usize).enumerate() {
                    let page = COMMAND + (i + 3) * PAGE;
                    assert_eq!(shared.rd32(page + 60), function);
                    assert_eq!(shared.rd32(page + 56), 32 + words.len() as u32 * 4);
                    for (j, &word) in words.iter().enumerate() {
                        assert_eq!(shared.rd32(page + 80 + j * 4), word);
                    }
                }
                rpc.confirm_idle().unwrap();
            }
        }
    }

    #[test]
    fn r570_child_parameters_controls_and_reverse_free_on_error() {
        use rm::{Allocation, Objects};
        // Distinct synthetic field values expose padding and width errors.
        // The VA space and channel are supplied by the test peer.
        let requests: &[(u32, &[u32])] = &[
            (103, &[1, 1, 2, 0x80, 0, 56, 0, 0, 1, 2, 3, 4, 5, 0, 6, 7, 8, 9, 10, 11, 12, 0]),
            (103, &[1, 2, 3, 0x2080, 0, 4, 0, 0, 0]),
            (103, &[1, 3, 4, 0xc761, 0, 0, 0, 0]),
            (103, &[1, 2, 5, 0xa06c, 0, 20, 0, 0, 11, 12, 13, 14, 0]),
            (103, &[1, 6, 7, 0xcab5, 0, 8, 0, 0, 1, 14]),
            (76, &[1, 5, 0xa06c0101, 0, 2, 0, 1]),
            (76, &[1, 3, 0x20802a08, 0, 4, 0, 0]),
            (76, &[1, 5, 0xa06c0101, 0, 2, 0, 0]),
            (10, &[1, 6, 7, 0]), (10, &[1, 2, 5, 0]), (10, &[1, 3, 4, 0]),
            (10, &[1, 2, 3, 0]), (10, &[1, 1, 2, 0]),
        ];
        for reply_size in [4, 3] {
            let tx = SimNvTransport::default();
            let mut rpc = r570_channel(&tx, &NvConfig::bare_metal());
            let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
            for (i, &(function, words)) in requests.iter().enumerate() {
                let mut reply: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                if function == 76 && words[2] == 0x20802a08 {
                    reply[16] = reply_size;
                    reply[24..].copy_from_slice(&0x7654_3210u32.to_le_bytes());
                }
                if function == 76 { reply.truncate(24 + le32(&reply, 16) as usize); }
                stage_status(shared, i, i as u32 + 1, function, &reply);
            }
            shared.wr32(STATUS + 16, requests.len() as u32);
            let result = Objects::with_client(&mut rpc, 1, |objects| {
                objects.alloc(1, 2, Allocation::Device {
                    id: 1, client_share: 2, target_client: 3, target_device: 4, flags: 5, va_size: 0x7_00000006,
                    va_start_internal: 0x9_00000008, va_limit_internal: 0xb_0000000a, va_mode: 12,
                })?;
                objects.alloc(2, 3, Allocation::Subdevice)?;
                objects.alloc(3, 4, Allocation::Usermode)?;
                assert!(objects.alloc(3, 4, Allocation::Usermode).is_err());
                objects.alloc(2, 5, Allocation::ChannelGroup { error: 11, ecc_error: 12, vaspace: 13, engine_type: 14 })?;
                objects.alloc(6, 7, Allocation::CopyEngine { engine_type: 14 })?;
                assert!(objects.bind_channel(4, 14).is_err());
                assert!(objects.schedule(4).is_err());
                objects.schedule(5)?;
                assert!(objects.schedule(5).is_err());
                objects.fault_method_buffer_size(3)
            });
            if reply_size == 4 {
                assert_eq!(result, Ok(0x7654_3210));
            } else {
                assert_eq!(result, Err(NvError::FirmwareBad("invalid GB202 method size reply")));
            }
            rpc.confirm_idle().unwrap();
            let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
            for (i, &(function, words)) in requests.iter().enumerate() {
                let mut page = [0; PAGE];
                shared.read(COMMAND + (3 + i) * PAGE, &mut page).unwrap();
                assert_eq!(le32(&page, 60), function);
                let bytes = if function == 76 { 24 + words[4] } else { 4 * words.len() as u32 };
                assert_eq!(le32(&page, 56), 32 + bytes);
                for (j, &word) in words.iter().enumerate() {
                    assert_eq!(le32(&page, 80 + j * 4), word);
                }
            }
        }
    }

    #[test]
    fn r570_bind_and_schedule_reject_wrong_sizes_before_publication() {
        let tx = SimNvTransport::default();
        let mut rpc = r570_channel(&tx, &NvConfig::bare_metal());
        for (cmd, valid) in [(0xa06f0104, 4), (0xa06f0103, 2), (0xa06c0101, 2)] {
            for len in 0..=6 {
                if len == valid { continue; }
                assert!(matches!(rpc.rm_control(1, 2, cmd, &[0; 6][..len]), Err(NvError::InvalidArg(_))));
            }
        }
        for cmd in [0xa06f0103, 0xa06c0101] {
            for params in [[2, 0], [1, 1], [0, 1]] {
                assert!(matches!(rpc.rm_control(1, 2, cmd, &params), Err(NvError::InvalidArg(_))));
            }
        }
        assert_eq!(rpc.stats.sent, 0);
    }

    #[test]
    fn r570_rm_rejects_malformed_replies_and_propagates_inner_status() {
        let tx = SimNvTransport::default();
        let mut rpc = r570_channel(&tx, &NvConfig::bare_metal());
        let oversized = vec![0; GSP_MAX_RPC_PAYLOAD_BYTES - 23];
        assert!(matches!(rpc.rm_control(1, 5, 0xc36f0108, &oversized), Err(NvError::InvalidArg(_))));
        assert!(matches!(rpc.rm_alloc(1, 2, 3, 0x2080, &oversized), Err(NvError::InvalidArg(_))));
        assert_eq!(rpc.stats.sent, 0);
        for (i, (function, length, offset, value, rm_error)) in [
            (103, 31, 0usize, 0u32, false), (103, 32, 20, u32::MAX, false),
            (103, 33, 20, 0, false), (103, 32, 28, 1, false), (103, 32, 16, 17, true),
            (76, 23, 0, 0, false), (76, 24, 16, 4, false),
            (76, 28, 16, 3, false), (76, 24, 12, 19, true),
            (10, 15, 0, 0, false), (10, 17, 0, 0, false), (10, 16, 12, 23, true),
        ].into_iter().enumerate() {
            let mut reply = vec![0; length];
            reply[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            let RpcTransport::R570 { shared, .. } = &rpc.transport else { panic!() };
            stage_status(shared, i, i as u32 + 1, function, &reply);
            shared.wr32(STATUS + 16, i as u32 + 1);
            let err = match function {
                103 => rpc.rm_alloc(1, 2, 3, 0x2080, &[0; 4]).unwrap_err(),
                76 => rpc.rm_control(1, 5, 0xc36f0108, &[0; 4]).unwrap_err(),
                10 => rpc.rm_free(1, 2, 3).unwrap_err(),
                _ => unreachable!(),
            };
            if rm_error {
                assert_eq!(err, NvError::GspRpc { function, status: value });
            } else {
                assert!(matches!(err, NvError::FirmwareBad(_)), "case {i}: {err:?}");
            }
        }
        rpc.confirm_idle().unwrap();
    }

    #[test]
    fn contiguous_layout_and_arguments() {
        let tx = SimNvTransport::default();
        let mut mem = DmaBuf::new(&tx, SHARED_BYTES, 0).unwrap();
        let shared = region(&mem);
        for address in [0, shared.address + 4, u64::MAX - 4095] {
            assert!(Queues::initialize(&mut mem, DmaRegion { address, ..shared }).is_err());
        }
        let mut short = DmaBuf::new(&tx, PAGE, 0).unwrap();
        let small = region(&short);
        assert!(Queues::initialize(&mut short, small).is_err());
        assert!(Queues::initialize(&mut short, shared).is_err());
        mem.fill(0, SHARED_BYTES, 0xff).unwrap();
        let mut queues = Queues::initialize(&mut mem, shared).unwrap();
        let args = queues.rmargs(7);
        assert_eq!((le64(&args, 0), le64(&args, 8)), (shared.address, 129));
        assert_eq!((le64(&args, 16), le64(&args, 24)), (0x1000, 0x41000));
        assert_eq!(&args[32..44], &[0; 12]);
        assert_eq!((le32(&args, 44), le64(&args, 48)), (7, 1));
        assert!(args[56..].iter().all(|&b| b == 0));
        for i in 0..129 {
            assert_eq!(queues.mem.read_u64(i * 8).unwrap(), shared.address + (i * PAGE) as u64);
        }
        assert_eq!(queues.mem.read_u64(129 * 8).unwrap(), 0);
        let header: [u32; 9] = core::array::from_fn(|i| queues.mem.rd32(COMMAND + i * 4));
        assert_eq!(header, [0, 262144, 4096, 63, 0, 1, 32, 4096, 0]);
        assert_eq!(queues.mem.rd32(STATUS + 4), 0);
        assert!(queues.try_status().unwrap().is_none());
    }

    #[test]
    fn startup_reserves_both_messages_and_wraps_registry() {
        let tx = SimNvTransport::default();
        let mut mem = DmaBuf::new(&tx, SHARED_BYTES, 0).unwrap();
        let shared = region(&mem);
        let mut queues = Queues::initialize(&mut mem, shared).unwrap();
        let mut system = [0; 928];
        system[88..92].copy_from_slice(&0x2b8510deu32.to_le_bytes());
        let empty_registry = 8u64.to_le_bytes();
        assert!(queues.try_startup(&system, &empty_registry, 42).is_err());
        system[920..].copy_from_slice(&4096u64.to_le_bytes());
        assert!(queues.try_startup(&system, &vec![0; MAX_SLOTS * PAGE - PAYLOAD + 1], 42).is_err());
        let mut registry = [0; PAGE];
        for (off, value) in [(0, 4096u32), (4, 1), (8, 24), (12, 2), (16, 28), (20, 4068)] {
            registry[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }
        registry[24] = b'K';
        registry[28..].fill(0x5a);

        queues.mem.wr32(COMMAND + 16, 61);
        queues.mem.wr32(COMMAND + 32, 9);
        for consumer in [62, 1] {
            queues.mem.wr32(STATUS + 32, consumer);
            assert!(!queues.try_startup(&system, &registry, 42).unwrap());
            assert_eq!(queues.mem.rd32(COMMAND + 16), 61);
            assert_eq!(queues.mem.rd32(COMMAND + 62 * PAGE + 60), 0);
        }
        queues.mem.wr32(STATUS + 32, 61);
        assert!(queues.try_startup(&system, &registry, 42).unwrap());
        assert_eq!((queues.mem.rd32(COMMAND + 16), queues.mem.rd32(COMMAND + 32)), (1, 9));
        assert_eq!(queues.mem.rd32(STATUS + 32), 61);
        assert!(queues.try_startup(&system, &registry, 42).is_err());

        let mut first = [0; PAGE];
        queues.mem.read(COMMAND + 62 * PAGE, &mut first).unwrap();
        assert_eq!((le32(&first, 36), le32(&first, 40), le32(&first, 60)), (0, 1, 72));
        assert_eq!(element_checksum(&first), 0);
        assert_eq!(&first[80..80 + 928], &system);
        let mut second = [0; 2 * PAGE];
        queues.mem.read(COMMAND + 63 * PAGE, &mut second[..PAGE]).unwrap();
        queues.mem.read(COMMAND + PAGE, &mut second[PAGE..]).unwrap();
        let fields: [u32; 11] = core::array::from_fn(|i| le32(&second, 36 + i * 4));
        assert_eq!(fields, [1, 2, 0, 0x03000000, 0x43505256, 4128, 73, u32::MAX, u32::MAX, 0, 42]);
        assert_eq!(element_checksum(&second), 0);
        assert_eq!(&second[80..80 + PAGE], &registry);
        assert!(second[80 + PAGE..].iter().all(|&v| v == 0));
    }

    #[test]
    fn registry_checks_table_and_string_extents() {
        let mut bytes = [0; 28];
        for (off, value) in [(0, 28u32), (4, 1), (8, 24), (12, 3), (16, 26), (20, 2)] {
            bytes[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[24] = b'K';
        bytes[26] = b'V';
        assert!(validate_registry(&bytes).is_ok());
        for (off, value) in [(0, 27), (4, 2), (8, 23), (12, 0), (12, 1), (16, 27), (20, 1), (27, 1)] {
            let mut bad = bytes;
            bad[off] = value;
            assert!(validate_registry(&bad).is_err(), "offset {off}");
        }
    }

    #[test]
    fn status_rejects_bad_frames_before_releasing_wrapped_slots() {
        let tx = SimNvTransport::default();
        let mut mem = DmaBuf::new(&tx, SHARED_BYTES, 0).unwrap();
        let shared = region(&mem);
        let mut queues = Queues::initialize(&mut mem, shared).unwrap();
        for (i, value) in HEADER.into_iter().enumerate() {
            queues.mem.wr32(STATUS + i * 4, value);
        }
        queues.mem.wr32(COMMAND + 32, 62);
        queues.mem.wr32(STATUS + 32, 17);
        let mut frame = [0; 2 * PAGE];
        for (off, v) in [(36, u32::MAX), (40, 2), (48, 0x03000000), (52, 0x43505256), (56, 4128), (60, 0x1001), (72, 7), (76, 8)] {
            frame[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        frame[80..80 + PAGE].fill(0x6a);
        let publish = |mem: &DmaBuf<'_, SimNvTransport>, frame: &mut [u8]| {
            frame[32..36].fill(0);
            let sum = element_checksum(&frame[..PAYLOAD + PAGE]);
            frame[32..36].copy_from_slice(&sum.to_le_bytes());
            mem.write(STATUS + 63 * PAGE, &frame[..PAGE]).unwrap();
            mem.write(STATUS + PAGE, &frame[PAGE..]).unwrap();
        };
        publish(queues.mem, &mut frame);
        for producer in [0, 63] {
            queues.mem.wr32(STATUS + 16, producer);
            assert!(queues.try_status().is_err());
            assert_eq!(queues.mem.rd32(COMMAND + 32), 62);
        }
        queues.mem.wr32(STATUS + 16, 1);
        queues.mem.wr32(STATUS + PAGE, 0);
        assert!(queues.try_status().is_err());
        assert_eq!(queues.mem.rd32(COMMAND + 32), 62);
        for (off, v) in [(0, 1u32), (40, 0), (40, 17), (44, 1), (48, 0), (52, 0), (56, 31), (56, 32), (56, u32::MAX), (60, 71)] {
            let mut bad = frame;
            bad[off..off + 4].copy_from_slice(&v.to_le_bytes());
            publish(queues.mem, &mut bad);
            assert!(queues.try_status().is_err(), "offset {off}");
            assert_eq!(queues.mem.rd32(COMMAND + 32), 62);
        }
        // The wrapped page retains unrelated bytes just past the payload
        // and at its very end. Neither belongs to the event.
        frame[PAYLOAD + PAGE] = 0x81;
        frame[2 * PAGE - 4] = 1;
        publish(queues.mem, &mut frame);
        let event = queues.try_status().unwrap().unwrap();
        assert_eq!((event.queue_sequence, event.function, event.rpc_sequence, event.context), (u32::MAX, 0x1001, 7, 8));
        assert_eq!(event.payload, &[0x6a; PAGE]);
        assert_eq!((queues.mem.rd32(COMMAND + 32), queues.mem.rd32(STATUS + 32)), (1, 17));
        assert!(queues.try_status().unwrap().is_none());
        queues.mem.wr32(COMMAND + 32, 62);
        assert!(queues.try_status().is_err(), "replayed queue sequence");
        frame[36..40].fill(0);
        publish(queues.mem, &mut frame);
        assert_eq!(queues.try_status().unwrap().unwrap().queue_sequence, 0);
    }
}
