//! A small PNG of one of a recipe's maps, evaluated on the CPU, that carries
//! the recipe itself. Whoever draws the picture shows it at once and can bake
//! the map at its full size; whoever only reads pictures sees a plain PNG.
//! The recipe rides in the file, so it survives any route the picture takes.

use super::*;

/// The side previews are evaluated at.
pub const PREVIEW_SIZE: u32 = 256;

/// Which of a recipe's maps a picture shows. The first two are packed for a
/// painted surface, the rest for a model's material.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MapKind {
    /// sRGB colour, height in alpha.
    LayerAlbedo,
    /// Tangent-space normal, roughness in alpha.
    LayerNormal,
    /// sRGB colour, coverage in alpha.
    BaseColor,
    Normal,
    /// Occlusion, roughness and metalness.
    Orm,
}

impl MapKind {
    const ALL: [Self; 5] = [Self::LayerAlbedo, Self::LayerNormal, Self::BaseColor, Self::Normal, Self::Orm];
}

/// One map of a recipe, as a picture carries it.
#[derive(Clone, Debug, PartialEq)]
pub struct RecipeMap {
    pub program: Arc<Program>,
    pub kind: MapKind,
    /// The metalness the ORM map is filled with.
    pub metallic: f32,
}

impl RecipeMap {
    /// The recipe's and the map's identity.
    pub fn id(&self) -> u64 {
        let mut h = Hasher64(self.program.hash());
        h.u64(self.kind as u64).f32(self.metallic).finish()
    }

    /// `png` with the recipe in a chunk of its own after the header.
    pub fn write_into(&self, png: &[u8]) -> Result<Vec<u8>, String> {
        if !png.starts_with(&PNG_MAGIC) || png.get(12..16) != Some(b"IHDR") || png.len() < HEADER_END { return Err("recipe preview: not a PNG".into()); }
        let body = encode(self)?;
        let mut out = Vec::with_capacity(png.len() + body.len() + 12);
        out.extend_from_slice(&png[..HEADER_END]);
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        let typed = out.len();
        out.extend_from_slice(CHUNK);
        out.extend_from_slice(&body);
        let crc = crc32(&out[typed..]);
        out.extend_from_slice(&crc.to_be_bytes());
        out.extend_from_slice(&png[HEADER_END..]);
        Ok(out)
    }

    /// The recipe a picture carries. A damaged or out-of-range one is an
    /// error: the picture itself is still good.
    pub fn read_from(png: &[u8]) -> Option<Result<Self, String>> {
        if !png.starts_with(&PNG_MAGIC) || png.get(HEADER_END + 4..HEADER_END + 8) != Some(CHUNK) { return None; }
        let len = u32::from_be_bytes(png[HEADER_END..HEADER_END + 4].try_into().unwrap()) as usize;
        let typed = HEADER_END + 4;
        let whole = typed.checked_add(4).and_then(|n| n.checked_add(len)).and_then(|end| Some((png.get(typed..end)?, png.get(end..end + 4)?)));
        let Some((body, crc)) = whole else { return Some(Err("recipe preview: cut short".into())) };
        if crc32(body).to_be_bytes() != crc { return Some(Err("recipe preview: checksum".into())); }
        Some(decode(&body[4..]).map_err(|e| format!("recipe preview: {e}")))
    }
}

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
/// The signature and the IHDR chunk, which always comes first.
const HEADER_END: usize = 33;
/// Ancillary, private, and not to be copied by an editor that changes pixels.
const CHUNK: &[u8; 4] = b"rcPE";
const VERSION: u8 = 1;

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, b| (0..8).fold(crc ^ *b as u32, |c, _| (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg())))
}

struct Writer(Vec<u8>);
impl Writer {
    fn u8(&mut self, v: u8) -> &mut Self { self.0.push(v); self }
    fn u32(&mut self, v: u32) -> &mut Self { self.0.extend_from_slice(&v.to_le_bytes()); self }
    fn at(&mut self, v: usize) -> &mut Self { self.u32(v as u32) }
    fn f32s(&mut self, v: &[f32]) -> &mut Self { for v in v { self.u32(v.to_bits()); } self }
}

