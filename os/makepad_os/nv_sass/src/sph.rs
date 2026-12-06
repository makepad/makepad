//! The program header a 3D stage program starts with: 32 little-endian words (128 bytes) in
//! front of the code, telling the engine what kind of program follows and which attributes it
//! reads and writes. Version 4 of the header, the one the Blackwell 3D classes take.
//!
//! The fields, by bit of the 1024-bit header (bit `n` is bit `n % 32` of word `n / 32`):
//!
//! ```text
//! common   4:0 header type (1 vertex-class, 2 pixel)   9:5 version (4)
//!          13:10 shader type (1 vertex, 5 pixel)       14 MRT enable (pixel)
//!          15 kills pixels   16 global store   20:17 SASS version (1)
//!          147:140 first stored attribute word (0xFF: none), 159:152 last
//!          191:160 system inputs A/B, one bit a word below 0x80 (position: 188..191)
//! vertex   319:192 generic inputs, one bit a lane from 0x80
//!          351:336 system inputs C from 0x2C0 (instance id 350, vertex id 351)
//!          431:400 system outputs A/B (position 428..431)
//!          559:432 generic outputs, one bit a lane from 0x80
//! pixel    447:192 generic inputs, two bits a lane (0 unused, 1 constant, 2 perspective,
//!          3 screen-linear)
//!          607:576 colour outputs, one bit a lane, four a target; 608 sample mask, 609 depth
//! ```
//!
//! `Sph::vertex()` / `Sph::pixel()` give the header of a program that reads and writes
//! nothing; `mark_*` add what its instructions touch. `validate` is what a loader checks
//! before it trusts a header from a file.

use crate::gfx::{Interp, Stage};
use crate::isa::{ATTR_GENERIC, ATTR_GENERIC_END, ATTR_INSTANCE_ID, ATTR_POSITION, ATTR_VERTEX_ID};

pub const SPH_WORDS: usize = 32;
pub const SPH_BYTES: usize = 4 * SPH_WORDS;

const TYPE_VTG: u32 = 1;
const TYPE_PS: u32 = 2;
const VERSION: u32 = 4;
const SHADER_VERTEX: u32 = 1;
const SHADER_PIXEL: u32 = 5;
const SASS_VERSION: u32 = 1;

const F_TYPE: (u32, u32) = (0, 5);
const F_VERSION: (u32, u32) = (5, 5);
const F_SHADER: (u32, u32) = (10, 4);
const BIT_MRT: u32 = 14;
const BIT_KILLS: u32 = 15;
const F_SASS_VERSION: (u32, u32) = (17, 4);
const F_STORE_START: (u32, u32) = (140, 8);
const F_STORE_END: (u32, u32) = (152, 8);
/// System inputs A/B: one bit a word of the attribute space below the generics.
const IMAP_SYS_AB: u32 = 160;
const IMAP_GENERIC: u32 = 192;
/// Vertex: system inputs C, one bit a word from this address.
const VTG_IMAP_SYS_C: u32 = 336;
const SYS_C_BASE: u16 = 0x2c0;
const VTG_OMAP_SYS_AB: u32 = 400;
const VTG_OMAP_GENERIC: u32 = 432;
const PS_OMAP_TARGET: u32 = 576;
const PS_OMAP_SAMPLE_MASK: u32 = 608;
const PS_OMAP_DEPTH: u32 = 609;

/// Colour targets a pixel program can write.
pub const SPH_TARGETS: u8 = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sph {
    pub words: [u32; SPH_WORDS],
}

impl Sph {
    fn new(header: u32, shader: u32) -> Sph {
        let mut s = Sph { words: [0; SPH_WORDS] };
        s.set(F_TYPE, header);
        s.set(F_VERSION, VERSION);
        s.set(F_SHADER, shader);
        s.set(F_SASS_VERSION, SASS_VERSION);
        s.set(F_STORE_START, 0xff);
        s
    }

    /// A vertex program that reads and writes nothing yet.
    pub fn vertex() -> Sph {
        Sph::new(TYPE_VTG, SHADER_VERTEX)
    }

    /// A pixel program that reads and writes nothing yet (several targets allowed). It always
    /// declares the position's W word (0x7c) as an input: the hardware traps on a pixel program
    /// whose header leaves it out, whether or not an instruction reads it.
    pub fn pixel() -> Sph {
        let mut s = Sph::new(TYPE_PS, SHADER_PIXEL);
        s.set_bit(BIT_MRT);
        s.set_bit(IMAP_SYS_AB + u32::from(ATTR_POSITION + 12) / 4);
        s
    }

    pub fn for_stage(stage: Stage) -> Sph {
        match stage {
            Stage::Vertex => Sph::vertex(),
            Stage::Fragment => Sph::pixel(),
        }
    }

