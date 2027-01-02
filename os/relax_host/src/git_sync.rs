//! Live incremental `git fetch` orchestration for MakepadOS `relax_host`.
//!
//! Fetches thin delta packs over Smart HTTP v1/v2 using `makepad_git::http_sync`, verifies every
//! SHA-1 trailer and resolved OID against `MKPGIT01` + prior overlay packs without exploding into
//! loose files, persists the verified thin pack as an `EXTENT_KIND_GIT_PACK` overlay extent in
//! `makepad-store` using strict crash-consistent ordering:
//!
//!   1. Write & flush new overlay pack extent (`STORE_EXTENT_ID_GIT_DELTA_BASE + next_seq`, unreferenced).
//!   2. Atomically CoW-commit `/git/packs/manifest.bin`.
//!   3. Atomically CoW-commit `/git/shallow`, then `/git/refs/remotes/origin/<branch>` +
//!      `/git/refs/heads/<branch>` (+ `/git/HEAD`).
//!   4. Invoke `reload_git_mount()` to swap `GitTreeMount` and receive the exact `changed_paths`
//!      for Relax / live kernel rebuilds.

use makepad_git::http_sync::{
    build_info_refs_request, build_upload_pack_request_with_options, build_v2_fetch_request,
    extract_pack_from_response, import_thin_pack_as_overlay, parse_info_refs_response, parse_negotiation,
    GitHttpMethod, GitHttpRequest, GitHttpResponse, UploadPackOptions,
};
use makepad_git::object::ObjectKind;
use makepad_git::oid::ObjectId;
use makepad_git::pack::{
    apply_delta_bytes, build_pack_and_index, PackBuildOptions, PackInputObject, VerifiedOverlayPack,
};
use makepad_os_core::store::{
    decode_overlay_manifest_count, decode_overlay_manifest_entry, encode_overlay_manifest,
    git_delta_extent_id, git_pack_extent_layout, overlay_manifest_len, GitPackExtentHeader,
    OverlayPackEntry, GIT_EXTENT_FLAG_THIN_OVERLAY, GIT_PACK_HEADER_LEN, STORE_BLOCK_SIZE,
    STORE_EXTENT_ID_GIT_DELTA_BASE, STORE_EXTENT_ID_GIT_PACK,
};
use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

pub const GIT_HEAD_KEY: &[u8] = b"/git/HEAD";
pub const GIT_SHALLOW_KEY: &[u8] = b"/git/shallow";
pub const GIT_MANIFEST_KEY: &[u8] = b"/git/packs/manifest.bin";

#[derive(Clone, Debug)]
pub struct GitSyncConfig {
    pub remote_url: String,
    pub branch: String,
    pub prefer_v2: bool,
    pub filter: Option<String>,
    pub gc_max_overlays: usize,
    pub gc_max_overlay_bytes: u64,
}

