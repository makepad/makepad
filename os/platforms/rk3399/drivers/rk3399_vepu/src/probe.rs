//! The first-use checks on real silicon (§6, P0 to P2, with parts of P4 and P7). Small synthetic
//! pictures settle what the hardware card left open, and every answer goes to the log. The hex
//! dump of the P3 colour bars, with its parameter sets, decodes offline.
//!
//! Without a decoder at hand, a stream's size is the evidence: P2's picture has identical rows,
//! so any wrong row length, pixel size or pixel order adds detail that costs many more bytes. The
//! same picture as NV12, whose layout has nothing open, gives the size to expect.

use crate::encoder::{Board, Hex, LengthSource, Outputs, Vepu};
use crate::params::{read_slice_start, start_code, write_parameter_sets};
use crate::regs::{self, Input, PicSize, Slice};
use crate::VepuError;
use alloc::{vec, vec::Vec};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};

const WIDTH: u32 = 192;
const HEIGHT: u32 = 128;
/// P2's rows are longer than its pixels, and the gap holds noise.
const RGB_STRIDE: u32 = 1024;
/// The widest misreading (pixels taken as four times the stride) stays inside the buffer.
const INPUT_BYTES: usize = RGB_STRIDE as usize * 4 * HEIGHT as usize;
/// More than a 192x128 picture can take; the part checked for its last written byte.
const CHECKED: usize = 64 << 10;
const FILL: u8 = 0xa5;
const PROBE_QP: u8 = 20;
/// Bytes of the P3 picture written to the log.
const DUMP: usize = 1024;
/// P3's bars, left to right, as B, G, R: white, black, red, green, blue, grey.
const BARS: [[u8; 3]; 6] = [[255; 3], [0; 3], [0, 0, 255], [0, 255, 0], [255, 0, 0], [128; 3]];
/// In captures that are not for decoding, values no other field holds (P4).
const MARKED_IDR: u8 = 9;
const MARKED_FRAME_NUM: u16 = 0x5a5a;

/// The output swaps P1 tries, the expected one first.
const OUTPUT_SWAPS: [u32; 8] = [
    regs::SWAP_OUT_ALL, 0, 0x1000_0000, 0x0800_0000, 0x0400_0000, 0x1800_0000, 0x1400_0000, 0x0c00_0000,
];

struct Shot {
    out: Outputs,
    bytes: Vec<u8>,
    /// One past the last byte the hardware changed.
    written: usize,
    table: u32,
}

impl<M: Mmio, A: DmaAlloc, C: Clock, P: Board> Vepu<M, A, C, P> {
    /// Brings the block up and runs the probes. The identity word, once H.264 comes out.
    pub fn bring_up(&mut self) -> Result<u32, VepuError> {
        let id = match self.power_up() {
            Ok(id) => id,
            Err(e) => {
                self.board.log(format_args!("[vepu] P0 FAIL: {e:?}, no hardware encoder"));
                return Err(e);
            }
        };
        let config = self.regs.r32(regs::swreg(regs::CONFIG));
        self.board.log(format_args!(
            "[vepu] P0 PASS: identity={id:#010x} config={config:#010x} max_width={} mmu_status={:#x}",
            config & 0xfff, self.regs.r32(0x804),
        ));
        self.ensure_common()?;
        let size = PicSize::new(WIDTH, HEIGHT)?;
        let recon = self.recon_pair(size)?;
        let result = match self.buffer(INPUT_BYTES) {
            Ok(picture) => {
                let planes = [recon[0].bus() as u32, recon[1].bus() as u32];
                let result = self.probe_output(size, &picture, planes).and_then(|()| self.probe_rgb(size, &picture, planes));
                let intact = Self::guards_intact(size, &recon);
                self.board.log(format_args!("[vepu] P7 {}: reconstruction guard pages", if intact { "PASS" } else { "FAIL (overrun)" }));
                self.release(picture);
                result
            }
            Err(e) => Err(e),
        };
        recon.into_iter().for_each(|b| self.release(b));
        match result {
            Ok(()) => {
                self.board.log(format_args!("[vepu] ready: {:?}", self.tuning));
                Ok(id)
            }
            Err(e) => {
                self.board.log(format_args!("[vepu] probes failed: {e:?}, no hardware encoder"));
                Err(e)
            }
        }
    }

    /// Frees a buffer, unless a stuck engine may still use it.
    fn release(&mut self, buf: A::Buf) {
        if self.is_dead() { core::mem::forget(buf) } else { self.alloc.free(buf) }
    }

    /// One small picture, with the whole written part of the stream buffer.
    fn shoot(&mut self, size: PicSize, input: Input, slice: Slice, planes: (u32, u32)) -> Result<Shot, VepuError> {
        let fill = vec![FILL; CHECKED];
        self.common.as_ref().ok_or(VepuError::NoMemory)?.stream.write(0, &fill);
        let out = self.run_picture(size, input, slice, PROBE_QP, planes)?;
        let common = self.common.as_ref().ok_or(VepuError::NoMemory)?;
        let mut bytes = fill;
        common.stream.read(0, &mut bytes);
        let written = bytes.iter().rposition(|b| *b != FILL).map_or(0, |i| i + 1);
        Ok(Shot { out, bytes, written, table: common.nal_table.r32(0) })
    }

