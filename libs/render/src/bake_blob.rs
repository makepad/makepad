//! Finished lighting bakes as plain files: the content signature of a scene's
//! bake inputs, and the codecs for `manifest.json`, `lightmap.bin`,
//! `probes.bin` and `spec_atlas.bin`. Pure and deterministic; a loader
//! compares the signature before it decodes anything, so a stale bake is
//! never read.
#![forbid(unsafe_code)]

use makepad_core_util::sha256::Sha256;
use std::fmt;

pub const BAKE_FORMAT_VERSION: u32 = 1;

/// The largest texture edge any backend allocates.
const MAX_EDGE: u32 = 16384;
/// LZ4 never expands a byte past this many output bytes.
const LZ4_MAX_RATIO: u64 = 255;

/// The SHA-256 of a scene's bake inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct BakeSignature(pub [u8; 32]);

impl BakeSignature {
    pub fn to_hex(&self) -> String {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut s = String::with_capacity(64);
        for b in self.0 {
            s.push(DIGITS[(b >> 4) as usize] as char);
            s.push(DIGITS[(b & 15) as usize] as char);
        }
        s
    }

    pub fn from_hex(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() != 64 {
            return None;
        }
        let nib = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        };
        let mut out = [0u8; 32];
        for (i, o) in out.iter_mut().enumerate() {
            *o = nib(b[2 * i])? << 4 | nib(b[2 * i + 1])?;
        }
        Some(Self(out))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BakeInstance {
    pub mesh_hash: u64,
    pub transform: [f32; 16],
    pub albedo_hash: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BakeLamp {
    pub pos: [f32; 3],
    pub color: [f32; 3],
    pub intensity: f32,
    pub range: f32,
    pub cookie_hash: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BakeRoom {
    pub min: [f32; 3],
    pub max: [f32; 3],
    pub clamp_margin: f32,
    pub probe_pos: Option<[f32; 3]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct BakeSun {
    pub dir: [f32; 3],
    pub color: [f32; 3],
    pub ambient: [f32; 3],
    pub time_of_day: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct BakeEnvironment {
    pub source_hash: u64,
    pub rotation_deg: f32,
    pub intensity: f32,
}

pub struct BakeInputs<'a> {
    pub instances: &'a [BakeInstance],
    pub terrain_rev: u64,
    pub voxel_rev: u64,
    pub sun: BakeSun,
    pub environment: BakeEnvironment,
    pub lamps: &'a [BakeLamp],
    pub rooms: &'a [BakeRoom],
    pub probe_spacing: f32,
    pub bounce_passes: u8,
}

/// Quantized scales: 1e-4 for lengths and angles, 1e-5 for colours.
const POS: f64 = 1e4;
const COLOR: f64 = 1e5;

/// `x` on a grid of `1 / scale`; -0.0 and 0.0 agree, every NaN is one value.
fn quant(x: f32, scale: f64) -> i64 {
    if x.is_nan() {
        i64::MIN
    } else {
        (x as f64 * scale).round() as i64
    }
}

fn quant3(v: [f32; 3], scale: f64) -> [i64; 3] {
    [quant(v[0], scale), quant(v[1], scale), quant(v[2], scale)]
}

struct SigWriter(Sha256);

impl SigWriter {
    fn u8(&mut self, v: u8) {
        self.0.update(&[v]);
    }
    fn u32(&mut self, v: u32) {
        self.0.update(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.update(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.update(&v.to_le_bytes());
    }
    fn section(&mut self, tag: &[u8; 4], count: usize) {
        self.0.update(tag);
        self.u64(count as u64);
    }
    fn q(&mut self, x: f32, scale: f64) {
        self.i64(quant(x, scale));
    }
    fn q3(&mut self, v: [f32; 3], scale: f64) {
        for i in quant3(v, scale) {
            self.i64(i);
        }
    }
}

/// The signature of everything a bake depends on. Instance and lamp order
/// carry no meaning and do not change it; room order does.
pub fn bake_signature(inputs: &BakeInputs) -> BakeSignature {
    let mut w = SigWriter(Sha256::new());
    w.0.update(b"MKBAKE");
    w.u32(BAKE_FORMAT_VERSION);

    let mut instances: Vec<(u64, [i64; 16], u64)> = inputs
        .instances
        .iter()
        .map(|i| {
            let mut t = [0i64; 16];
            for (o, v) in t.iter_mut().zip(i.transform) {
                *o = quant(v, POS);
            }
            (i.mesh_hash, t, i.albedo_hash)
        })
        .collect();
    instances.sort_unstable();
    w.section(b"INST", instances.len());
    for (mesh, t, albedo) in instances {
        w.u64(mesh);
        for v in t {
            w.i64(v);
        }
        w.u64(albedo);
    }

    w.section(b"TERR", 1);
    w.u64(inputs.terrain_rev);
    w.section(b"VOXL", 1);
    w.u64(inputs.voxel_rev);

    w.section(b"SUN_", 1);
    let sun = &inputs.sun;
    w.q3(sun.dir, COLOR);
    w.q3(sun.color, COLOR);
    w.q3(sun.ambient, COLOR);
    match sun.time_of_day {
        Some(t) => {
            w.u8(1);
            w.q(t, POS);
        }
        None => w.u8(0),
    }

    w.section(b"ENV_", 1);
    let env = &inputs.environment;
    w.u64(env.source_hash);
    w.q(env.rotation_deg, POS);
    w.q(env.intensity, COLOR);

    let mut lamps: Vec<([i64; 3], [i64; 3], i64, i64, u64)> = inputs
        .lamps
        .iter()
        .map(|l| {
            (
                quant3(l.pos, POS),
                quant3(l.color, COLOR),
                quant(l.intensity, COLOR),
                quant(l.range, POS),
                l.cookie_hash,
            )
        })
        .collect();
    lamps.sort_unstable();
    w.section(b"LAMP", lamps.len());
    for (pos, color, intensity, range, cookie) in lamps {
        for v in pos.into_iter().chain(color) {
            w.i64(v);
        }
        w.i64(intensity);
        w.i64(range);
        w.u64(cookie);
    }

    w.section(b"ROOM", inputs.rooms.len());
    for r in inputs.rooms {
        w.q3(r.min, POS);
        w.q3(r.max, POS);
        w.q(r.clamp_margin, POS);
        match r.probe_pos {
            Some(p) => {
                w.u8(1);
                w.q3(p, POS);
            }
            None => w.u8(0),
        }
    }

    w.section(b"PROB", 1);
    w.q(inputs.probe_spacing, POS);
    w.u8(inputs.bounce_passes);

    BakeSignature(w.0.finalize())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BakeBlobError {
    BadMagic,
    BadVersion(u32),
    SignatureMismatch,
    Truncated,
    BadSize(String),
    Corrupt(String),
    Json(String),
}

impl fmt::Display for BakeBlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BakeBlobError::BadMagic => write!(f, "not a bake file (bad magic)"),
            BakeBlobError::BadVersion(v) => write!(f, "unsupported bake format version {v}"),
            BakeBlobError::SignatureMismatch => write!(f, "bake signature does not match the scene"),
            BakeBlobError::Truncated => write!(f, "bake file is truncated"),
            BakeBlobError::BadSize(s) => write!(f, "bad bake size: {s}"),
            BakeBlobError::Corrupt(s) => write!(f, "corrupt bake data: {s}"),
            BakeBlobError::Json(s) => write!(f, "bad bake manifest: {s}"),
        }
    }
}

impl std::error::Error for BakeBlobError {}

/// `bakes/manifest.json`: what the bake folder holds and which scene it fits.
#[derive(Clone, Debug, PartialEq)]
pub struct BakeManifest {
    pub version: u32,
    pub sig: BakeSignature,
    pub lightmap: Option<[u32; 2]>,
    pub probes: Option<[u32; 3]>,
    pub spec_probes: u32,
}

impl BakeManifest {
    pub fn to_json(&self) -> String {
        let lightmap = match self.lightmap {
            Some([w, h]) => format!("[{w},{h}]"),
            None => "null".to_string(),
        };
        let probes = match self.probes {
            Some([x, y, z]) => format!("[{x},{y},{z}]"),
            None => "null".to_string(),
        };
        format!(
            "{{\"v\":{},\"sig\":\"{}\",\"lightmap\":{},\"probes\":{},\"spec_probes\":{}}}",
            self.version,
            self.sig.to_hex(),
            lightmap,
            probes,
            self.spec_probes
        )
    }

    /// Parses the flat manifest schema. Whitespace and key order are free;
    /// unknown keys are skipped (any JSON value); `lightmap`, `probes` and
    /// `spec_probes` default to none, none and 0 when absent. `v` and `sig`
    /// are required, and `v` must be [`BAKE_FORMAT_VERSION`].
    pub fn from_json(s: &str) -> Result<Self, BakeBlobError> {
        let mut p = JsonCursor { b: s.as_bytes(), i: 0 };
        let mut version = None;
        let mut sig = None;
        let mut lightmap = None;
        let mut probes = None;
        let mut spec_probes = 0;
        p.expect(b'{')?;
        if !p.eat(b'}') {
            loop {
                let key = p.string()?;
                p.expect(b':')?;
                match key.as_str() {
                    "v" => version = Some(p.uint()?),
                    "sig" => {
                        let hex = p.string()?;
                        sig = Some(BakeSignature::from_hex(&hex).ok_or_else(|| json_err("sig is not 64 hex digits"))?);
                    }
                    "lightmap" => lightmap = p.opt_uints::<2>()?,
                    "probes" => probes = p.opt_uints::<3>()?,
                    "spec_probes" => spec_probes = p.uint()?,
                    _ => p.skip_value()?,
                }
                if p.eat(b',') {
                    continue;
                }
                p.expect(b'}')?;
                break;
            }
        }
        p.ws();
        if p.i != p.b.len() {
            return Err(json_err("trailing characters"));
        }
        let version = version.ok_or_else(|| json_err("missing v"))?;
        if version != BAKE_FORMAT_VERSION {
            return Err(BakeBlobError::BadVersion(version));
        }
        let sig = sig.ok_or_else(|| json_err("missing sig"))?;
        Ok(Self { version, sig, lightmap, probes, spec_probes })
    }
}

fn json_err(s: &str) -> BakeBlobError {
    BakeBlobError::Json(s.to_string())
}

struct JsonCursor<'a> {
    b: &'a [u8],
    i: usize,
}

impl JsonCursor<'_> {
    fn ws(&mut self) {
        while matches!(self.b.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.b.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, c: u8) -> Result<(), BakeBlobError> {
        if self.eat(c) {
            Ok(())
        } else {
            Err(BakeBlobError::Json(format!("expected '{}' at byte {}", c as char, self.i)))
        }
    }

    fn word(&mut self, w: &[u8]) -> bool {
        self.ws();
        if self.b[self.i..].starts_with(w) {
            self.i += w.len();
            true
        } else {
            false
        }
    }

    fn string(&mut self) -> Result<String, BakeBlobError> {
        self.expect(b'"')?;
        let mut out = Vec::new();
        loop {
            match self.b.get(self.i) {
                None => return Err(json_err("unterminated string")),
                Some(b'"') => {
                    self.i += 1;
                    return String::from_utf8(out).map_err(|_| json_err("string is not utf-8"));
                }
                Some(b'\\') => {
                    let c = match self.b.get(self.i + 1) {
                        Some(b'"') => b'"',
                        Some(b'\\') => b'\\',
                        Some(b'/') => b'/',
                        Some(b'n') => b'\n',
                        Some(b't') => b'\t',
                        Some(b'r') => b'\r',
                        _ => return Err(json_err("unsupported string escape")),
                    };
                    out.push(c);
                    self.i += 2;
                }
                Some(&c) => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
    }

    fn uint(&mut self) -> Result<u32, BakeBlobError> {
        self.ws();
        let start = self.i;
        while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        std::str::from_utf8(&self.b[start..self.i])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| BakeBlobError::Json(format!("expected an unsigned integer at byte {start}")))
    }

    fn opt_uints<const N: usize>(&mut self) -> Result<Option<[u32; N]>, BakeBlobError> {
        if self.word(b"null") {
            return Ok(None);
        }
        self.expect(b'[')?;
        let mut out = [0u32; N];
        for (k, o) in out.iter_mut().enumerate() {
            if k > 0 {
                self.expect(b',')?;
            }
            *o = self.uint()?;
        }
        self.expect(b']')?;
        Ok(Some(out))
    }

    fn skip_value(&mut self) -> Result<(), BakeBlobError> {
        self.ws();
        match self.b.get(self.i) {
            Some(b'"') => self.string().map(|_| ()),
            Some(&c @ (b'[' | b'{')) => {
                let close = if c == b'[' { b']' } else { b'}' };
                self.i += 1;
                if self.eat(close) {
                    return Ok(());
                }
                loop {
                    if c == b'{' {
                        self.string()?;
                        self.expect(b':')?;
                    }
                    self.skip_value()?;
                    if self.eat(b',') {
                        continue;
                    }
                    return self.expect(close);
                }
            }
            Some(_) => {
                let start = self.i;
                while matches!(self.b.get(self.i), Some(c) if !matches!(c, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')) {
                    self.i += 1;
                }
                if self.i == start {
                    Err(json_err("expected a value"))
                } else {
                    Ok(())
                }
            }
            None => Err(json_err("unexpected end")),
        }
    }
}

struct Reader<'a> {
    b: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], BakeBlobError> {
        if self.b.len() < n {
            return Err(BakeBlobError::Truncated);
        }
        let (head, rest) = self.b.split_at(n);
        self.b = rest;
        Ok(head)
    }
    fn u32(&mut self) -> Result<u32, BakeBlobError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn f32(&mut self) -> Result<f32, BakeBlobError> {
        self.u32().map(f32::from_bits)
    }

    /// Checks the magic, the version byte and the signature.
    fn header(&mut self, magic: &[u8; 4], expected: &BakeSignature) -> Result<(), BakeBlobError> {
        let m = self.take(8)?;
        if &m[..4] != magic || m[5..8] != [0, 0, 0] {
            return Err(BakeBlobError::BadMagic);
        }
        if m[4] as u32 != BAKE_FORMAT_VERSION {
            return Err(BakeBlobError::BadVersion(m[4] as u32));
        }
        if self.take(32)? != expected.0 {
            return Err(BakeBlobError::SignatureMismatch);
        }
        Ok(())
    }

    /// Reads the raw length and the LZ4 payload, and returns the inflated
    /// bytes. `want` is the length the header's dimensions require.
    fn lz4_payload(&mut self, want: u64) -> Result<Vec<u8>, BakeBlobError> {
        let raw_len = self.u32()? as u64;
        if raw_len != want {
            return Err(BakeBlobError::BadSize(format!("raw length {raw_len}, dimensions need {want}")));
        }
        let payload = self.b;
        if raw_len > payload.len() as u64 * LZ4_MAX_RATIO {
            return Err(BakeBlobError::Corrupt("payload too short for the raw length".into()));
        }
        let mut out = vec![0u8; raw_len as usize];
        let n = makepad_lz4::decompress_safe(payload, &mut out)
            .map_err(|e| BakeBlobError::Corrupt(e.to_string()))?;
        if n as u64 != raw_len {
            return Err(BakeBlobError::Corrupt(format!("inflated {n} bytes, expected {raw_len}")));
        }
        Ok(out)
    }
}

fn check_edge(what: &str, v: u32) -> Result<(), BakeBlobError> {
    if v == 0 || v > MAX_EDGE {
        return Err(BakeBlobError::BadSize(format!("{what} {v} is outside 1..={MAX_EDGE}")));
    }
    Ok(())
}

fn check_dims(w: u32, h: u32) -> Result<(), BakeBlobError> {
    check_edge("width", w)?;
    check_edge("height", h)
}

struct Writer(Vec<u8>);

impl Writer {
    fn new(magic: &[u8; 4], sig: &BakeSignature) -> Self {
        let mut v = Vec::new();
        v.extend_from_slice(magic);
        v.push(BAKE_FORMAT_VERSION as u8);
        v.extend_from_slice(&[0, 0, 0]);
        v.extend_from_slice(&sig.0);
        Self(v)
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.u32(v.to_bits());
    }
    fn lz4(mut self, raw: &[u8]) -> Vec<u8> {
        self.u32(raw.len() as u32);
        let packed = makepad_lz4::compress_default(raw).expect("bake texels fit one LZ4 block");
        self.0.extend_from_slice(&packed);
        self.0
    }
}

/// `lightmap.bin`: the RGBA8 atlas and the chart regions it was packed with.
#[derive(Clone, Debug, PartialEq)]
pub struct LightmapBlob {
    pub width: u32,
    pub height: u32,
    /// The atlas holds the settled sky+bounce layout.
    pub settled: bool,
    /// Each region is `[x, y, w, h]` in texels.
    pub regions: Vec<[u32; 4]>,
    pub rgba8: Vec<u8>,
}

pub fn encode_lightmap(sig: &BakeSignature, blob: &LightmapBlob) -> Vec<u8> {
    let mut w = Writer::new(b"MKLM", sig);
    w.u32(blob.width);
    w.u32(blob.height);
    w.u32(blob.settled as u32);
    w.u32(blob.regions.len() as u32);
    for r in &blob.regions {
        for v in r {
            w.u32(*v);
        }
    }
    w.lz4(&blob.rgba8)
}

pub fn decode_lightmap(bytes: &[u8], expected: &BakeSignature) -> Result<LightmapBlob, BakeBlobError> {
    let mut r = Reader { b: bytes };
    r.header(b"MKLM", expected)?;
    let width = r.u32()?;
    let height = r.u32()?;
    let flags = r.u32()?;
    let count = r.u32()? as usize;
    check_dims(width, height)?;
    if count > r.b.len() / 16 {
        return Err(BakeBlobError::Truncated);
    }
    let mut regions = Vec::with_capacity(count);
    for _ in 0..count {
        let g = [r.u32()?, r.u32()?, r.u32()?, r.u32()?];
        let fits = |o: u32, s: u32, edge: u32| o as u64 + s as u64 <= edge as u64;
        if !fits(g[0], g[2], width) || !fits(g[1], g[3], height) {
            return Err(BakeBlobError::Corrupt("region outside the atlas".into()));
        }
        regions.push(g);
    }
    let rgba8 = r.lz4_payload(width as u64 * height as u64 * 4)?;
    Ok(LightmapBlob { width, height, settled: flags & 1 != 0, regions, rgba8 })
}

/// `probes.bin`: the GI probe grid packed into one RGBA8 atlas.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeFieldBlob {
    pub grid: [u32; 3],
    pub origin: [f32; 3],
    pub spacing: f32,
    pub atlas: [u32; 2],
    pub rgba8: Vec<u8>,
}

pub fn encode_probes(sig: &BakeSignature, blob: &ProbeFieldBlob) -> Vec<u8> {
    let mut w = Writer::new(b"MKPR", sig);
    for v in blob.grid {
        w.u32(v);
    }
    for v in blob.origin {
        w.f32(v);
    }
    w.f32(blob.spacing);
    w.u32(blob.atlas[0]);
    w.u32(blob.atlas[1]);
    w.lz4(&blob.rgba8)
}

pub fn decode_probes(bytes: &[u8], expected: &BakeSignature) -> Result<ProbeFieldBlob, BakeBlobError> {
    let mut r = Reader { b: bytes };
    r.header(b"MKPR", expected)?;
    let grid = [r.u32()?, r.u32()?, r.u32()?];
    let origin = [r.f32()?, r.f32()?, r.f32()?];
    let spacing = r.f32()?;
    let atlas = [r.u32()?, r.u32()?];
    check_dims(atlas[0], atlas[1])?;
    let rgba8 = r.lz4_payload(atlas[0] as u64 * atlas[1] as u64 * 4)?;
    Ok(ProbeFieldBlob { grid, origin, spacing, atlas, rgba8 })
}

/// The texels of a specular probe atlas.
#[derive(Clone, Debug, PartialEq)]
pub enum SpecTexels {
    /// RGBA16F as raw half-float bits.
    Rgba16f(Vec<u16>),
    /// RGBM8 for targets without float textures; see [`RGBM_RANGE`].
    Rgbm8(Vec<u8>),
}

/// `spec_atlas.bin`: local reflection probes and their cube faces.
#[derive(Clone, Debug, PartialEq)]
pub struct SpecAtlasBlob {
    pub width: u32,
    pub height: u32,
    /// Per probe: pos.xyz, blend_margin, box_min.xyz, flags, box_max.xyz, gain.
    pub probes: Vec<[f32; 12]>,
    pub texels: SpecTexels,
}

pub fn encode_spec_atlas(sig: &BakeSignature, blob: &SpecAtlasBlob) -> Vec<u8> {
    let mut w = Writer::new(b"MKSP", sig);
    w.u32(match blob.texels {
        SpecTexels::Rgba16f(_) => 0,
        SpecTexels::Rgbm8(_) => 1,
    });
    w.u32(blob.width);
    w.u32(blob.height);
    w.u32(blob.probes.len() as u32);
    for p in &blob.probes {
        for v in p {
            w.f32(*v);
        }
    }
    match &blob.texels {
        SpecTexels::Rgba16f(h) => {
            let mut raw = Vec::with_capacity(h.len() * 2);
            for v in h {
                raw.extend_from_slice(&v.to_le_bytes());
            }
            w.lz4(&raw)
        }
        SpecTexels::Rgbm8(b) => w.lz4(b),
    }
}

pub fn decode_spec_atlas(bytes: &[u8], expected: &BakeSignature) -> Result<SpecAtlasBlob, BakeBlobError> {
    let mut r = Reader { b: bytes };
    r.header(b"MKSP", expected)?;
    let format = r.u32()?;
    let width = r.u32()?;
    let height = r.u32()?;
    let count = r.u32()? as usize;
    let texel_bytes = match format {
        0 => 8u64,
        1 => 4,
        f => return Err(BakeBlobError::Corrupt(format!("unknown texel format {f}"))),
    };
    check_dims(width, height)?;
    if count > r.b.len() / 48 {
        return Err(BakeBlobError::Truncated);
    }
    let mut probes = Vec::with_capacity(count);
    for _ in 0..count {
        let mut p = [0f32; 12];
        for v in &mut p {
            *v = r.f32()?;
        }
        probes.push(p);
    }
    let raw = r.lz4_payload(width as u64 * height as u64 * texel_bytes)?;
    let texels = if format == 0 {
        SpecTexels::Rgba16f(raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect())
    } else {
        SpecTexels::Rgbm8(raw)
    };
    Ok(SpecAtlasBlob { width, height, probes, texels })
}

/// The linear range an RGBM8 texel covers. The shader decodes
/// `rgb = texel.rgb * texel.a * 16.0`.
pub const RGBM_RANGE: f32 = 16.0;

/// RGBA16F (raw half bits, four per texel) to RGBM8; alpha is dropped and
/// colour above [`RGBM_RANGE`] clamps.
pub fn rgba16f_to_rgbm8(halves: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(halves.len() / 4 * 4);
    for t in halves.chunks_exact(4) {
        let c = [0, 1, 2].map(|i| (f16_to_f32(t[i]) / RGBM_RANGE).max(0.0).min(1.0));
        let max = c[0].max(c[1]).max(c[2]);
        let m = ((max * 255.0).ceil() / 255.0).max(1.0 / 255.0);
        for v in c {
            out.push((v / m * 255.0).round() as u8);
        }
        out.push((m * 255.0).round() as u8);
    }
    out
}

/// RGBM8 to RGBA16F with alpha 1.
pub fn rgbm8_to_rgba16f(bytes: &[u8]) -> Vec<u16> {
    let one = f32_to_f16(1.0);
    let mut out = Vec::with_capacity(bytes.len() / 4 * 4);
    for t in bytes.chunks_exact(4) {
        let m = t[3] as f32 / 255.0 * RGBM_RANGE;
        for &v in &t[..3] {
            out.push(f32_to_f16(v as f32 / 255.0 * m));
        }
        out.push(one);
    }
    out
}

pub(crate) fn f16_to_f32(h: u16) -> f32 {
    let s = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let e = ((h >> 10) & 0x1f) as i32;
    let m = (h & 0x3ff) as f32;
    s * match e {
        0 => m * 2f32.powi(-24),
        31 if m != 0.0 => f32::NAN,
        31 => f32::INFINITY,
        _ => (1.0 + m / 1024.0) * 2f32.powi(e - 15),
    }
}

/// Round-to-nearest-even; overflow goes to infinity, tiny values to
/// subnormals or zero.
pub(crate) fn f32_to_f16(f: f32) -> u16 {
    let bits = f.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let man = bits & 0x7f_ffff;
    if exp == 0xff {
        return if man == 0 { sign | 0x7c00 } else { sign | 0x7e00 | (man >> 13) as u16 };
    }
    let e = exp - 127 + 15;
    if e >= 31 {
        return sign | 0x7c00;
    }
    let (value, shift) = if e <= 0 {
        if exp == 0 {
            return sign;
        }
        (man | 0x80_0000, (14 - e) as u32)
    } else {
        ((e as u32) << 23 | man, 13)
    };
    if shift >= 32 {
        return sign;
    }
    let q = value >> shift;
    let rem = value & ((1u32 << shift) - 1);
    let half = 1u32 << (shift - 1);
    let up = rem > half || (rem == half && q & 1 == 1);
    // For normals `value` carries the exponent in bits 23.., so the shifted
    // result is (e << 10 | mantissa) and a rounding carry walks into the
    // exponent, reaching infinity at the top.
    sign | (q + up as u32) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: [f32; 16] = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];

    fn inst(mesh: u64, x: f32) -> BakeInstance {
        let mut t = ID;
        t[12] = x;
        BakeInstance { mesh_hash: mesh, transform: t, albedo_hash: mesh * 7 }
    }

    fn lamp(x: f32) -> BakeLamp {
        BakeLamp { pos: [x, 2.0, 3.0], color: [1.0, 0.8, 0.6], intensity: 5.0, range: 10.0, cookie_hash: 0 }
    }

    fn room(max_x: f32) -> BakeRoom {
        BakeRoom { min: [0.0; 3], max: [max_x, 3.0, 4.0], clamp_margin: 0.1, probe_pos: Some([1.0, 1.0, 1.0]) }
    }

    struct Scene {
        instances: Vec<BakeInstance>,
        lamps: Vec<BakeLamp>,
        rooms: Vec<BakeRoom>,
        terrain_rev: u64,
        spacing: f32,
        passes: u8,
    }

    fn scene() -> Scene {
        Scene {
            instances: vec![inst(1, 0.5), inst(2, 1.5), inst(3, -2.0)],
            lamps: vec![lamp(1.0), lamp(4.0), lamp(-3.0)],
            rooms: vec![room(5.0), room(7.0)],
            terrain_rev: 3,
            spacing: 0.5,
            passes: 2,
        }
    }

    fn sig(s: &Scene) -> BakeSignature {
        bake_signature(&BakeInputs {
            instances: &s.instances,
            terrain_rev: s.terrain_rev,
            voxel_rev: 9,
            sun: BakeSun { dir: [0.0, 1.0, 0.0], color: [1.0; 3], ambient: [0.1; 3], time_of_day: Some(12.0) },
            environment: BakeEnvironment { source_hash: 5, rotation_deg: 30.0, intensity: 1.0 },
            lamps: &s.lamps,
            rooms: &s.rooms,
            probe_spacing: s.spacing,
            bounce_passes: s.passes,
        })
    }

    #[test]
    fn signature_is_deterministic_and_order_free() {
        let a = scene();
        assert_eq!(sig(&a).to_hex(), sig(&scene()).to_hex());
        let mut b = scene();
        b.instances.reverse();
        b.lamps.rotate_left(1);
        assert_eq!(sig(&a), sig(&b));
        let mut c = scene();
        for i in &mut c.instances {
            for v in &mut i.transform {
                *v += 1e-6;
            }
        }
        c.instances[0].transform[0] = -0.0 + 1.0;
        assert_eq!(sig(&a), sig(&c));
    }

    #[test]
    fn signature_changes_with_inputs() {
        let base = sig(&scene());
        let mut s = scene();
        s.lamps[0].pos[0] += 0.01;
        assert_ne!(sig(&s), base);
        let mut s = scene();
        s.spacing = 0.6;
        assert_ne!(sig(&s), base);
        let mut s = scene();
        s.passes = 3;
        assert_ne!(sig(&s), base);
        let mut s = scene();
        s.rooms[1].max[0] += 0.01;
        assert_ne!(sig(&s), base);
        let mut s = scene();
        s.rooms.swap(0, 1);
        assert_ne!(sig(&s), base);
        let mut s = scene();
        s.terrain_rev = 4;
        assert_ne!(sig(&s), base);
    }

    #[test]
    fn signature_hex_round_trips() {
        let s = sig(&scene());
        assert_eq!(BakeSignature::from_hex(&s.to_hex()), Some(s));
        assert_eq!(BakeSignature::from_hex("abc"), None);
        assert_eq!(BakeSignature::from_hex(&"g".repeat(64)), None);
        assert_eq!(BakeSignature::from_hex(&format!("{}é", "a".repeat(62))), None);
    }

    fn other_sig() -> BakeSignature {
        let mut s = scene();
        s.passes = 9;
        sig(&s)
    }

    fn flat_rgba(w: u32, h: u32) -> Vec<u8> {
        (0..w * h).flat_map(|i| if i % 64 < 8 { [200, 100, 50, 255] } else { [10, 10, 10, 255] }).collect()
    }

    fn lightmap() -> LightmapBlob {
        LightmapBlob { width: 16, height: 8, settled: true, regions: vec![[0, 0, 8, 8], [8, 0, 8, 4]], rgba8: flat_rgba(16, 8) }
    }

    fn probes() -> ProbeFieldBlob {
        ProbeFieldBlob { grid: [4, 2, 4], origin: [-1.0, 0.5, 2.0], spacing: 0.5, atlas: [16, 8], rgba8: flat_rgba(16, 8) }
    }

    fn spec(texels: SpecTexels) -> SpecAtlasBlob {
        let mut p = [0f32; 12];
        for (i, v) in p.iter_mut().enumerate() {
            *v = i as f32 * 0.5;
        }
        SpecAtlasBlob { width: 8, height: 4, probes: vec![p, [1.0; 12]], texels }
    }

    fn spec_half() -> SpecAtlasBlob {
        spec(SpecTexels::Rgba16f((0..8 * 4 * 4).map(|i| if i % 8 < 4 { 0x3c00 } else { 0 }).collect()))
    }

    #[test]
    fn blobs_round_trip() {
        let s = sig(&scene());
        let lm = lightmap();
        let bytes = encode_lightmap(&s, &lm);
        assert!(bytes.len() < 8 + 32 + 16 + 32 + 4 + lm.rgba8.len());
        assert_eq!(decode_lightmap(&bytes, &s), Ok(lm));
        let pr = probes();
        assert_eq!(decode_probes(&encode_probes(&s, &pr), &s), Ok(pr));
        let sp = spec_half();
        assert_eq!(decode_spec_atlas(&encode_spec_atlas(&s, &sp), &s), Ok(sp));
        let sp = spec(SpecTexels::Rgbm8(flat_rgba(8, 4)));
        assert_eq!(decode_spec_atlas(&encode_spec_atlas(&s, &sp), &s), Ok(sp));
    }

    #[test]
    fn flat_atlas_compresses() {
        let s = sig(&scene());
        let big = LightmapBlob { width: 128, height: 128, settled: false, regions: vec![], rgba8: vec![7; 128 * 128 * 4] };
        assert!(encode_lightmap(&s, &big).len() < big.rgba8.len() / 8);
    }

    #[test]
    fn decoders_reject_bad_headers() {
        let s = sig(&scene());
        let lm = encode_lightmap(&s, &lightmap());
        let pr = encode_probes(&s, &probes());
        assert_eq!(decode_lightmap(&pr, &s), Err(BakeBlobError::BadMagic));
        assert_eq!(decode_probes(&lm, &s), Err(BakeBlobError::BadMagic));
        assert_eq!(decode_spec_atlas(&lm, &s), Err(BakeBlobError::BadMagic));
        let mut v = lm.clone();
        v[4] = 2;
        assert_eq!(decode_lightmap(&v, &s), Err(BakeBlobError::BadVersion(2)));
        assert_eq!(decode_lightmap(&lm, &other_sig()), Err(BakeBlobError::SignatureMismatch));
        assert_eq!(decode_probes(&pr, &other_sig()), Err(BakeBlobError::SignatureMismatch));
        assert_eq!(decode_spec_atlas(&encode_spec_atlas(&s, &spec_half()), &other_sig()), Err(BakeBlobError::SignatureMismatch));
    }

    #[test]
    fn every_truncation_errors() {
        let s = sig(&scene());
        let files = [
            (0, encode_lightmap(&s, &lightmap())),
            (1, encode_probes(&s, &probes())),
            (2, encode_spec_atlas(&s, &spec_half())),
        ];
        for (kind, f) in &files {
            for n in 0..f.len() {
                let r = match kind {
                    0 => decode_lightmap(&f[..n], &s).map(|_| ()),
                    1 => decode_probes(&f[..n], &s).map(|_| ()),
                    _ => decode_spec_atlas(&f[..n], &s).map(|_| ()),
                };
                assert!(r.is_err(), "kind {kind} length {n}");
            }
        }
    }

    #[test]
    fn size_checks_reject_before_allocating() {
        let s = sig(&scene());
        let lm = encode_lightmap(&s, &lightmap());
        // width sits right after magic + sig; raw length after the regions.
        let mut v = lm.clone();
        v[40..44].copy_from_slice(&17u32.to_le_bytes());
        assert!(matches!(decode_lightmap(&v, &s), Err(BakeBlobError::BadSize(_))));
        for bad in [0u32, 20000] {
            let mut v = lm.clone();
            v[40..44].copy_from_slice(&bad.to_le_bytes());
            assert!(matches!(decode_lightmap(&v, &s), Err(BakeBlobError::BadSize(_))));
            let mut v = encode_probes(&s, &probes());
            let at = 8 + 32 + 12 + 12 + 4;
            v[at..at + 4].copy_from_slice(&bad.to_le_bytes());
            assert!(matches!(decode_probes(&v, &s), Err(BakeBlobError::BadSize(_))));
            let mut v = encode_spec_atlas(&s, &spec_half());
            v[44..48].copy_from_slice(&bad.to_le_bytes());
            assert!(matches!(decode_spec_atlas(&v, &s), Err(BakeBlobError::BadSize(_))));
        }
        // A maximal atlas with a tiny payload is refused without a 1 GiB buffer.
        let mut v = encode_lightmap(&s, &LightmapBlob { width: 1, height: 1, settled: false, regions: vec![], rgba8: vec![0; 4] });
        v[40..48].copy_from_slice(&[0, 0x40, 0, 0, 0, 0x40, 0, 0]);
        let at = v.len() - makepad_lz4::compress_default(&[0; 4]).unwrap().len() - 4;
        v[at..at + 4].copy_from_slice(&(16384u32 * 16384 * 4).to_le_bytes());
        assert!(matches!(decode_lightmap(&v, &s), Err(BakeBlobError::Corrupt(_))));
    }

    #[test]
    fn corrupt_payload_errors() {
        let s = sig(&scene());
        let lm = lightmap();
        let bytes = encode_lightmap(&s, &lm);
        let payload = 8 + 32 + 16 + 32 + 4;
        for i in payload..bytes.len() {
            let mut v = bytes.clone();
            v[i] ^= 0xff;
            if let Ok(d) = decode_lightmap(&v, &s) {
                assert_ne!(d, lm, "flip at {i} went unnoticed");
            }
        }
        let mut v = bytes.clone();
        v[payload] = 0xff;
        v.truncate(payload + 3);
        assert!(decode_lightmap(&v, &s).is_err());
    }

    #[test]
    fn manifest_round_trips() {
        let full = BakeManifest {
            version: 1,
            sig: sig(&scene()),
            lightmap: Some([2048, 1024]),
            probes: Some([64, 16, 64]),
            spec_probes: 6,
        };
        let j = full.to_json();
        assert_eq!(j, format!("{{\"v\":1,\"sig\":\"{}\",\"lightmap\":[2048,1024],\"probes\":[64,16,64],\"spec_probes\":6}}", full.sig.to_hex()));
        assert_eq!(BakeManifest::from_json(&j), Ok(full.clone()));
        let none = BakeManifest { lightmap: None, probes: None, spec_probes: 0, ..full.clone() };
        assert!(none.to_json().contains("\"lightmap\":null,\"probes\":null"));
        assert_eq!(BakeManifest::from_json(&none.to_json()), Ok(none));
        let spaced = format!(
            " {{ \"extra\": {{\"a\": [1, \"x\"]}}, \"spec_probes\" : 6,\n \"probes\":[64, 16,64], \"sig\":\"{}\", \"lightmap\" : [2048,1024] , \"v\":1 }} ",
            full.sig.to_hex()
        );
        assert_eq!(BakeManifest::from_json(&spaced), Ok(full));
    }

    #[test]
    fn manifest_rejects_malformed() {
        let hex = sig(&scene()).to_hex();
        for bad in [
            String::new(),
            "{".into(),
            "[]".into(),
            "{\"v\":1}".into(),
            format!("{{\"sig\":\"{hex}\"}}"),
            "{\"v\":1,\"sig\":\"abc\"}".into(),
            format!("{{\"v\":1,\"sig\":\"{hex}\",\"lightmap\":[1]}}"),
            format!("{{\"v\":1,\"sig\":\"{hex}\",\"spec_probes\":-1}}"),
            format!("{{\"v\":1,\"sig\":\"{hex}\"}} x"),
            format!("{{\"v\":1 \"sig\":\"{hex}\"}}"),
        ] {
            assert!(matches!(BakeManifest::from_json(&bad), Err(BakeBlobError::Json(_))), "{bad}");
        }
        assert_eq!(BakeManifest::from_json(&format!("{{\"v\":2,\"sig\":\"{hex}\"}}")), Err(BakeBlobError::BadVersion(2)));
    }

    #[test]
    fn half_floats_convert() {
        for (f, h) in [(0.0f32, 0u16), (1.0, 0x3c00), (-2.0, 0xc000), (65504.0, 0x7bff), (2f32.powi(-14), 0x0400), (2f32.powi(-24), 0x0001), (f32::INFINITY, 0x7c00), (f32::NEG_INFINITY, 0xfc00)] {
            assert_eq!(f32_to_f16(f), h, "{f}");
            assert_eq!(f16_to_f32(h), f, "{h:#x}");
        }
        assert_eq!(f16_to_f32(0x0155), 0x155 as f32 * 2f32.powi(-24));
        assert!(f16_to_f32(f32_to_f16(f32::NAN)).is_nan());
        assert_eq!(f32_to_f16(70000.0), 0x7c00);
        assert_eq!(f32_to_f16(65520.0), 0x7c00);
        assert_eq!(f32_to_f16(1e-9), 0);
        assert_eq!(f32_to_f16(-0.0), 0x8000);
        // 1 + 2^-11 is a tie between 1.0 and 1 + 2^-10: even wins.
        assert_eq!(f32_to_f16(1.0 + 2f32.powi(-11)), 0x3c00);
        assert_eq!(f32_to_f16(1.0 + 3.0 * 2f32.powi(-11)), 0x3c02);
        let mut x = 1e-4f32;
        while x < 60000.0 {
            let back = f16_to_f32(f32_to_f16(x));
            assert!((back - x).abs() <= x * 2f32.powi(-11) * 1.001, "{x} -> {back}");
            x *= 1.0137;
        }
        for h in 0..=0xffffu16 {
            let f = f16_to_f32(h);
            if !f.is_nan() {
                assert_eq!(f32_to_f16(f), h);
            }
        }
    }

    #[test]
    fn rgbm_round_trips() {
        let mut halves = Vec::new();
        let mut want = Vec::new();
        for i in 0..=320 {
            let v = i as f32 * 0.05;
            halves.extend([f32_to_f16(v), f32_to_f16(v), f32_to_f16(v), f32_to_f16(0.5)]);
            want.push(v.min(RGBM_RANGE));
        }
        let rgbm = rgba16f_to_rgbm8(&halves);
        assert_eq!(rgbm.len(), halves.len());
        let back = rgbm8_to_rgba16f(&rgbm);
        for (i, w) in want.iter().enumerate() {
            let g = f16_to_f32(back[i * 4]);
            let tol = if *w > 0.05 { w / 128.0 } else { 0.01 };
            assert!((g - w).abs() <= tol, "{w} -> {g}");
            assert_eq!(back[i * 4 + 3], 0x3c00);
        }
        let hot = rgba16f_to_rgbm8(&[f32_to_f16(1000.0), 0, 0, 0x3c00]);
        let hot = rgbm8_to_rgba16f(&hot);
        assert_eq!(f16_to_f32(hot[0]), RGBM_RANGE);
        assert_eq!(rgba16f_to_rgbm8(&[0, 0, 0, 0]), vec![0, 0, 0, 1]);
    }
}
