//! A TPM 2.0 behind the Command Response Buffer interface at `0xFED4_0000`, locality 0.
//!
//! Written from the TCG PC Client Platform TPM Profile (the registers) and the TPM 2.0 Library
//! specification (the commands). It measures (a SHA-256 bank of 24 PCRs), answers what it can
//! do, gives random numbers and creates the standard ECC P-256 storage primary key. What it
//! does not have it does not list: objects below a primary, sealing, NV storage, HMAC and
//! policy sessions, RSA. An authorization is a password session with the empty password.
//!
//! A saved state holds the hierarchy seeds. Whoever reads it can derive every key.

use std::sync::Arc;

use crate::snapshot::{save_bytes, save_count, state_fields, SaveState, SnapError, StateReader};
use makepad_os_net::crypto::{hmac_sha256, p256_public_from_secret, p256_secret_from, sha256};

pub const TPM_BASE: u64 = 0xFED4_0000;
pub const TPM_SIZE: u64 = 0x1000;
/// The control area the ACPI TPM2 table points at.
pub const TPM_CONTROL_AREA: u64 = TPM_BASE + CTRL_REQ as u64;

const LOC_STATE: usize = 0x00;
const LOC_CTRL: usize = 0x08;
const LOC_STS: usize = 0x0C;
const INTF_ID: usize = 0x30;
const CTRL_REQ: usize = 0x40;
const CTRL_STS: usize = 0x44;
const CTRL_START: usize = 0x4C;
const CMD_SIZE: usize = 0x58;
const CMD_ADDR: usize = 0x5C;
const RSP_SIZE: usize = 0x64;
const RSP_ADDR: usize = 0x68;
const DATA: usize = 0x80;
const DATA_SIZE: usize = TPM_SIZE as usize - DATA;

const NO_SESSIONS: u16 = 0x8001;
const SESSIONS: u16 = 0x8002;
const CREATION_TICKET: u16 = 0x8021;
const HEADER: usize = 10;

const ALG_AES: u16 = 0x0006;
const ALG_SHA256: u16 = 0x000B;
const ALG_NULL: u16 = 0x0010;
const ALG_ECC: u16 = 0x0023;
const ALG_CFB: u16 = 0x0043;
const CURVE_P256: u16 = 0x0003;

const RH_OWNER: u32 = 0x4000_0001;
const RH_NULL: u32 = 0x4000_0007;
const RS_PASSWORD: u32 = 0x4000_0009;
const RH_LOCKOUT: u32 = 0x4000_000A;
const RH_ENDORSEMENT: u32 = 0x4000_000B;
const RH_PLATFORM: u32 = 0x4000_000C;
/// The hierarchies, in the order of [`Tpm::seeds`].
const HIERARCHIES: [u32; 4] = [RH_OWNER, RH_ENDORSEMENT, RH_PLATFORM, RH_NULL];
const TRANSIENT: u32 = 0x8000_0000;

const PCRS: usize = 24;
const PCR_DEBUG: usize = 16;
const PCR_APPLICATION: usize = 23;

// Response codes. Those below 0x100 get the number of the parameter or handle added.
const RC_BAD_TAG: u32 = 0x01E;
const RC_ATTRIBUTES: u32 = 0x082;
const RC_HASH: u32 = 0x083;
const RC_VALUE: u32 = 0x084;
const RC_KDF: u32 = 0x08C;
const RC_TYPE: u32 = 0x08A;
const RC_HANDLE: u32 = 0x08B;
const RC_SCHEME: u32 = 0x092;
const RC_SIZE: u32 = 0x095;
const RC_SYMMETRIC: u32 = 0x096;
const RC_INSUFFICIENT: u32 = 0x09A;
const RC_CURVE: u32 = 0x0A6;
const RC_INITIALIZE: u32 = 0x100;
const RC_AUTH_MISSING: u32 = 0x125;
const RC_COMMAND_SIZE: u32 = 0x142;
const RC_COMMAND_CODE: u32 = 0x143;
const RC_AUTH_SIZE: u32 = 0x144;
const RC_AUTH_CONTEXT: u32 = 0x145;
const RC_OBJECT_MEMORY: u32 = 0x902;
const RC_LOCALITY: u32 = 0x907;
const RC_REFERENCE_HANDLE: u32 = 0x910;
const RC_REFERENCE_SESSION: u32 = 0x918;
const RC_BAD_PASSWORD: u32 = 0x9A2;

const CC_CREATE_PRIMARY: u32 = 0x131;
const CC_PCR_RESET: u32 = 0x13D;
const CC_INCREMENTAL_SELF_TEST: u32 = 0x142;
const CC_SELF_TEST: u32 = 0x143;
const CC_STARTUP: u32 = 0x144;
const CC_SHUTDOWN: u32 = 0x145;
const CC_STIR_RANDOM: u32 = 0x146;
const CC_FLUSH_CONTEXT: u32 = 0x165;
const CC_READ_PUBLIC: u32 = 0x173;
const CC_GET_CAPABILITY: u32 = 0x17A;
const CC_GET_RANDOM: u32 = 0x17B;
const CC_GET_TEST_RESULT: u32 = 0x17C;
const CC_PCR_READ: u32 = 0x17E;
const CC_PCR_EXTEND: u32 = 0x182;

struct Command {
    code: u32,
    /// Takes a handle.
    handle: bool,
    /// The handle needs authorization.
    auth: bool,
}

const fn command(code: u32, handle: bool, auth: bool) -> Command {
    Command { code, handle, auth }
}

/// In the order `GetCapability` lists them.
const COMMANDS: [Command; 14] = [
    command(CC_CREATE_PRIMARY, true, true), command(CC_PCR_RESET, true, true), command(CC_INCREMENTAL_SELF_TEST, false, false),
    command(CC_SELF_TEST, false, false), command(CC_STARTUP, false, false), command(CC_SHUTDOWN, false, false),
    command(CC_STIR_RANDOM, false, false), command(CC_FLUSH_CONTEXT, false, false), command(CC_READ_PUBLIC, true, false),
    command(CC_GET_CAPABILITY, false, false), command(CC_GET_RANDOM, false, false), command(CC_GET_TEST_RESULT, false, false),
    command(CC_PCR_READ, false, false), command(CC_PCR_EXTEND, true, true),
];

