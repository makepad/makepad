//! TPM 2.0 locality-zero CRB transport and password-session command codecs.
//! The ACPI caller maps the locality page containing the control area at offset
//! 0x40. Start method 8 additionally needs an ACPI start callback at the platform layer.
#![deny(unsafe_code)]

use crate::{
    acpi::checksum8,
    aead::wipe_bytes,
    drv::{Clock, Mmio},
    hal::HalError,
};

pub const TPM_CRB_DEFAULT_BASE: u64 = 0xFED4_0000;
pub const TPM_CRB_WINDOW_LEN: u64 = 0x1000;
pub const TPM_CRB_CTRL_AREA_OFF: u64 = 0x40;
pub const TPM_CRB_DATA_MIN_OFF: u64 = 0x80;
pub const TPM_START_METHOD_CRB: u32 = 7;
pub const TPM_RH_OWNER: u32 = 0x4000_0001;
pub const TPM_RS_PW: u32 = 0x4000_0009;
pub const TPM_RC_SUCCESS: u32 = 0;
pub const TPM_RC_INITIALIZE: u32 = 0x100;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tpm2AcpiInfo {
    pub control_area_phys: u64,
    pub start_method: u32,
}

pub fn parse_tpm2_acpi_table(table: &[u8]) -> Option<Tpm2AcpiInfo> {
    if table.get(..4)? != b"TPM2" {
        return None;
    }
    let len = u32::from_le_bytes(table.get(4..8)?.try_into().ok()?) as usize;
    let table = table.get(..len)?;
    if len < 52 || checksum8(table) != 0 {
        return None;
    }
    Some(Tpm2AcpiInfo {
        control_area_phys: u64::from_le_bytes(table[40..48].try_into().ok()?),
        start_method: u32::from_le_bytes(table[48..52].try_into().ok()?),
    })
}

const LOC_STATE: u32 = 0x00;
const LOC_CTRL: u32 = 0x08;
const LOC_STS: u32 = 0x0c;
const INTF_ID: u32 = 0x30;
const CTRL_REQ: u32 = 0x40;
const CTRL_STS: u32 = 0x44;
const CTRL_CANCEL: u32 = 0x48;
const CTRL_START: u32 = 0x4c;
const CMD_SIZE: u32 = 0x58;
const CMD_ADDR: u32 = 0x5c;
const RSP_SIZE: u32 = 0x64;
const RSP_ADDR: u32 = 0x68;
const TRANSITION_NS: u64 = 750_000_000;
const EXECUTE_NS: u64 = 2_000_000_000;
const NO_SESSIONS: u16 = 0x8001;
const SESSIONS: u16 = 0x8002;
const HEADER: usize = 10;

fn frame_size(header: &[u8]) -> Result<usize, HalError> {
    if header.len() < HEADER || !matches!(u16::from_be_bytes(header[..2].try_into().unwrap()), NO_SESSIONS | SESSIONS) {
        return Err(HalError::Corrupt);
    }
    let size = u32::from_be_bytes(header[2..6].try_into().unwrap()) as usize;
    if size < HEADER {
        return Err(HalError::Corrupt);
    }
    Ok(size)
}

fn wait(clock: &dyn Clock, ns: u64, mut done: impl FnMut() -> bool) -> Result<(), HalError> {
    let start = clock.now_ns();
    while !done() {
        let elapsed = clock.now_ns().wrapping_sub(start);
        if elapsed >= ns {
            return Err(HalError::Io);
        }
        clock.wait((ns - elapsed).min(100_000));
    }
    Ok(())
}

pub struct Tpm2Crb<M: Mmio> {
    mmio: M,
    cmd_off: usize,
    cmd_size: usize,
    rsp_off: usize,
    rsp_size: usize,
}

