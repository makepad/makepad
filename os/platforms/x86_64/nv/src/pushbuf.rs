//! The channel's command stream: pushbuffer methods (`secop | count | subchannel | method`),
//! the GPFIFO entries that point the GPU at pushbuffer segments, the USERD page (`GP_GET`,
//! `GP_PUT`) and the host's semaphore methods.
//!
//! Subchannel 0 holds the 3D class once a channel asked for one (`NvDevice::ensure_3d`), 1 the
//! compute class, 4 the copy engine; methods below 0x100 are the channel's own (host) methods
//! on any subchannel.

use crate::regs::{NV_USERMODE_NOTIFY_CHANNEL_PENDING};
use crate::transport::{DmaBuf, NvTransport};
use crate::{GpuBuf, NvError};

pub const SUBCH_HOST: u32 = 0;
/// The 3D class's subchannel. Host methods (below 0x100) still reach the channel on it.
pub const SUBCH_3D: u32 = 0;
pub const SUBCH_COMPUTE: u32 = 1;
pub const SUBCH_COPY: u32 = 4;
pub const SUBCH_NVENC: u32 = 5;

pub const SECOP_INC: u32 = 1;
pub const SECOP_NON_INC: u32 = 3;
pub const SECOP_IMMD: u32 = 4;
pub const SECOP_ONE_INC: u32 = 5;

/// `SET_OBJECT`: binds a class to the subchannel.
pub const NV_SET_OBJECT: u32 = 0x0000;

// Host (channel class) methods.
pub const NVC96F_NON_STALL_INTERRUPT: u32 = 0x0020;
pub const NVC96F_SEM_ADDR_LO: u32 = 0x005C;
pub const NVC96F_SEM_ADDR_HI: u32 = 0x0060;
pub const NVC96F_SEM_PAYLOAD_LO: u32 = 0x0064;
pub const NVC96F_SEM_PAYLOAD_HI: u32 = 0x0068;
pub const NVC96F_SEM_EXECUTE: u32 = 0x006C;
pub const SEM_EXECUTE_OPERATION_ACQUIRE: u32 = 0;
pub const SEM_EXECUTE_OPERATION_RELEASE: u32 = 1;
pub const SEM_EXECUTE_OPERATION_ACQ_STRICT_GEQ: u32 = 2;
pub const SEM_EXECUTE_RELEASE_WFI_EN: u32 = 1 << 20;
pub const SEM_EXECUTE_PAYLOAD_SIZE_64BIT: u32 = 1 << 24;

// Compute class methods.
pub const NVCEC0_SEND_PCAS_A: u32 = 0x02B4;
pub const NVCEC0_SEND_SIGNALING_PCAS2_B: u32 = 0x02C0;
/// `SEND_SIGNALING_PCAS2_B.PCAS_ACTION`: schedule the QMD sent in `SEND_PCAS_A`.
pub const PCAS_ACTION_INVALIDATE_COPY_SCHEDULE: u32 = 9;
/// Where shared and local memory appear in the GPU VA, and the local-memory backing store.
/// Each 64-bit value is a pair whose `_A` word is the upper half and `_B` the lower (unlike the
/// host's `SEM_ADDR_LO`/`HI`).
pub const NVCEC0_SET_SHADER_SHARED_MEMORY_WINDOW_A: u32 = 0x02A0;
pub const NVCEC0_SET_SHADER_SHARED_MEMORY_WINDOW_B: u32 = 0x02A4;
pub const NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_A: u32 = 0x02E4;
pub const NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_B: u32 = 0x02E8;
pub const NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_C: u32 = 0x02EC;
pub const NVCEC0_SET_SHADER_LOCAL_MEMORY_A: u32 = 0x0790;
pub const NVCEC0_SET_SHADER_LOCAL_MEMORY_B: u32 = 0x0794;
pub const NVCEC0_SET_SHADER_LOCAL_MEMORY_WINDOW_A: u32 = 0x07B0;
pub const NVCEC0_SET_SHADER_LOCAL_MEMORY_WINDOW_B: u32 = 0x07B4;

