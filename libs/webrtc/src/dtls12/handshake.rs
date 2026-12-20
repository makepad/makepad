use super::record::VERSION;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const CLIENT_HELLO: u8 = 1;
pub(super) const HEADER: usize = 12;
// Budget across all in-flight handshake fragments. TLS record limits are separate.
pub(super) const MAX_MESSAGE: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Failure(pub u8, pub &'static str);
pub(super) const MALFORMED: Failure = Failure(50, "malformed handshake");
pub(super) const UNSUPPORTED: Failure = Failure(40, "unsupported handshake parameters");
pub(super) const BAD_VERSION: Failure = Failure(70, "unsupported protocol version");
pub(super) const BAD_POINT: Failure = Failure(47, "invalid P-256 point");
pub(super) type Parsed<T> = Result<T, Failure>;

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Parsed<&'a [u8]> {
        let (part, rest) = self.0.split_at_checked(len).ok_or(MALFORMED)?;
        self.0 = rest;
        Ok(part)
    }
    fn u8(&mut self) -> Parsed<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Parsed<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn vec8(&mut self) -> Parsed<&'a [u8]> {
        let n = self.u8()?;
        self.take(n as usize)
    }
    fn vec16(&mut self) -> Parsed<&'a [u8]> {
        let n = self.u16()?;
        self.take(n as usize)
    }
    fn vec24(&mut self) -> Parsed<&'a [u8]> {
        let n = u24(self.take(3)?);
        self.take(n)
    }
    fn end(self) -> Parsed<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(MALFORMED)
        }
    }
}

fn u24(data: &[u8]) -> usize {
    u32::from_be_bytes([0, data[0], data[1], data[2]]) as usize
}
fn put24(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u32).to_be_bytes()[1..]);
}

pub(super) fn fragment(out: &mut Vec<u8>, kind: u8, seq: u16, body: &[u8], offset: usize, len: usize) {
    out.push(kind);
    put24(out, body.len());
    out.extend_from_slice(&seq.to_be_bytes());
    put24(out, offset);
    put24(out, len);
    out.extend_from_slice(&body[offset..offset + len]);
}

pub(super) struct Fragment<'a> {
    pub kind: u8,
    pub seq: u16,
    pub total: usize,
    pub offset: usize,
    pub data: &'a [u8],
}
impl<'a> Fragment<'a> {
    pub fn take(input: &mut &'a [u8]) -> Option<Self> {
        let header = input.get(..HEADER)?;
        let len = u24(&header[9..12]);
        let data = input.get(HEADER..HEADER + len)?;
        let result = Self {
            kind: header[0],
            seq: u16::from_be_bytes([header[4], header[5]]),
            total: u24(&header[1..4]),
            offset: u24(&header[6..9]),
            data,
        };
        *input = &input[HEADER + len..];
        Some(result)
    }
    pub fn valid(&self) -> bool {
        self.total <= MAX_MESSAGE
            && self.offset + self.data.len() <= self.total
            && (self.total == 0 || !self.data.is_empty())
    }
}

struct Partial {
    kind: u8,
    bytes: Vec<u8>,
    covered: Vec<bool>,
    missing: usize,
}