impl<M: Mmio> Tpm2Crb<M> {
    pub fn probe(mmio: M, base_phys: u64) -> Result<Self, HalError> {
        if base_phys & 0xfff != 0 {
            return Err(HalError::UnalignedAddress);
        }
        let intf_id = mmio.r32(INTF_ID);
        let loc_state = mmio.r32(LOC_STATE);
        if intf_id == u32::MAX || intf_id & 0xf != 1 || loc_state & (1 << 7) == 0 {
            return Err(HalError::NotFound);
        }
        let buffer = |addr, size| {
            let phys = mmio.r64(addr);
            let size = mmio.r32(size);
            if size < HEADER as u32 {
                return Err(HalError::InvalidArg);
            }
            let off = phys.checked_sub(base_phys).ok_or(HalError::NotMapped)?;
            let end = off.checked_add(u64::from(size)).ok_or(HalError::NotMapped)?;
            if end > TPM_CRB_WINDOW_LEN {
                return Err(HalError::NotMapped);
            }
            if off < TPM_CRB_DATA_MIN_OFF {
                return Err(HalError::InvalidArg);
            }
            Ok((off as usize, size as usize))
        };
        let (cmd_off, cmd_size) = buffer(CMD_ADDR, CMD_SIZE)?;
        let (rsp_off, rsp_size) = buffer(RSP_ADDR, RSP_SIZE)?;
        Ok(Self { mmio, cmd_off, cmd_size, rsp_off, rsp_size })
    }

    pub fn transceive(&mut self, cmd: &[u8], rsp: &mut [u8], clock: &dyn Clock) -> Result<usize, HalError> {
        if frame_size(cmd) != Ok(cmd.len()) || cmd.len() > self.cmd_size || rsp.len() < HEADER {
            return Err(HalError::InvalidArg);
        }
        let io = &self.mmio;
        io.w32(LOC_CTRL, 1);
        let result = (|| {
            wait(clock, TRANSITION_NS, || io.r32(LOC_STS) & 1 != 0 && io.r32(LOC_STATE) & 0x1e == 2)?;
            // A previous cancellation may still be completing. Never overwrite an active command.
            wait(clock, TRANSITION_NS, || io.r32(CTRL_START) & 1 == 0)?;
            io.w32(CTRL_CANCEL, 0);
            io.w32(CTRL_REQ, 1);
            wait(clock, TRANSITION_NS, || io.r32(CTRL_REQ) & 1 == 0)?;
            let result = (|| {
                if io.r32(CTRL_STS) & 1 != 0 {
                    return Err(HalError::Io);
                }
                for (i, &b) in cmd.iter().enumerate() {
                    io.w8((self.cmd_off + i) as u32, b);
                }
                io.w32(CTRL_START, 1);
                if wait(clock, EXECUTE_NS, || io.r32(CTRL_START) & 1 == 0).is_err() {
                    io.w32(CTRL_CANCEL, 1);
                    wait(clock, TRANSITION_NS, || io.r32(CTRL_START) & 1 == 0)?;
                    io.w32(CTRL_CANCEL, 0);
                    return Err(HalError::Io);
                }
                if io.r32(CTRL_STS) & 1 != 0 {
                    return Err(HalError::Io);
                }
                let header: [u8; HEADER] = core::array::from_fn(|i| io.r8((self.rsp_off + i) as u32));
                let size = frame_size(&header)?;
                if size > self.rsp_size {
                    return Err(HalError::Corrupt);
                }
                let out = rsp.get_mut(..size).ok_or(HalError::NoSpace)?;
                out[..HEADER].copy_from_slice(&header);
                for (i, b) in out[HEADER..].iter_mut().enumerate() {
                    *b = io.r8((self.rsp_off + HEADER + i) as u32);
                }
                Ok(size)
            })();
            if io.r32(CTRL_START) & 1 == 0 {
                io.w32(CTRL_REQ, 2);
                wait(clock, TRANSITION_NS, || io.r32(CTRL_REQ) & 2 == 0)?;
            }
            result
        })();
        io.w32(LOC_CTRL, 2);
        if result.is_err() {
            wipe_bytes(rsp);
        }
        result
    }
}