/// Fills a buffer with random bytes.
pub type Entropy = Arc<dyn Fn(&mut [u8]) + Send + Sync>;

/// Big-endian command parameters. Every read fails with a response code.
struct Params<'a>(&'a [u8]);

impl<'a> Params<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], u32> {
        let (bytes, rest) = self.0.split_at_checked(n).ok_or(RC_INSUFFICIENT)?;
        self.0 = rest;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], u32> {
        self.take(N)?.try_into().map_err(|_| RC_INSUFFICIENT)
    }

    fn u8(&mut self) -> Result<u8, u32> {
        self.array().map(u8::from_be_bytes)
    }

    fn u16(&mut self) -> Result<u16, u32> {
        self.array().map(u16::from_be_bytes)
    }

    fn u32(&mut self) -> Result<u32, u32> {
        self.array().map(u32::from_be_bytes)
    }

    /// A TPM2B: a 16-bit size and that many bytes.
    fn sized(&mut self, max: usize) -> Result<&'a [u8], u32> {
        let size = usize::from(self.u16()?);
        if size > max { Err(RC_SIZE) } else { self.take(size) }
    }

    fn finish(&self) -> Result<(), u32> {
        if self.0.is_empty() { Ok(()) } else { Err(RC_SIZE) }
    }

    /// A PCR selection as a bit mask; `None` for an empty list.
    fn selection(&mut self) -> Result<Option<u32>, u32> {
        match self.u32()? {
            0 => return Ok(None),
            1 => {}
            _ => return Err(RC_SIZE),
        }
        if self.u16()? != ALG_SHA256 {
            return Err(RC_HASH);
        }
        if usize::from(self.u8()?) != PCRS / 8 {
            return Err(RC_VALUE);
        }
        let [a, b, c] = self.array()?;
        Ok(Some(u32::from_le_bytes([a, b, c, 0])))
    }
}

/// Adds the number of the parameter an error is about.
fn parameter(n: u32) -> impl Fn(u32) -> u32 {
    move |rc| if (0x80..0x100).contains(&rc) { rc | 0x40 | n << 8 } else { rc }
}

const HANDLE_1: u32 = 0x100;

fn put_sized(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u16).to_be_bytes());
    out.extend(bytes);
}

fn put_selection(out: &mut Vec<u8>, selected: Option<u32>) {
    out.extend(u32::from(selected.is_some()).to_be_bytes());
    if let Some(mask) = selected {
        out.extend(ALG_SHA256.to_be_bytes());
        out.push((PCRS / 8) as u8);
        out.extend(&mask.to_le_bytes()[..PCRS / 8]);
    }
}

#[derive(Default)]
struct Reply {
    handle: Option<u32>,
    params: Vec<u8>,
}

/// A loaded primary key. Its private part is derived from the seed when needed, which no
/// command here does.
struct Object {
    /// The TPMT_PUBLIC.
    public: Vec<u8>,
    hierarchy: u32,
}

impl Object {
    fn name(&self) -> Vec<u8> {
        [&ALG_SHA256.to_be_bytes()[..], &sha256(&self.public)].concat()
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Pcr([u8; 32]);

impl SaveState for Pcr {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.0.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.0.load(r)
    }
}

struct Tpm {
    entropy: Entropy,
    started: bool,
    /// The guest announced a suspend: the next start may keep the PCRs.
    suspended: bool,
    seeds: [[u8; 32]; 4],
    pcrs: [Pcr; PCRS],
    pcr_updates: u32,
    objects: [Option<Object>; 3],
}

impl Tpm {
    fn new(entropy: Entropy) -> Self {
        let seeds = std::array::from_fn(|_| {
            let mut seed = [0; 32];
            entropy(&mut seed);
            seed
        });
        Self { entropy, started: false, suspended: false, seeds, pcrs: [Pcr::default(); PCRS], pcr_updates: 0, objects: [None, None, None] }
    }

    /// Runs one command and returns its response.
    fn execute(&mut self, command: &[u8]) -> Vec<u8> {
        let (tag, result) = match self.run(command) {
            Ok((tag, reply)) => (tag, Ok(reply)),
            Err(rc) => (NO_SESSIONS, Err(rc)),
        };
        let mut out = tag.to_be_bytes().to_vec();
        out.extend([0; 4]);
        out.extend(result.as_ref().err().copied().unwrap_or(0).to_be_bytes());
        if let Ok(reply) = result {
            out.extend(reply.handle.iter().flat_map(|h| h.to_be_bytes()));
            if tag == SESSIONS {
                out.extend((reply.params.len() as u32).to_be_bytes());
            }
            out.extend(reply.params);
            if tag == SESSIONS {
                out.extend([0, 0, 1, 0, 0]); // no nonce, continueSession, no HMAC
            }
        }
        let size = out.len() as u32;
        out[2..6].copy_from_slice(&size.to_be_bytes());
        out
    }