impl GitSyncConfig {
    pub fn new(remote_url: impl Into<String>, branch: impl Into<String>) -> Self {
        Self {
            remote_url: remote_url.into(),
            branch: branch.into(),
            prefer_v2: false,
            filter: None,
            gc_max_overlays: 16,
            gc_max_overlay_bytes: 8 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitSyncOutcome {
    pub old_head: ObjectId,
    pub new_head: ObjectId,
    pub up_to_date: bool,
    pub wire_bytes: usize,
    pub pack_bytes: usize,
    pub idx_bytes: usize,
    pub overlay_extent_id: Option<u64>,
    pub changed_paths: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum GitSyncError {
    Store(String),
    Transport(String),
    Git(String),
    Corrupt(String),
    Reload(String),
}

impl fmt::Display for GitSyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(s) => write!(f, "store error: {s}"),
            Self::Transport(s) => write!(f, "http transport error: {s}"),
            Self::Git(s) => write!(f, "git protocol/pack error: {s}"),
            Self::Corrupt(s) => write!(f, "corrupt git store state: {s}"),
            Self::Reload(s) => write!(f, "git mount reload error: {s}"),
        }
    }
}

impl std::error::Error for GitSyncError {}

/// HTTP transport abstraction (plain HTTP over LAN TCP or TLS 1.3 via `std_shim/src/net_sock.rs`).
pub trait GitSyncTransport {
    fn send(&mut self, req: &GitHttpRequest) -> Result<GitHttpResponse, String>;
}

/// Persistent `makepad-store` + VFS reload abstraction.
pub trait GitSyncStore {
    fn kv_get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, String>;
    fn kv_put(&mut self, key: &[u8], value: &[u8]) -> Result<(), String>;
    /// Returns `Some((start_lba, block_count, byte_len))` if extent `id` exists.
    fn extent_find(&mut self, id: u64) -> Result<Option<(u64, u64, u64)>, String>;
    /// Reads `[byte_off..byte_off+byte_len]` from an extent starting at `start_lba`.
    fn extent_read(&mut self, start_lba: u64, byte_off: u64, byte_len: usize) -> Result<Vec<u8>, String>;
    /// Allocates extent `id` (`EXTENT_KIND_GIT_PACK`), writes block-padded `image`, flushes, and
    /// returns its `start_lba`.
    fn extent_write_new(&mut self, id: u64, image: &[u8], byte_len: u64) -> Result<u64, String>;
    fn extent_free(&mut self, id: u64) -> Result<(), String>;
    /// Atomically reloads `GitTreeMount` and returns the list of changed repo-relative paths.
    fn reload_mount(&mut self) -> Result<Vec<String>, String>;
}

/// Minimal HTTP/1.1 client over `std::net::TcpStream` for LAN `http://<host>:<port>/...` loops.
pub struct PlainHttpTransport {
    pub timeout: Duration,
}

impl Default for PlainHttpTransport {
    fn default() -> Self {
        Self { timeout: Duration::from_secs(30) }
    }
}

impl GitSyncTransport for PlainHttpTransport {
    fn send(&mut self, req: &GitHttpRequest) -> Result<GitHttpResponse, String> {
        let rest = req
            .url
            .strip_prefix("http://")
            .ok_or_else(|| format!("PlainHttpTransport only supports http:// URLs, got {}", req.url))?;
        let (host_port, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let addr = if host_port.contains(':') {
            host_port.to_string()
        } else {
            format!("{host_port}:80")
        };
        let mut stream = TcpStream::connect(&addr).map_err(|e| format!("connect {addr}: {e}"))?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));

        let method = match req.method {
            GitHttpMethod::Get => "GET",
            GitHttpMethod::Post => "POST",
        };
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host_port}\r\n");
        for (k, v) in &req.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", req.body.len()));
        stream.write_all(head.as_bytes()).map_err(|e| format!("write headers: {e}"))?;
        if !req.body.is_empty() {
            stream.write_all(&req.body).map_err(|e| format!("write body: {e}"))?;
        }
        stream.flush().map_err(|e| format!("flush: {e}"))?;

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).map_err(|e| format!("read response: {e}"))?;
        let sep = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| "malformed HTTP response (missing CRLFCRLF)".to_string())?;
        let head_str = std::str::from_utf8(&raw[..sep]).map_err(|_| "non-UTF8 HTTP headers")?;
        let mut lines = head_str.lines();
        let status_line = lines.next().ok_or("empty HTTP status line")?;
        let status_code = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| format!("invalid HTTP status `{status_line}`"))?;
        let mut headers = Vec::new();
        let mut chunked = false;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let (k, v) = (k.trim().to_string(), v.trim().to_string());
                if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                    chunked = true;
                }
                headers.push((k, v));
            }
        }
        let body = if chunked {
            decode_chunked(&raw[sep + 4..])?
        } else {
            raw[sep + 4..].to_vec()
        };
        Ok(GitHttpResponse { status_code, headers, body })
    }
}

fn decode_chunked(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let crlf = raw[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("truncated HTTP chunk size")?
            + pos;
        let line = std::str::from_utf8(&raw[pos..crlf]).map_err(|_| "bad chunk size")?;
        let hex = line.split(';').next().unwrap_or("").trim();
        let sz = usize::from_str_radix(hex, 16).map_err(|_| format!("bad chunk hex `{hex}`"))?;
        pos = crlf + 2;
        if sz == 0 {
            break;
        }
        if pos + sz + 2 > raw.len() {
            return Err("truncated HTTP chunk payload".into());
        }
        out.extend_from_slice(&raw[pos..pos + sz]);
        pos += sz + 2;
    }
    Ok(out)
}