/// USERD: where the GPU reports how far it got, and where the driver says how far to go.
pub const USERD_GP_GET: usize = 0x88;
pub const USERD_GP_PUT: usize = 0x8C;

/// `GP_ENTRY1` bit 9, set on every entry as the Slice 3B plan specifies (Layer B confirms).
pub const GP_ENTRY_FLAG: u64 = 1 << 41;
/// GPFIFO entries address 40 bits of GPU VA.
pub const GP_ENTRY_VA_BITS: u32 = 40;
pub const GP_ENTRY_MAX_DWORDS: u32 = (1 << 21) - 1;

pub const fn method_header(secop: u32, count: u32, subch: u32, method: u32) -> u32 {
    secop << 29 | (count & 0x1FFF) << 16 | (subch & 7) << 13 | (method >> 2) & 0x1FFF
}

/// `(secop, count or immediate, subchannel, method)`.
pub const fn decode_header(w: u32) -> (u32, u32, u32, u32) {
    (w >> 29, (w >> 16) & 0x1FFF, (w >> 13) & 7, (w & 0x1FFF) << 2)
}

/// The GPFIFO entry of a pushbuffer segment of `dwords` words at `va`.
pub fn gpfifo_entry(va: u64, dwords: u32) -> Result<u64, NvError> {
    if va >> GP_ENTRY_VA_BITS != 0 || va % 4 != 0 || dwords == 0 || dwords > GP_ENTRY_MAX_DWORDS {
        return Err(NvError::InvalidArg("a pushbuffer segment outside what a GPFIFO entry addresses"));
    }
    Ok((va & !3) | u64::from(dwords) << 42 | GP_ENTRY_FLAG)
}

/// `(va, dwords)` of a GPFIFO entry.
pub const fn decode_gpfifo_entry(e: u64) -> (u64, u32) {
    (e & ((1 << GP_ENTRY_VA_BITS) - 1) & !3, ((e >> 42) & GP_ENTRY_MAX_DWORDS as u64) as u32)
}

/// Segment resident methods at packet boundaries. Prefer the normal pushbuffer
/// size, then use full hardware entries if the GPFIFO could not hold that many.
pub(crate) fn graph_entries(words: &[u32], va: u64, preferred: usize, slots: usize) -> Result<Vec<u64>, NvError> {
    let max = GP_ENTRY_MAX_DWORDS as usize;
    let preferred = preferred.clamp(1, max);
    let runs = match split_methods(words, preferred) {
        Ok(runs) if runs.len() <= slots => runs,
        _ => split_methods(words, max)?,
    };
    if runs.is_empty() || runs.len() > slots {
        return Err(NvError::InvalidArg("graph exceeds the channel GPFIFO capacity"));
    }
    let mut at = va;
    runs.into_iter().map(|run| {
        let entry = gpfifo_entry(at, run.len() as u32)?;
        at += 4 * run.len() as u64;
        Ok(entry)
    }).collect()
}

/// Expands a pushbuffer segment into `(subchannel, method, data)` writes.
pub fn decode_methods(words: &[u32]) -> Result<Vec<(u32, u32, u32)>, &'static str> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let (secop, count, subch, method) = decode_header(words[i]);
        i += 1;
        if secop == SECOP_IMMD {
            out.push((subch, method, count));
            continue;
        }
        if !matches!(secop, SECOP_INC | SECOP_NON_INC | SECOP_ONE_INC) {
            return Err("an unknown pushbuffer opcode");
        }
        let data = words.get(i..i + count as usize).ok_or("a pushbuffer method past its segment")?;
        for (k, &d) in data.iter().enumerate() {
            let m = match secop {
                SECOP_INC => method + 4 * k as u32,
                SECOP_ONE_INC => method + if k == 0 { 0 } else { 4 },
                _ => method,
            };
            out.push((subch, m, d));
        }
        i += count as usize;
    }
    Ok(out)
}

pub(crate) const RELEASE_WORDS: usize = 6;