    /// P1: a grey NV12 IDR. Output byte order, NAL header, length register, macroblock count.
    fn probe_output(&mut self, size: PicSize, picture: &A::Buf, [a, b]: [u32; 2]) -> Result<(), VepuError> {
        fill_rows(picture, INPUT_BYTES, |row| row.fill(0x80));
        let base = picture.bus() as u32;
        let input = Input { luma: base, chroma: base + WIDTH * HEIGHT, row_length: WIDTH, format: regs::FORMAT_NV12, swap: regs::SWAP_IN_ALL };
        // The count itself is one of the questions.
        self.tuning.counts_macroblocks = false;
        for swap in OUTPUT_SWAPS {
            self.tuning.output_swap = swap;
            let shot = self.shoot(size, input, Slice::Idr { idr_pic_id: MARKED_IDR }, (a, b))?;
            let Shot { out, ref bytes, written, table } = shot;
            self.board.log(format_args!(
                "[vepu] P1 swap={swap:#010x} swreg53={} ({} bytes if bits) nal_table={table} last_written={written} macroblocks={}/{} qp={} swreg109={:#x} {} us",
                out.length, out.length / 8, out.macroblocks, size.macroblocks(), out.average_qp, out.status, out.ns / 1000,
            ));
            self.board.log(format_args!("[vepu] P1 IDR bytes: {}", Hex(&bytes[..written.clamp(8, 32)])));
            let header = start_code(bytes).map(|n| bytes[n]);
            if header.is_none_or(|h| h & 0x9f != 5) {
                continue;
            }
            self.tuning.counts_macroblocks = out.macroblocks == size.macroblocks();
            // The last burst may pad the stream, and its last byte may equal the fill.
            let near = |n: u32| written.abs_diff(n as usize) <= 16;
            self.tuning.length = if near(out.length.div_ceil(8)) {
                LengthSource::Bits
            } else if near(out.length) {
                LengthSource::Bytes
            } else if near(table) {
                LengthSource::NalTable
            } else {
                self.board.log(format_args!("[vepu] P1 FAIL: no length source agrees with the bytes written"));
                return Err(VepuError::Probe);
            };
            self.board.log(format_args!(
                "[vepu] P1 PASS: NAL header {:#04x}, length from {:?}, macroblock count {}",
                header.unwrap_or(0), self.tuning.length, if self.tuning.counts_macroblocks { "agrees" } else { "DISAGREES (not checked from here on)" },
            ));
            let slice = read_slice_start(bytes);
            let marked = slice.is_some_and(|s| s.idr_pic_id == Some(MARKED_IDR.into()) && s.frame_num == 0);
            self.board.log(format_args!("[vepu] P4 {}: IDR slice header {slice:?}", if marked { "PASS" } else { "FAIL" }));
            return Ok(());
        }
        self.board.log(format_args!("[vepu] P1 FAIL: no output byte order gives a start code and an IDR NAL"));
        Err(VepuError::Probe)
    }