/// Lightweight parsed `.idx` v2 + extent coordinates for looking up base objects across `MKPGIT01`
/// and prior overlays when verifying an incoming thin pack.
struct MountedExtentPack {
    start_lba: u64,
    pack_offset: u64,
    pack_len: u64,
    oids: Vec<ObjectId>,
    offsets: Vec<u64>,
    sorted_offsets: Vec<u64>,
    fanout: [u32; 256],
}

impl MountedExtentPack {
    fn load(store: &mut dyn GitSyncStore, extent_id: u64) -> Result<(Self, GitPackExtentHeader), GitSyncError> {
        let (start_lba, _blocks, byte_len) = store
            .extent_find(extent_id)
            .map_err(GitSyncError::Store)?
            .ok_or_else(|| GitSyncError::Corrupt(format!("extent {extent_id:#x} not found")))?;
        let head = store
            .extent_read(start_lba, 0, GIT_PACK_HEADER_LEN)
            .map_err(GitSyncError::Store)?;
        let hdr = GitPackExtentHeader::decode(&head, byte_len)
            .map_err(|e| GitSyncError::Corrupt(format!("extent {extent_id:#x} header: {e:?}")))?;
        let idx_bytes = store
            .extent_read(start_lba, hdr.idx_offset, hdr.idx_len as usize)
            .map_err(GitSyncError::Store)?;
        let (fanout, oids, offsets, sorted_offsets) = parse_idx_v2(&idx_bytes)?;
        Ok((
            Self {
                start_lba,
                pack_offset: hdr.pack_offset,
                pack_len: hdr.pack_len,
                oids,
                offsets,
                sorted_offsets,
                fanout,
            },
            hdr,
        ))
    }

    fn find_offset(&self, oid: &ObjectId) -> Option<u64> {
        let b0 = usize::from(oid.as_bytes()[0]);
        let start = if b0 == 0 { 0 } else { self.fanout[b0 - 1] as usize };
        let end = self.fanout[b0] as usize;
        self.oids[start..end]
            .binary_search_by(|probe| probe.as_bytes().cmp(oid.as_bytes()))
            .ok()
            .map(|i| self.offsets[start + i])
    }

    fn entry_end(&self, offset: u64) -> u64 {
        let next = self.sorted_offsets.partition_point(|&o| o <= offset);
        self.sorted_offsets
            .get(next)
            .copied()
            .unwrap_or_else(|| self.pack_len.saturating_sub(20))
    }
}

fn parse_idx_v2(data: &[u8]) -> Result<([u32; 256], Vec<ObjectId>, Vec<u64>, Vec<u64>), GitSyncError> {
    if data.len() < 1072 || data[0..4] != [0xff, 0x74, 0x4f, 0x63] {
        return Err(GitSyncError::Corrupt("invalid .idx v2 magic".into()));
    }
    let ver = u32::from_be_bytes(data[4..8].try_into().unwrap());
    if ver != 2 {
        return Err(GitSyncError::Corrupt(format!("unsupported .idx version {ver}")));
    }
    let mut fanout = [0u32; 256];
    for i in 0..256 {
        let at = 8 + i * 4;
        fanout[i] = u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
    }
    let count = fanout[255] as usize;
    let oid_start = 8 + 1024;
    let crc_start = oid_start + count * 20;
    let off_start = crc_start + count * 4;
    let large_start = off_start + count * 4;
    if large_start + 40 > data.len() {
        return Err(GitSyncError::Corrupt("truncated .idx v2".into()));
    }
    let oids: Vec<ObjectId> = data[oid_start..crc_start]
        .chunks_exact(20)
        .map(|c| ObjectId::from_bytes(c.try_into().unwrap()))
        .collect();
    let mut offsets = Vec::with_capacity(count);
    for i in 0..count {
        let at = off_start + i * 4;
        let raw = u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
        if raw & 0x8000_0000 != 0 {
            let li = (raw & 0x7fff_ffff) as usize;
            let lat = large_start + li * 8;
            if lat + 8 > data.len() - 40 {
                return Err(GitSyncError::Corrupt("truncated large offset table".into()));
            }
            offsets.push(u64::from_be_bytes(data[lat..lat + 8].try_into().unwrap()));
        } else {
            offsets.push(u64::from(raw));
        }
    }
    let mut sorted = offsets.clone();
    sorted.sort_unstable();
    Ok((fanout, oids, offsets, sorted))
}