    fn run(&mut self, command: &[u8]) -> Result<(u16, Reply), u32> {
        let mut r = Params(command);
        let (tag, size, code) = (r.u16()?, r.u32()?, r.u32()?);
        if tag != NO_SESSIONS && tag != SESSIONS {
            return Err(RC_BAD_TAG);
        }
        if size as usize != command.len() {
            return Err(RC_COMMAND_SIZE);
        }
        let command = COMMANDS.iter().find(|c| c.code == code).ok_or(RC_COMMAND_CODE)?;
        if !self.started && code != CC_STARTUP {
            return Err(RC_INITIALIZE);
        }
        let handle = if command.handle { r.u32()? } else { 0 };
        match (tag == SESSIONS, command.auth) {
            (true, true) => Self::authorize(&mut r)?,
            (true, false) => return Err(RC_AUTH_CONTEXT),
            (false, true) => return Err(RC_AUTH_MISSING),
            (false, false) => {}
        }
        let reply = match code {
            CC_STARTUP => self.startup(r),
            CC_SHUTDOWN => self.shutdown(r),
            CC_SELF_TEST => {
                let full = r.u8().map_err(parameter(1))?;
                if full > 1 { Err(RC_VALUE) } else { r.finish().map(|()| Vec::new()) }
            }
            CC_INCREMENTAL_SELF_TEST => {
                let count = r.u32().map_err(parameter(1))? as usize;
                r.take(count.saturating_mul(2)).map_err(parameter(1))?;
                r.finish().map(|()| vec![0; 4]) // nothing left to test
            }
            CC_GET_TEST_RESULT => r.finish().map(|()| vec![0; 6]), // no data, success
            CC_GET_CAPABILITY => self.capability(r),
            CC_GET_RANDOM => {
                let want = usize::from(r.u16().map_err(parameter(1))?);
                r.finish()?;
                let mut bytes = vec![0; want.min(32)];
                (self.entropy)(&mut bytes);
                let mut out = Vec::new();
                put_sized(&mut out, &bytes);
                Ok(out)
            }
            CC_STIR_RANDOM => {
                r.sized(128).map_err(parameter(1))?; // the host's generator needs no help
                r.finish().map(|()| Vec::new())
            }
            CC_PCR_READ => self.pcr_read(r),
            CC_PCR_EXTEND => self.pcr_extend(handle, r),
            CC_PCR_RESET => self.pcr_reset(handle, r),
            CC_CREATE_PRIMARY => return Ok((tag, self.create_primary(handle, r)?)),
            CC_READ_PUBLIC => self.read_public(handle, r),
            CC_FLUSH_CONTEXT => self.flush(r),
            _ => Err(RC_COMMAND_CODE),
        }?;
        Ok((tag, Reply { handle: None, params: reply }))
    }

    /// One password session with the empty password: all a handle here asks for.
    fn authorize(r: &mut Params<'_>) -> Result<(), u32> {
        let size = r.u32().map_err(|_| RC_AUTH_SIZE)? as usize;
        let mut area = Params(r.take(size).map_err(|_| RC_AUTH_SIZE)?);
        let mut field = || {
            let session = area.u32()?;
            let nonce = area.sized(DATA_SIZE)?;
            let _attributes = area.u8()?;
            Ok((session, nonce, area.sized(DATA_SIZE)?))
        };
        let (session, nonce, password) = field().map_err(|_: u32| RC_AUTH_SIZE)?;
        if session != RS_PASSWORD {
            return Err(RC_REFERENCE_SESSION);
        }
        if !nonce.is_empty() || !password.is_empty() {
            return Err(RC_BAD_PASSWORD);
        }
        if area.0.is_empty() { Ok(()) } else { Err(RC_AUTH_CONTEXT) }
    }

    /// 0 clears the state, 1 resumes the one a shutdown saved.
    fn startup(&mut self, mut r: Params<'_>) -> Result<Vec<u8>, u32> {
        let kind = r.u16().map_err(parameter(1))?;
        r.finish()?;
        if self.started {
            return Err(RC_INITIALIZE);
        }
        let resume = kind == 1 && self.suspended;
        if kind != 0 && !resume {
            return Err(parameter(1)(RC_VALUE));
        }
        for (n, pcr) in self.pcrs.iter_mut().enumerate() {
            // 17 to 22 belong to a dynamic launch, which starts by clearing them.
            *pcr = match n {
                17..=22 => Pcr([0xFF; 32]),
                _ if resume && n < PCR_DEBUG => *pcr,
                _ => Pcr::default(),
            };
        }
        if !resume {
            self.pcr_updates = 0;
            (self.entropy)(&mut self.seeds[3]); // the null hierarchy lives until the next reset
        }
        (self.started, self.suspended) = (true, false);
        Ok(Vec::new())
    }

    fn shutdown(&mut self, mut r: Params<'_>) -> Result<Vec<u8>, u32> {
        let kind = r.u16().map_err(parameter(1))?;
        r.finish()?;
        if kind > 1 {
            return Err(parameter(1)(RC_VALUE));
        }
        self.suspended = kind == 1;
        Ok(Vec::new())
    }

    fn capability(&self, mut r: Params<'_>) -> Result<Vec<u8>, u32> {
        let capability = r.u32().map_err(parameter(1))?;
        let first = r.u32().map_err(parameter(2))?;
        let count = r.u32().map_err(parameter(3))? as usize;
        r.finish()?;
        let entry = |id: u32, value: u32| (id, [id.to_be_bytes(), value.to_be_bytes()].concat());
        // What the capability lists, each with the number `first` is compared with.
        let list: Vec<(u32, Vec<u8>)> = match capability {
            // Algorithms: symmetric, hash, asymmetric object, symmetric encryption mode.
            0 => [(ALG_AES, 0x02u32), (ALG_SHA256, 0x04), (ALG_ECC, 0x09), (ALG_CFB, 0x42)].into_iter()
                .map(|(alg, kind)| (u32::from(alg), [&alg.to_be_bytes()[..], &kind.to_be_bytes()].concat())).collect(),
            1 => self.handles(first >> 24).into_iter().map(|h| (h, h.to_be_bytes().to_vec())).collect(),
            2 => COMMANDS.iter().map(|c| {
                let returns = if c.code == CC_CREATE_PRIMARY { 1 << 28 } else { 0 };
                (c.code, (c.code | u32::from(c.handle) << 25 | returns).to_be_bytes().to_vec())
            }).collect(),
            3 | 4 => Vec::new(), // commands that need physical presence or an audit
            5 => {
                let mut out = vec![0, 0, 0, 0, 5];
                put_selection(&mut out, Some((1 << PCRS) - 1));
                return Ok(out);
            }
            6 => Self::properties().into_iter().map(|(id, value)| entry(id, value)).collect(),
            8 => vec![(u32::from(CURVE_P256), CURVE_P256.to_be_bytes().to_vec())],
            _ => return Err(parameter(1)(RC_VALUE)),
        };
        let rest = &list[list.partition_point(|(id, _)| *id < first)..];
        let given = &rest[..count.min(rest.len())];
        let mut out = vec![u8::from(given.len() < rest.len())];
        out.extend(capability.to_be_bytes());
        out.extend((given.len() as u32).to_be_bytes());
        given.iter().for_each(|(_, bytes)| out.extend(bytes));
        Ok(out)
    }