/// The words `sem_release` and `non_stall_interrupt` add behind a segment's methods: the fence
/// every submission ends with.
pub const FENCE_TAIL_WORDS: usize = RELEASE_WORDS + 2;

pub(crate) fn release_packet(va: u64, payload: u64, wfi: bool) -> [u32; RELEASE_WORDS] {
    let exec = SEM_EXECUTE_OPERATION_RELEASE | SEM_EXECUTE_PAYLOAD_SIZE_64BIT | if wfi { SEM_EXECUTE_RELEASE_WFI_EN } else { 0 };
    [method_header(SECOP_INC, 5, SUBCH_HOST, NVC96F_SEM_ADDR_LO), va as u32, (va >> 32) as u32, payload as u32, (payload >> 32) as u32, exec]
}

pub(crate) fn fence_tail(va: u64, payload: u64) -> [u32; FENCE_TAIL_WORDS] {
    let mut tail = [0; FENCE_TAIL_WORDS];
    tail[..RELEASE_WORDS].copy_from_slice(&release_packet(va, payload, true));
    tail[RELEASE_WORDS] = method_header(SECOP_INC, 1, SUBCH_HOST, NVC96F_NON_STALL_INTERRUPT);
    tail
}

/// Cuts a method stream into runs of at most `max_words` words, each made of whole methods (a
/// header with all its data), so each run is a pushbuffer segment of its own. The runs cover
/// `words` in order with nothing left out. A single method longer than `max_words` cannot be
/// cut and is refused, as is a stream that ends inside a method.
pub fn split_methods(words: &[u32], max_words: usize) -> Result<Vec<&[u32]>, NvError> {
    let mut runs = Vec::new();
    let (mut start, mut i) = (0, 0);
    while i < words.len() {
        let (secop, count, _, _) = decode_header(words[i]);
        let len = if secop == SECOP_IMMD { 1 } else { 1 + count as usize };
        if i + len > words.len() {
            return Err(NvError::InvalidArg("a pushbuffer method past its stream"));
        }
        if len > max_words {
            return Err(NvError::InvalidArg("one pushbuffer method longer than its ring"));
        }
        if i + len - start > max_words {
            runs.push(&words[start..i]);
            start = i;
        }
        i += len;
    }
    if start < words.len() {
        runs.push(&words[start..]);
    }
    Ok(runs)
}

/// A pushbuffer segment being built.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PushBuf {
    pub words: Vec<u32>,
}

impl PushBuf {
    pub fn new() -> PushBuf {
        PushBuf::default()
    }

    pub fn inc(&mut self, subch: u32, method: u32, data: &[u32]) -> &mut Self {
        self.words.push(method_header(SECOP_INC, data.len() as u32, subch, method));
        self.words.extend_from_slice(data);
        self
    }

    pub fn non_inc(&mut self, subch: u32, method: u32, data: &[u32]) -> &mut Self {
        self.words.push(method_header(SECOP_NON_INC, data.len() as u32, subch, method));
        self.words.extend_from_slice(data);
        self
    }

    pub fn one_inc(&mut self, subch: u32, method: u32, data: &[u32]) -> &mut Self {
        self.words.push(method_header(SECOP_ONE_INC, data.len() as u32, subch, method));
        self.words.extend_from_slice(data);
        self
    }

    /// A method whose 13-bit value rides in the header.
    pub fn immd(&mut self, subch: u32, method: u32, value: u32) -> &mut Self {
        debug_assert!(value < 1 << 13);
        self.words.push(method_header(SECOP_IMMD, value, subch, method));
        self
    }

    pub fn set_object(&mut self, subch: u32, class: u32) -> &mut Self {
        self.inc(subch, NV_SET_OBJECT, &[class])
    }

    /// Writes the 64-bit `payload` to `va` once everything before it is done (`wfi`).
    pub fn sem_release(&mut self, va: u64, payload: u64, wfi: bool) -> &mut Self {
        self.words.extend_from_slice(&release_packet(va, payload, wfi));
        self
    }