fn read_object_from_mounted_packs(
    store: &mut dyn GitSyncStore,
    packs: &[MountedExtentPack],
    oid: &ObjectId,
    cache: &mut HashMap<ObjectId, (ObjectKind, Vec<u8>)>,
) -> Option<(ObjectKind, Vec<u8>)> {
    if let Some(hit) = cache.get(oid) {
        return Some(hit.clone());
    }
    let find_any = |target: &ObjectId| -> Option<(usize, u64)> {
        packs.iter().enumerate().find_map(|(i, p)| p.find_offset(target).map(|o| (i, o)))
    };
    let mut cur = find_any(oid)?;
    let mut chain: Vec<(usize, u64)> = Vec::new();

    let (kind, mut data) = loop {
        if chain.len() > 256 {
            return None;
        }
        let pack = &packs[cur.0];
        let end = pack.entry_end(cur.1);
        let len = usize::try_from(end.checked_sub(cur.1)?).ok()?;
        let raw = store.extent_read(pack.start_lba, pack.pack_offset + cur.1, len).ok()?;
        let (type_num, size, mut pos) = parse_pack_header(&raw)?;
        match type_num {
            1..=4 => {
                let kind = ObjectKind::from_type_num(type_num).ok()?;
                let mut out = vec![0u8; size];
                let (_, written) = makepad_fast_inflate::zlib_decompress(&raw[pos..], &mut out).ok()?;
                out.truncate(written);
                break (kind, out);
            }
            6 => {
                let dist = parse_ofs_dist(&raw, &mut pos)?;
                let base_off = cur.1.checked_sub(dist)?;
                chain.push(cur);
                cur = (cur.0, base_off);
            }
            7 => {
                let base_oid = ObjectId::from_slice(raw.get(pos..pos + 20)?).ok()?;
                chain.push(cur);
                if let Some(hit) = cache.get(&base_oid) {
                    break hit.clone();
                }
                cur = find_any(&base_oid)?;
            }
            _ => return None,
        }
    };

    while let Some((pi, off)) = chain.pop() {
        let pack = &packs[pi];
        let end = pack.entry_end(off);
        let len = usize::try_from(end.checked_sub(off)?).ok()?;
        let raw = store.extent_read(pack.start_lba, pack.pack_offset + off, len).ok()?;
        let (type_num, size, mut pos) = parse_pack_header(&raw)?;
        if type_num == 6 {
            let _ = parse_ofs_dist(&raw, &mut pos)?;
        } else if type_num == 7 {
            pos += 20;
        }
        let mut delta = vec![0u8; size];
        let (_, written) = makepad_fast_inflate::zlib_decompress(&raw[pos..], &mut delta).ok()?;
        delta.truncate(written);
        data = apply_delta_bytes(&data, &delta).ok()?;
    }

    cache.insert(*oid, (kind, data.clone()));
    Some((kind, data))
}

fn parse_pack_header(raw: &[u8]) -> Option<(u8, usize, usize)> {
    let first = *raw.first()?;
    let kind = (first >> 4) & 7;
    let mut size = usize::from(first & 0x0f);
    let mut pos = 1usize;
    let mut b = first;
    let mut shift = 4usize;
    while b & 0x80 != 0 {
        b = *raw.get(pos)?;
        pos += 1;
        size |= usize::from(b & 0x7f) << shift;
        shift += 7;
    }
    Some((kind, size, pos))
}

fn parse_ofs_dist(raw: &[u8], pos: &mut usize) -> Option<u64> {
    let mut b = *raw.get(*pos)?;
    *pos += 1;
    let mut dist = u64::from(b & 0x7f);
    while b & 0x80 != 0 {
        b = *raw.get(*pos)?;
        *pos += 1;
        dist = ((dist + 1) << 7) | u64::from(b & 0x7f);
    }
    Some(dist)
}