fn encode(map: &RecipeMap) -> Result<Vec<u8>, String> {
    let program = &map.program;
    let out = program.validate()?;
    let mut w = Writer(Vec::new());
    w.u8(VERSION).u8(map.kind as u8).f32s(&[map.metallic]).u32(program.size).u32(program.seed).at(program.nodes.len());
    for node in &program.nodes {
        match node {
            Node::Noise { kind, scale, octaves, seed } => w.u8(0).u8(*kind as u8).u32(*scale).u32(*octaves).u32(*seed),
            Node::Cells { kind, count, gap, bevel, jitter, seed, channel } => w.u8(1).u8(*kind as u8).u8(*channel as u8).u32(count[0]).u32(count[1]).f32s(&[*gap, *bevel, *jitter]).u32(*seed),
            Node::Gradient(dir) => w.u8(2).f32s(dir),
            Node::Speckle { density, size, seed } => w.u8(3).f32s(&[*density, *size]).u32(*seed),
            Node::Scratches { count, length, seed } => w.u8(4).u32(*count).f32s(&[*length]).u32(*seed),
            Node::Cracks { scale, width, seed } => w.u8(5).u32(*scale).f32s(&[*width]).u32(*seed),
            Node::Drips { count, length, seed } => w.u8(6).u32(*count).f32s(&[*length]).u32(*seed),
            Node::Blend { a, b, mode, amount, mask } => w.u8(7).at(*a).at(*b).u8(*mode as u8).f32s(&[*amount]).u32(mask.map_or(u32::MAX, |m| m as u32)),
            Node::Levels { a, lo, hi, gamma } => w.u8(8).at(*a).f32s(&[*lo, *hi, *gamma]),
            Node::Invert(a) => w.u8(9).at(*a),
            Node::Threshold { a, at, soft } => w.u8(10).at(*a).f32s(&[*at, *soft]),
            Node::Warp { a, by, amount } => w.u8(11).at(*a).at(*by).f32s(&[*amount]),
            Node::Blur { a, radius } => w.u8(12).at(*a).f32s(&[*radius]),
            Node::SlopeBlur { a, by, amount } => w.u8(13).at(*a).at(*by).f32s(&[*amount]),
            Node::Const(v) => w.u8(14).f32s(&[*v]),
            Node::Colorize { a, ramp } => { w.u8(15).at(*a).at(ramp.len()); for (at, c) in ramp { w.f32s(&[*at]).f32s(c); } &mut w }
            Node::Color(c) => w.u8(16).f32s(c),
            Node::MixColor { a, b, mask } => w.u8(17).at(*a).at(*b).at(*mask),
        };
    }
    w.at(out.base_color).at(out.height).at(out.roughness).u32(out.alpha.map_or(u32::MAX, |a| a as u32)).f32s(&[out.normal_strength]).f32s(&program.ageing);
    Ok(w.0)
}

/// Reads what [`encode`] wrote. Pictures come from anywhere, so every value is
/// held to the range the recorder holds it to.
struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let (head, rest) = self.0.split_first_chunk::<N>().ok_or("cut short")?;
        self.0 = rest;
        Ok(*head)
    }
    fn u8(&mut self) -> Result<u8, String> { Ok(self.take::<1>()?[0]) }
    fn u32(&mut self) -> Result<u32, String> { Ok(u32::from_le_bytes(self.take()?)) }
    fn from1(&mut self) -> Result<u32, String> { let v = self.u32()?; if v == 0 { Err("a zero scale".into()) } else { Ok(v) } }
    fn f32(&mut self, lo: f32, hi: f32) -> Result<f32, String> {
        let v = f32::from_bits(self.u32()?);
        if (lo..=hi).contains(&v) { Ok(v) } else { Err(format!("{v} is not in {lo}..{hi}")) }
    }
    fn unit(&mut self) -> Result<f32, String> { self.f32(0.0, 1.0) }
    fn rgb(&mut self) -> Result<[f32; 3], String> { Ok([self.unit()?, self.unit()?, self.unit()?]) }
    fn one_of<T: Copy>(&mut self, all: &[T]) -> Result<T, String> { let i = self.u8()?; all.get(i as usize).copied().ok_or_else(|| format!("no kind {i}")) }
    /// An earlier node of the wanted type.
    fn node(&mut self, nodes: &[Node], color: bool) -> Result<usize, String> {
        let i = self.u32()? as usize;
        if nodes.get(i).is_some_and(|n| n.is_color() == color) { Ok(i) } else { Err(format!("node {i} is not an input")) }
    }
    fn optional(&mut self, nodes: &[Node]) -> Result<Option<usize>, String> {
        if self.0.starts_with(&[0xff; 4]) { self.u32()?; return Ok(None); }
        self.node(nodes, false).map(Some)
    }
}