    fn handles(&self, kind: u32) -> Vec<u32> {
        match kind {
            0x00 => (0..PCRS as u32).collect(),
            0x40 => vec![RH_OWNER, RH_NULL, RS_PASSWORD, RH_LOCKOUT, RH_ENDORSEMENT, RH_PLATFORM],
            0x80 => (0..).zip(&self.objects).filter(|(_, object)| object.is_some()).map(|(n, _)| TRANSIENT + n).collect(),
            _ => Vec::new(),
        }
    }

    /// TPM properties in ascending order.
    fn properties() -> Vec<(u32, u32)> {
        let text = |s: &[u8; 4]| u32::from_be_bytes(*s);
        vec![
            (0x100, text(b"2.0\0")), (0x101, 0), (0x102, 138), // family, level, revision 1.38
            (0x103, 1), (0x104, 2016),
            (0x105, text(b"MKPD")), (0x106, text(b"Make")), (0x107, text(b"pad ")), (0x108, text(b"vTPM")), (0x109, 0),
            (0x10A, 1), (0x10B, 1), (0x10C, 0), // type, firmware version
            (0x10D, 1024), // input buffer
            (0x10E, 3), (0x10F, 0), (0x110, 0), (0x111, 0), // transient, persistent, sessions
            (0x112, PCRS as u32), (0x113, (PCRS / 8) as u32),
            (0x117, 0), // NV index size
            (0x11E, DATA_SIZE as u32), (0x11F, DATA_SIZE as u32), (0x120, 32), // command, response, digest
            (0x129, COMMANDS.len() as u32), (0x12A, COMMANDS.len() as u32), (0x12B, 0),
            (0x200, 1 << 10), (0x201, 0xF), // seeds from the host; all hierarchies enabled
        ]
    }

    fn pcr_read(&self, mut r: Params<'_>) -> Result<Vec<u8>, u32> {
        const MAX_DIGESTS: usize = 8;
        let wanted = r.selection().map_err(parameter(1))?;
        r.finish()?;
        let given: Vec<usize> = (0..PCRS).filter(|n| wanted.unwrap_or(0) & 1 << n != 0).take(MAX_DIGESTS).collect();
        let mut out = self.pcr_updates.to_be_bytes().to_vec();
        put_selection(&mut out, wanted.map(|_| given.iter().fold(0, |mask, n| mask | 1 << n)));
        out.extend((given.len() as u32).to_be_bytes());
        given.into_iter().for_each(|n| put_sized(&mut out, &self.pcrs[n].0));
        Ok(out)
    }

    fn changed(&mut self, pcr: usize) {
        // The PCRs that debuggers and applications own do not count.
        if !matches!(pcr, PCR_DEBUG | 21..=PCR_APPLICATION) {
            self.pcr_updates = self.pcr_updates.wrapping_add(1);
        }
    }

    fn pcr_extend(&mut self, handle: u32, mut r: Params<'_>) -> Result<Vec<u8>, u32> {
        let mut digest = || {
            let count = r.u32()?;
            if count > 1 {
                return Err(RC_SIZE);
            }
            if count == 1 && r.u16()? != ALG_SHA256 {
                return Err(RC_HASH);
            }
            if count == 1 { r.array::<32>().map(Some) } else { Ok(None) }
        };
        let digest = digest().map_err(parameter(1))?;
        r.finish()?;
        let pcr = match handle as usize {
            _ if handle == RH_NULL => return Ok(Vec::new()),
            17..=22 => return Err(RC_LOCALITY),
            n if n < PCRS => n,
            _ => return Err(RC_VALUE | HANDLE_1),
        };
        if let Some(digest) = digest {
            self.pcrs[pcr] = Pcr(sha256(&[self.pcrs[pcr].0, digest].concat()));
            self.changed(pcr);
        }
        Ok(Vec::new())
    }

    fn pcr_reset(&mut self, handle: u32, r: Params<'_>) -> Result<Vec<u8>, u32> {
        r.finish()?;
        match handle as usize {
            n @ (PCR_DEBUG | PCR_APPLICATION) => self.pcrs[n] = Pcr::default(),
            n if n < PCRS => return Err(RC_LOCALITY),
            _ if handle == RH_NULL => {}
            _ => return Err(RC_VALUE | HANDLE_1),
        }
        Ok(Vec::new())
    }