fn load_overlay_manifest(store: &mut dyn GitSyncStore) -> Result<Vec<OverlayPackEntry>, GitSyncError> {
    let Some(bytes) = store.kv_get(GIT_MANIFEST_KEY).map_err(GitSyncError::Store)? else {
        return Ok(Vec::new());
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let count = decode_overlay_manifest_count(&bytes)
        .map_err(|e| GitSyncError::Corrupt(format!("overlay manifest header: {e:?}")))?;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        out.push(
            decode_overlay_manifest_entry(&bytes, i)
                .map_err(|e| GitSyncError::Corrupt(format!("overlay manifest entry {i}: {e:?}")))?,
        );
    }
    Ok(out)
}

fn resolve_local_head(
    store: &mut dyn GitSyncStore,
    fallback: ObjectId,
    branch: &str,
) -> Result<ObjectId, GitSyncError> {
    let ref_key = if branch.starts_with("refs/") {
        format!("/git/{branch}")
    } else {
        format!("/git/refs/heads/{branch}")
    };
    if let Some(bytes) = store.kv_get(ref_key.as_bytes()).map_err(GitSyncError::Store)? {
        if let Ok(hex) = std::str::from_utf8(&bytes) {
            if let Ok(oid) = ObjectId::from_hex(hex.trim()) {
                return Ok(oid);
            }
        }
    }
    if let Some(head_bytes) = store.kv_get(GIT_HEAD_KEY).map_err(GitSyncError::Store)? {
        if let Ok(s) = std::str::from_utf8(&head_bytes) {
            let trimmed = s.trim();
            if let Ok(oid) = ObjectId::from_hex(trimmed) {
                return Ok(oid);
            }
            if let Some(sym) = trimmed.strip_prefix("ref:") {
                let k = format!("/git/{}", sym.trim());
                if let Some(rv) = store.kv_get(k.as_bytes()).map_err(GitSyncError::Store)? {
                    if let Ok(hex) = std::str::from_utf8(&rv) {
                        if let Ok(oid) = ObjectId::from_hex(hex.trim()) {
                            return Ok(oid);
                        }
                    }
                }
            }
        }
    }
    Ok(fallback)
}

/// The commits the store holds without their parents: the base pack's, and those fetched since.
/// Of the latter only the local head's matters once it is one itself: no other is offered.
fn load_shallow_oids(store: &mut dyn GitSyncStore, base_head: ObjectId, local_head: ObjectId) -> Result<Vec<ObjectId>, GitSyncError> {
    let mut out = vec![base_head];
    if let Some(bytes) = store.kv_get(GIT_SHALLOW_KEY).map_err(GitSyncError::Store)? {
        if let Ok(text) = std::str::from_utf8(&bytes) {
            for line in text.lines() {
                if let Ok(oid) = ObjectId::from_hex(line.trim()) {
                    if !out.contains(&oid) { out.push(oid); }
                }
            }
        }
    }
    if out.contains(&local_head) { out.retain(|oid| *oid == base_head || *oid == local_head); }
    Ok(out)
}

fn build_overlay_extent_image(
    head_commit: ObjectId,
    root_tree: ObjectId,
    branch_ref: &str,
    verified: &VerifiedOverlayPack,
) -> Result<(Vec<u8>, u64, u64), GitSyncError> {
    let (pack_off, idx_off, total_len) =
        git_pack_extent_layout(verified.pack.len() as u64, verified.idx.len() as u64)
            .map_err(|e| GitSyncError::Corrupt(format!("overlay layout: {e:?}")))?;
    let hdr_branch = if branch_ref.len() <= 40 { branch_ref } else { "refs/heads/main" };
    let hdr = GitPackExtentHeader::new(
        *head_commit.as_bytes(),
        *root_tree.as_bytes(),
        GIT_EXTENT_FLAG_THIN_OVERLAY,
        verified.pack.len() as u64,
        verified.idx.len() as u64,
        hdr_branch,
    )
    .map_err(|e| GitSyncError::Corrupt(format!("overlay header: {e:?}")))?;
    let mut img = vec![0u8; (total_len as usize).next_multiple_of(STORE_BLOCK_SIZE)];
    hdr.encode(&mut img[..GIT_PACK_HEADER_LEN])
        .map_err(|e| GitSyncError::Corrupt(format!("encode overlay header: {e:?}")))?;
    img[pack_off as usize..pack_off as usize + verified.pack.len()].copy_from_slice(&verified.pack);
    img[idx_off as usize..idx_off as usize + verified.idx.len()].copy_from_slice(&verified.idx);
    Ok((img, idx_off, total_len))
}