#[derive(Default)]
pub(super) struct Reassembly(BTreeMap<u16, Partial>);
impl Reassembly {
    // The caller admits only the sequence range of this fixed handshake.
    // Preserve room for the earliest gap if future messages filled the budget.
    pub fn insert(&mut self, f: &Fragment<'_>) -> bool {
        if !f.valid() {
            return false;
        }
        if !self.0.contains_key(&f.seq) {
            let mut used: usize = self.0.values().map(|p| p.bytes.len()).sum();
            while used + f.total > MAX_MESSAGE {
                if !self.0.last_key_value().is_some_and(|(&seq, _)| seq > f.seq) {
                    return false;
                }
                let Some((_, popped)) = self.0.pop_last() else {
                    return false;
                };
                used = used.saturating_sub(popped.bytes.len());
            }
        }
        let p = self.0.entry(f.seq).or_insert_with(|| Partial {
            kind: f.kind,
            bytes: vec![0; f.total],
            covered: vec![false; f.total],
            missing: f.total,
        });
        if p.kind != f.kind || p.bytes.len() != f.total {
            return false;
        }
        // Validate the entire overlap before changing a single byte.
        if f.data.iter().enumerate().any(|(i, b)| p.covered[f.offset + i] && p.bytes[f.offset + i] != *b) {
            return false;
        }
        for (i, &b) in f.data.iter().enumerate() {
            let at = f.offset + i;
            if !p.covered[at] {
                p.covered[at] = true;
                p.bytes[at] = b;
                p.missing -= 1;
            }
        }
        true
    }
    pub fn take(&mut self, seq: u16) -> Option<(u8, Vec<u8>)> {
        if self.0.get(&seq)?.missing != 0 {
            return None;
        }
        let p = self.0.remove(&seq)?;
        Some((p.kind, p.bytes))
    }
}

const SUITE: u16 = 0xc02b;
const GROUP: u16 = 0x0017;
const SIG: u16 = 0x0403;
const SCSV: u16 = 0x00ff;
const RI: u16 = 0xff01;
const EMS: u16 = 0x0017;
const FORMATS: u16 = 0x000b;
const GROUPS: u16 = 0x000a;
const SIGNATURES: u16 = 0x000d;
const USE_SRTP: u16 = 14;
// One SRTP_AES128_CM_HMAC_SHA1_80 profile and an empty MKI.
pub(super) const SRTP_SELECTION: &[u8] = &[0, 2, 0, 1, 0];

#[derive(Default)]
pub(super) struct Hello {
    pub random: [u8; 32],
    pub cookie: Vec<u8>,
    pub ems: bool,
    pub srtp: bool,
    ri: bool,
    formats: bool,
}

fn vec16(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
}
fn extension(out: &mut Vec<u8>, id: u16, bytes: &[u8]) {
    out.extend_from_slice(&id.to_be_bytes());
    vec16(out, bytes);
}

fn extensions(mut input: Reader<'_>, mut visit: impl FnMut(u16, &[u8]) -> Parsed<()>) -> Parsed<()> {
    if input.0.is_empty() {
        return Ok(());
    }
    let mut list = Reader(input.vec16()?);
    input.end()?;
    let mut seen = BTreeSet::new();
    while !list.0.is_empty() {
        let id = list.u16()?;
        if !seen.insert(id) {
            return Err(MALFORMED);
        }
        visit(id, list.vec16()?)?;
    }
    Ok(())
}

fn has_u16(bytes: &[u8], value: u16) -> Parsed<bool> {
    if bytes.len() % 2 != 0 || bytes.is_empty() {
        return Err(MALFORMED);
    }
    Ok(bytes.chunks_exact(2).any(|v| v == value.to_be_bytes()))
}
fn has_point_format(bytes: &[u8]) -> Parsed<bool> {
    let mut r = Reader(bytes);
    let formats = r.vec8()?;
    r.end()?;
    if formats.is_empty() {
        return Err(MALFORMED);
    }
    Ok(formats.contains(&0))
}

fn offers_srtp(mut value: Reader<'_>) -> Parsed<bool> {
    let offered = has_u16(value.vec16()?, 1)?;
    value.vec8()?; // The server can select an empty MKI regardless of the offer's MKI.
    value.end()?;
    Ok(offered)
}

