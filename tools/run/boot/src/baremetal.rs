//! Reusable bare-metal GPU Galaxy Boot Screen over `makepad-hal` (`hal_mali` + `hal_nv`).
//!
//! Renders Makepad's signature Ignition Field spiral galaxy at native VSync (97.41 Hz on
//! RK3399 Mali-T860 MP4, 60–240 Hz on NVIDIA SM120) with zero 30 fps cap, zero MRT, and
//! zero `R16F`/`RGBA16F` render targets. Star kinematics run deterministically on the CPU
//! thread using the same logarithmic-spiral formulas as desktop `field.rs`, igniting live
//! stars as Relax installs compiled functions via `relax_base::boot_stats::installs()`.

use crate::gpu::{self, InstanceBuffer, Pipeline};
use crate::text;
use makepad_hal::{
    buffer_kind, clock_ns, font::wire, format, info_flags, pass_load, target, usage, window_kind,
    Attr, CmdWriter, EventStore, FrameMeta, Hal, HalEvent, Id, OpenReq, Pass,
};
use makepad_script::{
    host::ScriptVmHost, id, LiveId, NoTrap, ScriptMod, ScriptVm, ScriptVmBase,
};
use relax_base::boot_stats as stats;
use std::f32::consts::{PI, TAU};
use std::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub const BAREMETAL_DOCUMENT: &str = include_str!("../resources/baremetal_boot.splash");

/// Maximum UTF-8 byte length of the lock-free status line in [`BootProgressChannel`].
pub const STATUS_TEXT_CAP: usize = 192;

/// Dimension of the CPU-generated 64x64 `RGBA8` smooth value-noise lattice texture.
pub const NOISE_LATTICE_SIZE: u32 = 64;

/// Pipeline indices for the 4 lean bare-metal boot pipelines.
const PIPE_BACKDROP: usize = 0;
const PIPE_STARS: usize = 1;
const PIPE_RING: usize = 2;
const PIPE_GLYPH: usize = 3;

/// Session-local HAL resource IDs for the bare-metal boot screen.
const WINDOW_ID: Id = Id::new(1, 1);
const NOISE_TEX_ID: Id = Id::new(10, 1);
const STARS_BUF_ID: Id = Id::new(20, 0);
const RING_BUF_ID: Id = Id::new(21, 0);
const GLYPH_BUF_ID: Id = Id::new(22, 0);

// Logarithmic spiral & star weight constants matching desktop `field.rs`.
const WIND: f32 = 2.3;
const R0: f32 = 0.08;
const REACH0: f32 = 0.18;
const REACH_STARS: f32 = 5600.0;
const WEIGHT_LIGHT: f32 = 8.0 * 5.0;
const WEIGHT_HEAVY: f32 = 8.0 * 13.0;
const SIZE_LIGHT: f32 = 0.45;
const SIZE_HEAVY: f32 = 2.85;
const SPIN_EASE: f32 = 0.9;
const WARP_SECS: f32 = 1.6;
const GLINT_SECS: f32 = 0.5;
const GOLD_FLARE_SECS: f32 = 0.8;

/// Coarse monotonic boot pipeline stage reported by the background Relax compile supervisor.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum BootStage {
    ProbeCache = 0,
    MountSource = 1,
    ResolveGraph = 2,
    ParseFront = 3,
    CompileCrates = 4,
    PrelinkCode = 5,
    LaunchApp = 6,
    /// Signals Galaxy to finish immediately and release its session without touching scanout.
    AppFirstFrame = 7,
    Failed = 8,
}

impl BootStage {
    pub const fn from_u32(v: u32) -> Self {
        match v {
            0 => Self::ProbeCache,
            1 => Self::MountSource,
            2 => Self::ResolveGraph,
            3 => Self::ParseFront,
            4 => Self::CompileCrates,
            5 => Self::PrelinkCode,
            6 => Self::LaunchApp,
            7 => Self::AppFirstFrame,
            _ => Self::Failed,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::ProbeCache => "Checking JIT cache",
            Self::MountSource => "Mounting source tree",
            Self::ResolveGraph => "Resolving crate graph",
            Self::ParseFront => "Parsing Rust sources",
            Self::CompileCrates => "JIT compiling crates",
            Self::PrelinkCode => "Prelinking native code",
            Self::LaunchApp => "Launching application",
            Self::AppFirstFrame => "Ready",
            Self::Failed => "Compilation failed",
        }
    }

    /// Weighted `(base, span)` on `[0.0, 1.0]` for smooth progress ring interpolation.
    const fn progress_band(self) -> (f32, f32) {
        match self {
            Self::ProbeCache => (0.00, 0.03),
            Self::MountSource => (0.03, 0.05),
            Self::ResolveGraph => (0.08, 0.08),
            Self::ParseFront => (0.16, 0.22),
            Self::CompileCrates => (0.38, 0.44),
            Self::PrelinkCode => (0.82, 0.10),
            Self::LaunchApp => (0.92, 0.08),
            Self::AppFirstFrame => (1.00, 0.00),
            Self::Failed => (1.00, 0.00),
        }
    }
}

/// Snapshot sampled lock-free from [`BootProgressChannel`] on every display VSync.
#[derive(Clone, Copy, Debug)]
pub struct BootProgressSnapshot {
    pub stage: BootStage,
    pub done: u32,
    pub total: u32,
    pub text_len: usize,
    /// Read lock-free from `relax_base::boot_stats::installs()`.
    pub fns_installed: u32,
    /// Read lock-free from `relax_base::boot_stats::FILES_PARSED`.
    pub files_parsed: u32,
    /// Monotonic timestamp (ns) set when the app presents frame #1 (`0` before handoff).
    pub app_first_frame_ns: u64,
}