    /// Waits until the 64-bit value at `va` is at least `payload`.
    pub fn sem_acquire_geq(&mut self, va: u64, payload: u64) -> &mut Self {
        let exec = SEM_EXECUTE_OPERATION_ACQ_STRICT_GEQ | SEM_EXECUTE_PAYLOAD_SIZE_64BIT;
        self.inc(SUBCH_HOST, NVC96F_SEM_ADDR_LO, &[va as u32, (va >> 32) as u32, payload as u32, (payload >> 32) as u32, exec])
    }

    /// Waits until the 64-bit value at `va` equals `payload`.
    pub fn sem_acquire_eq(&mut self, va: u64, payload: u64) -> &mut Self {
        let exec = SEM_EXECUTE_OPERATION_ACQUIRE | SEM_EXECUTE_PAYLOAD_SIZE_64BIT;
        self.inc(SUBCH_HOST, NVC96F_SEM_ADDR_LO, &[va as u32, (va >> 32) as u32, payload as u32, (payload >> 32) as u32, exec])
    }

    /// Raises the channel's non-stall interrupt (MSI-X entry 1).
    pub fn non_stall_interrupt(&mut self) -> &mut Self {
        self.inc(SUBCH_HOST, NVC96F_NON_STALL_INTERRUPT, &[0])
    }

    /// Launches the grid the QMD at `qmd_va` (256-byte aligned) describes.
    pub fn launch_qmd(&mut self, qmd_va: u64) -> &mut Self {
        self.inc(SUBCH_COMPUTE, NVCEC0_SEND_PCAS_A, &[(qmd_va >> 8) as u32]);
        self.inc(SUBCH_COMPUTE, NVCEC0_SEND_SIGNALING_PCAS2_B, &[PCAS_ACTION_INVALIDATE_COPY_SCHEDULE])
    }

    /// Tells the compute class where shared memory (`shared_window_va`) and local memory
    /// (`local_window_va`) appear in the GPU VA, and the local-memory backing store
    /// (`local_mem_va`, `local_mem_size_per_sm` bytes per SM on `sm_count` SMs; 0 for none).
    pub fn setup_compute_windows(&mut self, shared_window_va: u64, local_window_va: u64, local_mem_va: u64, local_mem_size_per_sm: u64, sm_count: u32) -> &mut Self {
        let hi_lo = |v: u64| [(v >> 32) as u32, v as u32];
        self.inc(SUBCH_COMPUTE, NVCEC0_SET_SHADER_SHARED_MEMORY_WINDOW_A, &hi_lo(shared_window_va));
        self.inc(SUBCH_COMPUTE, NVCEC0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, &hi_lo(local_window_va));
        self.inc(SUBCH_COMPUTE, NVCEC0_SET_SHADER_LOCAL_MEMORY_A, &hi_lo(local_mem_va));
        let [hi, lo] = hi_lo(local_mem_size_per_sm);
        self.inc(SUBCH_COMPUTE, NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_A, &[hi, lo, sm_count])
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
}

/// The driver's one channel: its GPFIFO ring, pushbuffer, semaphore page and USERD.
pub struct Channel<'a, T: NvTransport> {
    pub gpfifo: GpuBuf<'a, T>,
    pub entries: u32,
    pub gp_put: u32,
    pub pb: GpuBuf<'a, T>,
    pub pb_put: usize,
    pub sem: GpuBuf<'a, T>,
    pub userd: DmaBuf<'a, T>,
    pub token: u32,
    pub usermode_offset: u32,
}

impl<'a, T: NvTransport> Channel<'a, T> {
    pub fn new(gpfifo: GpuBuf<'a, T>, entries: u32, pb: GpuBuf<'a, T>, sem: GpuBuf<'a, T>, userd: DmaBuf<'a, T>, token: u32, usermode_offset: u32) -> Self {
        let _ = userd.fill(0, userd.len(), 0);
        let _ = sem.buf.fill(0, sem.buf.len(), 0);
        Channel { gpfifo, entries, gp_put: 0, pb, pb_put: 0, sem, userd, token, usermode_offset }
    }