    /// P2: which format number, row unit and pixel order read a padded BGRA picture.
    fn probe_rgb(&mut self, size: PicSize, picture: &A::Buf, [a, b]: [u32; 2]) -> Result<(), VepuError> {
        let base = picture.bus() as u32;
        let idr = Slice::Idr { idr_pic_id: 0 };
        // The same grey values as NV12: Y is the value itself, chroma is flat.
        let mut y = 0;
        fill_rows_of(picture, WIDTH as usize, HEIGHT as usize * 3 / 2, |row| {
            for (x, v) in row.iter_mut().enumerate() {
                *v = if y < HEIGHT { shade(x as u32) } else { 0x80 };
            }
            y += 1;
        });
        let nv12 = Input { luma: base, chroma: base + WIDTH * HEIGHT, row_length: WIDTH, format: regs::FORMAT_NV12, swap: regs::SWAP_IN_ALL };
        let shot = self.shoot(size, nv12, idr, (a, b))?;
        let expected = self.stream_length(&shot.out)?;
        self.board.log(format_args!("[vepu] P2 reference: the picture as NV12 takes {expected} bytes"));

        let mut noise = 0x2545_f491u32;
        fill_rows_of(picture, RGB_STRIDE as usize, INPUT_BYTES / RGB_STRIDE as usize, |row| {
            for (x, px) in row.chunks_exact_mut(4).enumerate() {
                noise ^= noise << 13;
                noise ^= noise >> 17;
                noise ^= noise << 5;
                let v = shade(x as u32);
                px.copy_from_slice(&if (x as u32) < WIDTH { [v, v, v, 0xff] } else { noise.to_le_bytes() });
            }
        });
        let pixels = RGB_STRIDE / 4;
        let candidates = [
            (regs::FORMAT_RGB32, false, regs::SWAP_IN_32),
            (regs::FORMAT_RGB32, true, regs::SWAP_IN_32),
            (regs::FORMAT_RGB32, false, 0),
            (regs::FORMAT_RGB32_ALT, false, regs::SWAP_IN_32),
            (regs::FORMAT_RGB32_ALT, true, regs::SWAP_IN_32),
            (regs::FORMAT_RGB32_ALT, false, 0),
        ];
        let mut best: Option<(usize, usize)> = None;
        for (i, &(format, in_bytes, swap)) in candidates.iter().enumerate() {
            let row_length = if in_bytes { RGB_STRIDE } else { pixels };
            let input = Input { luma: base, chroma: base, row_length, format, swap };
            let taken = self.shoot(size, input, idr, (a, b)).and_then(|s| self.stream_length(&s.out));
            self.board.log(format_args!(
                "[vepu] P2 format={format} row_length={row_length} ({}) swap={swap:#010x}: {taken:?} bytes", if in_bytes { "bytes" } else { "pixels" },
            ));
            if self.is_dead() {
                return Err(VepuError::Dead);
            }
            // An earlier candidate is the better documented one: a later one must be clearly smaller.
            if let Ok(bytes) = taken {
                if best.is_none_or(|(_, least)| bytes * 8 < least * 7) {
                    best = Some((i, bytes));
                }
            }
        }
        let Some((i, bytes)) = best else {
            self.board.log(format_args!("[vepu] P2 FAIL: no RGB input format encodes"));
            return Err(VepuError::Probe);
        };
        let (format, in_bytes, swap) = candidates[i];
        self.tuning.rgb_format = format;
        self.tuning.row_in_bytes = in_bytes;
        self.tuning.rgb_swap = swap;
        let confirmed = bytes * 4 <= expected * 5;
        self.board.log(format_args!(
            "[vepu] P2 {}: format={format} row_length in {} swap={swap:#010x}, {bytes} bytes against {expected} as NV12",
            if confirmed { "PASS" } else { "UNCONFIRMED (check the dump below)" }, if in_bytes { "bytes" } else { "pixels" },
        ));

        // P3: colour bars to dump, whose decoded colours show the channel order, the matrix and
        // the range; then a P picture of the same pixels.
        fill_rows_of(picture, RGB_STRIDE as usize, HEIGHT as usize, |row| {
            for (x, px) in row.chunks_exact_mut(4).enumerate() {
                let [b, g, r] = BARS[(x * BARS.len() / WIDTH as usize).min(BARS.len() - 1)];
                px.copy_from_slice(&[b, g, r, 0xff]);
            }
        });
        let input = Input { luma: base, chroma: base, row_length: if in_bytes { RGB_STRIDE } else { pixels }, format, swap };
        let shot = self.shoot(size, input, idr, (a, b))?;
        let mut dump = Vec::new();
        write_parameter_sets(size, &mut dump);
        dump.extend_from_slice(&shot.bytes[..self.stream_length(&shot.out)?.min(CHECKED)]);
        self.board.log(format_args!("[vepu] P3 bars {WIDTH}x{HEIGHT}, {} bytes{}:", dump.len(), if dump.len() > DUMP { " (cut)" } else { "" }));
        for line in dump[..dump.len().min(DUMP)].chunks(64) {
            self.board.log(format_args!("[vepu] {}", Hex(line)));
        }
        let shot = self.shoot(size, input, Slice::P { frame_num: MARKED_FRAME_NUM }, (b, a))?;
        let length = self.stream_length(&shot.out)?;
        let slice = read_slice_start(&shot.bytes);
        let marked = slice.is_some_and(|s| s.nal_type == 1 && s.frame_num == MARKED_FRAME_NUM);
        self.board.log(format_args!(
            "[vepu] P4 {}: P slice header {slice:?}, {length} bytes unchanged after the IDR: {}",
            if marked { "PASS" } else { "FAIL" }, Hex(&shot.bytes[..length.min(32)]),
        ));
        Ok(())
    }
}

/// Bars with edges at odd columns over a ramp: exchanged pixels turn both into a comb.
fn shade(x: u32) -> u8 {
    (32 + x % 64 * 2 + if x % 38 < 19 { 64 } else { 0 }) as u8
}

fn fill_rows<B: DmaMem>(buf: &B, bytes: usize, row: impl FnMut(&mut [u8])) {
    fill_rows_of(buf, 4096, bytes / 4096, row);
}

/// Writes `rows` rows of `stride` bytes, each filled by `row`.
fn fill_rows_of<B: DmaMem>(buf: &B, stride: usize, rows: usize, mut row: impl FnMut(&mut [u8])) {
    let mut bytes = vec![0; stride];
    for y in 0..rows {
        row(&mut bytes);
        buf.write(y * stride, &bytes);
    }
}