const STARTUP: u32 = 0x144;
const SELF_TEST: u32 = 0x143;
const GET_RANDOM: u32 = 0x17b;
const CREATE_PRIMARY: u32 = 0x131;
const CREATE: u32 = 0x153;
const LOAD: u32 = 0x157;
const UNSEAL: u32 = 0x15e;
const FLUSH: u32 = 0x165;

// The fixed fields are emitted in TPM wire order; inputs are slices so sensitive
// parameters need only one bounded staging copy. Drop clears it on every exit.
struct Scratch<const N: usize>([u8; N]);
impl<const N: usize> Drop for Scratch<N> {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

fn send<'a, F>(
    tx: &mut F,
    code: u32,
    auth_handle: Option<u32>,
    parts: &[&[u8]],
    response: &'a mut [u8],
) -> Result<(u32, &'a [u8]), HalError>
where
    F: FnMut(&[u8], &mut [u8]) -> Result<usize, HalError>,
{
    // The largest command is Load: a 512-byte sealed pair plus the PW-session prefix.
    let mut command = Scratch([0; HEADER + 17 + 512]);
    let data = &mut command.0;
    let tag = if auth_handle.is_some() { SESSIONS } else { NO_SESSIONS };
    data[..2].copy_from_slice(&tag.to_be_bytes());
    data[6..10].copy_from_slice(&code.to_be_bytes());
    let mut end = HEADER;
    if let Some(handle) = auth_handle {
        data[10..14].copy_from_slice(&handle.to_be_bytes());
        data[14..18].copy_from_slice(&9u32.to_be_bytes());
        data[18..22].copy_from_slice(&TPM_RS_PW.to_be_bytes());
        // Empty nonce, session attributes = 0, empty password.
        end = 27;
    }
    for part in parts {
        let next = end.checked_add(part.len()).ok_or(HalError::InvalidArg)?;
        data.get_mut(end..next).ok_or(HalError::InvalidArg)?.copy_from_slice(part);
        end = next;
    }
    data[2..6].copy_from_slice(&(end as u32).to_be_bytes());
    let n = tx(&data[..end], response)?;
    let frame = response.get(..n).ok_or(HalError::Corrupt)?;
    if frame_size(frame)? != n {
        return Err(HalError::Corrupt);
    }
    let rc = u32::from_be_bytes(frame[6..10].try_into().unwrap());
    let expected_tag = if rc == TPM_RC_SUCCESS { tag } else { NO_SESSIONS };
    if frame[..2] != expected_tag.to_be_bytes() || (rc != TPM_RC_SUCCESS && n != HEADER) {
        return Err(HalError::Corrupt);
    }
    Ok((rc, &frame[HEADER..]))
}

fn success(reply: (u32, &[u8])) -> Result<&[u8], HalError> {
    if reply.0 == TPM_RC_SUCCESS {
        Ok(reply.1)
    } else {
        Err(HalError::Io)
    }
}

fn empty(data: &[u8]) -> Result<(), HalError> {
    if data.is_empty() {
        Ok(())
    } else {
        Err(HalError::Corrupt)
    }
}

fn take<'a>(input: &mut &'a [u8], count: usize) -> Result<&'a [u8], HalError> {
    let (value, rest) = input.split_at_checked(count).ok_or(HalError::Corrupt)?;
    *input = rest;
    Ok(value)
}

fn sized<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], HalError> {
    let size = u16::from_be_bytes(take(input, 2)?.try_into().unwrap());
    take(input, usize::from(size))
}