    /// The public area of the one kind of key there is: a restricted P-256 decryption key with
    /// AES-128-CFB. Returns everything before the unique point.
    fn template<'a>(area: &'a [u8]) -> Result<&'a [u8], u32> {
        const STORAGE: u32 = 1 << 1 | 1 << 4 | 1 << 5 | 1 << 16 | 1 << 17; // fixed, TPM-made, restricted, decrypt
        const ALLOWED: u32 = STORAGE | 1 << 6 | 1 << 7 | 1 << 10; // how it is authorized, no lockout
        let mut p = Params(area);
        if p.u16()? != ALG_ECC {
            return Err(RC_TYPE);
        }
        if p.u16()? != ALG_SHA256 {
            return Err(RC_HASH);
        }
        let attributes = p.u32()?;
        if attributes & STORAGE != STORAGE || attributes & !ALLOWED != 0 {
            return Err(RC_ATTRIBUTES);
        }
        if !matches!(p.sized(32)?.len(), 0 | 32) {
            return Err(RC_SIZE);
        }
        if (p.u16()?, p.u16()?, p.u16()?) != (ALG_AES, 128, ALG_CFB) {
            return Err(RC_SYMMETRIC);
        }
        if p.u16()? != ALG_NULL {
            return Err(RC_SCHEME);
        }
        if p.u16()? != CURVE_P256 {
            return Err(RC_CURVE);
        }
        if p.u16()? != ALG_NULL {
            return Err(RC_KDF);
        }
        let fixed = &area[..area.len() - p.0.len()];
        p.sized(32)?;
        p.sized(32)?;
        p.finish()?;
        Ok(fixed)
    }

    /// The same seed and template always give the same key.
    fn create_primary(&mut self, hierarchy: u32, mut r: Params<'_>) -> Result<Reply, u32> {
        let seed = HIERARCHIES.iter().position(|&h| h == hierarchy).ok_or(RC_VALUE | HANDLE_1)?;
        let mut sensitive = Params(r.sized(DATA_SIZE).map_err(parameter(1))?);
        // No password and no chosen private part: the TPM makes the key.
        if sensitive.take(4).map_err(parameter(1))? != [0; 4] || !sensitive.0.is_empty() {
            return Err(parameter(1)(RC_SIZE));
        }
        let area = r.sized(DATA_SIZE).map_err(parameter(2))?;
        let fixed = Self::template(area).map_err(parameter(2))?;
        let outside = r.sized(64).map_err(parameter(3))?;
        let selected = r.selection().map_err(parameter(4))?;
        r.finish()?;
        let slot = self.objects.iter().position(Option::is_none).ok_or(RC_OBJECT_MEMORY)?;

        let seed = &self.seeds[seed];
        let mut round = 0u32;
        let secret = p256_secret_from(|bytes| {
            *bytes = hmac_sha256(seed, &[b"primary", &round.to_be_bytes(), area]);
            round += 1;
        });
        // A secret in range has a point.
        let point = p256_public_from_secret(&secret).ok_or(RC_VALUE)?;
        let mut public = fixed.to_vec();
        put_sized(&mut public, &point[1..33]);
        put_sized(&mut public, &point[33..]);
        let object = Object { public, hierarchy };
        let name = object.name();

        // When and where the key was made.
        let mut creation = Vec::new();
        put_selection(&mut creation, selected);
        let values: Vec<u8> = (0..PCRS).filter(|n| selected.unwrap_or(0) & 1 << n != 0).flat_map(|n| self.pcrs[n].0).collect();
        put_sized(&mut creation, &sha256(&values));
        creation.push(1); // locality 0
        creation.extend(ALG_NULL.to_be_bytes());
        put_sized(&mut creation, &hierarchy.to_be_bytes());
        put_sized(&mut creation, &hierarchy.to_be_bytes());
        put_sized(&mut creation, outside);
        let creation_hash = sha256(&creation);
        let proof = hmac_sha256(seed, &[b"proof"]);
        let ticket = hmac_sha256(&proof, &[&CREATION_TICKET.to_be_bytes(), &name, &creation_hash]);

        let mut params = Vec::new();
        put_sized(&mut params, &object.public);
        put_sized(&mut params, &creation);
        put_sized(&mut params, &creation_hash);
        params.extend(CREATION_TICKET.to_be_bytes());
        params.extend(hierarchy.to_be_bytes());
        put_sized(&mut params, &ticket);
        put_sized(&mut params, &name);
        self.objects[slot] = Some(object);
        Ok(Reply { handle: Some(TRANSIENT + slot as u32), params })
    }

    fn read_public(&self, handle: u32, r: Params<'_>) -> Result<Vec<u8>, u32> {
        r.finish()?;
        if handle >> 24 != TRANSIENT >> 24 {
            return Err(RC_HANDLE | HANDLE_1);
        }
        let object = self.objects.get((handle - TRANSIENT) as usize).and_then(Option::as_ref).ok_or(RC_REFERENCE_HANDLE)?;
        let name = object.name();
        let qualified = sha256(&[&object.hierarchy.to_be_bytes()[..], &name].concat());
        let mut out = Vec::new();
        put_sized(&mut out, &object.public);
        put_sized(&mut out, &name);
        put_sized(&mut out, &[&ALG_SHA256.to_be_bytes()[..], &qualified].concat());
        Ok(out)
    }

    fn flush(&mut self, mut r: Params<'_>) -> Result<Vec<u8>, u32> {
        let handle = r.u32().map_err(parameter(1))?;
        r.finish()?;
        handle.checked_sub(TRANSIENT).and_then(|n| self.objects.get_mut(n as usize)).and_then(Option::take)
            .map(|_| Vec::new()).ok_or(parameter(1)(RC_HANDLE))
    }
}

pub struct Vtpm {
    tpm: Tpm,
    /// The guest holds locality 0.
    granted: bool,
    /// It asked for a command buffer and has not gone idle.
    ready: bool,
    buffer: Box<[u8; DATA_SIZE]>,
}

impl Vtpm {
    /// A new TPM with seeds of its own. One that should outlive its machine is saved and
    /// loaded with that machine's disk.
    pub fn new(entropy: Entropy) -> Self {
        Self { tpm: Tpm::new(entropy), granted: false, ready: false, buffer: Box::new([0; DATA_SIZE]) }
    }

    /// The machine was reset: the TPM waits for its startup command.
    pub fn reset(&mut self) {
        (self.granted, self.ready) = (false, false);
        self.buffer.fill(0);
        self.tpm.started = false;
        self.tpm.objects = [None, None, None];
    }