pub(super) fn parse_client_hello(input: &[u8]) -> Parsed<Hello> {
    let mut r = Reader(input);
    if !matches!(r.u16()?, 0xfe00..=VERSION) {
        return Err(BAD_VERSION);
    }
    let random: [u8; 32] = r.take(32)?.try_into().map_err(|_| MALFORMED)?;
    let mut hello = Hello { random, ..Default::default() };
    if r.vec8()?.len() > 32 {
        return Err(MALFORMED);
    }
    hello.cookie = r.vec8()?.to_vec();
    let suites = r.vec16()?;
    let suite = has_u16(suites, SUITE)?;
    hello.ri = has_u16(suites, SCSV)?;
    let compression = r.vec8()?;
    if compression.is_empty() {
        return Err(MALFORMED);
    }
    let mut groups = false;
    let mut signatures = false;
    let mut format_ok = true;
    extensions(r, |id, bytes| {
        let mut value = Reader(bytes);
        match id {
            GROUPS => groups = has_u16(value.vec16()?, GROUP)?,
            SIGNATURES => signatures = has_u16(value.vec16()?, SIG)?,
            RI => {
                if !value.vec8()?.is_empty() {
                    return Err(UNSUPPORTED);
                }
                hello.ri = true;
            }
            EMS => hello.ems = true,
            USE_SRTP => {
                hello.srtp = offers_srtp(value).unwrap_or(false);
                return Ok(());
            }
            FORMATS => {
                hello.formats = true;
                format_ok = has_point_format(bytes)?;
                return Ok(());
            }
            _ => return Ok(()),
        }
        value.end()
    })?;
    if !suite || !compression.contains(&0) || !groups || !signatures || !format_ok {
        return Err(UNSUPPORTED);
    }
    Ok(hello)
}

pub(super) fn client_hello(random: &[u8; 32]) -> Vec<u8> {
    let mut out = VERSION.to_be_bytes().to_vec();
    out.extend_from_slice(random);
    out.extend_from_slice(&[0, 0]); // empty session ID and cookie
    vec16(&mut out, &SUITE.to_be_bytes());
    out.extend_from_slice(&[1, 0]);
    let mut ext = Vec::new();
    extension(&mut ext, RI, &[0]);
    extension(&mut ext, EMS, &[]);
    extension(&mut ext, GROUPS, &[0, 2, 0, 23]);
    extension(&mut ext, SIGNATURES, &[0, 2, 4, 3]);
    extension(&mut ext, FORMATS, &[1, 0]);
    vec16(&mut out, &ext);
    out
}

fn append_client_extension(out: &mut Vec<u8>, id: u16, bytes: &[u8]) {
    // The extension block's length follows the version, the random and four
    // fields that each carry their own length.
    let mut ext_len_at = 2 + 32;
    for prefix in [1, 1, 2, 1] {
        // session ID, cookie, cipher suites, compression methods
        let len = out[ext_len_at..ext_len_at + prefix].iter().fold(0, |n, &b| n << 8 | usize::from(b));
        ext_len_at += prefix + len;
    }
    extension(out, id, bytes);
    let size = (out.len() - ext_len_at - 2) as u16;
    out[ext_len_at..ext_len_at + 2].copy_from_slice(&size.to_be_bytes());
}

pub(super) fn offer_srtp(out: &mut Vec<u8>, profiles_and_mki: &[u8]) {
    append_client_extension(out, USE_SRTP, profiles_and_mki);
}

#[cfg(test)]
pub(super) fn pad_client_hello(out: &mut Vec<u8>, body_len: usize) {
    let padding = body_len - out.len() - 4;
    append_client_extension(out, 0x0015, &vec![0; padding]);
}

pub(super) fn server_hello(client: &Hello, random: &[u8; 32]) -> Vec<u8> {
    let mut out = VERSION.to_be_bytes().to_vec();
    out.extend_from_slice(random);
    out.push(0);
    out.extend_from_slice(&SUITE.to_be_bytes());
    out.push(0);
    let mut ext = Vec::new();
    if client.ri {
        extension(&mut ext, RI, &[0]);
    }
    if client.ems {
        extension(&mut ext, EMS, &[]);
    }
    if client.formats {
        extension(&mut ext, FORMATS, &[1, 0]);
    }
    if client.srtp {
        extension(&mut ext, USE_SRTP, SRTP_SELECTION);
    }
    if !ext.is_empty() {
        vec16(&mut out, &ext);
    }
    out
}