    fn set(&mut self, (lo, len): (u32, u32), v: u32) {
        for k in 0..len {
            let (w, b) = (((lo + k) / 32) as usize, (lo + k) % 32);
            self.words[w] = self.words[w] & !(1 << b) | (v >> k & 1) << b;
        }
    }

    fn get(&self, (lo, len): (u32, u32)) -> u32 {
        (0..len).fold(0, |v, k| v | (self.words[((lo + k) / 32) as usize] >> ((lo + k) % 32) & 1) << k)
    }

    fn set_bit(&mut self, bit: u32) {
        self.set((bit, 1), 1);
    }

    fn bit(&self, bit: u32) -> bool {
        self.get((bit, 1)) != 0
    }

    /// The stage the header declares, when its kind, version and shader type agree.
    pub fn stage(&self) -> Option<Stage> {
        if self.get(F_VERSION) != VERSION || self.get(F_SASS_VERSION) != SASS_VERSION {
            return None;
        }
        match (self.get(F_TYPE), self.get(F_SHADER)) {
            (TYPE_VTG, SHADER_VERTEX) => Some(Stage::Vertex),
            (TYPE_PS, SHADER_PIXEL) => Some(Stage::Fragment),
            _ => None,
        }
    }

    /// What a loader checks: the header is of `stage`, declares nothing this compiler never
    /// writes (stream-out, local memory, a call stack, global stores, depth or sample-mask
    /// outputs), and its store range covers exactly what a vertex program can write.
    pub fn validate(&self, stage: Stage) -> Result<(), String> {
        if self.stage() != Some(stage) {
            return Err(format!("not a version {VERSION} {stage:?} program header (word 0 {:#010x})", self.words[0]));
        }
        if self.words[0] >> 21 != 0 || self.bit(16) || self.words[1] != 0 || self.words[2] != 0 || self.words[3] != 0 {
            return Err("a program header with stream-out, local memory, a call stack or global stores".into());
        }
        let (start, end) = (self.get(F_STORE_START), self.get(F_STORE_END));
        match stage {
            Stage::Vertex => {
                if start != 0xff && (start > end || end >= u32::from(ATTR_GENERIC_END) / 4) {
                    return Err(format!("a vertex program header storing attribute words {start}..={end}"));
                }
                if self.bit(BIT_MRT) || self.bit(BIT_KILLS) {
                    return Err("a vertex program header with pixel flags".into());
                }
            }
            Stage::Fragment => {
                if start != 0xff || end != 0 {
                    return Err("a pixel program header that stores attributes".into());
                }
                if self.bit(PS_OMAP_SAMPLE_MASK) || self.bit(PS_OMAP_DEPTH) {
                    return Err("a pixel program header writing depth or a sample mask".into());
                }
            }
        }
        Ok(())
    }

    /// A vertex program reads the attribute word at `addr` (`ALD`).
    pub fn mark_vertex_input(&mut self, addr: u16) -> Result<(), String> {
        let bit = match addr {
            a if a % 4 != 0 => None,
            a if (ATTR_GENERIC..ATTR_GENERIC_END).contains(&a) => Some(IMAP_GENERIC + u32::from(a - ATTR_GENERIC) / 4),
            ATTR_INSTANCE_ID | ATTR_VERTEX_ID => Some(VTG_IMAP_SYS_C + u32::from(addr - SYS_C_BASE) / 4),
            _ => None,
        };
        self.set_bit(bit.ok_or_else(|| format!("a[{addr:#x}] is not a vertex input"))?);
        Ok(())
    }

    /// A vertex program writes the attribute word at `addr` (`AST`).
    pub fn mark_vertex_output(&mut self, addr: u16) -> Result<(), String> {
        let bit = match addr {
            a if a % 4 != 0 => None,
            a if (ATTR_POSITION..ATTR_GENERIC).contains(&a) => Some(VTG_OMAP_SYS_AB + u32::from(a) / 4),
            a if (ATTR_GENERIC..ATTR_GENERIC_END).contains(&a) => Some(VTG_OMAP_GENERIC + u32::from(a - ATTR_GENERIC) / 4),
            _ => None,
        };
        self.set_bit(bit.ok_or_else(|| format!("a[{addr:#x}] is not a vertex output"))?);
        let word = u32::from(addr) / 4;
        let start = self.get(F_STORE_START);
        self.set(F_STORE_START, start.min(word));
        let end = self.get(F_STORE_END);
        self.set(F_STORE_END, if start == 0xff { word } else { end.max(word) });
        Ok(())
    }

