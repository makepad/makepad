// SPDX-License-Identifier: MIT OR Apache-2.0
//! Structural checks against the three GB202 captures in gb202-nvenc.md r4.
use super::*;

fn invalid<T>(result: Result<T, NvError>) {
    assert!(matches!(result, Err(NvError::InvalidArg(_))));
}

fn put(dst: &mut [u8], offset: usize, value: u32) {
    dst[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn get(src: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(src[offset..offset + 4].try_into().unwrap())
}

#[test]
fn discovery_uses_the_returned_set_and_per_engine_class() {
    assert_eq!((GET_ENGINES, GET_ENGINE_CLASSES), (0x20800170, 0x20800124));
    let mut reply = [0; 340];
    for (i, id) in [6, 0x1b, 0x1c, 0x3f, 0x1b, 0, u32::MAX, 0x1d].into_iter().enumerate() {
        put(&mut reply, i * 4, id);
    }
    let found = discover_engines(&reply).unwrap();
    let ids: Vec<_> = found.iter().map(|e| (e.engine_type(), e.instance())).collect();
    assert_eq!(ids, [(0x1b, 0), (0x1c, 1), (0x3f, 3)]);
    assert_eq!(found[0].allocation_params(&[0xcfb7]).unwrap(), None);
    assert_eq!(found[1].allocation_params(&[0xcfb7]).unwrap(), Some([12, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]));
    assert_eq!(found[2].allocation_params(&[0xc9b7, 0xcfb7]).unwrap(), Some([12, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0]));
    invalid(found[0].allocation_params(&[0xc9b7]));
    assert_eq!(NvencEngine::from_engine_type(0x1d).unwrap().instance(), 2);
    assert_eq!(NvencEngine::from_engine_type(0x1e), None);
    invalid(discover_engines(&reply[..339]));
    put(&mut reply, 0, 85);
    invalid(discover_engines(&reply));
    put(&mut reply, 0, 0);
    assert!(discover_engines(&reply).unwrap().is_empty());
}

#[test]
fn channel_init_and_extended_base_zero_entries() {
    assert_eq!((CHANNEL_CLASS, CHANNEL_ENTRIES, CHANNEL_ALLOC_ENGINE_TYPE), (0xca6f, 4096, 0));
    assert_eq!((CHANNEL_BIND, CHANNEL_SCHEDULE, GET_WORK_SUBMIT_TOKEN), (0xa06f0104, 0xa06f0103, 0xc36f0108));
    assert_eq!(SCHEDULE_ENABLE, [1, 0]);
    assert_eq!(SCHEDULE_DISABLE, [0, 0]);
    assert_eq!(work_submit_token(0x12, 1), 0x4012_0001);
    assert_eq!(channel_init().words, [0x20018000, 0xcfb7, 0x20018081, 0x186a00]);
    assert_eq!(EXTENDED_BASE_ZERO, 0x00000004_00000000);
    assert_eq!(channel_segment(GpuPtr(0x1_2008_0004), 4).unwrap(), 0x00001001_20080004);
    for (va, words) in [(1, 1), (4, 0), (1 << 40, 4), ((1 << 40) - 4, 2), (4, 1 << 21)] {
        invalid(channel_segment(GpuPtr(va), words));
    }
}

#[test]
fn all_captured_surface_and_buffer_extents() {
    assert_eq!(1 << GOB_HEIGHT_LOG2, 2);
    for (w, h, pitch, y, uv, total, history, used, pool, stride, me, aux, output) in [
        (256, 256, 256, 0x10000, 0x8000, 0x18000, 0x20000, 0x18000, 0x12000, 0x4800, 0x10000, 0x2000, 0x1a000),
        (3440, 1440, 3456, 0x4bf000, 0x26d000, 0x72c000, 0x150000, 0x143000, 0x4f0000, 0x13be00, 0x140000, 0x7000, 0x739000),
    ] {
        let plan = Gb202NvencMemoryPlan::new(w, h).unwrap();
        let s = plan.surface;
        assert_eq!((s.pitch(), s.uv_offset(), s.chroma, s.bytes()), (pitch, y, uv, total));
        assert_eq!((plan.scratch_used, plan.coloc_stride), (used, stride));
        let b = plan.buffers;
        for (spec, bytes) in [
            (b.input, total), (b.dpb[0], total), (b.dpb[1], total), (b.scratch, history),
            (b.coloc, pool), (b.me_aux[0], me), (b.me_aux[1], me),
        ] {
            assert_eq!(spec, BufferSpec { bytes, alignment: 256, memory: Memory::Vram });
        }
        for (spec, bytes) in [(b.setup, 0x9000), (b.rc, 0x3000), (b.status, 4096), (b.zero_aux, aux), (b.bitstream, output)] {
            assert_eq!(spec, BufferSpec { bytes, alignment: 256, memory: Memory::CpuVisible });
        }
        assert_eq!(b.semaphore, BufferSpec { bytes: 4, alignment: 4, memory: Memory::CpuVisible });
        assert!(2 * stride <= pool && used <= history);
    }
}

/// The encoder's own records at sixteen resolutions (gb202-nvenc, "Buffer sizes by
/// resolution"): scratch used, motion stride, zero page bytes, output bytes.
#[test]
fn buffers_have_the_measured_size_at_every_resolution() {
    for (w, h, scratch, stride, aux, output) in [
        (256, 256, 0x18000, 0x4800, 0x2000, 0x1a000),
        (640, 360, 0x3c000, 0x10400, 0x3000, 0x59000),
        (1000, 700, 0x5f000, 0x2d600, 0x4000, 0x10a000),
        (1024, 768, 0x60000, 0x32000, 0x4000, 0x127000),
        (1280, 720, 0x78000, 0x3e800, 0x4000, 0x159000),
        (1366, 768, 0x81000, 0x43400, 0x4000, 0x18c000),
        (1440, 900, 0x87000, 0x57400, 0x5000, 0x1eb000),
        (1600, 900, 0x96000, 0x60e00, 0x5000, 0x222000),
        (1920, 1080, 0xb4000, 0x83400, 0x6000, 0x30c000),
        (1920, 1200, 0xb4000, 0x92400, 0x6000, 0x35d000),
        (2000, 1300, 0xbc000, 0xa8000, 0x7000, 0x3d4000),
        (2560, 1440, 0xf0000, 0xeb000, 0x7000, 0x560000),
        (2560, 1600, 0xf0000, 0xff000, 0x8000, 0x5f9000),
        (3440, 1440, 0x143000, 0x13be00, 0x7000, 0x739000),
        (3840, 2160, 0x168000, 0x205800, 0xa000, 0xc16000),
        (4096, 2304, 0x180000, 0x248000, 0xa000, 0xdc0000),
    ] {
        let plan = Gb202NvencMemoryPlan::new(w, h).unwrap();
        let b = plan.buffers;
        assert_eq!((plan.scratch_used, plan.coloc_stride, b.zero_aux.bytes, b.bitstream.bytes), (scratch, stride, aux, output), "{w}x{h}");
        let rows = |n: u32| n.next_multiple_of(16).next_multiple_of(32) as usize;
        let pitch = w.next_multiple_of(64) as usize;
        assert_eq!((plan.surface.uv_offset(), b.input.bytes), (pitch * rows(h), pitch * (rows(h) + (h.next_multiple_of(16) / 2).next_multiple_of(32) as usize)), "{w}x{h}");
    }
}

#[test]
fn one_allocation_holds_every_picture_a_session_takes() {
    let largest = Gb202NvencMemoryPlan::largest().all();
    for w in (16..=4096).step_by(22) {
        for h in (16..=4096).step_by(22) {
            let Ok(plan) = Gb202NvencMemoryPlan::new(w, h) else {
                assert!(w.div_ceil(16) * h.div_ceil(16) > MAX_MACROBLOCKS, "{w}x{h}");
                continue;
            };
            assert!(plan.buffers.all().iter().zip(&largest).all(|(need, have)| need.bytes <= have.bytes), "{w}x{h}");
        }
    }
    assert!(largest[..12].iter().all(|spec| spec.bytes % 4096 == 0), "the GPU maps whole pages: {largest:x?}");
    invalid(Gb202NvencMemoryPlan::new(4096, 2306));
}

#[test]
fn synthetic_nv12_interleaves_sectors_and_starts_uv_on_a_new_block() {
    let layout = Nv12Layout::new(82, 66).unwrap();
    assert_eq!((layout.pitch(), layout.uv_offset(), layout.bytes()), (128, 12288, 20480));
    let mut src = vec![0xee; 96 * 99];
    let mut dst = vec![0xba; layout.bytes() + 1];
    let mut expected = vec![0; layout.bytes()];
    for row in 0..99 {
        let (y, base) = if row < 66 { (row, 0) } else { (row - 66, 12288) };
        for x in 0..82 {
            let value = (1 + (row * 97 + x) % 253) as u8;
            src[row * 96 + x] = value;
            let block = (y / 16 * 2 + x / 64) * 1024;
            let gob = (y / 8 % 2) * 512;
            let strip = if row < 66 { 8 } else { 16 };
            let index = base + block + gob + (x % 64 / strip * 8 + y % 8) * strip + x % strip;
            expected[index] = value;
        }
    }
    layout.pack(&src, 96, &mut dst).unwrap();
    assert_eq!(dst[layout.bytes()], 0xba);
    assert_eq!(&dst[..layout.bytes()], expected);
    invalid(layout.pack(&src, 81, &mut dst));
    invalid(layout.pack(&src, usize::MAX, &mut dst));
    invalid(layout.pack(&src[1..], 96, &mut dst));
    invalid(layout.pack(&src, 96, &mut dst[2..]));
}

#[test]
fn pack_both_measured_sizes_without_copying_stride_or_chroma_padding() {
    for (width, height, pitch, uv, end_y, end_uv) in [
        (256, 256, 272, 0x10000, 0xffff, 0x17fff),
        (3440, 1440, 3456, 0x4bf000, 0x4bef7f, 0x71e77f),
    ] {
        let surface = Nv12Layout::new(width, height).unwrap();
        let rows = height as usize;
        let mut src = vec![0xee; pitch * (rows + rows / 2)];
        for (row, line) in src.chunks_exact_mut(pitch).enumerate() {
            line[..width as usize].fill(if row < rows { 16 } else { 128 });
        }
        let mut dst = vec![0xee; surface.bytes()];
        for frame in 0..2 {
            src[(rows - 1) * pitch + width as usize - 1] = 220 + frame;
            src[rows * pitch] = 100 + frame;
            src[rows * pitch + 1] = 150 + frame;
            src[(rows + rows / 2 - 1) * pitch + width as usize - 1] = 180 + frame;
            surface.pack(&src, pitch, &mut dst).unwrap();
            assert_eq!(dst[0], 16);
            assert_eq!(dst[end_y], 220 + frame);
            assert_eq!(&dst[uv..uv + 3], &[100 + frame, 150 + frame, 128]);
            assert_eq!(dst[end_uv], 180 + frame);
            if width == 3440 {
                assert_eq!(dst[end_y + 1], 0);
                assert_eq!(dst[end_uv + 1], 0);
                assert_eq!(dst[0x72bfff], 0);
            }
        }
    }
}

#[test]
fn dimensions_and_unmeasured_allocations_fail_cleanly() {
    for n in [0, 1, 14, 15, 17, 4095, 4097, 4098, u32::MAX] {
        invalid(Nv12Layout::new(n, 256));
        invalid(Nv12Layout::new(256, n));
        invalid(H264Headers::new(256, n, 30, Entropy::Cabac));
        invalid(Gb202NvencMemoryPlan::new(n, 256));
    }
    assert_eq!(Nv12Layout::new(16, 16).unwrap().bytes(), 4096);
    assert_eq!(Nv12Layout::new(4096, 4096).unwrap().bytes(), 0x1800000);
    invalid(Gb202NvencMemoryPlan::new(4096, 4096));
    invalid(H264Headers::new(256, 256, 0, Entropy::Cabac));
    invalid(H264Headers::new(16, 16, u32::MAX, Entropy::Cabac));
}

fn mappings(width: u32, height: u32) -> NvencBuffers<Mapping> {
    mapped(Gb202NvencMemoryPlan::new(width, height).unwrap().buffers)
}

fn mapped(b: NvencBuffers<BufferSpec>) -> NvencBuffers<Mapping> {
    let map = |va, spec: BufferSpec| Mapping { va: GpuPtr(va), bytes: spec.bytes };
    NvencBuffers {
        setup: map(0x1_2003_4000, b.setup),
        status: map(0x1_2010_0000, b.status),
        rc: map(0x1_2020_0000, b.rc),
        zero_aux: map(0x1_2030_0000, b.zero_aux),
        bitstream: map(0x1_2100_0000, b.bitstream),
        dpb: [map(0x1_2200_0000, b.dpb[0]), map(0x1_2300_0000, b.dpb[1])],
        scratch: map(0x1_2400_0000, b.scratch),
        coloc: map(0x1_2500_0000, b.coloc),
        me_aux: [map(0x1_2600_0000, b.me_aux[0]), map(0x1_2700_0000, b.me_aux[1])],
        input: map(0x1234_5678_9000_0000, b.input),
        semaphore: map(0x1_2800_0004, b.semaphore),
    }
}

impl Gb202NvencSession {
    /// A session over made-up addresses, for what drives one.
    pub(crate) fn over_test_memory(w: u32, h: u32, fps: u32, buffers: NvencBuffers<BufferSpec>) -> Self {
        Self::new(w, h, fps, mapped(buffers)).unwrap()
    }
}

fn session(w: u32, h: u32) -> Gb202NvencSession {
    Gb202NvencSession::new(w, h, 30, mappings(w, h)).unwrap()
}

#[test]
fn rejects_misalignment_short_mappings_overlap_and_overflow_before_submission() {
    let base = mappings(256, 256);
    let bind = |m| Gb202NvencSession::new(256, 256, 30, m);
    for fps in [0, 23, 241] {
        invalid(Gb202NvencSession::new(256, 256, fps, base));
    }
    let mut m = base;
    m.input.va = GpuPtr(0x1004);
    invalid(bind(m));
    m = base;
    m.dpb[1].bytes -= 1;
    invalid(bind(m));
    m = base;
    m.me_aux[0].va = GpuPtr(base.scratch.va.0 + 256);
    invalid(bind(m));
    m = base;
    m.coloc.va = GpuPtr(u64::MAX - 255);
    invalid(bind(m));
    m = base;
    m.setup.va = GpuPtr(0);
    invalid(bind(m));
    for va in [2, 1 << 40] {
        m = base;
        m.semaphore.va = GpuPtr(va);
        invalid(bind(m));
    }
}

#[derive(Clone, Copy)]
struct Capture {
    width: u32,
    height: u32,
    qp: u8,
    qp_word: u32,
    idr_qp: u32,
    bytes: u32,
    total_bits: u32,
    cost: u32,
}

const CAPTURES: [Capture; 3] = [
    Capture { width: 256, height: 256, qp: 23, qp_word: 0x121e1722, idr_qp: 18, bytes: 6261, total_bits: 0xc3a8, cost: 0x388c7 },
    Capture { width: 256, height: 256, qp: 30, qp_word: 0x18271e22, idr_qp: 24, bytes: 4725, total_bits: 0x93a8, cost: 0x37a4a },
    Capture { width: 3440, height: 1440, qp: 23, qp_word: 0x121e1722, idr_qp: 18, bytes: 189229, total_bits: 0x171968, cost: 0x4d292d },
];

fn check_image(actual: &[u8], expected: &[u32]) {
    assert_eq!(actual.len(), 4 * expected.len());
    for (i, &word) in expected.iter().enumerate() {
        assert_eq!(get(actual, 4 * i), word, "offset {:#06x}", i * 4);
    }
}

#[test]
fn rc_initial_state_matches_both_blocks_and_reserved_bytes() {
    let mut dst = vec![0x55; 0x3001];
    initialize_rc(&mut dst).unwrap();
    assert_eq!(dst.pop(), Some(0x55));
    let mut expected = vec![0; 0x3000 / 4];
    for start in [0, 64] {
        expected[start..start + 22].copy_from_slice(&[
            0x61a800, 0, 0x18, 0xc, 0x30, 0x18, 0x18, 0x18, 0xc, 0xc, 0xc,
            0x30, 0x30, 0x30, 0xf90, 0, 0, 0, 0, 0, 0x100, 0x1a,
        ]);
    }
    expected[0x4c / 4] = 0xfff70007;
    check_image(&dst, &expected);
    invalid(initialize_rc(&mut dst[1..]));
}

fn check_setup(actual: &[u8], c: Capture, idr: bool) {
    let mut expected = vec![0u32; 0x9000 / 4];
    let wide = c.width == 3440;
    let (size, pitch, y, uv, seq, budget, rate, scratch, output, aux) = if wide {
        (0x059f0d6f, 0x0d800d80, 0x25f8, 0x1368, 0x14493264, 0x14, 3, 0x14300, 0x739000, 0x700)
    } else {
        (0x00ff00ff, 0x01000100, 0x80, 0x40, 0x14491564, 0x61a, 0x104, 0x1800, 0x1a000, 0x200)
    };
    expected[..0xc0 / 4].copy_from_slice(&[
        0xcfb70006, size, pitch, 0, 0, 0, 0, 0,
        2, size, pitch, 0, 0, y, 0, uv,
        2, size, pitch, 0, 0, 0, 0, 0,
        2, seq, 0x500, 0xc0, c.qp_word, 0x33000000, 0x03063333, 0x100,
        0x100, 0x100, 0x1e00, 0x003d0900, 0x003d0900, if idr { 0x1e8480 } else { 0x1e4880 }, 0x003d0900, 0x001e8480,
        0xfa, 0xf9, budget, rate, rate, 0, 0x10040, 0x10100,
    ]);
    expected[0xc8 / 4..0xd8 / 4].fill(0xfefefefe);
    if !idr {
        expected[0xc8 / 4] = 0xfefefe00;
        expected[0xd8 / 4..0xe8 / 4].copy_from_slice(&[0xffffff01, !0, !0, !0]);
        for record in expected[0xe8 / 4..0x168 / 4].chunks_mut(4) {
            record.copy_from_slice(&[0xffff0100, !0, !0, !0]);
        }
        expected[0x168 / 4..0x170 / 4].fill(0xfefefefe);
        expected[0x17c / 4] = 0x00020001;
    }
    expected[0x180 / 4..0x1e0 / 4].copy_from_slice(&[
        0, 0, 0, 0x5000, 0x3000, 0x3c00, 0x4400, scratch,
        output, 0, if idr { 0x9c } else { 0x90 }, 0, 0, 0x100, 0x100, 0x7000,
        0, 0, 0x07000000, 0x00c80008, 0, aux, 0x100, 0,
    ]);
    expected[0x200 / 4] = 0x80031704;
    expected[0x208 / 4] = 0x999;
    let me = &mut expected[0x3000 / 4..0x309c / 4];
    me[..3].copy_from_slice(&[0x74002, 0x0f004001, 0x00fc1ffc]);
    if idr {
        me[3] = 0x28000000;
        me[5] = 0xa0000000;
        me[11] = 0x1c1c0000;
        me[12] = 0x1c;
    } else {
        me[3] = 0x29aa26ac;
        me[5] = 0xa2000000;
        me[6] = 0x1b6;
        me[11..14].copy_from_slice(&[0xff1e0c0c, 0x000c0c1e, 1]);
        for triple in me[14..32].chunks_mut(3) {
            triple.copy_from_slice(&[0xff0c0c00, 0xc0c, 1]);
        }
        me[36..].copy_from_slice(&[0x008c0000, 0x062d565b, 0x46880000]);
    }
    expected[0x3c00 / 4..0x3c40 / 4].copy_from_slice(&[
        0, 0x03ffffff, 0x0800000f, 0xffff0000, !0, 0x2ffff, 0xfffcfffe, 0xfffffffe,
        0, 0x30020, 2, 0x130009, 0xffff0000, 0x3ce2ffff, 0x99080000, if idr { 0x121 } else { 0x1a1 },
    ]);
    expected[0x4400 / 4..0x4454 / 4].copy_from_slice(&[
        0xaaff056b, 0xfffaa, 0xf0f0f, 0, 0x036e03ff, 0x02aa0334, 0x0334036e, 0x020002aa,
        0x02aa0334, 0x019a0200, 0x020002aa, 0x019a019a, 0x024a02aa, 0x01c80222, 0x0222024a, 0x015601c8,
        0x01c80222, 0x01240156, 0x015601c8, 0x01120124, 0x015602aa,
    ]);
    expected[0x4454 / 4..0x4474 / 4].fill(0x02aa02aa);
    expected[0x4474 / 4..0x4494 / 4].fill(0x01560156);
    expected[0x5000 / 4..0x5010 / 4].copy_from_slice(&if idr {
        [0x00900100, 0, 0x330000, 0]
    } else {
        [0x00b80100, 0, 0x330000, 1]
    });
    check_image(actual, &expected);
}

fn check_commands(frame: &PreparedFrame, wide: bool, idr: bool) {
    // All values here are literal PB words or offsets in 256-byte units.
    let index = u32::from(!idr);
    let uv = if wide { 0x4bf0 } else { 0x100 };
    let stride = if wide { 0x13be } else { 0x48 };
    let recon = if idr { 0x1220000 } else { 0x1230000 };
    let mut expected = vec![
        0x20018080, 1, 0x200181c0, 0x1303, 0x200181c1, index,
        0x600281c4, 0x1200340, 0, 0x600281c8, 0x1240000, 0,
    ];
    if !idr {
        expected.extend([0x600281ca, 0x1250000, 0]);
    }
    expected.extend([0x600281cb, 0x1250000 + index * stride, 0]);
    if !idr {
        expected.extend([0x600281ce, 0x1260000, 0, 0x600281cf, 0x1270000, 0]);
    }
    expected.extend([
        0x600281c9, 0x1202000, 0, 0x600281cc, recon, 0, 0x600281d3, recon + uv, 0,
        0x600281c6, 0x1201000, 0, 0x600281c7, 0x1210000, 0,
        0x600281cd, 0x78900000, 0x123456, 0x600281d0, 0x78900000 + uv, 0x123456,
        0x600281d1, 0x78900000 + uv, 0x123456, 0x600281c3, 0x1203000, 0,
    ]);
    if !idr {
        expected.extend([0x60028100, 0x1220000, 0, 0x60028110, 0x1220000 + uv, 0]);
    }
    expected.extend([
        0x200180c0, 0, 0x20018090, 1, 0x20018091, 0x28000004, 0x20018092, index + 1,
        0x200180c1, 0, 0x200180c1, 0x30000,
    ]);
    assert_eq!(frame.release_payload, index + 1);
    assert_eq!(frame.pushbuffer.words, expected);
}

fn idr_status(c: Capture) -> [u8; 128] {
    let mut record = [0; 128];
    for (offset, value) in [
        (8, c.total_bits), (0xc, c.total_bits - 32), (0x10, 0x10003),
        (0x14, c.idr_qp << 16), (0x1c, 0x61a800), (0x24, c.bytes),
        (0x28, if c.width == 256 { 256 } else { 19350 }),
        (0x2c, c.cost), (0x34, c.cost), (0x78, c.idr_qp << 16),
    ] {
        put(&mut record, offset, value);
    }
    record
}

// Revision 4 has P slice prefixes but no separate completed P status.
fn synthetic_p_status(c: Capture, index: u32) -> [u8; 128] {
    let mut record = idr_status(c);
    for (offset, value) in [
        (0, index), (8, 64), (0xc, 32), (0x10, 0x10000),
        (0x14, u32::from(c.qp) << 16), (0x24, 8), (0x78, u32::from(c.qp) << 16),
    ] {
        put(&mut record, offset, value);
    }
    record
}

#[test]
fn captured_status_counts_are_lengths_and_exclude_host_headers() {
    for c in CAPTURES {
        let record = idr_status(c);
        let parsed = CompletionStatus::parse(&record, c.bytes as usize).unwrap();
        assert_eq!(parsed, CompletionStatus {
            index: 0, error_status: 0, kind: FrameKind::Idr, total_bits: c.total_bits, payload_bits: c.total_bits - 32,
            slice_count: 1, avg_qp: c.idr_qp as u16, rc_echo: 6_400_000, slice_offset: 0,
            bytes: c.bytes as usize, macroblocks: if c.width == 256 { 0x100 } else { 0x4b96 },
            cost: [c.cost; 2], qp_echo: c.idr_qp << 16,
        });
        let mut r570_record = record;
        put(&mut r570_record, 4, 2);
        let r570_parsed = CompletionStatus::parse(&r570_record, c.bytes as usize).unwrap();
        assert_eq!(r570_parsed.error_status, 2);
        assert_eq!(r570_parsed.bytes, c.bytes as usize);
        if c.width == 3440 {
            // Silicon 3440x1440 flat-frame IDR emits 75 3-byte CABAC-zero / unit markers
            // past the 4-byte start code (slice_count = 0x4c = 76, overhead = 32 + 75*24 = 1832 bits).
            let mut cabac_stuffed = r570_record;
            put(&mut cabac_stuffed, 8, 48_528);
            put(&mut cabac_stuffed, 0xc, 46_696);
            put(&mut cabac_stuffed, 0x10, 0x004c_0003);
            put(&mut cabac_stuffed, 0x24, 6_066);
            let stuffed = CompletionStatus::parse(&cabac_stuffed, 0x739000).unwrap();
            assert_eq!((stuffed.slice_count, stuffed.bytes, stuffed.macroblocks), (76, 6_066, 0x4b96));
        }
        if c.width == 3440 {
            assert_eq!(parsed.bytes + 40 + 8 + 15 + 12, 189304);
        }
        invalid(CompletionStatus::parse(&record, c.bytes as usize - 1));
        invalid(CompletionStatus::parse(&record[..127], usize::MAX));
    }
}

#[test]
fn rejects_encoder_errors_corrupt_counts_and_wrapping_lengths() {
    let record = idr_status(CAPTURES[0]);
    for (offset, bad) in [
        (4, 4), (4, 0x80000000), (8, 0), (0xc, u32::MAX), (0x10, 3), (0x10, 0x20003),
        (0x10, 0x10002), (0x14, 52 << 16), (0x20, 1), (0x24, 0), (0x24, 5),
        (0x24, 6260), (0x24, 6262), (0x24, 0x20001875), (0x28, 0),
    ] {
        let mut corrupt = record;
        put(&mut corrupt, offset, bad);
        invalid(CompletionStatus::parse(&corrupt, usize::MAX));
    }
}

#[test]
fn every_setup_word_method_pair_and_slice_prefix_for_all_three_captures() {
    for c in CAPTURES {
        let mut encoder = session(c.width, c.height);
        let mut setup = vec![0xab; 0x9001];
        let idr = encoder.prepare_frame(FrameKind::Idr, c.qp, &mut setup).unwrap();
        assert_eq!(setup.pop(), Some(0xab));
        check_setup(&setup, c, true);
        check_commands(&idr, c.width == 3440, true);
        assert!(encoder.observe_release(1).unwrap());

        // Only the first eight slice bytes are known. Test exact bounded
        // assembly with a synthetic tail and a sentinel past the byte count.
        let mut output = vec![0x55; c.bytes as usize + 1];
        output[..8].copy_from_slice(&[0, 0, 0, 1, 0x65, 0xb8, 4, if c.qp == 23 { 8 } else { 0x2f }]);
        check_slice_prefix(&output[..8], idr.picture);
        output[c.bytes as usize] = 0xee;
        let packet = encoder.finish_frame(&idr_status(c), &output).unwrap();
        let headers = H264Headers::new(c.width, c.height, 30, Entropy::Cabac).unwrap();
        let boundary = headers.sps.len() + headers.pps.len();
        assert_eq!(&packet[..headers.sps.len()], headers.sps);
        assert_eq!(&packet[headers.sps.len()..boundary], headers.pps);
        assert_eq!(&packet[boundary..], &output[..c.bytes as usize]);

        let p = encoder.prepare_frame(FrameKind::P, c.qp, &mut setup).unwrap();
        check_setup(&setup, c, false);
        check_commands(&p, c.width == 3440, false);
        assert!(encoder.observe_release(2).unwrap());
        let slice = [0, 0, 0, 1, 0x61, 0xe0, 0x39, if c.qp == 23 { 0x3f } else { 0x11 }];
        check_slice_prefix(&slice, p.picture);
        let mut p_st = synthetic_p_status(c, 1);
        if c.width == 256 {
            // Silicon P-frame packs [15:0]=intra_mbs (60) and [31:16]=inter_mbs (196).
            put(&mut p_st, 0x28, (196 << 16) | 60);
        }
        assert_eq!(encoder.finish_frame(&p_st, &slice).unwrap(), slice);

        let next = encoder.prepare_frame(FrameKind::P, c.qp, &mut setup).unwrap();
        assert_eq!((next.picture.slot, get(&setup, 0x17c)), (0, 0x40002));
        let words = next.pushbuffer.words;
        assert!(words.windows(3).any(|w| w == [0x60028100, 0x1230000, 0]));
        assert!(words.windows(3).any(|w| w == [0x600281cc, 0x1220000, 0]));
        let stride = if c.width == 256 { 0x48 } else { 0x13be };
        assert!(words.windows(6).any(|w| w == [0x600281ca, 0x1250000 + stride, 0, 0x600281cb, 0x1250000, 0]));
        assert!(encoder.observe_release(3).unwrap());
        encoder.finish_frame(&synthetic_p_status(c, 2), &slice).unwrap();
        let reset = encoder.prepare_frame(FrameKind::Idr, c.qp, &mut setup).unwrap();
        assert_eq!((reset.picture.index, get(&setup, 0x17c), get(&setup, 0x180)), (3, 0, 1));
        assert_eq!(&setup[0xd8..0x170], &[0; 0x98]);
        assert_eq!(get(&setup, 0x3090), 0);
    }
}

#[test]
fn two_picture_slots_retire_in_order_without_reusing_pending_output() {
    let c = CAPTURES[0];
    let maps = mappings(c.width, c.height);
    let mut second = maps;
    for m in [&mut second.input, &mut second.setup, &mut second.status, &mut second.bitstream, &mut second.semaphore] {
        m.va.0 += 0x1000_0000;
    }
    invalid(session(c.width, c.height).with_second_slot(NvencBuffers { input: maps.input, ..second }));
    let mut encoder = session(c.width, c.height).with_second_slot(second).unwrap();
    let mut setup = vec![0; SETUP_BYTES];
    let idr = encoder.prepare_frame(FrameKind::Idr, c.qp, &mut setup).unwrap();
    let predicted = encoder.prepare_frame(FrameKind::P, c.qp, &mut setup).unwrap();
    assert_eq!((idr.picture.slot, predicted.picture.slot, predicted.picture.index), (0, 1, 1));
    assert!(predicted.pushbuffer.words.windows(2).any(|w| w == [(second.setup.va.0 >> 8) as u32, 0]));
    assert_eq!(encoder.next_slot(), None);
    invalid(encoder.prepare_frame(FrameKind::P, c.qp, &mut setup));
    assert!(!encoder.observe_release(2).unwrap());
    assert!(encoder.observe_release(1).unwrap());
    let mut slice = vec![0; c.bytes as usize];
    slice[..5].copy_from_slice(&[0, 0, 0, 1, 0x65]);
    encoder.finish_frame(&idr_status(c), &slice).unwrap();
    assert_eq!(encoder.next_slot(), Some(0));
    let third = encoder.prepare_frame(FrameKind::P, c.qp, &mut setup).unwrap();
    assert_eq!((third.picture.slot, third.picture.index), (0, 2));
    assert!(encoder.observe_release(2).unwrap());
    let p = [0, 0, 0, 1, 0x61, 0xe0, 0x39, 8];
    assert_eq!(encoder.finish_frame(&synthetic_p_status(c, 1), &p).unwrap(), p);
    assert_eq!(encoder.next_slot(), Some(1));
}

#[test]
fn adaptive_qp_tracks_rate_changes_without_steps_or_stream_restarts() {
    let mut encoder = Gb202NvencSession::new(1920, 1080, 60, mappings(1920, 1080)).unwrap();
    let mut setup = vec![0; SETUP_BYTES];
    let mut last_qp: Option<u8> = None;
    let mut index = 0;
    for kbps in [6_000, 12_000, 24_000, 8_000, 8_001, 0] {
        let bps = if kbps == 0 { DEFAULT_BITRATE_KBPS } else { kbps } * 1000;
        let mut last_second = 0;
        for i in 0..180 {
            let kind = if index == 0 { FrameKind::Idr } else { FrameKind::P };
            let prepared = encoder.prepare_at_rate(kind, kbps, &mut setup).unwrap();
            assert_eq!(prepared.picture.index, index);
            assert_eq!(get(&setup, 0x9c), bps);
            assert_eq!(get(&setup, 0xb0), bps / 60 / 8160);
            let qp = setup[0x71];
            assert!(qp <= 51 && last_qp.is_none_or(|last| qp.abs_diff(last) <= 2));
            last_qp = Some(qp);

            // A repeatable scene whose encoded size falls with the selected QP.
            let bytes = 25_000 * 28 * 28 / (u32::from(qp) + 5).pow(2);
            let mut raw = idr_status(CAPTURES[0]);
            for (at, value) in [
                (0, index), (8, bytes * 8), (0xc, bytes * 8 - 32),
                (0x10, if index == 0 { 0x10003 } else { 0x10000 }),
                (0x14, u32::from(qp) << 16), (0x24, bytes), (0x28, 8160),
            ] {
                put(&mut raw, at, value);
            }
            assert!(encoder.observe_release(prepared.release_payload).unwrap());
            let status = CompletionStatus::parse(&raw, encoder.plan().buffers.bitstream.bytes).unwrap();
            assert_eq!(encoder.retire_frame(status).unwrap(), index == 0);
            if i >= 120 { last_second += status.total_bits; }
            index += 1;
        }
        assert!(last_second.abs_diff(bps) < bps / 50, "target {bps}, got {last_second}");
    }
}

#[test]
fn feedback_uses_the_released_slots_rate_and_rc_echo() {
    let mut second = mappings(256, 256);
    for m in [&mut second.input, &mut second.setup, &mut second.status, &mut second.bitstream, &mut second.semaphore] {
        m.va.0 += 0x1000_0000;
    }
    let mut encoder = session(256, 256).with_second_slot(second).unwrap();
    let mut setup = vec![0; SETUP_BYTES];
    invalid(encoder.prepare_at_rate(FrameKind::Idr, u32::MAX, &mut setup));
    assert!(encoder.feedback.is_none());
    let first = encoder.prepare_at_rate(FrameKind::Idr, 500, &mut setup).unwrap();
    let qp = setup[0x71];
    let next = encoder.prepare_at_rate(FrameKind::P, 4_000, &mut setup).unwrap();
    for frame in [&first, &next] {
        assert!(frame.pushbuffer.words.windows(3).any(|w| w == [0x600281c9, (second.rc.va.0 >> 8) as u32, 0]));
    }
    assert_eq!(setup[0x71], qp);
    let mut status = CompletionStatus::parse(&idr_status(CAPTURES[0]), 6261).unwrap();
    status.rc_echo = 100;
    assert!(!encoder.observe_release(next.release_payload).unwrap());
    invalid(encoder.retire_frame(status));
    assert!(encoder.observe_release(first.release_payload).unwrap());
    invalid(encoder.retire_frame(CompletionStatus { macroblocks: 255, ..status }));
    assert_eq!(encoder.feedback.as_ref().unwrap().debt, 0);
    assert!(encoder.retire_frame(status).unwrap());
    let feedback = encoder.feedback.as_ref().unwrap();
    assert_eq!(feedback.debt, 100 * 30);
    assert_eq!(feedback.qp(), qp + 2);
    assert!(encoder.observe_release(next.release_payload).unwrap());
    let status = CompletionStatus::parse(&synthetic_p_status(CAPTURES[0], 1), 8).unwrap();
    assert!(!encoder.retire_frame(status).unwrap());
    assert_eq!(encoder.feedback.as_ref().unwrap().qp(), qp);
    encoder.restart([256, 256, 30]).unwrap();
    assert!(encoder.feedback.is_none());
}

#[test]
fn session_requires_release_matching_status_and_valid_output_before_dpb_advance() {
    let mut encoder = session(256, 256);
    let mut setup = vec![0xff; 0x9000];
    let mut output = vec![0x66; 6261];
    let status = idr_status(CAPTURES[0]);
    invalid(encoder.observe_release(0));
    invalid(encoder.prepare_frame(FrameKind::P, 23, &mut setup));
    invalid(encoder.prepare_frame(FrameKind::Idr, 52, &mut setup));
    invalid(encoder.prepare_frame(FrameKind::Idr, 23, &mut setup[1..]));
    assert!(setup.iter().all(|&b| b == 0xff));
    let frame = encoder.prepare_frame(FrameKind::Idr, 23, &mut setup).unwrap();
    assert_eq!(frame.release_payload, 1);
    assert!(!encoder.observe_release(0).unwrap());
    invalid(encoder.finish_frame(&status, &output));
    invalid(encoder.prepare_frame(FrameKind::Idr, 23, &mut setup));
    assert!(encoder.observe_release(1).unwrap());
    invalid(encoder.finish_frame(&status, &output));
    output[..5].copy_from_slice(&[0, 0, 0, 1, 0x65]);
    invalid(encoder.finish_frame(&status, &output[1..]));
    for (offset, value) in [(0, 1), (4, 4), (0x10, 0x10000), (0x28, 255)] {
        let mut stale = status;
        put(&mut stale, offset, value);
        invalid(encoder.finish_frame(&stale, &output));
    }
    let mut over = status;
    let n = 0x1a001;
    put(&mut over, 8, n * 8);
    put(&mut over, 0xc, n * 8 - 32);
    put(&mut over, 0x24, n);
    output.resize(n as usize, 0x66);
    invalid(encoder.finish_frame(&over, &output));
    invalid(encoder.prepare_frame(FrameKind::P, 23, &mut setup));
    encoder.finish_frame(&status, &output).unwrap();
    invalid(encoder.finish_frame(&status, &output));
    encoder.prepare_frame(FrameKind::P, 23, &mut setup).unwrap();
    assert!(!encoder.observe_release(1).unwrap());
    invalid(encoder.finish_frame(&synthetic_p_status(CAPTURES[0], 1), &[0, 0, 0, 1, 0x61, 0xe0]));
}

#[test]
fn qp_presets_only_change_one_word_and_boundaries_do_not_wrap() {
    let mut low = vec![0; 0x9000];
    let mut high = low.clone();
    for (qp, word) in [(0, 0x22), (51, 0x33333322)] {
        session(256, 256).prepare_frame(FrameKind::Idr, qp, &mut low).unwrap();
        assert_eq!(get(&low, 0x70), word);
    }
    session(256, 256).prepare_frame(FrameKind::Idr, 23, &mut low).unwrap();
    session(256, 256).prepare_frame(FrameKind::Idr, 30, &mut high).unwrap();
    let changed: Vec<_> = (0..0x9000).step_by(4).filter(|&i| get(&low, i) != get(&high, i)).collect();
    assert_eq!(changed, [0x70]);
}

#[test]
fn assembler_rejects_bad_start_codes_missing_payload_and_wrong_types() {
    let h = H264Headers::new(256, 256, 30, Entropy::Cabac).unwrap();
    let valid = [0, 0, 0, 1, 0x65, 0xb8, 0x04, 0x08];
    invalid(assemble_annex_b_frame(true, &h.sps, &h.pps, &valid[1..]));
    invalid(assemble_annex_b_frame(true, &h.sps, &h.pps, &valid[..5]));
    invalid(assemble_annex_b_frame(false, &[], &[], &valid));
    invalid(assemble_annex_b_frame(true, &h.pps, &h.sps, &valid));
    invalid(assemble_annex_b_frame(true, &h.sps, &[], &valid));
}

struct Reader {
    bytes: Vec<u8>,
    pos: usize,
}

impl Reader {
    fn nal(nal: &[u8], header: u8) -> Self {
        assert_eq!(&nal[..5], &[0, 0, 0, 1, header]);
        let ebsp = &nal[5..];
        let mut bytes = Vec::new();
        for (i, &v) in ebsp.iter().enumerate() {
            if i >= 2 && ebsp[i - 2..i] == [0, 0] {
                assert!(v >= 3, "unescaped start-code emulation at {i}");
                if v == 3 {
                    assert!(ebsp[i + 1] <= 3);
                    continue;
                }
            }
            bytes.push(v);
        }
        Self { bytes, pos: 0 }
    }

    fn bits(&mut self, n: usize) -> u64 {
        let mut value = 0;
        for _ in 0..n {
            let bit = self.bytes[self.pos / 8] >> (7 - self.pos % 8) & 1;
            value = value * 2 + u64::from(bit);
            self.pos += 1;
        }
        value
    }

    fn flag(&mut self) -> bool {
        self.bits(1) != 0
    }

    fn ue(&mut self) -> u64 {
        let mut zeros = 0;
        while !self.flag() {
            zeros += 1;
        }
        (1 << zeros) - 1 + self.bits(zeros)
    }

    fn se(&mut self) -> i64 {
        let code = self.ue() as i64;
        if code % 2 == 0 { -(code / 2) } else { (code + 1) / 2 }
    }

    fn trailing(mut self) {
        assert!(self.flag());
        while self.pos % 8 != 0 {
            assert!(!self.flag());
        }
        assert_eq!(self.pos, self.bytes.len() * 8);
    }
}

fn check_slice_prefix(nal: &[u8], picture: Picture) {
    let idr = picture.kind == FrameKind::Idr;
    let mut r = Reader::nal(nal, if idr { 0x65 } else { 0x61 });
    assert_eq!(r.ue(), 0); // first MB
    assert_eq!(r.ue(), if idr { 2 } else { 0 });
    assert_eq!(r.ue(), 0); // PPS id
    assert_eq!(r.bits(8), u64::from(picture.frame_num));
    if idr {
        assert_eq!(r.ue(), u64::from(picture.idr_pic_id));
        assert!(!r.flag() && !r.flag()); // no_output_of_prior_pics, long_term_reference
    } else {
        assert!(r.flag()); // override PPS default of three L0 entries
        assert_eq!(r.ue() + 1, 1);
        assert!(!r.flag() && !r.flag()); // list modification, adaptive marking
        assert_eq!(r.ue(), 0); // CABAC init
    }
}

fn parse_sps(nal: &[u8], width: u32, height: u32, fps: u32, level: u8) {
    let mut r = Reader::nal(nal, 0x67);
    assert_eq!((r.bits(8), r.bits(8), r.bits(8)), (100, 0, u64::from(level)));
    assert_eq!((r.ue(), r.ue(), r.ue(), r.ue()), (0, 1, 0, 0)); // SPS 0, 4:2:0, 8 bits
    assert!(!r.flag());
    assert!(!r.flag());
    assert_eq!((r.ue() + 4, r.ue(), r.ue()), (8, 2, 3)); // frame_num bits, POC type, refs
    assert!(!r.flag());
    let cols = r.ue() as u32 + 1;
    let rows = r.ue() as u32 + 1;
    assert_eq!((cols, rows), (width.div_ceil(16), height.div_ceil(16)));
    assert!(r.flag() && r.flag());
    let crop = r.flag();
    assert_eq!(crop, width % 16 != 0 || height % 16 != 0);
    let [left, right, top, bottom] = if crop {
        [r.ue(), r.ue(), r.ue(), r.ue()]
    } else {
        [0; 4]
    };
    assert_eq!((left, top), (0, 0));
    assert_eq!(cols * 16 - 2 * right as u32, width);
    assert_eq!(rows * 16 - 2 * bottom as u32, height);
    assert!(r.flag()); // VUI
    assert!(r.flag());
    assert_eq!(r.bits(8), 1);
    assert_eq!(r.bits(3), 0);
    assert!(r.flag());
    let (ticks, scale, fixed) = (r.bits(32), r.bits(32), r.flag());
    assert_eq!((ticks, scale, fixed), (1000, u64::from(fps) * 2000, true));
    assert!(r.flag());
    assert_eq!((r.ue(), r.bits(4), r.bits(4)), (0, 0, 0));
    assert_eq!(((r.ue() + 1) << 6, (r.ue() + 1) << 4, r.flag()), (2_000_000, 4_000_000, false));
    assert_eq!((r.bits(5), r.bits(5), r.bits(5), r.bits(5)), (23, 15, 5, 2));
    assert!(!r.flag() && !r.flag() && r.flag());
    assert!(r.flag() && r.flag());
    assert_eq!((r.ue(), r.ue(), r.ue(), r.ue()), (0, 0, 13, 9));
    assert_eq!((r.ue(), r.ue()), (0, 3)); // reorder, buffering
    r.trailing();
}

fn parse_pps(nal: &[u8], entropy: Entropy) {
    let mut r = Reader::nal(nal, 0x68);
    assert_eq!((r.ue(), r.ue()), (0, 0));
    assert_eq!(r.flag(), entropy == Entropy::Cabac);
    assert!(!r.flag());
    assert_eq!((r.ue(), r.ue() + 1, r.ue() + 1), (0, 3, 1));
    assert_eq!(r.bits(3), 0);
    assert_eq!((r.se(), r.se(), r.se()), (0, 0, 0));
    assert!(r.flag() && !r.flag() && !r.flag());
    assert!(r.flag() && !r.flag()); // 8x8, no scaling matrix
    assert_eq!(r.se(), 0);
    r.trailing();
}

#[test]
fn captured_annex_b_headers_are_byte_exact() {
    let wide = H264Headers::new(3440, 1440, 30, Entropy::Cabac).unwrap();
    assert_eq!(wide.sps, [
        0, 0, 0, 1, 0x67, 0x64, 0, 0x32, 0xac, 0x2b, 0x20, 0x06, 0xb8, 0x16, 0xb6, 0x02,
        0x20, 0, 0, 0x7d, 0, 0, 0x1d, 0x4c, 0x1c, 0, 0, 0x0f, 0x42, 0x40, 0, 0x0f,
        0x42, 0x41, 0x77, 0x94, 0x47, 0xc7, 0x0a, 0x92,
    ]);
    assert_eq!(wide.pps, [0, 0, 0, 1, 0x68, 0xeb, 0x8f, 0x2c]);
    let small = H264Headers::new(256, 256, 30, Entropy::Cabac).unwrap();
    assert_eq!(small.pps, wide.pps);
    parse_sps(&wide.sps, 3440, 1440, 30, 50);
    parse_sps(&small.sps, 256, 256, 30, 21);
    parse_pps(&wide.pps, Entropy::Cabac);
}

#[test]
fn sixty_hz_level_matches_picture_setup_and_sps() {
    let mut encoder = Gb202NvencSession::new(3440, 1440, 60, mappings(3440, 1440)).unwrap();
    let mut setup = vec![0; 0x9000];
    encoder.prepare_frame(FrameKind::Idr, 23, &mut setup).unwrap();
    assert_eq!(get(&setup, 0x64), 0x14493464);
    assert_eq!(encoder.headers.sps[7], 52);
    parse_sps(&encoder.headers.sps, 3440, 1440, 60, 52);
    parse_pps(&encoder.headers.pps, Entropy::Cabac);
}

/// The parameter sets the reference encoder writes at high refresh rates, cropped ones too.
#[test]
fn captured_high_rate_headers_are_byte_exact() {
    let hex = |s: &str| -> Vec<u8> { (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect() };
    for (w, h, fps, sps) in [
        (3440, 1440, 60, "0000000167640034ac2b2006b816b6022000007d00003a981c00000f4240000f4241779447c70a92"),
        (3440, 1440, 120, "000000016764003cac2b2006b816b6022000007d000075301c00000f4240000f4241779447c70a92"),
        (3440, 1440, 240, "000000016764003dac2b2006b816b6022000007d0000ea601c00000f4240000f4241779447c70a92"),
        (1920, 1080, 120, "0000000167640033ac2b200f0044fcb808800001f40001d4c07000003d0900003d0905de511f1c2a48"),
        (1920, 1080, 240, "0000000167640034ac2b200f0044fcb808800001f40003a9807000003d0900003d0905de511f1c2a48"),
        (3840, 2160, 120, "000000016764003cac2b200780087d808800001f40001d4c0700000303d0900003d0905de511f1c2a480"),
    ] {
        let headers = H264Headers::new(w, h, fps, Entropy::Cabac).unwrap();
        assert_eq!(headers.sps, hex(sps), "{w}x{h}@{fps}");
    }
}

/// Sizes and rates follow one another in one allocation. Each stream starts with an IDR of its
/// own size, and nothing of it depends on the stream before.
#[test]
fn a_session_restarts_at_any_size_and_rate_with_a_clean_idr() {
    let first = mapped(Gb202NvencMemoryPlan::largest());
    let mut second = first;
    for m in [&mut second.input, &mut second.setup, &mut second.status, &mut second.bitstream, &mut second.semaphore] {
        m.va.0 += 0x1000_0000;
    }
    let mut encoder = Gb202NvencSession::new(3440, 1440, 120, first).unwrap().with_second_slot(second).unwrap();
    let setup_of = |encoder: &mut Gb202NvencSession, kind| {
        let mut setup = vec![0xff; SETUP_BYTES];
        (encoder.prepare_frame(kind, 23, &mut setup).unwrap(), setup)
    };
    for _ in 0..3 {
        for (w, h, fps, level) in [
            (1920, 1080, 120, 51), (2560, 1440, 120, 52), (1440, 900, 60, 42), (3840, 2160, 120, 60),
            (3840, 2160, 240, 61), (3840, 2160, 60, 52), (1366, 768, 240, 52), (3440, 1440, 240, 61),
        ] {
            encoder.restart([w, h, fps]).unwrap();
            assert_eq!(encoder.format(), [w, h, fps]);
            assert_eq!((encoder.maps[0], encoder.maps[1]), (first, second), "no buffer moves");
            invalid(encoder.prepare_frame(FrameKind::P, 23, &mut vec![0; SETUP_BYTES]));
            let (idr, setup) = setup_of(&mut encoder, FrameKind::Idr);
            assert_eq!((idr.picture.index, idr.picture.slot, idr.release_payload), (0, 0, 1));
            let size = |w: u32, h: u32| (h - 1) << 16 | (w - 1);
            let coded = size(w.next_multiple_of(16), h.next_multiple_of(16));
            assert_eq!([0x04, 0x24, 0x44].map(|at| get(&setup, at)), [coded, size(w, h), coded]);
            assert_eq!((get(&setup, 0x64), get(&setup, 0x88)), (0x14490064 | level << 8, fps << 8));
            parse_sps(&encoder.headers.sps, w, h, fps, level as u8);
            // its first frames take no reference outside themselves, and it is the same stream
            // one that never had another size would give
            let mut fresh = Gb202NvencSession::new(w, h, fps, first).unwrap().with_second_slot(second).unwrap();
            let (same, image) = setup_of(&mut fresh, FrameKind::Idr);
            assert!((same.pushbuffer.words, image) == (idr.pushbuffer.words, setup), "{w}x{h}@{fps}");
            let (p, _) = setup_of(&mut encoder, FrameKind::P);
            assert_eq!((p.picture.slot, p.release_payload), (1, 2));
        }
    }
    for format in [[4096, 4096, 60], [1921, 1080, 60], [1920, 1080, 241]] {
        invalid(encoder.restart(format));
        assert_eq!(encoder.format(), [3440, 1440, 240], "a refused format leaves the session as it was");
    }
}

#[test]
fn round_trip_cropped_even_pictures_entropy_and_timing() {
    for (width, height, fps, level) in [
        (16, 16, 30, 21), (18, 30, 30, 21), (254, 256, 30, 21), (256, 242, 30, 21),
        (1920, 1080, 60, 42), (3438, 1438, 60, 52), (4096, 4096, 60, 60),
    ] {
        for entropy in [Entropy::Cabac, Entropy::Cavlc] {
            let headers = H264Headers::new(width, height, fps, entropy).unwrap();
            parse_sps(&headers.sps, width, height, fps, level);
            parse_pps(&headers.pps, entropy);
        }
    }
}

#[test]
fn exp_golomb_extremes_and_all_emulation_prevention_cases() {
    let mut b = Rbsp::default();
    for byte in 0..=4 {
        b.bits(0, 16);
        b.bits(byte, 8);
    }
    let unsigned = [0, 1, 2, 3, 15, 16, 255, 65535, u32::MAX];
    let signed = [0, -1, 1, -2, 2, -26, 25, i32::MIN, i32::MAX];
    for u in unsigned {
        b.ue(u);
    }
    for i in signed {
        b.se(i);
    }
    let nal = b.annex_b(0x67);
    let mut r = Reader::nal(&nal, 0x67);
    for byte in 0..=4 {
        assert_eq!(r.bits(24), byte);
    }
    for u in unsigned {
        assert_eq!(r.ue(), u64::from(u));
    }
    for i in signed {
        assert_eq!(r.se(), i64::from(i));
    }
    r.trailing();
}