pub(super) fn negotiated_server_hello(input: &[u8], offered_srtp: bool) -> Parsed<([u8; 32], bool)> {
    let mut r = Reader(input);
    if r.u16()? != VERSION {
        return Err(BAD_VERSION);
    }
    let random: [u8; 32] = r.take(32)?.try_into().map_err(|_| MALFORMED)?;
    if r.vec8()?.len() > 32 {
        return Err(MALFORMED);
    }
    if r.u16()? != SUITE || r.u8()? != 0 {
        return Err(UNSUPPORTED);
    }
    let mut ems = false;
    let mut srtp = false;
    extensions(r, |id, bytes| match id {
        EMS if bytes.is_empty() => {
            ems = true;
            Ok(())
        }
        RI if bytes == [0] => Ok(()),
        USE_SRTP if offered_srtp && bytes == SRTP_SELECTION => {
            srtp = true;
            Ok(())
        }
        FORMATS if has_point_format(bytes)? => Ok(()),
        RI | EMS => Err(MALFORMED),
        _ => Err(UNSUPPORTED),
    })?;
    if !ems {
        return Err(UNSUPPORTED);
    }
    Ok((random, srtp))
}

pub(super) fn certificate(der: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + der.len());
    put24(&mut out, 3 + der.len());
    put24(&mut out, der.len());
    out.extend_from_slice(der);
    out
}

pub(super) fn leaf(input: &[u8]) -> Parsed<&[u8]> {
    let mut r = Reader(input);
    let mut chain = Reader(r.vec24()?);
    r.end()?;
    let leaf = chain.vec24()?;
    if leaf.is_empty() {
        return Err(MALFORMED);
    }
    while !chain.0.is_empty() {
        if chain.vec24()?.is_empty() {
            return Err(MALFORMED);
        }
    }
    Ok(leaf)
}

fn point<'a>(r: &mut Reader<'a>) -> Parsed<&'a [u8; 65]> {
    let point: &[u8; 65] = r.vec8()?.try_into().map_err(|_| BAD_POINT)?;
    if point[0] != 4 {
        return Err(BAD_POINT);
    }
    Ok(point)
}

pub(super) fn client_key_exchange(point: &[u8]) -> Vec<u8> {
    let mut out = vec![65];
    out.extend_from_slice(point);
    out
}
pub(super) fn parse_client_key_exchange(input: &[u8]) -> Parsed<&[u8; 65]> {
    let mut r = Reader(input);
    let point = point(&mut r)?;
    r.end()?;
    Ok(point)
}

pub(super) fn server_params(point: &[u8]) -> Vec<u8> {
    let mut params = vec![3, 0, 23, 65];
    params.extend_from_slice(point);
    params
}

pub(super) fn signed_exchange(mut params: Vec<u8>, signature: &[u8]) -> Vec<u8> {
    params.extend_from_slice(&SIG.to_be_bytes());
    vec16(&mut params, signature);
    params
}

pub(super) struct Exchange<'a> {
    pub params: &'a [u8],
    pub point: &'a [u8; 65],
    pub signature: &'a [u8],
}
pub(super) fn parse_exchange(input: &[u8]) -> Parsed<Exchange<'_>> {
    let mut r = Reader(input);
    if r.u8()? != 3 || r.u16()? != GROUP {
        return Err(UNSUPPORTED);
    }
    let point = point(&mut r)?;
    let params = &input[..input.len() - r.0.len()];
    if r.u16()? != SIG {
        return Err(UNSUPPORTED);
    }
    let signature = r.vec16()?;
    r.end()?;
    Ok(Exchange { params, point, signature })
}

pub(super) const SERVER_HELLO: u8 = 2;
pub(super) const CERTIFICATE: u8 = 11;
pub(super) const SERVER_KEY_EXCHANGE: u8 = 12;
pub(super) const SERVER_HELLO_DONE: u8 = 14;
pub(super) const CLIENT_KEY_EXCHANGE: u8 = 16;
pub(super) const FINISHED: u8 = 20;