impl BootProgressSnapshot {
    /// Overall weighted progress in `0.0..=1.0`.
    pub fn progress_fraction(&self) -> f32 {
        let (base, span) = self.stage.progress_band();
        let sub = if self.total > 0 {
            (self.done as f32 / self.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (base + span * sub).clamp(0.0, 1.0)
    }
}

/// Lock-free progress channel shared between background Relax compile/app threads
/// and the foreground VSync [`GalaxyBootScreen`] render thread.
///
/// Zero mutexes: the foreground render thread never blocks on compiler locks or GC sweeps.
/// Multi-writer text updates serialize via an atomic CAS seqlock on `text_seq` (odd = write in
/// progress, even = published) so concurrent writers never tear UTF-8 bytes.
pub struct BootProgressChannel {
    stage: AtomicU32,
    /// Packed `(done: u32) << 32 | (total: u32)` for current stage progress bar.
    items_packed: AtomicU64,
    /// Monotonic compile-error count (if > 0 and stage == Failed, HUD renders error summary).
    error_seq: AtomicU32,
    /// Seqlock-protected UTF-8 status line (e.g. `"Compiling makepad-dso (34/42 crates)"`).
    text_seq: AtomicU32,
    text_len: AtomicU32,
    text_buf: [AtomicU8; STATUS_TEXT_CAP],
    /// Set by `hal_mali` / `hal_nv` the instant the app's session presents frame #1.
    app_first_frame_ns: AtomicU64,
}

impl Default for BootProgressChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl BootProgressChannel {
    pub const fn new() -> Self {
        Self {
            stage: AtomicU32::new(BootStage::ProbeCache as u32),
            items_packed: AtomicU64::new(0),
            error_seq: AtomicU32::new(0),
            text_seq: AtomicU32::new(0),
            text_len: AtomicU32::new(0),
            text_buf: [const { AtomicU8::new(0) }; STATUS_TEXT_CAP],
            app_first_frame_ns: AtomicU64::new(0),
        }
    }

    /// Monotonically advance `stage` and update `(done, total, status)`.
    ///
    /// A stale writer calling with an earlier stage than the current one never regresses
    /// `stage` or clobbers the newer stage's status text.
    pub fn set_stage(&self, stage: BootStage, done: u32, total: u32, status: &str) {
        let next = stage as u32;
        let prev = self.stage.fetch_max(next, Ordering::AcqRel);
        if next < prev {
            return;
        }
        let packed = (u64::from(done) << 32) | u64::from(total);
        self.items_packed.store(packed, Ordering::Release);
        self.write_text_guarded(next, status);
    }

    /// Transition monotonically to [`BootStage::Failed`], bump `error_seq`, and publish `summary`.
    pub fn set_failed(&self, summary: &str) {
        self.stage
            .fetch_max(BootStage::Failed as u32, Ordering::AcqRel);
        self.error_seq.fetch_add(1, Ordering::AcqRel);
        self.write_text_guarded(BootStage::Failed as u32, summary);
    }

    /// Called by `hal_mali` / `hal_nv` the instant the JIT-compiled app presents frame #1.
    pub fn notify_app_first_frame(&self, monotonic_ns: u64) {
        let ts = monotonic_ns.max(1);
        let _ = self
            .app_first_frame_ns
            .compare_exchange(0, ts, Ordering::AcqRel, Ordering::Relaxed);
        // Advance stage to AppFirstFrame unless already Failed.
        let target = BootStage::AppFirstFrame as u32;
        let mut cur = self.stage.load(Ordering::Acquire);
        while cur < target {
            match self
                .stage
                .compare_exchange_weak(cur, target, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn stage(&self) -> BootStage {
        BootStage::from_u32(self.stage.load(Ordering::Acquire))
    }

    pub fn error_count(&self) -> u32 {
        self.error_seq.load(Ordering::Acquire)
    }

    pub fn app_first_frame_ns(&self) -> u64 {
        self.app_first_frame_ns.load(Ordering::Acquire)
    }

    /// Sample a consistent, tear-free snapshot without taking any lock.
    pub fn snapshot(&self, out_text: &mut [u8; STATUS_TEXT_CAP]) -> BootProgressSnapshot {
        let text_len = loop {
            let s1 = self.text_seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let len = (self.text_len.load(Ordering::Relaxed) as usize).min(STATUS_TEXT_CAP);
            for (dst, src) in out_text[..len].iter_mut().zip(&self.text_buf[..len]) {
                *dst = src.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);
            let s2 = self.text_seq.load(Ordering::Relaxed);
            if s1 == s2 {
                break len;
            }
        };
        let stage = BootStage::from_u32(self.stage.load(Ordering::Acquire));
        let packed = self.items_packed.load(Ordering::Acquire);
        let done = (packed >> 32) as u32;
        let total = packed as u32;
        let app_first_frame_ns = self.app_first_frame_ns.load(Ordering::Acquire);
        BootProgressSnapshot {
            stage,
            done,
            total,
            text_len,
            fns_installed: stats::installs(),
            files_parsed: stats::FILES_PARSED.load(Ordering::Relaxed),
            app_first_frame_ns,
        }
    }

    /// Multi-writer-safe CAS seqlock write; truncates `text` cleanly at a UTF-8 char boundary.
    fn write_text_guarded(&self, writer_stage: u32, text: &str) {
        let bytes = truncate_utf8(text, STATUS_TEXT_CAP);
        // Acquire exclusive odd sequence number via CAS loop (no mutex).
        let seq = loop {
            let s = self.text_seq.load(Ordering::Acquire);
            if s & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            if self
                .text_seq
                .compare_exchange_weak(
                    s,
                    s.wrapping_add(1),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                break s;
            }
        };
        // Only publish if no higher stage superseded us while waiting for the seqlock.
        if self.stage.load(Ordering::Acquire) <= writer_stage {
            for (dst, &b) in self.text_buf[..bytes.len()].iter().zip(bytes) {
                dst.store(b, Ordering::Relaxed);
            }
            self.text_len.store(bytes.len() as u32, Ordering::Relaxed);
        }
        // Release store transitions sequence from odd -> next even, publishing all writes above.
        self.text_seq.store(seq.wrapping_add(2), Ordering::Release);
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &[u8] {
    if s.len() <= max_bytes {
        return s.as_bytes();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s.as_bytes()[..end]
}

// ---------------------------------------------------------------------------
// CPU 64x64 RGBA8 smooth value-noise lattice generator
// ---------------------------------------------------------------------------

#[inline]
fn hash_u32(x: u32, salt: u32) -> f32 {
    let mut h = x.wrapping_mul(0x9E37_79B1) ^ salt.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^= h >> 15;
    (h >> 8) as f32 / (1u32 << 24) as f32
}

#[inline]
fn lattice_hash2d(x: i32, y: i32, seed: u32) -> f32 {
    let gx = x.rem_euclid(NOISE_LATTICE_SIZE as i32) as u32;
    let gy = y.rem_euclid(NOISE_LATTICE_SIZE as i32) as u32;
    hash_u32(gx ^ gy.wrapping_mul(0x0100_0193), seed)
}

#[inline]
fn smooth_tile_noise(px: f32, py: f32, period: i32, seed: u32) -> f32 {
    let ix = px.floor() as i32;
    let iy = py.floor() as i32;
    let fx = px - px.floor();
    let fy = py - py.floor();
    let ux = fx * fx * (3.0 - 2.0 * fx);
    let uy = fy * fy * (3.0 - 2.0 * fy);
    let h = |x: i32, y: i32| {
        let wx = x.rem_euclid(period) as u32;
        let wy = y.rem_euclid(period) as u32;
        hash_u32(wx.wrapping_mul(73_856_093) ^ wy.wrapping_mul(19_349_663), seed)
    };
    let a = h(ix, iy);
    let b = h(ix + 1, iy);
    let c = h(ix, iy + 1);
    let d = h(ix + 1, iy + 1);
    let ab = a + (b - a) * ux;
    let cd = c + (d - c) * ux;
    ab + (cd - ab) * uy
}

/// Generate a deterministic 64x64 `RGBA8` smooth value-noise lattice (`16 KiB`, `< 0.2 ms` CPU).
///
/// - `R`: smooth periodic low-frequency nebula octave
/// - `G`: smooth periodic higher-frequency turbulent octave
/// - `B`: raw tileable lattice hash
/// - `A`: `255`
pub fn generate_noise_lattice_rgba8() -> Vec<u8> {
    let n = NOISE_LATTICE_SIZE as usize;
    let mut out = vec![0u8; n * n * 4];
    for y in 0..n {
        for x in 0..n {
            let u = x as f32 / n as f32;
            let v = y as f32 / n as f32;
            let oct1 = smooth_tile_noise(u * 8.0, v * 8.0, 8, 0x1337_5EED);
            let oct2 = smooth_tile_noise(u * 16.0, v * 16.0, 16, 0xC0DE_BEEF);
            let raw = lattice_hash2d(x as i32, y as i32, 0xA5A5_1234);
            let idx = (y * n + x) * 4;
            out[idx] = (oct1.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            out[idx + 1] = (oct2.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            out[idx + 2] = (raw.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            out[idx + 3] = 255;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// CPU logarithmic-spiral star-field kinematics (reusing field.rs math)
// ---------------------------------------------------------------------------

#[inline]
fn reach_of(stars: f32) -> f32 {
    REACH0 + (1.0 - REACH0) * (1.0 - (-stars / REACH_STARS).exp())
}

#[inline]
fn size_of(weight: u8) -> f32 {
    let t = ((weight as f32 - WEIGHT_LIGHT) / (WEIGHT_HEAVY - WEIGHT_LIGHT)).clamp(0.0, 1.0);
    SIZE_LIGHT + (SIZE_HEAVY - SIZE_LIGHT) * t * t
}

#[inline]
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [mix(a[0], b[0], t), mix(a[1], b[1], t), mix(a[2], b[2], t)]
}

#[inline]
fn lane_shade(a: f32, r: f32) -> f32 {
    let psi = a + WIND * (r.max(0.02) / R0).ln();
    let b = 0.5 + 0.5 * (2.0 * (psi + 0.38)).cos();
    let b3 = b * b * b;
    let lane = b3 * b3 * b * smoothstep(0.06, 0.2, r) * (1.0 - smoothstep(0.5, 0.95, r));
    1.0 - 0.8 * lane
}

/// Deterministic `(angle, radius, seed)` placement along the 2 main + 2 faint logarithmic arms
/// and central bulge, identical to `tools/run/boot/src/field.rs::star_at`.
fn star_at(g: u32) -> (f32, f32, f32) {
    let h = |salt| hash_u32(g, salt);
    let reach = reach_of(g as f32);
    let kind = h(1);
    let (a, r) = if kind < 0.1 {
        let r = (0.12 * (-(h(2).max(1e-4)).ln()).sqrt())
            .min(0.4)
            .min(reach);
        (h(3) * TAU, r)
    } else {
        let s: f32 = 0.5;
        let x = -s * (1.0 - h(2) * (1.0 - (-1.0 / s).exp())).ln();
        let r = 0.03 + x * reach;
        let (base, spread) = if kind < 0.86 {
            let arm = h(4);
            let base = if arm < 0.4 {
                0.0
            } else if arm < 0.8 {
                PI
            } else if arm < 0.9 {
                0.5 * PI
            } else {
                1.5 * PI
            };
            (base, (h(5) + h(6) - 1.0) * (0.26 + 0.2 * r))
        } else {
            (h(5) * TAU, 0.0)
        };
        (base + spread - WIND * (r / R0).ln(), r)
    };
    (a, r, h(8))
}

fn star_rest_color(a: f32, r: f32, size: f32, seed: f32) -> ([f32; 3], f32) {
    let h1 = (seed * 7.31 + 0.13).fract();
    let h2 = (seed * 13.7 + 0.41).fract();
    let h3 = (seed * 29.3 + 0.77).fract();
    let heavy = ((size - SIZE_LIGHT) / (SIZE_HEAVY - SIZE_LIGHT)).clamp(0.0, 1.0);
    let shade = lane_shade(a, r);
    let warm = mix3([1.0, 0.824, 0.631], [1.0, 0.949, 0.890], smoothstep(0.04, 0.30, r));
    let cool = mix3(
        [1.0, 0.949, 0.890],
        [0.616, 0.722, 1.0],
        smoothstep(0.12, 0.60, r) * (0.6 + 0.4 * h2),
    );
    let mut c = mix3(warm, cool, smoothstep(0.12, 0.40, r));
    if h3 >= 0.90 {
        c = mix3(c, [0.561, 0.690, 1.0], smoothstep(0.25, 0.50, r));
    }
    if h2 >= 0.975 {
        c = mix3(c, [1.0, 0.612, 0.812], smoothstep(0.30, 0.50, r));
    }
    let light = (0.38 + 0.62 * heavy.sqrt()) * (0.8 + 0.4 * h1 * h1) * shade;
    (c, light)
}

#[derive(Clone, Copy)]
struct Star {
    /// Precomputed unit direction before disk spin (`cos(a), sin(a)`) when settled.
    cos_a: f32,
    sin_a: f32,
    /// Radius in disk radii (`r`).
    r: f32,
    /// For ambient dust grains only: start radius & angular delta for the 1.6s warp-in ease.
    warp_start: f32,
    warp_r0: f32,
    warp_da: f32,
    base_angle: f32,
    /// Rest color (RGB) and rest luminosity.
    color: [f32; 3],
    rest_light: f32,
    /// Base radius scale (`size_of(weight)`).
    size: f32,
    /// Heavy factor `0..1` for diffraction flare & halo scaling.
    heavy: f32,
    /// Twinkle phase `[0, TAU)` and angular speed (rad/s).
    phase: f32,
    pace: f32,
    /// Birth timestamp (s), glint timestamp (s, `< 0` none), O3 gold timestamp (s, `< 0` none).
    born_at: f32,
    glint_at: f32,
    gold_at: f32,
    /// True for ambient source-dust seed grains; false for live compiled-function stars.
    ambient: bool,
}

/// CPU-driven galaxy star kinematics feeding `boot_stars` (8 floats = 32 bytes per star).
pub struct GalaxyStarField {
    max_stars: usize,
    stars: Vec<Star>,
    /// Next slot index to reuse for newly compiled functions.
    cursor: usize,
    /// Seen entries in `relax_base::boot_stats`.
    seen_installs: u32,
    /// Total live function stars ignited in this boot session.
    spawned_installs: u64,
    /// Monotonic birth counter used for deterministic spiral arm placement.
    birth_seq: u32,
    /// Map from `(aux, slot)` -> pool index (`u32::MAX` = none) for glints & O3 gold tier-ups.
    slot_to_star: [Vec<u32>; 2],
    /// Smoothed galaxy reach (`REACH0..=1.0`), spin angle (rad), and install rate (fns/s).
    reach: f32,
    spin: f32,
    rate: f32,
    last_time: f32,
    view: [f32; 4],
    /// Reusable instance staging buffer (`max_stars * 8` f32s; zero per-frame allocations).
    instances: Vec<f32>,
}

impl GalaxyStarField {
    pub fn new(max_stars: usize) -> Self {
        let cap = max_stars.max(64);
        let mut stars = Vec::with_capacity(cap);
        // Seed the field with ambient source-dust grains that warp into the spiral arms
        // over the first 1.6 s so frame #1 is immediately alive before functions finish.
        let ambient_count = (cap / 2).clamp(64, 768);
        for i in 0..ambient_count {
            let g = i as u32;
            let h = |salt| hash_u32(g, salt);
            let a0 = h(11) * TAU;
            let r0 = 0.08 + 1.02 * h(12).powf(0.65);
            let r1 = (r0 * (0.9 + 0.1 * h(13))).min(1.0);
            let kind = h(16);
            let da = if kind < 0.86 {
                let base = if kind < 0.7 { 0.0 } else { 0.5 * PI };
                let spread = (h(17) + h(18) - 1.0) * (0.26 + 0.2 * r1);
                let ridge = base + spread - WIND * (r1 / R0).ln();
                (ridge - a0 + 0.5 * PI).rem_euclid(PI) - 0.5 * PI
            } else {
                (h(17) - 0.5) * 0.4
            };
            let a_final = a0 + da;
            let seed = h(15);
            let size = 0.55 + 0.85 * h(14).powi(3);
            let (col, light) = star_rest_color(a_final, r1, size, seed);
            stars.push(Star {
                cos_a: a_final.cos(),
                sin_a: a_final.sin(),
                r: r1,
                warp_start: 0.12 + 0.25 * h(19),
                warp_r0: r0,
                warp_da: da,
                base_angle: a0,
                color: mix3([0.596, 0.565, 0.878], col, 0.65),
                rest_light: light * 0.65,
                size,
                heavy: 0.0,
                phase: h(21) * TAU,
                pace: 1.0 + 1.6 * h(22),
                born_at: 0.0,
                glint_at: -1.0,
                gold_at: -1.0,
                ambient: true,
            });
        }
        Self {
            max_stars: cap,
            stars,
            cursor: 0,
            seen_installs: stats::installs(),
            spawned_installs: 0,
            birth_seq: 0,
            slot_to_star: Default::default(),
            reach: REACH0,
            spin: 0.0,
            rate: 0.0,
            last_time: 0.0,
            view: [512.0, 288.0, 198.0, REACH0],
            instances: Vec::with_capacity(cap * 8),
        }
    }

    pub fn star_count(&self) -> usize {
        self.stars.len()
    }

    pub fn spawned_installs(&self) -> u64 {
        self.spawned_installs
    }

    pub fn galaxy_view(&self) -> [f32; 4] {
        self.view
    }

    pub fn spin(&self) -> f32 {
        self.spin
    }

    pub fn instances(&self) -> &[f32] {
        &self.instances
    }

    /// Ingest any newly installed functions from `relax_base::boot_stats` and spawn/glint stars.
    fn ingest_boot_stats(&mut self, prev_time: f32, time_s: f32) -> u32 {
        let end = stats::installs();
        if end < self.seen_installs {
            self.seen_installs = 0;
            for map in &mut self.slot_to_star {
                map.clear();
            }
        }
        let mut new_count = 0u32;
        let mut newly_spawned: Vec<usize> = Vec::new();
        while self.seen_installs < end {
            let Some(inst) = stats::install(self.seen_installs) else {
                break;
            };
            self.seen_installs += 1;
            if !inst.o3 {
                new_count += 1;
            }
            let aux = usize::from(inst.aux);
            let slot = inst.slot as usize;
            if self.slot_to_star[aux].len() <= slot {
                self.slot_to_star[aux].resize(slot + 1, u32::MAX);
            }
            let existing = self.slot_to_star[aux][slot];
            if existing != u32::MAX && (existing as usize) < self.stars.len() {
                let s = &mut self.stars[existing as usize];
                if inst.o3 {
                    s.gold_at = time_s.max(1e-3);
                } else {
                    s.glint_at = time_s.max(1e-3);
                    s.size = size_of(inst.weight);
                    s.heavy = ((s.size - SIZE_LIGHT) / (SIZE_HEAVY - SIZE_LIGHT)).clamp(0.0, 1.0);
                }
            } else {
                let idx = self.alloc_star_slot(inst.weight, inst.o3, time_s);
                self.slot_to_star[aux][slot] = idx as u32;
                newly_spawned.push(idx);
                self.spawned_installs += 1;
            }
        }
        if !newly_spawned.is_empty() {
            let dt = (time_s - prev_time).max(0.0);
            let n = newly_spawned.len() as f32;
            for (i, &idx) in newly_spawned.iter().enumerate() {
                let at = prev_time + dt * (i + 1) as f32 / n;
                let s = &mut self.stars[idx];
                s.born_at = at;
                if s.gold_at > 0.0 {
                    s.gold_at = at.max(1e-3);
                }
            }
        }
        new_count
    }

    fn alloc_star_slot(&mut self, weight: u8, o3: bool, time_s: f32) -> usize {
        let g = self.birth_seq;
        self.birth_seq = self.birth_seq.wrapping_add(1);
        let (a, r, seed) = star_at(g);
        let size = size_of(weight);
        let heavy = ((size - SIZE_LIGHT) / (SIZE_HEAVY - SIZE_LIGHT)).clamp(0.0, 1.0);
        let (color, rest_light) = star_rest_color(a, r, size, seed);
        let star = Star {
            cos_a: a.cos(),
            sin_a: a.sin(),
            r,
            warp_start: 0.0,
            warp_r0: r,
            warp_da: 0.0,
            base_angle: a,
            color,
            rest_light,
            size,
            heavy,
            phase: (seed * 29.3 + 0.77).fract() * TAU,
            pace: 0.9 + 1.8 * hash_u32(g, 23),
            born_at: time_s,
            glint_at: -1.0,
            gold_at: if o3 { time_s.max(1e-3) } else { -1.0 },
            ambient: false,
        };
        if self.stars.len() < self.max_stars {
            let idx = self.stars.len();
            self.stars.push(star);
            return idx;
        }
        // Prefer replacing ambient dust or lighter non-gold stars so heavy/O3 landmarks persist.
        let cap = self.stars.len();
        for _ in 0..8 {
            let idx = self.cursor % cap;
            self.cursor = self.cursor.wrapping_add(1);
            let cur = &self.stars[idx];
            if cur.ambient || (cur.gold_at < 0.0 && cur.heavy < 0.65) {
                self.stars[idx] = star;
                return idx;
            }
        }
        let idx = self.cursor % cap;
        self.cursor = self.cursor.wrapping_add(1);
        self.stars[idx] = star;
        idx
    }

    /// Advance all stars by `dt_s` at monotonic elapsed `time_s`, filling the 8-float-per-star
    /// instance buffer (`center_px: vec2`, `half_size_px: vec2`, `color_rgb: vec3`, `core_sharpness: f32`).
    pub fn step(&mut self, dt_s: f32, time_s: f32, viewport: [f32; 2], fault: bool) -> &[f32] {
        let dt = dt_s.clamp(0.0, 0.1);
        let prev = self.last_time;
        self.last_time = time_s;

        let installed_now = self.ingest_boot_stats(prev, time_s);

        let w = viewport[0].max(1.0);
        let h = viewport[1].max(1.0);
        let narrow = w < 600.0;
        let radius = (w * if narrow { 0.36 } else { 0.31 })
            .min(h * 0.35)
            .max(16.0);
        let cx = w * 0.5;
        let cy = h * 0.45;
        let scale = (radius / 220.0).clamp(0.75, 2.0);

        let total_stars = (self.spawned_installs as f32).max(self.stars.len() as f32 * 0.25);
        let target_reach = reach_of(total_stars);
        self.reach += (target_reach - self.reach) * (1.0 - (-dt * 4.0).exp());
        self.view = [cx, cy, radius, self.reach];

        if !fault {
            self.spin = 0.042 * (time_s - SPIN_EASE * (1.0 - (-time_s / SPIN_EASE).exp()));
        }
        if dt > 0.0 {
            let inst_rate = installed_now as f32 / dt.max(1.0 / 240.0);
            self.rate += (inst_rate - self.rate) * (1.0 - (-dt * 2.5).exp());
        }
        let glitter = 1.0 - (-self.rate / 2000.0).exp();
        let exposure = (3200.0 / (self.stars.len() as f32).max(1.0))
            .sqrt()
            .min(1.0);

        let spin_cos = self.spin.cos();
        let spin_sin = self.spin.sin();
        let in_warp = time_s < WARP_SECS + 0.4;
        let fault_f = if fault { 1.0 } else { 0.0 };

        self.instances.clear();
        for s in &self.stars {
            let (px, py) = if s.ambient && in_warp {
                let w0 = ((time_s - s.warp_start) / 1.05).clamp(0.0, 1.0);
                let u = w0 * w0 * w0 * (w0 * (w0 * 6.0 - 15.0) + 10.0);
                let r = mix(s.warp_r0, s.r, u);
                let a = s.base_angle + s.warp_da * u + self.spin;
                (cx + a.cos() * r * radius, cy + a.sin() * r * radius)
            } else {
                // Fast precomputed rotation: zero per-star trig calls!
                let rx = s.cos_a * spin_cos - s.sin_a * spin_sin;
                let ry = s.sin_a * spin_cos + s.cos_a * spin_sin;
                (cx + rx * s.r * radius, cy + ry * s.r * radius)
            };

            // Gentle twinkle (fast triangle-wave approx in [0, 1], avoids per-star sin())
            let ph = ((time_s * s.pace + s.phase) * (1.0 / TAU)).fract();
            let tri = 1.0 - (ph * 2.0 - 1.0).abs();
            let tw = 1.0 - (1.0 - fault_f) * 0.20 * tri;

            let (mut rgb, lum, half_px, sharp) = if s.ambient {
                let fade_in = smoothstep(0.0, 0.35, time_s);
                let sz = (2.2 + s.size * 2.4 * scale).clamp(2.0, 10.0);
                (s.color, s.rest_light * fade_in * tw * 0.72, sz, 0.08)
            } else {
                let age = (time_s - s.born_at).max(0.0);
                let fade_in = smoothstep(0.0, 0.25, age);
                let x = age / 0.30;
                let arrive = if x < 5.5 {
                    x * (1.0 - x).exp() * (0.95 - 0.35 * glitter) * (1.0 - fault_f)
                } else {
                    0.0
                };
                let glint = if s.glint_at >= 0.0 {
                    let ga = time_s - s.glint_at;
                    if (0.0..GLINT_SECS).contains(&ga) {
                        (1.0 - ga / GLINT_SECS) * (1.0 - fault_f)
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };
                if s.gold_at >= 0.0 {
                    let ga = (time_s - s.gold_at).max(0.0);
                    let flare = (1.0 - ga / GOLD_FLARE_SECS).clamp(0.0, 1.0) * (1.0 - fault_f);
                    let sz = ((5.0 + s.size * 3.8 + flare * 9.0) * scale).clamp(3.0, 28.0);
                    let lum = (0.90 + 0.95 * flare) * fade_in * tw;
                    let sharp = (0.55 + 0.45 * flare).clamp(0.0, 1.0);
                    ([1.0, 0.812, 0.416], lum, sz, sharp)
                } else {
                    let lit = s.rest_light * mix(exposure, 1.0, s.heavy) * tw;
                    let lum = lit * (fade_in + arrive * 1.15) * (1.0 + 2.0 * glint * glint);
                    let col = mix3(s.color, [1.0, 1.0, 1.0], glint.max(0.45 * arrive).clamp(0.0, 1.0));
                    let burst = (arrive + glint).clamp(0.0, 1.0);
                    let sz = ((2.4 + s.size * 3.2 + burst * 7.5 + s.heavy * 5.0) * scale)
                        .clamp(2.2, 26.0);
                    let sharp = (0.12 + 0.55 * s.heavy + 0.65 * burst).clamp(0.0, 1.0);
                    (col, lum, sz, sharp)
                }
            };

            if fault {
                rgb = mix3(rgb, [0.541, 0.498, 0.722], 0.55);
            }
            let r_c = (rgb[0] * lum).clamp(0.0, 2.5);
            let g_c = (rgb[1] * lum).clamp(0.0, 2.5);
            let b_c = (rgb[2] * lum).clamp(0.0, 2.5);
            self.instances
                .extend_from_slice(&[px, py, half_px, half_px, r_c, g_c, b_c, sharp]);
        }
        &self.instances
    }
}

// ---------------------------------------------------------------------------
// GalaxyBootConfig & GalaxyBootScreen (VSync HAL render loop + SDF HUD)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct GalaxyBootConfig {
    pub app_name: String,
    pub backend: u32,
    pub star_count: usize,
    pub width: u32,
    pub height: u32,
    pub dpi: f32,
    pub app_key: u64,
}

impl Default for GalaxyBootConfig {
    fn default() -> Self {
        Self {
            app_name: "MakepadOS".to_owned(),
            backend: makepad_hal::backend_id::HEADLESS,
            star_count: 1536,
            width: 1024,
            height: 600,
            dpi: 1.0,
            app_key: 0x4741_4C41_5859_0001,
        }
    }
}

/// Bare-metal GPU Galaxy Boot Screen over `makepad-hal`.
pub struct GalaxyBootScreen {
    config: GalaxyBootConfig,
    session: u32,
    dialect: u32,
    display_clock: bool,
    viewport: [f32; 2],
    dpi: f32,
    pipes: [Pipeline; 4],
    stars_buf: InstanceBuffer,
    ring_buf: InstanceBuffer,
    glyph_buf: InstanceBuffer,
    text: text::Text,
    stars: GalaxyStarField,
    progress: Arc<BootProgressChannel>,
    events: EventStore,
    began: Instant,
    last_frame: Instant,
    smooth_progress: f32,
    frame_serial: u64,
    in_flight: u32,
    need_frame: bool,
    alive: bool,
    closed: bool,
    /// Scratch buffers reused every frame (zero hot-path allocations).
    status_bytes: [u8; STATUS_TEXT_CAP],
    uni_backdrop: Vec<f32>,
    uni_stars: Vec<f32>,
    uni_ring: Vec<f32>,
    uni_glyph: Vec<f32>,
    ring_data: Vec<f32>,
    glyph_data: Vec<f32>,
    glyph_reqs: Vec<(u32, f32)>,
}

impl GalaxyBootScreen {
    /// Open a bare-metal Galaxy boot session on `Hal::global()`.
    pub fn open_global(
        config: GalaxyBootConfig,
        progress: Arc<BootProgressChannel>,
    ) -> Result<Self, String> {
        Self::open(Hal::global(), config, progress)
    }

    /// Open a bare-metal Galaxy boot session on `hal`, compile the 4 lean shaders from
    /// `baremetal_boot.splash`, upload the unit quad and 64x64 `RGBA8` noise lattice, and
    /// create the fullscreen HAL window.
    pub fn open(
        hal: &Hal,
        config: GalaxyBootConfig,
        progress: Arc<BootProgressChannel>,
    ) -> Result<Self, String> {
        let info = hal.open(&OpenReq {
            backend: config.backend,
            app_key: config.app_key,
            flags: 0,
            dpi_hint: config.dpi,
            parent: 0,
        });
        if info.session == 0 {
            return Err(format!(
                "GalaxyBootScreen: HAL refused session on backend {}",
                config.backend
            ));
        }
        let session = info.session;
        let dialect = info.dialect;
        let pipes = match compile_baremetal_pipelines(dialect) {
            Ok(p) => p,
            Err(err) => {
                hal.close(session);
                return Err(err);
            }
        };

        let max_w = if info.max_window[0] > 0 { info.max_window[0] } else { u32::MAX };
        let max_h = if info.max_window[1] > 0 { info.max_window[1] } else { u32::MAX };
        let w = if config.width > 0 {
            config.width.min(max_w) as f32
        } else if info.max_window[0] > 0 && info.max_window[0] < 16384 {
            info.max_window[0] as f32
        } else {
            1024.0
        };
        let h = if config.height > 0 {
            config.height.min(max_h) as f32
        } else if info.max_window[1] > 0 && info.max_window[1] < 16384 {
            info.max_window[1] as f32
        } else {
            600.0
        };
        let dpi = if info.dpi.is_finite() && info.dpi > 0.0 {
            info.dpi
        } else {
            config.dpi.max(1.0)
        };

        let mut writer = CmdWriter::new(session);
        writer.window_create(WINDOW_ID, window_kind::NORMAL, Id::NONE, [0.0, 0.0, w, h], false);
        writer.str_def(1, config.app_name.as_bytes());
        writer.window_title(WINDOW_ID, 1);

        let (vertices, indices) = crate::quad();
        writer.buffer_create(
            gpu::VERTICES,
            buffer_kind::VERTEX,
            vertices.len() as u64,
            Attr::default(),
        );
        writer.buffer_create(
            gpu::INDICES,
            buffer_kind::INDEX,
            indices.len() as u64,
            Attr::default(),
        );
        crate::upload_quad(&mut writer);

        let noise = generate_noise_lattice_rgba8();
        writer.texture_create(
            NOISE_TEX_ID,
            usage::SAMPLED,
            format::RGBA8,
            NOISE_LATTICE_SIZE,
            NOISE_LATTICE_SIZE,
            [1, 1],
            Attr::default(),
        );
        writer.texture_update(
            NOISE_TEX_ID,
            0,
            [0, 0, NOISE_LATTICE_SIZE, NOISE_LATTICE_SIZE],
            0,
            &noise,
        );

        let text = match text::Text::new(&mut writer) {
            Ok(t) => t,
            Err(err) => {
                hal.close(session);
                return Err(err);
            }
        };
        for pipe in &pipes {
            pipe.create(&mut writer, dialect);
        }
        hal.submit(&writer.buf());

        let now = Instant::now();
        let star_count = config.star_count.max(64);
        Ok(Self {
            config,
            session,
            dialect,
            display_clock: info.flags & info_flags::DISPLAY_CLOCK != 0,
            viewport: [w, h],
            dpi,
            pipes,
            stars_buf: InstanceBuffer::new(STARS_BUF_ID),
            ring_buf: InstanceBuffer::new(RING_BUF_ID),
            glyph_buf: InstanceBuffer::new(GLYPH_BUF_ID),
            text,
            stars: GalaxyStarField::new(star_count),
            progress,
            events: EventStore::new(session, 128, 8192),
            began: now,
            last_frame: now,
            smooth_progress: 0.0,
            frame_serial: 0,
            in_flight: 0,
            need_frame: true,
            alive: true,
            closed: false,
            status_bytes: [0u8; STATUS_TEXT_CAP],
            uni_backdrop: Vec::with_capacity(16),
            uni_stars: Vec::with_capacity(8),
            uni_ring: Vec::with_capacity(8),
            uni_glyph: Vec::with_capacity(16),
            ring_data: Vec::with_capacity(64),
            glyph_data: Vec::with_capacity(2048),
            glyph_reqs: Vec::with_capacity(64),
        })
    }

    pub fn session_id(&self) -> u32 {
        self.session
    }

    pub fn window_id(&self) -> Id {
        WINDOW_ID
    }

    pub fn dialect(&self) -> u32 {
        self.dialect
    }

    pub fn frames_submitted(&self) -> u64 {
        self.frame_serial
    }

    pub fn pipelines_ready(&self) -> bool {
        self.pipes.iter().all(|p| p.ready)
    }

    /// True once the JIT-compiled app has presented its first frame and taken scanout ownership.
    pub fn handoff_completed(&self) -> bool {
        self.progress.app_first_frame_ns() != 0
            || self.progress.stage() == BootStage::AppFirstFrame
    }

    /// Pump HAL events for up to `timeout_ns`. Returns `false` if the session closed or failed.
    pub fn pump_events(&mut self, hal: &Hal, timeout_ns: u64) -> bool {
        let mut buf = self.events.buf();
        let count = hal.pump(timeout_ns, &mut buf);
        let arena_len = buf.arena_len;
        let mut alive = self.alive;
        for (_, ev) in self.events.reader(count, arena_len) {
            let _ = self.text.event(&ev);
            match ev {
                HalEvent::Geom { window, w, h, dpi, .. } if window == WINDOW_ID => {
                    if w.is_finite() && w > 0.0 && h.is_finite() && h > 0.0 {
                        self.viewport = [w as f32, h as f32];
                    }
                    if dpi.is_finite() && dpi > 0.0 {
                        self.dpi = dpi;
                    }
                    self.need_frame = true;
                }
                HalEvent::Display { window, dpi, .. } if window == WINDOW_ID => {
                    if dpi.is_finite() && dpi > 0.0 {
                        self.dpi = dpi;
                    }
                }
                HalEvent::PipelineReady { pipeline } => {
                    for pipe in &mut self.pipes {
                        if pipe.id == pipeline {
                            pipe.ready = true;
                        }
                    }
                    if self.pipelines_ready() {
                        self.need_frame = true;
                    }
                }
                HalEvent::PipelineFailed { pipeline, log } => {
                    if self.pipes.iter().any(|p| p.id == pipeline) {
                        eprintln!(
                            "[galaxy-boot] pipeline {:?} failed: {}",
                            pipeline,
                            String::from_utf8_lossy(log)
                        );
                        alive = false;
                    }
                }
                HalEvent::FrameReady { window, .. } if window == WINDOW_ID => {
                    self.need_frame = true;
                }
                HalEvent::FrameDone { window, .. } if window == WINDOW_ID => {
                    self.in_flight = self.in_flight.saturating_sub(1);
                    if !self.display_clock {
                        self.need_frame = true;
                    }
                }
                HalEvent::CloseRequested { window } | HalEvent::Closed { window }
                    if window == WINDOW_ID =>
                {
                    alive = false;
                }
                HalEvent::DeviceLost { .. } => {
                    alive = false;
                }
                _ => {}
            }
        }
        self.alive = alive;
        alive
    }

    /// Submit one Galaxy frame if handoff has not yet completed and pipelines are ready.
    /// Returns `false` if handoff completed (caller should exit immediately without drawing).
    pub fn render_frame(&mut self, hal: &Hal) -> bool {
        if self.handoff_completed() {
            return false;
        }
        if !self.pipelines_ready() {
            return true;
        }
        let snap = self.progress.snapshot(&mut self.status_bytes);
        if snap.app_first_frame_ns != 0 || snap.stage == BootStage::AppFirstFrame {
            return false;
        }

        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32();
        self.last_frame = now;
        let elapsed = now.duration_since(self.began).as_secs_f32();
        let failed = snap.stage == BootStage::Failed;

        // Smooth overall compile progress 0..1.
        let target_prog = snap.progress_fraction();
        self.smooth_progress +=
            (target_prog - self.smooth_progress).max(0.0) * (1.0 - (-dt * 4.5).exp());
        if target_prog - self.smooth_progress < 0.002 {
            self.smooth_progress = self.smooth_progress.max(target_prog);
        }

        let vp = self.viewport;
        let dpi = self.dpi;
        let pixels = [
            (vp[0] * dpi).round().max(1.0),
            (vp[1] * dpi).round().max(1.0),
        ];
        let scissor = [0.0, 0.0, pixels[0], pixels[1]];

        // Step CPU star-field kinematics.
        self.stars.step(dt, elapsed, vp, failed);
        let view = self.stars.galaxy_view();
        let spin = self.stars.spin();
        let core_lit = (0.20 + 0.80 * self.smooth_progress).clamp(0.0, 1.0);
        let fault_f = if failed { 1.0 } else { 0.0 };

        // Prepare uniform blocks.
        self.uni_backdrop.clear();
        self.pipes[PIPE_BACKDROP].uniforms.write(
            &[
                (id!(viewport), &vp),
                (id!(galaxy), &view),
                (id!(anim), &[spin, core_lit, fault_f, elapsed]),
            ],
            &mut self.uni_backdrop,
        );

        self.uni_stars.clear();
        self.pipes[PIPE_STARS]
            .uniforms
            .write(&[(id!(viewport), &vp)], &mut self.uni_stars);

        self.uni_ring.clear();
        self.pipes[PIPE_RING].uniforms.write(
            &[(id!(viewport), &vp), (id!(dpi), &[dpi])],
            &mut self.uni_ring,
        );

        let sdf = makepad_font_core::raster::Settings::default().sdfer;
        self.uni_glyph.clear();
        self.pipes[PIPE_GLYPH].uniforms.write(
            &[
                (id!(viewport), &vp),
                (id!(radius), &[sdf.radius]),
                (id!(cutoff), &[sdf.cutoff]),
            ],
            &mut self.uni_glyph,
        );

        // Build ring + optional error card backdrop instances.
        self.ring_data.clear();
        let ring_r = (view[2] * 1.16).min(vp[1] * 0.42);
        let ring_rect = [
            view[0] - ring_r,
            view[1] - ring_r,
            ring_r * 2.0,
            ring_r * 2.0,
        ];
        let sweep_phase = (elapsed * 0.42).fract();
        let ring_color = if failed {
            [1.0, 0.478, 0.361, 1.0]
        } else {
            [0.616, 0.549, 1.0, 1.0]
        };
        self.pipes[PIPE_RING].instances.write(
            &[
                (id!(rect), &ring_rect),
                (id!(params), &[0.0, self.smooth_progress, sweep_phase, 0.92]),
                (id!(color), &ring_color),
            ],
            &mut self.ring_data,
        );

        // Build HUD card when Failed (subtle rounded ember-accented card at bottom).
        let card_w = (vp[0] - 64.0).clamp(240.0, 720.0);
        let card_x = (vp[0] - card_w) * 0.5;
        let card_h = if failed { 104.0 } else { 0.0 };
        let card_y = (vp[1] - card_h - 24.0).max(16.0);
        if failed {
            self.pipes[PIPE_RING].instances.write(
                &[
                    (id!(rect), &[card_x, card_y, card_w, card_h]),
                    (id!(params), &[1.0, 8.0, 1.0, 0.95]),
                    (id!(color), &[1.0, 0.478, 0.361, 1.0]),
                ],
                &mut self.ring_data,
            );
        }

        // Shape and collect HUD glyphs via text.rs (never blocks galaxy rendering on frame #1).
        let mut writer = CmdWriter::new(self.session);
        self.text.begin_layout();
        self.text.begin_frame();
        self.glyph_reqs.clear();
        self.glyph_data.clear();

        let status_str = std::str::from_utf8(&self.status_bytes[..snap.text_len])
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| snap.stage.label());
        let title_text = self.config.app_name.clone();
        let status_owned = status_str.to_owned();
        let stats_line = if failed {
            format!(
                "Compile halted ({} errors) · {} fns · {} files",
                self.progress.error_count().max(1),
                snap.fns_installed,
                snap.files_parsed
            )
        } else if snap.total > 0 {
            format!(
                "{}/{} · {} fns · {} files",
                snap.done, snap.total, snap.fns_installed, snap.files_parsed
            )
        } else {
            format!(
                "{} fns compiled · {} files parsed",
                snap.fns_installed, snap.files_parsed
            )
        };

        let hud_y = if failed {
            card_y + 14.0
        } else {
            (vp[1] - 92.0).max(view[1] + view[2] + 18.0).min(vp[1] - 78.0)
        };
        let hud_max_w = (vp[0] - 96.0).max(160.0);
        let hud_clip = [0.0, 0.0, vp[0], vp[1]];

        let lines: [(&str, f32, f32, f32, [f32; 4]); 3] = [
            (
                &title_text,
                16.0,
                22.0,
                hud_y,
                [0.925, 0.902, 1.0, 0.95],
            ),
            (
                &status_owned,
                13.0,
                18.0,
                hud_y + 24.0,
                if failed {
                    [1.0, 0.56, 0.44, 1.0]
                } else {
                    [0.77, 0.72, 0.96, 0.92]
                },
            ),
            (
                &stats_line,
                11.0,
                16.0,
                hud_y + 46.0,
                [0.54, 0.50, 0.71, 0.85],
            ),
        ];

        for (line_text, size, line_h, y, color) in lines {
            if line_text.is_empty() {
                continue;
            }
            let shaped = self.text.shape(line_text, size, hud_max_w, line_h);
            let line_x = (vp[0] - shaped.width) * 0.5;
            for glyph in shaped.visible(0.0, line_h * 2.0, size, line_h) {
                let baseline = [
                    line_x + glyph.x + (shaped.width - glyph.row_width) * 0.5,
                    y + glyph.y,
                ];
                let Some(entry) = self.text.lookup(glyph.id, size, dpi, &mut self.glyph_reqs)
                else {
                    continue;
                };
                if entry.atlas_kind == wire::glyph::EMPTY
                    || entry.atlas_kind == wire::glyph::NO_ROOM
                {
                    continue;
                }
                let (rect, uv) = self.text.quad(entry, baseline, size);
                let (rect, uv) = crate::crop(rect, uv, hud_clip);
                if rect[2] <= 0.0 || rect[3] <= 0.0 {
                    continue;
                }
                self.pipes[PIPE_GLYPH].instances.write(
                    &[
                        (id!(rect), &rect),
                        (id!(uv), &uv),
                        (id!(color), &color),
                        (id!(atlas_plane), &[entry.plane as f32]),
                        (
                            id!(color_glyph),
                            &[if entry.atlas_kind == wire::glyph::COLOR {
                                1.0
                            } else {
                                0.0
                            }],
                        ),
                    ],
                    &mut self.glyph_data,
                );
            }
        }
        self.text.end_layout();
        let glyphs_ready = self.text.finish_frame(&mut writer, &self.glyph_reqs);

        // Emit frame packet: single pass, zero MRT, zero offscreen RTs.
        self.frame_serial += 1;
        writer.frame_begin(
            self.frame_serial,
            FrameMeta {
                build_start_ns: clock_ns(),
                ..Default::default()
            },
        );
        writer.pass(Pass {
            load: [pass_load::CLEAR; 5],
            clear: [[0.031, 0.024, 0.059, 1.0]; 4],
            viewport: [0.0, 0.0, pixels[0], pixels[1]],
            dpi,
            ..Default::default()
        });

        self.pipes[PIPE_BACKDROP].draw_quad(
            &mut writer,
            &self.uni_backdrop,
            &[NOISE_TEX_ID],
            scissor,
        );
        self.pipes[PIPE_STARS].draw(
            &mut writer,
            &mut self.stars_buf,
            self.stars.instances(),
            &self.uni_stars,
            &[],
            scissor,
        );
        self.pipes[PIPE_RING].draw(
            &mut writer,
            &mut self.ring_buf,
            &self.ring_data,
            &self.uni_ring,
            &[],
            scissor,
        );
        if glyphs_ready && !self.glyph_data.is_empty() && !self.text.atlas().is_none() {
            self.pipes[PIPE_GLYPH].draw(
                &mut writer,
                &mut self.glyph_buf,
                &self.glyph_data,
                &self.uni_glyph,
                &[self.text.atlas()],
                scissor,
            );
        }

        writer.frame_set_build_end(clock_ns());
        writer.frame_end(WINDOW_ID, target::WINDOW);
        hal.submit(&writer.buf());
        self.in_flight += 1;
        self.need_frame = false;
        true
    }

    /// Drive the Galaxy boot screen locked to native HAL VSync (`FrameReady` beats) with NO
    /// 30 fps cap until the app presents frame #1 (or the session closes).
    ///
    /// Returns as soon as `app_first_frame_ns != 0` without submitting any further frame.
    /// Call [`GalaxyBootScreen::close`] afterwards to release boot GPU resources cleanly.
    pub fn run_until_handoff(&mut self, hal: &Hal) {
        // Bound wait to 4 ms so `app_first_frame_ns` is observed promptly even between VSync beats.
        const PUMP_TIMEOUT_NS: u64 = 4_000_000;
        while self.alive && !self.handoff_completed() {
            if !self.pump_events(hal, PUMP_TIMEOUT_NS) {
                break;
            }
            if self.handoff_completed() {
                break;
            }
            if self.need_frame && self.in_flight < 2 {
                if !self.render_frame(hal) {
                    break;
                }
            }
        }
    }

    /// Free boot buffers, textures, and pipelines and close the boot HAL session without
    /// disturbing the display scanout now owned by the app.
    pub fn close(mut self, hal: &Hal) {
        self.close_inner(hal);
    }

    fn close_inner(&mut self, hal: &Hal) {
        if self.closed {
            return;
        }
        self.closed = true;
        let mut writer = CmdWriter::new(self.session);
        self.stars_buf.release(&mut writer);
        self.ring_buf.release(&mut writer);
        self.glyph_buf.release(&mut writer);
        writer.texture_destroy(NOISE_TEX_ID);
        writer.buffer_destroy(gpu::VERTICES);
        writer.buffer_destroy(gpu::INDICES);
        for pipe in &self.pipes {
            writer.pipeline_destroy(pipe.id);
        }
        writer.window_close(WINDOW_ID);
        hal.submit(&writer.buf());
        hal.close(self.session);
    }
}

/// Evaluate `baremetal_boot.splash` and compile its 4 pipelines for `dialect`.
pub fn compile_baremetal_pipelines(dialect: u32) -> Result<[Pipeline; 4], String> {
    let mut host = ScriptVmHost::new((), ());
    let mut vm = ScriptVm {
        host: host.host_context(),
        bx: Box::new(ScriptVmBase::new()),
    };
    vm.bx.captured_errors = Some(Vec::new());
    makepad_script::glyph_coverage::script_mod(&mut vm);
    let value = vm.eval(ScriptMod::new(
        "",
        "relax_boot_baremetal",
        "baremetal_boot.splash",
        0,
        0,
        BAREMETAL_DOCUMENT,
        &[],
    ));
    vm.drain_errors();
    if let Some(errs) = vm.bx.captured_errors.take() {
        if !errs.is_empty() {
            let msg = errs
                .iter()
                .map(|e| e.message())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(format!("baremetal_boot.splash eval errors: {msg}"));
        }
    }
    let root = value
        .as_object()
        .ok_or("baremetal_boot.splash must evaluate to a root shader table")?;
    let keys = [
        (id!(boot_backdrop), 1u32),
        (id!(boot_stars), 2u32),
        (id!(boot_ring), 3u32),
        (id!(boot_glyph), 4u32),
    ];
    let mut out = Vec::with_capacity(4);
    for (key, slot) in keys {
        let obj = vm
            .heap()
            .value(root, key.into(), NoTrap)
            .as_object()
            .ok_or_else(|| format!("baremetal_boot.splash missing `{key}`"))?;
        out.push(Pipeline::compile_baremetal(
            &mut vm,
            obj,
            dialect,
            Id::new(slot, 1),
        )?);
    }
    out.try_into()
        .map_err(|_| "expected 4 bare-metal boot pipelines".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_lattice_and_baremetal_pipelines_compile_desktop_and_custom_dialect() {
        let noise = generate_noise_lattice_rgba8();
        assert_eq!(noise.len(), (NOISE_LATTICE_SIZE * NOISE_LATTICE_SIZE * 4) as usize);
        assert!(noise.chunks_exact(4).all(|px| px[3] == 255));
        let min_r = noise.chunks_exact(4).map(|px| px[0]).min().unwrap();
        let max_r = noise.chunks_exact(4).map(|px| px[0]).max().unwrap();
        assert!(max_r - min_r > 64, "noise lattice lacks dynamic range ({min_r}..{max_r})");

        // All 4 bare-metal shaders compile for desktop dialects too.
        for d in [
            makepad_hal::dialect::MSL,
            makepad_hal::dialect::SPIRV,
            makepad_hal::dialect::HLSL,
            makepad_hal::dialect::GLSL,
        ] {
            let pipes = compile_baremetal_pipelines(d)
                .unwrap_or_else(|e| panic!("baremetal_boot.splash failed for dialect {d}: {e}"));
            assert_eq!(pipes[PIPE_BACKDROP].instances.defaults.len(), 0);
            assert_eq!(pipes[PIPE_STARS].instances.defaults.len(), 8);
            assert_eq!(pipes[PIPE_RING].instances.defaults.len(), 12);
            assert_eq!(pipes[PIPE_GLYPH].instances.defaults.len(), 14);
        }

        // Custom dialect dispatch via `register_global_draw_dialect` + `CompiledShader::build_dialect`.
        const TEST_DIALECT: u32 = 0x7A42;
        fn mock_dialect_compiler(
            output: &makepad_shader::shader_output::ShaderOutput,
            ir: &mut makepad_shader::shader_ir::IrModule,
            _types: &dyn makepad_shader::shader_types::ShaderTypes,
        ) -> Result<Vec<u8>, String> {
            Ok(vec![
                b'M',
                output.io.len() as u8,
                ir.functions.len() as u8,
            ])
        }
        makepad_script::shader_compile::register_global_draw_dialect(
            TEST_DIALECT,
            mock_dialect_compiler,
        );
        let pipes = compile_baremetal_pipelines(TEST_DIALECT)
            .expect("custom dialect compilation via global_draw_dialect_slot failed");
        assert_eq!(pipes[PIPE_STARS].instances.defaults.len(), 8);
    }
}
