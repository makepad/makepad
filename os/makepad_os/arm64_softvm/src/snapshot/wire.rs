use super::{codec::{Reader, Wire}, *};
use makepad_os_core::arm64::hmac_sha256;

const HEADER: usize = 96;
const TAG: usize = 32;
const LZ4: u32 = 1;
const AUTH: u32 = 2;
const TEMPLATE: u32 = 1;
const CHECKPOINT: u32 = 2;

fn equal_tag(left: &[u8; 32], right: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 { diff |= left[i] ^ right[i]; }
    core::hint::black_box(diff) == 0
}

fn encode(s: &TemplateSnapshot, cp: Option<&SessionCheckpoint>, key: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"MKPSVM02");
    [2, if cp.is_some() { CHECKPOINT } else { TEMPLATE }, AUTH | LZ4, 0].put(&mut out);
    [s.ram_base, s.config.ram_bytes, 0, 0, 0].put(&mut out);
    out.extend_from_slice(&s.image_binding_hash);
    debug_assert_eq!(out.len(), HEADER);
    codec::put_state(s, &mut out);
    if let Some(cp) = cp {
        cp.fuse_state.put(&mut out);
        out.extend_from_slice(&cp.overlay_snapshot_id);
    }
    let page_start = out.len();
    let count = pages::write_pages(&s.ram_pages, &mut out);
    let extent = (out.len() - page_start) as u64;
    out[40..48].copy_from_slice(&((page_start - HEADER) as u64).to_le_bytes());
    out[48..56].copy_from_slice(&count.to_le_bytes());
    out[56..64].copy_from_slice(&extent.to_le_bytes());
    let tag = hmac_sha256(key, &out);
    out.extend_from_slice(&tag);
    out
}

type Decoded = (TemplateSnapshot, Option<(FuseServerState, [u8; 32])>);

fn decode(bytes: &[u8], key: &[u8; 32], image: &[u8; 32], kind: u32) -> Result<Decoded> {
    if bytes.len() < HEADER + TAG { return Err(invalid("truncated snapshot")); }
    let (signed, tag) = bytes.split_at(bytes.len() - TAG);
    if !equal_tag(&hmac_sha256(key, signed), tag.try_into().unwrap()) { return Err(invalid("snapshot HMAC")); }

    let mut r = Reader(signed);
    if r.take(8)? != b"MKPSVM02" || u32::get(&mut r)? != 2 || u32::get(&mut r)? != kind {
        return Err(invalid("magic, version or kind"));
    }
    let flags = u32::get(&mut r)?;
    if flags & AUTH == 0 || flags & !(AUTH | LZ4) != 0 || u32::get(&mut r)? != 0 { return Err(invalid("header flags")); }
    let [base, ram_bytes, state_len, count, extent] = <[u64; 5]>::get(&mut r)?;
    let hash = <[u8; 32]>::get(&mut r)?;
    if !equal_tag(image, &hash) { return Err(invalid("image mismatch")); }
    if base != RAM_BASE || !(RAM_MIN..=RAM_MAX).contains(&ram_bytes) || ram_bytes % PAGE_SIZE != 0
        || state_len.checked_add(extent) != Some(r.0.len() as u64) {
        return Err(invalid("header extent"));
    }
    let mut state = Reader(r.take(usize::try_from(state_len).map_err(|_| invalid("state length"))?)?);
    let mut snap = codec::get_state(&mut state, hash, kind == CHECKPOINT)?;
    if snap.config.ram_bytes != ram_bytes { return Err(invalid("RAM length mismatch")); }
    let session = if kind == CHECKPOINT {
        let fuse = FuseServerState::get(&mut state)?;
        codec::check_fuse(&fuse)?;
        Some((fuse, Wire::get(&mut state)?))
    } else { None };
    if !state.0.is_empty() { return Err(invalid("trailing state")); }
    snap.restore_cpu()?;
    let mut bus = snap.restore_board()?;
    snap.ram_pages = pages::read_pages(r.0, snap.valid_pages, count, flags & LZ4 != 0)?;
    // Both transports validate ring spans and indices against the actual
    // restored pages. Open-inode counts need the bound overlay at resume.
    let ram = snap.ram()?;
    snap.restore_console(&mut bus, &ram)?;
    bus.virtio_fs.restore_transport(&snap.virtio_fs, &ram)?;
    if let Some((fuse, _)) = &session {
        let live = bus.virtio_fs.is_live();
        if (fuse.mounted && !live) || (live && snap.virtio_fs.notify_pending) {
            return Err(invalid("fuse transport/session mismatch"));
        }
    }
    Ok((snap, session))
}

impl TemplateSnapshot {
    pub fn try_to_bytes_authenticated(&self, host_key: &[u8; 32]) -> Result<Vec<u8>> {
        self.require_template()?;
        Ok(encode(self, None, host_key))
    }
    pub fn to_bytes_authenticated(&self, host_key: &[u8; 32]) -> Vec<u8> {
        self.try_to_bytes_authenticated(host_key).expect("only reusable templates can be exported as templates")
    }
    pub fn from_bytes_authenticated(bytes: &[u8], host_key: &[u8; 32], expected_image_hash: &[u8; 32]) -> Result<Self> {
        Ok(decode(bytes, host_key, expected_image_hash, TEMPLATE)?.0)
    }
}
impl SessionCheckpoint {
    pub fn to_bytes_authenticated(&self, host_key: &[u8; 32]) -> Result<Vec<u8>> {
        if !self.overlay_is_durable { return Err(invalid("base provider lacks durable identity")); }
        Ok(encode(&self.base, Some(self), host_key))
    }
    pub fn from_bytes_authenticated(bytes: &[u8], host_key: &[u8; 32], expected_image_hash: &[u8; 32]) -> Result<Self> {
        let (base, session) = decode(bytes, host_key, expected_image_hash, CHECKPOINT)?;
        let (fuse_state, overlay_snapshot_id) = session.ok_or(invalid("missing session"))?;
        Ok(Self { base, fuse_state, overlay_snapshot_id, overlay_is_durable: true })
    }
}