    fn register(&self, at: usize) -> u32 {
        match at {
            LOC_STATE => 1 << 7 | u32::from(self.granted) << 1, // registers valid, assigned to locality 0
            LOC_STS => self.granted.into(),
            // A CRB, version 1, one locality, 64-byte transfers, nothing else to select.
            INTF_ID => 1 | 1 << 4 | 3 << 11 | 1 << 14 | 1 << 17 | 1 << 19,
            CTRL_STS => u32::from(!self.ready) << 1,
            CMD_SIZE | RSP_SIZE => DATA_SIZE as u32,
            CMD_ADDR | RSP_ADDR => TPM_BASE as u32 + DATA as u32,
            _ => 0, // requests and the start bit are done when the write returns
        }
    }

    fn byte(&self, at: usize) -> u8 {
        match at {
            0..DATA => self.register(at & !3).to_le_bytes()[at % 4],
            _ => self.buffer.get(at - DATA).copied().unwrap_or(0xFF),
        }
    }

    /// A read at `offset` into the window.
    pub fn mmio_read(&self, offset: u64, size: u8) -> u64 {
        let bytes = std::array::from_fn(|n| if n < usize::from(size) { self.byte(offset as usize + n) } else { 0 });
        u64::from_le_bytes(bytes)
    }

    pub fn mmio_write(&mut self, offset: u64, size: u8, value: u64) {
        let at = offset as usize;
        if at < DATA {
            if at % 4 == 0 && size >= 4 {
                self.write_register(at, value as u32);
            }
            if at % 8 == 0 && size == 8 {
                self.write_register(at + 4, (value >> 32) as u32);
            }
        } else if self.granted && self.ready {
            for (slot, byte) in self.buffer.iter_mut().skip(at - DATA).zip(value.to_le_bytes()).take(size.into()) {
                *slot = byte;
            }
        }
    }

    fn write_register(&mut self, at: usize, value: u32) {
        match at {
            LOC_CTRL if value & 2 != 0 => self.granted = false,
            LOC_CTRL if value & 1 != 0 => self.granted = true,
            _ if !self.granted => {}
            CTRL_REQ if value & 2 != 0 => {
                self.ready = false;
                self.buffer.fill(0);
            }
            CTRL_REQ if value & 1 != 0 => self.ready = true,
            CTRL_START if value & 1 != 0 && self.ready => {
                let size = u32::from_be_bytes([self.buffer[2], self.buffer[3], self.buffer[4], self.buffer[5]]) as usize;
                let size = if (HEADER..=DATA_SIZE).contains(&size) { size } else { HEADER };
                let response = self.tpm.execute(&self.buffer[..size]);
                self.buffer.fill(0);
                self.buffer[..response.len()].copy_from_slice(&response);
            }
            _ => {}
        }
    }
}

impl SaveState for Object {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.hierarchy.save(out)?;
        save_bytes(out, &self.public)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.hierarchy.load(r)?;
        self.public = r.bytes(DATA_SIZE)?.to_vec();
        Ok(())
    }
}

impl Default for Object {
    fn default() -> Self {
        Self { public: Vec::new(), hierarchy: RH_NULL }
    }
}

state_fields!(Tpm { started, suspended, seeds, pcrs, pcr_updates, objects });