    pub fn gp_get(&self) -> u32 {
        self.userd.read_u32(USERD_GP_GET).unwrap_or(0)
    }

    pub fn gpfifo_full(&self) -> bool {
        (self.gp_put + 1) % self.entries == self.gp_get() % self.entries
    }

    pub fn push_entry(&mut self, va: u64, dwords: u32) -> Result<(), NvError> {
        let e = gpfifo_entry(va, dwords)?;
        self.push_encoded_entry(e)
    }

    pub(crate) fn push_encoded_entry(&mut self, e: u64) -> Result<(), NvError> {
        self.gpfifo.buf.write_u64(8 * self.gp_put as usize, e)?;
        self.gp_put = (self.gp_put + 1) % self.entries;
        Ok(())
    }

    pub fn write_gp_put(&self) -> Result<(), NvError> {
        self.userd.write_u32(USERD_GP_PUT, self.gp_put)
    }

    pub fn doorbell_offset(&self) -> u32 {
        self.usermode_offset + NV_USERMODE_NOTIFY_CHANNEL_PENDING
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ce::*;

    #[test]
    fn resident_graph_entries_preserve_packets_at_the_wire_length_limit() {
        let max = GP_ENTRY_MAX_DWORDS as usize;
        let mut words = Vec::with_capacity(max + 8);
        while words.len() + 8192 < max {
            words.push(method_header(SECOP_NON_INC, 8191, SUBCH_COMPUTE, 0x400));
            words.resize(words.len() + 8191, 0);
        }
        // Leave one word before the LENGTH field saturates. A five-word packet
        // must start in the next entry, even though its header would fit here.
        let count = max - words.len() - 2;
        words.push(method_header(SECOP_NON_INC, count as u32, SUBCH_COMPUTE, 0x400));
        words.resize(max - 1, 0);
        let base = 0x2000;
        let mut end = words.clone();
        end.push(method_header(SECOP_IMMD, 7, SUBCH_COMPUTE, 0x400));
        assert_eq!(graph_entries(&end, base, max, 1).unwrap(), [gpfifo_entry(base, max as u32).unwrap()]);
        words.extend_from_slice(&[method_header(SECOP_INC, 4, SUBCH_COMPUTE, 0x400), 1, 2, 3, 4]);
        let entries = graph_entries(&words, base, 1024, 2).unwrap();
        assert_eq!(entries.iter().copied().map(decode_gpfifo_entry).collect::<Vec<_>>(), [
            (base, max as u32 - 1), (base + (max as u64 - 1) * 4, 5),
        ]);
        assert!(graph_entries(&words, base, max, 1).is_err());
    }

    #[test]
    fn type2_methods_gpfifo_entry_and_ce_dma_encoding() {
        // Headers: INC / NON_INC / IMMD / ONE_INC, and their decoding.
        assert_eq!(method_header(SECOP_INC, 1, SUBCH_COMPUTE, NVCEC0_SEND_PCAS_A), 0x2001_20AD);
        assert_eq!(method_header(SECOP_NON_INC, 3, 4, 0x400), 0x6003_8100);
        assert_eq!(method_header(SECOP_IMMD, 0x1FFF, 7, 0x3FFC), 0x9FFF_EFFF);
        assert_eq!(method_header(SECOP_INC, 1, 4, 0x4000), 0x2001_9000);
        assert_eq!(decode_header(0x2001_9FFF), (SECOP_INC, 1, 4, 0x7FFC));
        for (s, c, sub, m) in [(1, 5, 0, 0x5C), (3, 2, 4, 0x700), (4, 77, 1, 0x20), (5, 9, 7, 0x3FFC)] {
            assert_eq!(decode_header(method_header(s, c, sub, m)), (s, c, sub, m));
        }
        let mut pb = PushBuf::new();
        pb.inc(1, 0x100, &[10, 11]).non_inc(2, 0x200, &[20, 21]).immd(3, 0x300, 33).one_inc(4, 0x400, &[40, 41, 42]);
        assert_eq!(
            decode_methods(&pb.words).unwrap(),
            vec![(1, 0x100, 10), (1, 0x104, 11), (2, 0x200, 20), (2, 0x200, 21), (3, 0x300, 33), (4, 0x400, 40), (4, 0x404, 41), (4, 0x404, 42)]
        );
        assert!(decode_methods(&[method_header(SECOP_INC, 3, 0, 0x5C), 1]).is_err(), "data past the segment");
        assert!(decode_methods(&[0xE000_0000]).is_err(), "an unknown opcode");

        // GPFIFO entries.
        let e = gpfifo_entry(0x1_0000_1000, 37).unwrap();
        assert_eq!(e, 0x1_0000_1000 | 37 << 42 | 1 << 41);
        assert_eq!(decode_gpfifo_entry(e), (0x1_0000_1000, 37));
        assert!(gpfifo_entry(1 << 40, 1).is_err() && gpfifo_entry(0x1000, 0).is_err() && gpfifo_entry(0x1002, 1).is_err());

        // The host semaphore and the launch.
        let mut pb = PushBuf::new();
        pb.sem_release(0x1_0002_0000, 0x1_0000_0005, true).non_stall_interrupt().launch_qmd(0x1_0003_0100);
        let m = decode_methods(&pb.words).unwrap();
        assert_eq!(
            m,
            vec![
                (0, NVC96F_SEM_ADDR_LO, 0x0002_0000),
                (0, NVC96F_SEM_ADDR_HI, 1),
                (0, NVC96F_SEM_PAYLOAD_LO, 5),
                (0, NVC96F_SEM_PAYLOAD_HI, 1),
                (0, NVC96F_SEM_EXECUTE, 1 | 1 << 20 | 1 << 24),
                (0, NVC96F_NON_STALL_INTERRUPT, 0),
                (1, NVCEC0_SEND_PCAS_A, 0x0100_0301),
                (1, NVCEC0_SEND_SIGNALING_PCAS2_B, 9),
            ]
        );

        // The copy engine: a copy longer than one line chunk, a memset, its own semaphore.
        let mut pb = PushBuf::new();
        ce_copy(&mut pb, 0x1_0000_0000, 0x80_0000_1000, u64::from(CE_MAX_LINE) + 16);
        let m = decode_methods(&pb.words).unwrap();
        let launches: Vec<u32> = m.iter().filter(|w| w.1 == NVC9B5_LAUNCH_DMA).map(|w| w.2).collect();
        assert_eq!(launches.len(), 2, "split at the line limit");
        assert!(launches.iter().all(|&f| f == LAUNCH_DMA_TRANSFER_NON_PIPELINED | LAUNCH_DMA_FLUSH | LAUNCH_DMA_SRC_PITCH | LAUNCH_DMA_DST_PITCH));
        assert!(m.iter().all(|w| w.0 == SUBCH_COPY));
        let lines: Vec<u32> = m.iter().filter(|w| w.1 == NVC9B5_LINE_LENGTH_IN).map(|w| w.2).collect();
        assert_eq!(lines, vec![CE_MAX_LINE, 16]);
        let outs: Vec<u32> = m.iter().filter(|w| w.1 == NVC9B5_OFFSET_OUT_LOWER).map(|w| w.2).collect();
        assert_eq!(outs, vec![0x1000, 0x1000 + CE_MAX_LINE], "the second chunk starts where the first ended");
        assert!(m.contains(&(SUBCH_COPY, NVC9B5_OFFSET_IN_UPPER, 1)) && m.contains(&(SUBCH_COPY, NVC9B5_OFFSET_OUT_UPPER, 0x80)));

        let mut pb = PushBuf::new();
        ce_memset32(&mut pb, 0x80_0000_2000, 0xDEAD_BEEF, 1024);
        ce_semaphore_release(&mut pb, 0x1_0002_0010, 77);
        let m = decode_methods(&pb.words).unwrap();
        assert!(m.contains(&(SUBCH_COPY, NVC9B5_SET_REMAP_CONST_A, 0xDEAD_BEEF)));
        assert!(m.contains(&(SUBCH_COPY, NVC9B5_SET_REMAP_COMPONENTS, REMAP_DST_X_CONST_A | REMAP_COMPONENT_SIZE_FOUR)));
        assert!(m.contains(&(SUBCH_COPY, NVC9B5_LINE_LENGTH_IN, 1024)), "a remapped line counts components");
        assert!(m.contains(&(SUBCH_COPY, NVC9B5_LAUNCH_DMA, LAUNCH_DMA_TRANSFER_NON_PIPELINED | LAUNCH_DMA_FLUSH | LAUNCH_DMA_SRC_PITCH | LAUNCH_DMA_DST_PITCH | LAUNCH_DMA_REMAP)));
        assert!(m.contains(&(SUBCH_COPY, NVC9B5_SET_SEMAPHORE_PAYLOAD, 77)));
        assert!(m.contains(&(SUBCH_COPY, NVC9B5_LAUNCH_DMA, LAUNCH_DMA_FLUSH | LAUNCH_DMA_SEMAPHORE_RELEASE_ONE_WORD)));
    }

    #[test]
    fn compute_subchannel_memory_window_methods_encode_exact() {
        let mut pb = PushBuf::new();
        pb.setup_compute_windows(0x0000_0200_0000_1000, 0x0000_0300_0000_2000, 0x0000_0012_3456_7000, 0x0000_0001_0000_0800, 170);
        assert_eq!(
            decode_methods(&pb.words).unwrap(),
            vec![
                (SUBCH_COMPUTE, NVCEC0_SET_SHADER_SHARED_MEMORY_WINDOW_A, 0x0000_0200),
                (SUBCH_COMPUTE, NVCEC0_SET_SHADER_SHARED_MEMORY_WINDOW_B, 0x0000_1000),
                (SUBCH_COMPUTE, NVCEC0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, 0x0000_0300),
                (SUBCH_COMPUTE, NVCEC0_SET_SHADER_LOCAL_MEMORY_WINDOW_B, 0x0000_2000),
                (SUBCH_COMPUTE, NVCEC0_SET_SHADER_LOCAL_MEMORY_A, 0x0000_0012),
                (SUBCH_COMPUTE, NVCEC0_SET_SHADER_LOCAL_MEMORY_B, 0x3456_7000),
                (SUBCH_COMPUTE, NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_A, 1),
                (SUBCH_COMPUTE, NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_B, 0x800),
                (SUBCH_COMPUTE, NVCEC0_SET_SHADER_LOCAL_MEMORY_NON_THROTTLED_C, 170),
            ],
            "each 64-bit value goes upper word first, on the compute subchannel"
        );
    }

    #[test]
    fn sem_acquire_eq_encoding_exact() {
        let mut pb = PushBuf::new();
        pb.sem_acquire_eq(0x0000_0012_3456_7020, 0x0000_0001_0000_0002);
        assert_eq!(pb.words.len(), 6);
        assert_eq!(
            decode_methods(&pb.words).unwrap(),
            vec![
                (SUBCH_HOST, NVC96F_SEM_ADDR_LO, 0x3456_7020),
                (SUBCH_HOST, NVC96F_SEM_ADDR_HI, 0x12),
                (SUBCH_HOST, NVC96F_SEM_PAYLOAD_LO, 2),
                (SUBCH_HOST, NVC96F_SEM_PAYLOAD_HI, 1),
                (SUBCH_HOST, NVC96F_SEM_EXECUTE, SEM_EXECUTE_OPERATION_ACQUIRE | SEM_EXECUTE_PAYLOAD_SIZE_64BIT),
            ]
        );
        let mut geq = PushBuf::new();
        geq.sem_acquire_geq(0x0000_0012_3456_7020, 0x0000_0001_0000_0002);
        assert_eq!(geq.words[..5], pb.words[..5], "only the operation differs from the >= acquire");
        assert_ne!(geq.words[5], pb.words[5]);
    }
}