fn decode(bytes: &[u8]) -> Result<RecipeMap, String> {
    let r = &mut Reader(bytes);
    let version = r.u8()?;
    if version != VERSION { return Err(format!("version {version}")); }
    let kind = r.one_of(&MapKind::ALL)?;
    let metallic = r.unit()?;
    let mut program = Program::new(r.u32()?, r.u32()?);
    if !(2..=MAX_SIZE).contains(&program.size) { return Err(format!("size {}", program.size)); }
    for _ in 0..r.u32()? {
        let n = &program.nodes;
        let node = match r.u8()? {
            0 => Node::Noise { kind: r.one_of(&[Noise::Value, Noise::Perlin, Noise::Fbm, Noise::Worley])?, scale: r.from1()?, octaves: r.from1()?, seed: r.u32()? },
            1 => {
                let kind = r.one_of(&[Cells::Bricks, Cells::Tiles, Cells::Planks, Cells::Hex, Cells::Voronoi])?;
                let channel = r.one_of(&[Channel::Height, Channel::Id, Channel::Edge])?;
                Node::Cells { kind, channel, count: [r.from1()?, r.from1()?], gap: r.unit()?, bevel: r.unit()?, jitter: r.unit()?, seed: r.u32()? }
            }
            2 => {
                let dir = [r.f32(f32::MIN, f32::MAX)?, r.f32(f32::MIN, f32::MAX)?];
                if dir == [0.0, 0.0] { return Err("a gradient without a direction".into()); }
                Node::Gradient(dir)
            }
            3 => Node::Speckle { density: r.unit()?, size: r.f32(f32::MIN_POSITIVE, 1.0)?, seed: r.u32()? },
            4 => Node::Scratches { count: r.u32()?, length: r.unit()?, seed: r.u32()? },
            5 => Node::Cracks { scale: r.from1()?, width: r.f32(f32::MIN_POSITIVE, 1.0)?, seed: r.u32()? },
            6 => Node::Drips { count: r.u32()?, length: r.unit()?, seed: r.u32()? },
            7 => {
                let (a, b) = (r.node(n, false)?, r.node(n, false)?);
                let mode = r.one_of(&[Blend::Mix, Blend::Add, Blend::Multiply, Blend::Max, Blend::Min, Blend::Overlay, Blend::Height])?;
                Node::Blend { a, b, mode, amount: r.unit()?, mask: r.optional(n)? }
            }
            8 => {
                // Beyond 0..1 they shift a field without cutting it.
                let (a, lo, hi) = (r.node(n, false)?, r.f32(f32::MIN, f32::MAX)?, r.f32(f32::MIN, f32::MAX)?);
                if hi <= lo { return Err("levels without a range".into()); }
                Node::Levels { a, lo, hi, gamma: r.f32(f32::MIN_POSITIVE, f32::MAX)? }
            }
            9 => Node::Invert(r.node(n, false)?),
            10 => Node::Threshold { a: r.node(n, false)?, at: r.unit()?, soft: r.unit()? },
            11 => Node::Warp { a: r.node(n, false)?, by: r.node(n, false)?, amount: r.unit()? },
            12 => Node::Blur { a: r.node(n, false)?, radius: r.unit()? },
            13 => Node::SlopeBlur { a: r.node(n, false)?, by: r.node(n, false)?, amount: r.unit()? },
            14 => Node::Const(r.unit()?),
            15 => {
                let a = r.node(n, false)?;
                let mut ramp: Vec<(f32, [f32; 3])> = Vec::new();
                for _ in 0..r.u32()? {
                    let at = r.unit()?;
                    if ramp.last().is_some_and(|(prev, _)| *prev >= at) { return Err("a ramp out of order".into()); }
                    ramp.push((at, r.rgb()?));
                }
                if ramp.len() < 2 { return Err("a ramp under two stops".into()); }
                Node::Colorize { a, ramp }
            }
            16 => Node::Color(r.rgb()?),
            17 => Node::MixColor { a: r.node(n, true)?, b: r.node(n, true)?, mask: r.node(n, false)? },
            other => return Err(format!("no node {other}")),
        };
        program.nodes.push(node);
    }
    let n = &program.nodes;
    let outputs = Outputs { base_color: r.node(n, true)?, height: r.node(n, false)?, roughness: r.node(n, false)?, alpha: r.optional(n)?, normal_strength: r.f32(0.0, f32::MAX)? };
    program.ageing = [r.unit()?, r.unit()?, r.unit()?, r.f32(0.0, placement::SPLASH_REACH)?];
    program.outputs = Some(outputs);
    if !r.0.is_empty() { return Err(format!("{} bytes too many", r.0.len())); }
    Ok(RecipeMap { program: Arc::new(program), kind, metallic })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every kind of node, each reading ones before it.
    fn whole() -> Program {
        let nodes = vec![
            Node::Noise { kind: Noise::Worley, scale: 7, octaves: 3, seed: 9 },
            Node::Cells { kind: Cells::Voronoi, count: [3, 5], gap: 0.1, bevel: 0.2, jitter: 0.3, seed: 4, channel: Channel::Edge },
            Node::Gradient([-2.0, 0.5]),
            Node::Speckle { density: 0.4, size: 0.02, seed: 1 },
            Node::Scratches { count: 12, length: 0.3, seed: 2 },
            Node::Cracks { scale: 6, width: 0.05, seed: 3 },
            Node::Drips { count: 8, length: 0.6, seed: 5 },
            Node::Blend { a: 0, b: 1, mode: Blend::Height, amount: 0.7, mask: Some(2) },
            Node::Blend { a: 3, b: 4, mode: Blend::Mix, amount: 0.7, mask: None },
            Node::Levels { a: 7, lo: -0.1, hi: 1.3, gamma: 2.2 },
            Node::Invert(8),
            Node::Threshold { a: 5, at: 0.5, soft: 0.1 },
            Node::Warp { a: 9, by: 6, amount: 0.05 },
            Node::Blur { a: 10, radius: 0.02 },
            Node::SlopeBlur { a: 11, by: 12, amount: 0.04 },
            Node::Const(0.25),
            Node::Colorize { a: 13, ramp: vec![(0.0, [0.1, 0.2, 0.3]), (1.0, [0.9, 0.8, 0.7])] },
            Node::Color([0.5, 0.4, 0.3]),
            Node::MixColor { a: 16, b: 17, mask: 14 },
        ];
        Program { size: 1024, seed: 6, nodes, outputs: Some(Outputs { base_color: 18, height: 12, roughness: 15, alpha: Some(11), normal_strength: 1.5 }), ageing: [0.5, 0.25, 0.0, 1.5] }
    }
    /// The parts of a PNG this module looks at.
    fn png() -> Vec<u8> {
        let mut png = PNG_MAGIC.to_vec();
        png.extend_from_slice(&[0, 0, 0, 13]);
        png.extend_from_slice(b"IHDR");
        png.resize(HEADER_END, 0);
        png.extend_from_slice(b"\0\0\0\0IEND\xae\x42\x60\x82");
        png
    }

    #[test]
    fn a_picture_carries_every_node_of_its_recipe() {
        let map = RecipeMap { program: Arc::new(whole()), kind: MapKind::Orm, metallic: 0.25 };
        let png = png();
        assert!(RecipeMap::read_from(&png).is_none(), "a plain picture carries none");
        let carried = map.write_into(&png).unwrap();
        let read = RecipeMap::read_from(&carried).unwrap().unwrap();
        assert_eq!(read, map);
        assert_eq!(read.id(), map.id());
        assert_eq!(carried[carried.len() - 12..], png[png.len() - 12..], "the picture's own chunks follow");
        assert_eq!(crc32(b"IEND"), 0xae42_6082);
    }

    #[test]
    fn any_changed_value_or_map_is_another_identity() {
        let id = |program: &Program, kind, metallic| RecipeMap { program: Arc::new(program.clone()), kind, metallic }.id();
        let whole = whole();
        let mut finer = whole.clone();
        let Node::Noise { octaves, .. } = &mut finer.nodes[0] else { unreachable!() };
        *octaves += 1;
        let ids = [id(&whole, MapKind::Orm, 0.0), id(&whole, MapKind::Orm, 1.0), id(&whole, MapKind::Normal, 0.0), id(&finer, MapKind::Orm, 0.0)];
        assert!((0..4).all(|i| (0..i).all(|j| ids[i] != ids[j])), "{ids:x?}");
    }

    #[test]
    fn a_damaged_recipe_is_refused_wherever_it_is_cut_or_changed() {
        let map = RecipeMap { program: Arc::new(whole()), kind: MapKind::BaseColor, metallic: 0.0 };
        let body = encode(&map).unwrap();
        for end in 0..body.len() { assert!(decode(&body[..end]).is_err(), "cut at {end}"); }
        // Any byte at its extreme is refused or still a recipe within its ranges.
        for at in 0..body.len() {
            let mut body = body.clone();
            body[at] = 0xff;
            if let Ok(map) = decode(&body) { assert!(map.program.validate().is_ok(), "byte {at}"); }
        }
        let mut carried = map.write_into(&png()).unwrap();
        carried[HEADER_END + 20] ^= 1;
        assert!(RecipeMap::read_from(&carried).unwrap().is_err(), "the checksum covers the recipe");
        carried.truncate(HEADER_END + 30);
        assert!(RecipeMap::read_from(&carried).unwrap().is_err());
    }
}