fn parameters(mut body: &[u8]) -> Result<&[u8], HalError> {
    let n = u32::from_be_bytes(take(&mut body, 4)?.try_into().unwrap());
    let params = take(&mut body, n as usize)?;
    // TPMS_AUTH_RESPONSE for a password session: empty nonce and HMAC.
    if !matches!(body, [0, 0, 0 | 1, 0, 0]) {
        return Err(HalError::Corrupt);
    }
    Ok(params)
}

pub fn tpm2_startup_and_selftest<F>(tx: &mut F) -> Result<(), HalError>
where
    F: FnMut(&[u8], &mut [u8]) -> Result<usize, HalError>,
{
    let mut rsp = [0; HEADER];
    let (rc, body) = send(tx, STARTUP, None, &[&0u16.to_be_bytes()], &mut rsp)?;
    if rc != TPM_RC_SUCCESS && rc != TPM_RC_INITIALIZE {
        return Err(HalError::Io);
    }
    empty(body)?;
    empty(success(send(tx, SELF_TEST, None, &[&[1]], &mut rsp)?)?)
}

pub fn tpm2_get_random<F>(tx: &mut F, out: &mut [u8]) -> Result<usize, HalError>
where
    F: FnMut(&[u8], &mut [u8]) -> Result<usize, HalError>,
{
    let mut rsp = Scratch([0; HEADER + 2 + 64]);
    let mut filled = 0;
    let result = (|| {
        while filled < out.len() {
            let want = (out.len() - filled).min(64);
            let mut params = success(send(tx, GET_RANDOM, None, &[&(want as u16).to_be_bytes()], &mut rsp.0)?)?;
            let bytes = sized(&mut params)?;
            empty(params)?;
            if bytes.is_empty() || bytes.len() > want {
                return Err(HalError::Io);
            }
            out[filled..filled + bytes.len()].copy_from_slice(bytes);
            filled += bytes.len();
        }
        Ok(filled)
    })();
    if result.is_err() {
        wipe_bytes(out);
    }
    result
}

// TPM2B_PUBLIC ECC storage primary: SHA256, fixedTPM|fixedParent|sensitiveDataOrigin|
// userWithAuth|restricted|decrypt, AES-128-CFB, NULL scheme, P-256, NULL KDF,
// empty unique point. The same owner seed and template reproduce the same key.
const SRK_PUBLIC: &[u8] =
    &[0, 26, 0, 0x23, 0, 0x0b, 0, 3, 0, 0x72, 0, 0, 0, 6, 0, 128, 0, 0x43, 0, 0x10, 0, 3, 0, 0x10, 0, 0, 0, 0];
// TPM2B_PUBLIC sealed data: KEYEDHASH, SHA256, fixedTPM|fixedParent|userWithAuth,
// empty authPolicy, NULL scheme, empty unique. Authorization is possession of this TPM.
const SEALED_PUBLIC: &[u8] = &[0, 14, 0, 8, 0, 0x0b, 0, 0, 0, 0x52, 0, 0, 0, 0x10, 0, 0];
const NO_CREATION_INPUT: &[u8] = &[0; 6]; // empty outsideInfo, empty creationPCR list

fn creation_evidence(body: &mut &[u8]) -> Result<(), HalError> {
    sized(body)?; // creationData
    sized(body)?; // creationHash
    if take(body, 2)? != [0x80, 0x21] {
        return Err(HalError::Corrupt);
    }
    take(body, 4)?; // ticket hierarchy
    sized(body)?; // ticket digest
    Ok(())
}

fn new_handle<F>(tx: &mut F, mut body: &[u8], primary: bool) -> Result<u32, HalError>
where
    F: FnMut(&[u8], &mut [u8]) -> Result<usize, HalError>,
{
    let handle = u32::from_be_bytes(take(&mut body, 4)?.try_into().unwrap());
    if handle >> 24 != 0x80 {
        return Err(HalError::Corrupt);
    }
    let check = (|| {
        let mut params = parameters(body)?;
        if primary {
            sized(&mut params)?; // outPublic
            creation_evidence(&mut params)?;
        }
        let name = sized(&mut params)?;
        if name.len() != 34 || name[..2] != [0, 0x0b] {
            return Err(HalError::Corrupt);
        }
        empty(params)
    })();
    if let Err(e) = check {
        tpm2_flush_context(tx, handle)?;
        return Err(e);
    }
    Ok(handle)
}