    /// A pixel program reads the attribute word at `addr` (`IPA`), interpolated as `interp`.
    /// The position words (the fragment's x, y, z and 1/w) take no interpolation mode.
    pub fn mark_pixel_input(&mut self, addr: u16, interp: Interp) -> Result<(), String> {
        if addr % 4 == 0 && (ATTR_POSITION..ATTR_GENERIC).contains(&addr) {
            self.set_bit(IMAP_SYS_AB + u32::from(addr) / 4);
            return Ok(());
        }
        if addr % 4 != 0 || !(ATTR_GENERIC..ATTR_GENERIC_END).contains(&addr) {
            return Err(format!("a[{addr:#x}] is not a pixel input"));
        }
        let field = (IMAP_GENERIC + u32::from(addr - ATTR_GENERIC) / 2, 2);
        let mode = match interp {
            Interp::Flat => 1,
            Interp::Perspective => 2,
            Interp::ScreenLinear => 3,
        };
        let old = self.get(field);
        if old != 0 && old != mode {
            return Err(format!("a[{addr:#x}] read with two interpolation modes"));
        }
        self.set(field, mode);
        Ok(())
    }

    /// How a pixel program's header says the generic word at `addr` is interpolated; None for
    /// a word it does not read.
    pub fn pixel_input(&self, addr: u16) -> Option<Interp> {
        if addr % 4 != 0 || !(ATTR_GENERIC..ATTR_GENERIC_END).contains(&addr) {
            return None;
        }
        match self.get((IMAP_GENERIC + u32::from(addr - ATTR_GENERIC) / 2, 2)) {
            1 => Some(Interp::Flat),
            2 => Some(Interp::Perspective),
            3 => Some(Interp::ScreenLinear),
            _ => None,
        }
    }

    /// A pixel program reads the position word at `addr` (0x70..0x7C).
    pub fn pixel_reads_position(&self, addr: u16) -> bool {
        addr % 4 == 0 && (ATTR_POSITION..ATTR_GENERIC).contains(&addr) && self.bit(IMAP_SYS_AB + u32::from(addr) / 4)
    }

    /// A vertex program's header lists the output word at `addr`.
    pub fn vertex_output(&self, addr: u16) -> bool {
        match addr {
            a if a % 4 != 0 => false,
            a if (ATTR_POSITION..ATTR_GENERIC).contains(&a) => self.bit(VTG_OMAP_SYS_AB + u32::from(a) / 4),
            a if (ATTR_GENERIC..ATTR_GENERIC_END).contains(&a) => self.bit(VTG_OMAP_GENERIC + u32::from(a - ATTR_GENERIC) / 4),
            _ => false,
        }
    }

    /// A vertex program's header lists the input word at `addr`.
    pub fn vertex_input(&self, addr: u16) -> bool {
        match addr {
            a if a % 4 != 0 => false,
            a if (ATTR_GENERIC..ATTR_GENERIC_END).contains(&a) => self.bit(IMAP_GENERIC + u32::from(a - ATTR_GENERIC) / 4),
            ATTR_INSTANCE_ID | ATTR_VERTEX_ID => self.bit(VTG_IMAP_SYS_C + u32::from(addr - SYS_C_BASE) / 4),
            _ => false,
        }
    }

    /// A pixel program writes lane `comp` of colour target `target` (from `R(4 * target +
    /// comp)` at its exit).
    pub fn mark_target(&mut self, target: u8, comp: u8) -> Result<(), String> {
        if target >= SPH_TARGETS || comp >= 4 {
            return Err(format!("colour target {target} lane {comp}: {SPH_TARGETS} targets of 4 lanes"));
        }
        self.set_bit(PS_OMAP_TARGET + 4 * u32::from(target) + u32::from(comp));
        Ok(())
    }

    /// The lanes of colour target `target` a pixel program writes (bit `c`: lane `c`).
    pub fn target_mask(&self, target: u8) -> u8 {
        if target >= SPH_TARGETS {
            return 0;
        }
        self.get((PS_OMAP_TARGET + 4 * u32::from(target), 4)) as u8
    }

    /// The colour targets a pixel program writes are 0..n with none left out: target `k` is
    /// read from `R(4k)..`, so a gap would hand the hardware registers no output was put in.
    pub fn targets_dense(&self) -> bool {
        let written = |k| self.target_mask(k) != 0;
        (1..SPH_TARGETS).all(|k| !written(k) || written(k - 1))
    }

    pub fn set_kills(&mut self) {
        self.set_bit(BIT_KILLS);
    }

    pub fn kills(&self) -> bool {
        self.bit(BIT_KILLS)
    }

    pub fn to_bytes(&self) -> [u8; SPH_BYTES] {
        let mut out = [0u8; SPH_BYTES];
        for (b, w) in out.chunks_exact_mut(4).zip(self.words) {
            b.copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(b: &[u8; SPH_BYTES]) -> Sph {
        let mut words = [0u32; SPH_WORDS];
        for (w, b) in words.iter_mut().zip(b.chunks_exact(4)) {
            *w = u32::from_le_bytes(b.try_into().unwrap());
        }
        Sph { words }
    }
}