impl SaveState for Vtpm {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.tpm.save(out)?;
        self.granted.save(out)?;
        self.ready.save(out)?;
        save_count(out, DATA_SIZE)?;
        out.extend_from_slice(&self.buffer[..]);
        Ok(())
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.tpm.load(r)?;
        self.granted.load(r)?;
        self.ready.load(r)?;
        let buffer = r.bytes(DATA_SIZE)?;
        if buffer.len() != DATA_SIZE {
            return Err(SnapError::Invalid);
        }
        self.buffer.copy_from_slice(buffer);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use makepad_os_core::drv::{Clock, Mmio};
    use makepad_os_core::tpm2::{tpm2_create_srk, tpm2_flush_context, tpm2_get_random, tpm2_startup_and_selftest, Tpm2Crb};
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicU8, Ordering};

    /// The registers as a driver maps them.
    struct Registers<'a>(&'a RefCell<Vtpm>);

    impl Registers<'_> {
        fn get(&self, off: u32, size: u8) -> u64 {
            self.0.borrow().mmio_read(off.into(), size)
        }
        fn put(&self, off: u32, size: u8, value: u64) {
            self.0.borrow_mut().mmio_write(off.into(), size, value);
        }
    }

    impl Mmio for Registers<'_> {
        fn r8(&self, off: u32) -> u8 {
            self.get(off, 1) as u8
        }
        fn r16(&self, off: u32) -> u16 {
            self.get(off, 2) as u16
        }
        fn r32(&self, off: u32) -> u32 {
            self.get(off, 4) as u32
        }
        fn w8(&self, off: u32, v: u8) {
            self.put(off, 1, v.into());
        }
        fn w16(&self, off: u32, v: u16) {
            self.put(off, 2, v.into());
        }
        fn w32(&self, off: u32, v: u32) {
            self.put(off, 4, v.into());
        }
    }

    /// Time passes only when a driver waits, which it never has to.
    #[derive(Default)]
    struct Still(Cell<u64>);

    impl Clock for Still {
        fn now_ns(&self) -> u64 {
            self.0.get()
        }
        fn wait(&self, ns: u64) {
            self.0.set(self.0.get() + ns);
        }
    }

    /// Bytes that differ from call to call.
    pub fn counting(start: u8) -> Entropy {
        let next = AtomicU8::new(start);
        Arc::new(move |bytes: &mut [u8]| bytes.fill_with(|| next.fetch_add(1, Ordering::Relaxed)))
    }

    fn run(tpm: &RefCell<Vtpm>, command: &[u8]) -> Vec<u8> {
        let mut response = [0; 1024];
        let mut crb = Tpm2Crb::probe(Registers(tpm), TPM_BASE).unwrap();
        let n = crb.transceive(command, &mut response, &Still::default()).unwrap();
        response[..n].to_vec()
    }

    /// A command without sessions: the response code and what follows it.
    fn plain(tpm: &RefCell<Vtpm>, code: u32, params: &[u8]) -> (u32, Vec<u8>) {
        let size = (HEADER + params.len()) as u32;
        let response = run(tpm, &[&NO_SESSIONS.to_be_bytes()[..], &size.to_be_bytes(), &code.to_be_bytes(), params].concat());
        (u32::from_be_bytes(response[6..10].try_into().unwrap()), response[HEADER..].to_vec())
    }

    pub fn start(tpm: &RefCell<Vtpm>) {
        assert_eq!(plain(tpm, CC_STARTUP, &[0, 0]), (0, vec![]));
    }

    /// A command with a password session for its one handle: the response code.
    fn authorized(tpm: &RefCell<Vtpm>, code: u32, handle: u32, password: &[u8], params: &[u8]) -> u32 {
        let mut auth = [&RS_PASSWORD.to_be_bytes()[..], &[0, 0, 0]].concat();
        put_sized(&mut auth, password);
        let body = [&handle.to_be_bytes()[..], &(auth.len() as u32).to_be_bytes(), &auth, params].concat();
        let size = (HEADER + body.len()) as u32;
        let response = run(tpm, &[&SESSIONS.to_be_bytes()[..], &size.to_be_bytes(), &code.to_be_bytes(), &body].concat());
        u32::from_be_bytes(response[6..10].try_into().unwrap())
    }

    pub fn pcr(tpm: &RefCell<Vtpm>, n: u32) -> (u32, [u8; 32]) {
        let mask = (1u32 << n).to_le_bytes();
        let (rc, body) = plain(tpm, CC_PCR_READ, &[0, 0, 0, 1, 0, 0x0B, 3, mask[0], mask[1], mask[2]]);
        assert_eq!((rc, &body[4..14], &body[14..20]), (0, &[0, 0, 0, 1, 0, 0x0B, 3, mask[0], mask[1], mask[2]][..], &[0, 0, 0, 1, 0, 32][..]));
        (u32::from_be_bytes(body[..4].try_into().unwrap()), body[20..].try_into().unwrap())
    }

    pub fn extend(tpm: &RefCell<Vtpm>, n: u32, digest: [u8; 32]) -> u32 {
        authorized(tpm, CC_PCR_EXTEND, n, b"", &[&[0, 0, 0, 1, 0, 0x0B][..], &digest].concat())
    }

    #[test]
    fn in_tree_driver_starts_it_and_makes_a_storage_key() {
        let tpm = RefCell::new(Vtpm::new(counting(1)));
        assert_eq!(plain(&tpm, CC_GET_RANDOM, &[0, 8]).0, RC_INITIALIZE);
        let mut crb = Tpm2Crb::probe(Registers(&tpm), TPM_BASE).unwrap();
        let clock = Still::default();
        let mut tx = |command: &[u8], response: &mut [u8]| crb.transceive(command, response, &clock);
        tpm2_startup_and_selftest(&mut tx).unwrap();
        tpm2_startup_and_selftest(&mut tx).unwrap(); // started already
        let mut random = [0; 80];
        assert_eq!(tpm2_get_random(&mut tx, &mut random), Ok(80));
        assert!(random.windows(2).all(|w| w[1] == w[0].wrapping_add(1)), "the host's bytes, none twice");

        let keys = [0; 3].map(|_| tpm2_create_srk(&mut tx).unwrap());
        assert_eq!(keys, [0x8000_0000, 0x8000_0001, 0x8000_0002]);
        assert!(tpm2_create_srk(&mut tx).is_err(), "three places");
        let public: Vec<_> = keys.iter().map(|k| plain(&tpm, CC_READ_PUBLIC, &k.to_be_bytes())).collect();
        assert!(public[0].0 == 0 && public.iter().all(|p| *p == public[0]), "one seed and template, one key");
        assert_eq!(public[0].1[..2], [0, 26 + 64]);
        tpm2_flush_context(&mut tx, keys[1]).unwrap();
        assert!(tpm2_flush_context(&mut tx, keys[1]).is_err());
        assert_eq!(plain(&tpm, CC_READ_PUBLIC, &keys[1].to_be_bytes()).0, RC_REFERENCE_HANDLE);
        assert_eq!(plain(&tpm, CC_GET_CAPABILITY, &[0, 0, 0, 1, 0x80, 0, 0, 0, 0, 0, 0, 9]).1, [0, 0, 0, 0, 1, 0, 0, 0, 2, 0x80, 0, 0, 0, 0x80, 0, 0, 2]);
        let other = RefCell::new(Vtpm::new(counting(200)));
        let mut crb = Tpm2Crb::probe(Registers(&other), TPM_BASE).unwrap();
        let mut tx = |command: &[u8], response: &mut [u8]| crb.transceive(command, response, &clock);
        tpm2_startup_and_selftest(&mut tx).unwrap();
        let key = tpm2_create_srk(&mut tx).unwrap();
        assert_ne!(plain(&other, CC_READ_PUBLIC, &key.to_be_bytes()), public[0]);
    }

    #[test]
    fn measurements_capabilities_and_refusals() {
        let tpm = RefCell::new(Vtpm::new(counting(0)));
        assert_eq!(plain(&tpm, CC_STARTUP, &[0, 1]).0, 0x1C4, "nothing to resume");
        start(&tpm);
        assert_eq!((pcr(&tpm, 0), pcr(&tpm, 17)), ((0, [0; 32]), (0, [0xFF; 32])));
        assert_eq!(extend(&tpm, 7, [0x11; 32]), 0);
        assert_eq!(extend(&tpm, 7, [0x22; 32]), 0);
        let expected = sha256(&[sha256(&[[0; 32], [0x11; 32]].concat()), [0x22; 32]].concat());
        assert_eq!(pcr(&tpm, 7), (2, expected));
        assert_eq!((extend(&tpm, 23, [1; 32]), pcr(&tpm, 23).0), (0, 2), "the application PCR does not count");
        assert_eq!((authorized(&tpm, CC_PCR_RESET, 23, b"", &[]), pcr(&tpm, 23).1), (0, [0; 32]));
        assert_eq!((extend(&tpm, 18, [1; 32]), extend(&tpm, 24, [1; 32]), extend(&tpm, RH_NULL, [1; 32])), (RC_LOCALITY, 0x184, 0));
        assert_eq!(authorized(&tpm, CC_PCR_RESET, 7, b"", &[]), RC_LOCALITY);

        // All 24 PCRs take three reads of at most eight.
        let (_, body) = plain(&tpm, CC_PCR_READ, &[0, 0, 0, 1, 0, 0x0B, 3, 0xFF, 0xFF, 0xFF]);
        assert_eq!((&body[11..14], body.len()), (&[0xFF, 0, 0][..], 18 + 8 * 34));

        let property = |id: u32| {
            let (rc, body) = plain(&tpm, CC_GET_CAPABILITY, &[&[0, 0, 0, 6][..], &id.to_be_bytes(), &[0, 0, 0, 1]].concat());
            assert_eq!((rc, body[0], u32::from_be_bytes(body[9..13].try_into().unwrap())), (0, 1, id));
            body[13..17].to_vec()
        };
        assert_eq!((property(0x100), property(0x112)), (b"2.0\0".to_vec(), vec![0, 0, 0, 24]));
        let (_, commands) = plain(&tpm, CC_GET_CAPABILITY, &[0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 1, 0]);
        assert_eq!((commands[0], commands[8] as usize, commands.len()), (0, COMMANDS.len(), 9 + 4 * COMMANDS.len()));
        assert_eq!(plain(&tpm, CC_GET_CAPABILITY, &[0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0, 1]).1, [0, 0, 0, 0, 5, 0, 0, 0, 1, 0, 0x0B, 3, 0xFF, 0xFF, 0xFF]);

        assert_eq!(plain(&tpm, 0x15E, &[0x80, 0, 0, 0]).0, RC_COMMAND_CODE, "no unseal");
        assert_eq!(plain(&tpm, CC_PCR_EXTEND, &[0; 4]).0, RC_AUTH_MISSING);
        assert_eq!(authorized(&tpm, CC_PCR_EXTEND, 0, b"guess", &[0; 4]), RC_BAD_PASSWORD);
        assert_eq!(plain(&tpm, CC_GET_RANDOM, &[0]).0, 0x1DA);
        assert_eq!(plain(&tpm, CC_GET_RANDOM, &[0, 1, 2]).0, RC_SIZE);
        assert_eq!(plain(&tpm, CC_PCR_READ, &[0, 0, 0, 1, 0, 4, 3, 1, 0, 0]).0, 0x1C3, "no SHA-1 bank");
        let rsa = [&[0, 4, 0, 0, 0, 0, 0, 2, 0, 1][..], &[0; 6]].concat();
        assert_eq!(authorized(&tpm, CC_CREATE_PRIMARY, RH_OWNER, b"", &rsa), 0x2CA, "type, parameter 2");
        // A frame longer than it says, and a size past the buffer, through raw registers.
        let mut raw = tpm.borrow_mut();
        raw.mmio_write(LOC_CTRL as u64, 4, 1);
        raw.mmio_write(CTRL_REQ as u64, 4, 1);
        raw.mmio_write(DATA as u64, 8, u64::from_le_bytes([0x80, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0]));
        raw.mmio_write(CTRL_START as u64, 4, 1);
        assert_eq!(raw.mmio_read(DATA as u64, 8), u64::from_le_bytes([0x80, 1, 0, 0, 0, 10, 0, 0]));
        assert_eq!(raw.mmio_read(DATA as u64 + 8, 2), 0x4201);
        raw.mmio_write(CTRL_REQ as u64, 4, 2);
        raw.mmio_write(DATA as u64, 4, 0x1234);
        assert_eq!((raw.mmio_read(DATA as u64, 4), raw.mmio_read(CTRL_STS as u64, 4)), (0, 2), "idle: no buffer");
        assert_eq!(raw.mmio_read(TPM_SIZE - 1, 8) & 0xFFFF, 0xFF00);
    }

    #[test]
    fn snapshot_and_suspend_keep_the_measurements() {
        let tpm = RefCell::new(Vtpm::new(counting(3)));
        start(&tpm);
        extend(&tpm, 4, [9; 32]);
        let mut crb = Tpm2Crb::probe(Registers(&tpm), TPM_BASE).unwrap();
        let clock = Still::default();
        let key = tpm2_create_srk(&mut |c: &[u8], r: &mut [u8]| crb.transceive(c, r, &clock)).unwrap();
        let public = plain(&tpm, CC_READ_PUBLIC, &key.to_be_bytes());
        let measured = pcr(&tpm, 4);

        let mut copy = Vtpm::new(counting(100));
        crate::snapshot::round_trip(&*tpm.borrow(), &mut copy);
        extend(&tpm, 4, [10; 32]);
        let copy = RefCell::new(copy);
        assert_eq!((pcr(&copy, 4), plain(&copy, CC_READ_PUBLIC, &key.to_be_bytes())), (measured, public));

        // A suspend keeps PCR 0 to 15 and drops loaded keys; a reset keeps neither.
        plain(&copy, CC_SHUTDOWN, &[0, 1]);
        copy.borrow_mut().reset();
        assert_eq!(plain(&copy, CC_STARTUP, &[0, 1]).0, 0);
        assert_eq!((pcr(&copy, 4), plain(&copy, CC_READ_PUBLIC, &key.to_be_bytes()).0), (measured, RC_REFERENCE_HANDLE));
        copy.borrow_mut().reset();
        assert_eq!((plain(&copy, CC_STARTUP, &[0, 0]).0, pcr(&copy, 4)), (0, (0, [0; 32])));
    }
}