/// Caller owns the transient parent and flushes it after its last seal/load.
pub fn tpm2_create_srk<F>(tx: &mut F) -> Result<u32, HalError>
where
    F: FnMut(&[u8], &mut [u8]) -> Result<usize, HalError>,
{
    let mut rsp = [0; 1024];
    let parts: &[&[u8]] = &[&[0, 4, 0, 0, 0, 0], SRK_PUBLIC, NO_CREATION_INPUT];
    let body = success(send(tx, CREATE_PRIMARY, Some(TPM_RH_OWNER), parts, &mut rsp)?)?;
    new_handle(tx, body, true)
}

/// Writes two wire-format TPM2B structures, each with its own BE16 size.
pub fn tpm2_seal_dek<F>(
    tx: &mut F,
    srk_handle: u32,
    dek: &[u8; 32],
    out_blob: &mut [u8; 512],
) -> Result<usize, HalError>
where
    F: FnMut(&[u8], &mut [u8]) -> Result<usize, HalError>,
{
    let mut rsp = [0; 1024];
    let parts: &[&[u8]] = &[&[0, 36, 0, 0, 0, 32], dek, SEALED_PUBLIC, NO_CREATION_INPUT];
    let all = parameters(success(send(tx, CREATE, Some(srk_handle), parts, &mut rsp)?)?)?;
    let mut rest = all;
    if sized(&mut rest)?.is_empty() || sized(&mut rest)?.is_empty() {
        return Err(HalError::Corrupt);
    }
    let len = all.len() - rest.len();
    creation_evidence(&mut rest)?;
    empty(rest)?;
    out_blob.get_mut(..len).ok_or(HalError::NoSpace)?.copy_from_slice(&all[..len]);
    Ok(len)
}

pub fn tpm2_unseal_dek<F>(tx: &mut F, srk_handle: u32, blob: &[u8]) -> Result<[u8; 32], HalError>
where
    F: FnMut(&[u8], &mut [u8]) -> Result<usize, HalError>,
{
    let mut rest = blob;
    if blob.len() > 512 || sized(&mut rest)?.is_empty() || sized(&mut rest)?.is_empty() || !rest.is_empty() {
        return Err(HalError::Corrupt);
    }
    let mut rsp = Scratch([0; 128]);
    let load = success(send(tx, LOAD, Some(srk_handle), &[blob], &mut rsp.0)?)?;
    let child = new_handle(tx, load, false)?;
    // Keep the secret in the zeroizing response buffer until cleanup succeeds.
    let result =
        send(tx, UNSEAL, Some(child), &[], &mut rsp.0).and_then(success).and_then(parameters).and_then(|mut params| {
            let dek: &[u8; 32] = sized(&mut params)?.try_into().map_err(|_| HalError::Corrupt)?;
            empty(params)?;
            Ok(dek)
        });
    tpm2_flush_context(tx, child)?;
    result.copied()
}