/// Orchestrates an incremental shallow thin-pack `git fetch` from `cfg.remote_url`, verifies and
/// persists the overlay extent in crash-consistent order, commits the ref, and reloads `GitTreeMount`.
pub fn fetch_and_apply_overlay(
    store: &mut dyn GitSyncStore,
    transport: &mut dyn GitSyncTransport,
    cfg: &GitSyncConfig,
) -> Result<GitSyncOutcome, GitSyncError> {
    let (base_pack, base_hdr) = MountedExtentPack::load(store, STORE_EXTENT_ID_GIT_PACK)?;
    let base_head = ObjectId::from_bytes(base_hdr.head_commit_oid);
    let local_head = resolve_local_head(store, base_head, &cfg.branch)?;
    let mut shallow_oids = load_shallow_oids(store, base_head, local_head)?;
    let mut manifest = load_overlay_manifest(store)?;

    let mut mounted_packs = Vec::with_capacity(manifest.len() + 1);
    for entry in manifest.iter().rev() {
        let (p, _) = MountedExtentPack::load(store, entry.extent_id)?;
        mounted_packs.push(p);
    }
    mounted_packs.push(base_pack);

    // 1. Discover remote tip OID & capabilities.
    let info_req = build_info_refs_request(&cfg.remote_url, None);
    let info_resp = transport.send(&info_req).map_err(GitSyncError::Transport)?;
    let remote_head = parse_info_refs_response(&info_resp, Some(&cfg.branch))
        .map_err(|e| GitSyncError::Git(e.to_string()))?;

    if remote_head.oid == local_head {
        return Ok(GitSyncOutcome {
            old_head: local_head,
            new_head: local_head,
            up_to_date: true,
            wire_bytes: 0,
            pack_bytes: 0,
            idx_bytes: 0,
            overlay_extent_id: None,
            changed_paths: Vec::new(),
        });
    }

    // 2. Request the thin delta pack of the tip's tree alone: `shallow` + `have <local_head>`, one
    // commit deep. The commits between, and what only they hold, are no part of a checkout.
    let opts = UploadPackOptions {
        have: vec![local_head],
        shallow: shallow_oids.clone(),
        depth: Some(1),
        filter: cfg.filter.clone(),
        thin_pack: true,
    };
    let fetch_req = if cfg.prefer_v2 {
        build_v2_fetch_request(&cfg.remote_url, &[remote_head.oid], &opts)
    } else {
        build_upload_pack_request_with_options(
            &cfg.remote_url,
            remote_head.oid,
            &remote_head.capabilities,
            &opts,
        )
    }
    .map_err(|e| GitSyncError::Git(e.to_string()))?;
    let fetch_resp = transport.send(&fetch_req).map_err(GitSyncError::Transport)?;
    let wire_bytes = fetch_resp.body.len();
    let pack_bytes = extract_pack_from_response(&fetch_resp)
        .map_err(|e| GitSyncError::Git(e.to_string()))?
        .ok_or_else(|| GitSyncError::Git("server returned no packfile".into()))?;
    let negotiated = parse_negotiation(&fetch_resp).map_err(|e| GitSyncError::Git(e.to_string()))?;

    // 3. Verify thin pack SHA-1 trailer + resolve & hash every object against mounted packs.
    let mut base_cache: HashMap<ObjectId, (ObjectKind, Vec<u8>)> = HashMap::new();
    let verified = import_thin_pack_as_overlay(&pack_bytes, |oid| {
        read_object_from_mounted_packs(store, &mounted_packs, oid, &mut base_cache)
    })
    .map_err(|e| GitSyncError::Git(e.to_string()))?;

    // Extract root tree OID from the fetched commit object for the overlay header.
    let unpacked = makepad_git::http_sync::unpack_pack(&verified.pack, &mut |oid| {
        read_object_from_mounted_packs(store, &mounted_packs, oid, &mut base_cache)
            .map(|(kind, data)| makepad_git::Object { kind, data })
    })
    .map_err(|e| GitSyncError::Git(e.to_string()))?;
    let commit_obj = unpacked
        .iter()
        .find(|(oid, _)| *oid == remote_head.oid)
        .map(|(_, o)| o)
        .ok_or_else(|| GitSyncError::Git("fetched pack does not contain target commit".into()))?;
    let parsed_commit = makepad_git::commit::parse_commit(&commit_obj.data)
        .map_err(|e| GitSyncError::Git(e.to_string()))?;

    let branch_ref = remote_head
        .ref_name
        .unwrap_or_else(|| format!("refs/heads/{}", cfg.branch));

    // 4. Crash-consistency Step A: write & flush overlay pack extent FIRST (still unreferenced).
    let next_seq = manifest
        .iter()
        .map(|e| (e.extent_id.saturating_sub(STORE_EXTENT_ID_GIT_DELTA_BASE)) as u32)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| GitSyncError::Store("overlay sequence overflow".into()))?;
    let overlay_extent_id = git_delta_extent_id(next_seq)
        .map_err(|e| GitSyncError::Store(format!("overlay id: {e:?}")))?;
    let (img, idx_offset, total_len) =
        build_overlay_extent_image(remote_head.oid, parsed_commit.tree, &branch_ref, &verified)?;
    store
        .extent_write_new(overlay_extent_id, &img, total_len)
        .map_err(GitSyncError::Store)?;

    // 5. Crash-consistency Step B: CoW-commit updated `/git/packs/manifest.bin`.
    manifest.push(OverlayPackEntry {
        extent_id: overlay_extent_id,
        pack_sha1: verified.pack_sha1,
        _pad0: [0; 4],
        pack_len: verified.pack.len() as u64,
        idx_offset,
        idx_len: verified.idx.len() as u64,
        obj_count: verified.object_count,
        flags: GIT_EXTENT_FLAG_THIN_OVERLAY,
    });
    let mut manifest_buf = vec![0u8; overlay_manifest_len(manifest.len())];
    encode_overlay_manifest(&manifest, &mut manifest_buf)
        .map_err(|e| GitSyncError::Store(format!("encode manifest: {e:?}")))?;
    store
        .kv_put(GIT_MANIFEST_KEY, &manifest_buf)
        .map_err(GitSyncError::Store)?;

    // 6. Crash-consistency Step C: CoW-commit the shallow boundaries, then the remote & local
    // branch refs + HEAD. The old boundaries stay named: a crash before the refs leaves the old head.
    shallow_oids.retain(|oid| !negotiated.unshallow.contains(oid));
    for oid in negotiated.shallow {
        if !shallow_oids.contains(&oid) { shallow_oids.push(oid); }
    }
    let shallow: String = shallow_oids.iter().map(|oid| format!("{}\n", oid.to_hex())).collect();
    store
        .kv_put(GIT_SHALLOW_KEY, shallow.as_bytes())
        .map_err(GitSyncError::Store)?;
    let tip_hex = format!("{}\n", remote_head.oid.to_hex());
    let short_branch = branch_ref.strip_prefix("refs/heads/").unwrap_or(&cfg.branch);
    let remote_ref_key = format!("/git/refs/remotes/origin/{short_branch}");
    let local_ref_key = format!("/git/{branch_ref}");
    store
        .kv_put(remote_ref_key.as_bytes(), tip_hex.as_bytes())
        .map_err(GitSyncError::Store)?;
    store
        .kv_put(local_ref_key.as_bytes(), tip_hex.as_bytes())
        .map_err(GitSyncError::Store)?;
    store
        .kv_put(GIT_HEAD_KEY, format!("ref: {branch_ref}\n").as_bytes())
        .map_err(GitSyncError::Store)?;

    // 7. Reload `GitTreeMount` atomically and collect changed paths for Relax live reload.
    let changed_paths = store.reload_mount().map_err(GitSyncError::Reload)?;

    // 8. Optional background overlay compaction when thresholds are exceeded.
    let _ = compact_overlays_if_needed(store, cfg);

    Ok(GitSyncOutcome {
        old_head: local_head,
        new_head: remote_head.oid,
        up_to_date: false,
        wire_bytes,
        pack_bytes: verified.pack.len(),
        idx_bytes: verified.idx.len(),
        overlay_extent_id: Some(overlay_extent_id),
        changed_paths,
    })
}