pub fn tpm2_flush_context<F>(tx: &mut F, handle: u32) -> Result<(), HalError>
where
    F: FnMut(&[u8], &mut [u8]) -> Result<usize, HalError>,
{
    let mut rsp = [0; HEADER];
    empty(success(send(tx, FLUSH, None, &[&handle.to_be_bytes()], &mut rsp)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::{Cell, RefCell};
    use std::{vec, vec::Vec};

    const BASE: u64 = 0x1_fed4_0000;
    const PARENT: u32 = 0x80000002;
    const CHILD: u32 = 0x80000005;
    const BLOB: &[u8] = &[0, 4, 0xab, 0xcd, 0xef, 0x68, 0, 3, 3, 4, 5];

    #[derive(Default)]
    struct MockClock(Cell<u64>);
    impl Clock for MockClock {
        fn now_ns(&self) -> u64 {
            self.0.get()
        }
        fn wait(&self, _: u64) {
            self.0.set(self.0.get() + 100_000_000);
        }
    }

    struct Mock {
        page: RefCell<[u8; 4096]>,
        log: RefCell<Vec<(u32, u32)>>,
        flushed: RefCell<Vec<u32>>,
        secret: Cell<[u8; 32]>,
        stall: Cell<Option<u32>>,
        malformed: Cell<bool>,
    }

    impl Mock {
        fn new() -> Self {
            let m = Self {
                page: RefCell::new([0; 4096]),
                log: RefCell::default(),
                flushed: RefCell::default(),
                secret: Cell::new([0; 32]),
                stall: Cell::new(None),
                malformed: Cell::new(false),
            };
            for (off, value) in [(LOC_STATE, 128), (INTF_ID, 1), (CMD_SIZE, 1024), (RSP_SIZE, 1024)] {
                m.reg(off, value);
            }
            m.w64(CMD_ADDR, BASE + 0x100);
            m.w64(RSP_ADDR, BASE + 0x800);
            m
        }

        fn reg(&self, off: u32, v: u32) {
            self.page.borrow_mut()[off as usize..off as usize + 4].copy_from_slice(&v.to_le_bytes());
        }

        fn answer(&self, cmd: &[u8]) -> Vec<u8> {
            let cc = u32::from_be_bytes(cmd[6..10].try_into().unwrap());
            let session = matches!(cc, 0x131 | 0x153 | 0x157 | 0x15e);
            assert_eq!(u32::from_be_bytes(cmd[2..6].try_into().unwrap()) as usize, cmd.len());
            assert_eq!(&cmd[..2], &[0x80, if session { 2 } else { 1 }]);
            if session {
                let handle = match cc {
                    0x131 => 0x40000001,
                    0x15e => CHILD,
                    _ => PARENT,
                };
                assert_eq!(&cmd[10..14], &handle.to_be_bytes());
                assert_eq!(&cmd[14..27], &[0, 0, 0, 9, 0x40, 0, 0, 9, 0, 0, 0, 0, 0]);
            }
            let mut params = Vec::new();
            let mut handles = Vec::new();
            let mut rc = 0u32;
            let evidence = [0, 1, 1, 0, 1, 2, 0x80, 0x21, 0x40, 0, 0, 1, 0, 1, 3];
            let mut name = vec![0, 34, 0, 0x0b];
            name.resize(36, 0x57);
            match cc {
                0x144 => {
                    assert_eq!(&cmd[10..], &[0, 0]);
                    rc = 0x100;
                }
                0x143 => assert_eq!(&cmd[10..], &[1]),
                0x17b => {
                    let want = u16::from_be_bytes(cmd[10..].try_into().unwrap());
                    let count = want.min(13);
                    params.extend_from_slice(&count.to_be_bytes());
                    params.resize(2 + count as usize, 0x42);
                }
                0x131 => {
                    let expected = crate::aead::tests::hex::<40>(concat!(
                        "000400000000",
                        "001a0023000b000300720000",
                        "00060080004300100003001000000000",
                        "000000000000"
                    ));
                    assert_eq!(&cmd[27..], &expected);
                    handles.extend_from_slice(&PARENT.to_be_bytes());
                    params.extend_from_slice(&[0, 2, 0, 0x23]);
                    params.extend_from_slice(&evidence);
                    params.extend_from_slice(&name);
                }
                0x153 => {
                    assert_eq!(&cmd[27..33], &[0, 36, 0, 0, 0, 32]);
                    self.secret.set(cmd[33..65].try_into().unwrap());
                    assert_eq!(
                        &cmd[65..],
                        &crate::aead::tests::hex::<22>("000e0008000b00000052000000100000000000000000")
                    );
                    params.extend_from_slice(BLOB);
                    params.extend_from_slice(&evidence);
                }
                0x157 => {
                    assert_eq!(&cmd[27..], BLOB);
                    handles.extend_from_slice(&CHILD.to_be_bytes());
                    params.extend_from_slice(&name);
                }
                0x15e => {
                    assert_eq!(cmd.len(), 27);
                    params.extend_from_slice(&[0, if self.malformed.get() { 33 } else { 32 }]);
                    params.extend_from_slice(&self.secret.get());
                }
                0x165 => {
                    self.flushed.borrow_mut().push(u32::from_be_bytes(cmd[10..].try_into().unwrap()));
                }
                _ => panic!("unexpected command {cc:x}"),
            }
            let mut response = vec![0x80, if session { 2 } else { 1 }, 0, 0, 0, 0];
            response.extend_from_slice(&rc.to_be_bytes());
            response.extend(handles);
            if session {
                response.extend_from_slice(&(params.len() as u32).to_be_bytes());
            }
            response.extend(params);
            if session {
                response.extend([0, 0, 1, 0, 0]);
            }
            let size = response.len() as u32;
            response[2..6].copy_from_slice(&size.to_be_bytes());
            response
        }
    }

    impl Mmio for Mock {
        fn r8(&self, off: u32) -> u8 {
            self.page.borrow()[off as usize]
        }
        fn r16(&self, _: u32) -> u16 {
            unreachable!()
        }
        fn r32(&self, off: u32) -> u32 {
            u32::from_le_bytes(self.page.borrow()[off as usize..off as usize + 4].try_into().unwrap())
        }
        fn w8(&self, off: u32, v: u8) {
            assert_eq!(self.r32(LOC_STS), 1);
            assert_eq!(self.r32(CTRL_START), 0);
            self.page.borrow_mut()[off as usize] = v;
        }
        fn w16(&self, _: u32, _: u16) {
            unreachable!()
        }
        fn w32(&self, off: u32, v: u32) {
            self.log.borrow_mut().push((off, v));
            self.reg(off, v);
            if self.stall.get() == Some(off) {
                return;
            }
            match (off, v) {
                (LOC_CTRL, 1) => {
                    self.reg(LOC_STS, 1);
                    self.reg(LOC_STATE, 130);
                }
                (LOC_CTRL, 2) => {
                    self.reg(LOC_STS, 0);
                    self.reg(LOC_STATE, 128);
                }
                (CTRL_REQ, _) => {
                    self.reg(CTRL_REQ, 0);
                    self.reg(CTRL_STS, if v == 2 { 2 } else { 0 });
                }
                (CTRL_CANCEL, 1) => self.reg(CTRL_START, 0),
                (CTRL_START, 1) => {
                    let page = self.page.borrow();
                    let n = u32::from_be_bytes(page[0x102..0x106].try_into().unwrap()) as usize;
                    let response = self.answer(&page[0x100..0x100 + n]);
                    drop(page);
                    self.page.borrow_mut()[0x800..0x800 + response.len()].copy_from_slice(&response);
                    self.reg(CTRL_START, 0);
                }
                _ => {}
            }
        }
    }

    #[test]
    fn tpm2_acpi_parser_and_crb_state_machine_mock() {
        let mut table = [0; 52];
        table[..4].copy_from_slice(b"TPM2");
        table[4..8].copy_from_slice(&52u32.to_le_bytes());
        let addr = TPM_CRB_DEFAULT_BASE + TPM_CRB_CTRL_AREA_OFF;
        table[40..48].copy_from_slice(&addr.to_le_bytes());
        table[48..].copy_from_slice(&7u32.to_le_bytes());
        table[9] = checksum8(&table).wrapping_neg();
        assert_eq!(parse_tpm2_acpi_table(&table), Some(Tpm2AcpiInfo { control_area_phys: addr, start_method: 7 }));
        assert_eq!(parse_tpm2_acpi_table(&table[..51]), None);
        table[9] ^= 1;
        assert_eq!(parse_tpm2_acpi_table(&table), None);

        let m = Mock::new();
        assert_eq!(Tpm2Crb::probe(&m, BASE + 1).err(), Some(HalError::UnalignedAddress));
        for (reg, value) in [(INTF_ID, u32::MAX), (INTF_ID, 2), (LOC_STATE, 0)] {
            let before = m.r32(reg);
            m.reg(reg, value);
            assert_eq!(Tpm2Crb::probe(&m, BASE).err(), Some(HalError::NotFound));
            m.reg(reg, before);
        }
        for (reg, cap) in [(CMD_ADDR, CMD_SIZE), (RSP_ADDR, RSP_SIZE)] {
            for (phys, size, err) in [
                (BASE, 9, HalError::InvalidArg),
                (BASE - 1, 10, HalError::NotMapped),
                (BASE + 127, 10, HalError::InvalidArg),
                (BASE + 4096 - 9, 10, HalError::NotMapped),
                (u64::MAX, 10, HalError::NotMapped),
            ] {
                m.w64(reg, phys);
                m.reg(cap, size);
                assert_eq!(Tpm2Crb::probe(&m, BASE).err(), Some(err));
            }
            m.w64(reg, BASE + 4096 - 10);
            m.reg(cap, 10);
            assert!(Tpm2Crb::probe(&m, BASE).is_ok());
            m.w64(reg, BASE + if reg == CMD_ADDR { 0x100 } else { 0x800 });
            m.reg(cap, 1024);
        }
        m.w64(CMD_ADDR, u64::MAX);
        assert_eq!(Tpm2Crb::probe(&m, 0).err(), Some(HalError::NotMapped));
        m.w64(CMD_ADDR, BASE + 0x100);

        let mut crb = Tpm2Crb::probe(&m, BASE).unwrap();
        let clock = MockClock::default();
        let mut tx = |cmd: &[u8], rsp: &mut [u8]| crb.transceive(cmd, rsp, &clock);
        tpm2_startup_and_selftest(&mut tx).unwrap();
        let mut rng = [0; 80];
        assert_eq!(tpm2_get_random(&mut tx, &mut rng), Ok(80));
        assert_eq!(rng, [0x42; 80]);
        let parent = tpm2_create_srk(&mut tx).unwrap();
        let mut blob = [0; 512];
        let n = tpm2_seal_dek(&mut tx, parent, &[0x19; 32], &mut blob).unwrap();
        assert_eq!(&blob[..n], BLOB);
        let mut malformed = blob;
        malformed[0] = 2;
        assert!(tpm2_unseal_dek(&mut tx, parent, &malformed[..n]).is_err());
        assert_eq!(tpm2_unseal_dek(&mut tx, parent, &blob[..n]), Ok([0x19; 32]));
        m.malformed.set(true);
        assert_eq!(tpm2_unseal_dek(&mut tx, parent, &blob[..n]), Err(HalError::Corrupt));
        tpm2_flush_context(&mut tx, parent).unwrap();
        assert_eq!(*m.flushed.borrow(), [CHILD, CHILD, PARENT]);
        for stage in [LOC_CTRL, CTRL_REQ, CTRL_START] {
            m.stall.set(Some(stage));
            assert_eq!(tpm2_startup_and_selftest(&mut tx), Err(HalError::Io));
        }
        assert!(m.log.borrow().contains(&(CTRL_CANCEL, 1)));
        assert_eq!(m.log.borrow().last(), Some(&(LOC_CTRL, 2)));
        m.stall.set(None);
        assert!(tpm2_startup_and_selftest(&mut tx).is_ok());
    }
}