/// Compacts all active overlay packs into one fresh overlay extent when count exceeds
/// `cfg.gc_max_overlays` or total overlay bytes exceed `cfg.gc_max_overlay_bytes`, freeing
/// superseded overlay extents while never touching `MKPGIT01`.
pub fn compact_overlays_if_needed(
    store: &mut dyn GitSyncStore,
    cfg: &GitSyncConfig,
) -> Result<bool, GitSyncError> {
    let manifest = load_overlay_manifest(store)?;
    let total_bytes: u64 = manifest.iter().map(|e| e.pack_len + e.idx_len).sum();
    if manifest.len() <= cfg.gc_max_overlays && total_bytes <= cfg.gc_max_overlay_bytes {
        return Ok(false);
    }

    let (base_pack, base_hdr) = MountedExtentPack::load(store, STORE_EXTENT_ID_GIT_PACK)?;
    let base_head = ObjectId::from_bytes(base_hdr.head_commit_oid);
    let head_oid = resolve_local_head(store, base_head, &cfg.branch)?;

    let mut mounted = Vec::with_capacity(manifest.len() + 1);
    for entry in manifest.iter().rev() {
        let (p, _) = MountedExtentPack::load(store, entry.extent_id)?;
        mounted.push(p);
    }
    mounted.push(base_pack);

    let mut cache: HashMap<ObjectId, (ObjectKind, Vec<u8>)> = HashMap::new();
    let mut merged: HashMap<ObjectId, PackInputObject> = HashMap::new();
    // Collect every unique object across all overlay packs (excluding base pack at last index).
    for pack in &mounted[..manifest.len()] {
        for oid in &pack.oids {
            if merged.contains_key(oid) {
                continue;
            }
            if let Some((kind, data)) = read_object_from_mounted_packs(store, &mounted, oid, &mut cache) {
                merged.insert(*oid, PackInputObject { kind, data, path_hint: None });
            }
        }
    }
    let inputs: Vec<PackInputObject> = merged.into_values().collect();
    let built = build_pack_and_index(&inputs, PackBuildOptions::default())
        .map_err(|e| GitSyncError::Git(e.to_string()))?;

    let head_tree = read_object_from_mounted_packs(store, &mounted, &head_oid, &mut cache)
        .and_then(|(_, data)| makepad_git::commit::parse_commit(&data).ok())
        .map(|c| c.tree)
        .unwrap_or_else(|| ObjectId::from_bytes(base_hdr.root_tree_oid));

    let next_seq = manifest
        .iter()
        .map(|e| (e.extent_id.saturating_sub(STORE_EXTENT_ID_GIT_DELTA_BASE)) as u32)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| GitSyncError::Store("overlay sequence overflow".into()))?;
    let new_ext_id = git_delta_extent_id(next_seq)
        .map_err(|e| GitSyncError::Store(format!("overlay id: {e:?}")))?;
    let verified = VerifiedOverlayPack {
        pack: built.pack,
        idx: built.idx,
        pack_sha1: built.pack_sha1,
        object_count: built.object_count,
        is_thin: false,
        objects: Vec::new(),
    };
    let branch_ref = format!("refs/heads/{}", cfg.branch);
    let (img, idx_offset, total_len) =
        build_overlay_extent_image(head_oid, head_tree, &branch_ref, &verified)?;
    store
        .extent_write_new(new_ext_id, &img, total_len)
        .map_err(GitSyncError::Store)?;

    let new_entry = OverlayPackEntry {
        extent_id: new_ext_id,
        pack_sha1: verified.pack_sha1,
        _pad0: [0; 4],
        pack_len: verified.pack.len() as u64,
        idx_offset,
        idx_len: verified.idx.len() as u64,
        obj_count: verified.object_count,
        flags: GIT_EXTENT_FLAG_THIN_OVERLAY,
    };
    let mut manifest_buf = vec![0u8; overlay_manifest_len(1)];
    encode_overlay_manifest(&[new_entry], &mut manifest_buf)
        .map_err(|e| GitSyncError::Store(format!("encode compacted manifest: {e:?}")))?;
    store
        .kv_put(GIT_MANIFEST_KEY, &manifest_buf)
        .map_err(GitSyncError::Store)?;
    let _ = store.reload_mount().map_err(GitSyncError::Reload)?;

    // Free old superseded overlay extents now that the compacted manifest is live.
    for old in &manifest {
        let _ = store.extent_free(old.extent_id);
    }
    Ok(true)
}
