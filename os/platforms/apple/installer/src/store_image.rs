#![forbid(unsafe_code)]

use crate::{InstallerError, Result};
use makepad_os_core::{
    lz4_boot::{
        self, Lz4BootHeader, MKPLZ4_BLOCK_ENTRY_LEN, MKPLZ4_COMP_RAW_BIT, MKPLZ4_HEADER_LEN, MKPLZ4_MAGIC,
    },
    ota::Sha256,
    store::{StoreSuperblock, STORE_BLOCK_SIZE},
};
use std::io::{self, Read, Seek, Write};

const MAX_MKPLZ4_STORE_BYTES: u64 = 16 << 30;

pub(super) fn invalid(msg: impl Into<String>) -> InstallerError { InstallerError::InvalidPayload(msg.into()) }

pub(crate) fn check_raw_header(input: &mut impl Read, len: u64) -> Result<()> {
    let mut blocks = [0u8; 2 * STORE_BLOCK_SIZE];
    input.read_exact(&mut blocks).map_err(|_| invalid("truncated Store superblocks"))?;
    if len % STORE_BLOCK_SIZE as u64 != 0 || !blocks.chunks_exact(STORE_BLOCK_SIZE).enumerate().any(|(i, b)| {
        StoreSuperblock::decode(b, i as u64, len / STORE_BLOCK_SIZE as u64).is_some()
    }) {
        return Err(invalid("invalid MakepadOS-Store superblocks or image size"));
    }
    Ok(())
}

enum StoreFormat {
    Raw,
    Lz4Frame(crate::store_frame::Frame),
    Mkplz4(Lz4BootHeader, Vec<u8>),
}

fn detect(input: &mut (impl Read + Seek), len: u64) -> Result<StoreFormat> {
    input.rewind()?;
    let mut magic = [0; 4];
    input.read_exact(&mut magic).map_err(|_| invalid("truncated Store image"))?;
    if magic == crate::store_frame::MAGIC {
        return crate::store_frame::Frame::header(input).map(StoreFormat::Lz4Frame);
    }
    if magic == MKPLZ4_MAGIC[..4] {
        let mut head = [0u8; MKPLZ4_HEADER_LEN];
        head[..4].copy_from_slice(&magic);
        input.read_exact(&mut head[4..]).map_err(|_| invalid("truncated MKPLZ401 header"))?;
        if head[..8] == MKPLZ4_MAGIC {
            let count = u32::from_le_bytes(head[28..32].try_into().unwrap()) as usize;
            let table_end = MKPLZ4_HEADER_LEN
                .checked_add(count.checked_mul(MKPLZ4_BLOCK_ENTRY_LEN).ok_or_else(|| invalid("MKPLZ401 table overflow"))?)
                .ok_or_else(|| invalid("MKPLZ401 table overflow"))?;
            let total_len = usize::try_from(len).map_err(|_| invalid("MKPLZ401 image size overflow"))?;
            if table_end > total_len {
                return Err(invalid("truncated MKPLZ401 block table"));
            }
            let mut prefix = vec![0u8; table_end];
            prefix[..MKPLZ4_HEADER_LEN].copy_from_slice(&head);
            input.read_exact(&mut prefix[MKPLZ4_HEADER_LEN..]).map_err(|_| invalid("truncated MKPLZ401 block table"))?;
            let hdr = lz4_boot::parse_header_prefix(&prefix, total_len, MAX_MKPLZ4_STORE_BYTES)
                .map_err(|e| invalid(format!("invalid MKPLZ401 Store header: {e:?}")))?;
            if hdr.uncompressed_len < 2 * STORE_BLOCK_SIZE as u64 || hdr.uncompressed_len % STORE_BLOCK_SIZE as u64 != 0 {
                return Err(invalid("invalid MKPLZ401 Store image size"));
            }
            return Ok(StoreFormat::Mkplz4(hdr, prefix));
        }
    }
    input.rewind()?;
    Ok(StoreFormat::Raw)
}

fn unpack_mkplz4(
    input: &mut impl Read,
    hdr: &Lz4BootHeader,
    prefix: &[u8],
    capacity: u64,
    output: &mut impl Write,
) -> Result<u64> {
    if hdr.uncompressed_len > capacity {
        return Err(invalid("Store image exceeds the reviewed partition"));
    }
    let mut sha = Sha256::new();
    let mut head_blocks = Vec::with_capacity(2 * STORE_BLOCK_SIZE);
    let mut comp = Vec::new();
    let mut raw = vec![0u8; hdr.block_size as usize];
    let mut written = 0u64;
    for idx in 0..hdr.block_count as usize {
        let off = MKPLZ4_HEADER_LEN + idx * MKPLZ4_BLOCK_ENTRY_LEN;
        let comp_field = u32::from_le_bytes(prefix[off..off + 4].try_into().unwrap());
        let raw_len = u32::from_le_bytes(prefix[off + 4..off + 8].try_into().unwrap()) as usize;
        let expected_crc = u32::from_le_bytes(prefix[off + 8..off + 12].try_into().unwrap());
        let is_raw = (comp_field & MKPLZ4_COMP_RAW_BIT) != 0;
        let comp_len = (comp_field & !MKPLZ4_COMP_RAW_BIT) as usize;
        comp.resize(comp_len, 0);
        input.read_exact(&mut comp).map_err(|_| invalid("truncated MKPLZ401 block data"))?;
        if lz4_boot::crc32_ieee(&comp) != expected_crc {
            return Err(invalid(format!("MKPLZ401 block {idx} CRC mismatch")));
        }
        let dst = &mut raw[..raw_len];
        if is_raw {
            if comp_len != raw_len {
                return Err(invalid(format!("MKPLZ401 raw block {idx} length mismatch")));
            }
            dst.copy_from_slice(&comp);
        } else {
            let decoded = lz4_boot::decompress_lz4_block(&comp, dst)
                .map_err(|()| invalid(format!("corrupt MKPLZ401 block {idx}")))?;
            if decoded != raw_len {
                return Err(invalid(format!("MKPLZ401 block {idx} decoded size mismatch")));
            }
        }
        if head_blocks.len() < 2 * STORE_BLOCK_SIZE {
            let need = (2 * STORE_BLOCK_SIZE - head_blocks.len()).min(raw_len);
            head_blocks.extend_from_slice(&dst[..need]);
        }
        sha.update(dst);
        output.write_all(dst)?;
        written += raw_len as u64;
    }
    if written != hdr.uncompressed_len {
        return Err(invalid("MKPLZ401 unpacked length mismatch"));
    }
    if sha.finalize() != hdr.payload_sha256 {
        return Err(invalid("MKPLZ401 Store SHA-256 mismatch"));
    }
    check_raw_header(&mut io::Cursor::new(&head_blocks), hdr.uncompressed_len)?;
    Ok(written)
}

pub(crate) fn check_header(input: &mut (impl Read + Seek), len: u64) -> Result<()> {
    match detect(input, len)? {
        StoreFormat::Lz4Frame(_) | StoreFormat::Mkplz4(_, _) => Ok(()),
        StoreFormat::Raw => check_raw_header(input, len),
    }
}

pub(crate) fn copy_hashed(input: &mut impl Read, out: &mut impl Write) -> Result<(usize, [u8; 32])> {
    let mut buf = [0; 64 * 1024];
    let mut sha = Sha256::new();
    let mut len = 0usize;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 { break; }
        len = len.checked_add(n).ok_or_else(|| invalid("Store image size overflow"))?;
        sha.update(&buf[..n]);
        out.write_all(&buf[..n])?;
    }
    Ok((len, sha.finalize()))
}

#[cfg(target_os = "macos")]
pub(crate) fn stage(dir: &std::path::Path, store: Option<&crate::VerifiedPayload>) -> Result<()> {
    if let Some(p) = store {
        let mut src = crate::host::open_regular(&p.path)?;
        let len = src.metadata()?.len();
        let name = match detect(&mut src, len)? {
            StoreFormat::Raw => crate::STORE_IMAGE_RAW,
            StoreFormat::Lz4Frame(_) | StoreFormat::Mkplz4(_, _) => crate::STORE_IMAGE_LZ4,
        };
        src.rewind()?;
        let mut dest = std::fs::File::create_new(dir.join(name))?;
        if copy_hashed(&mut src, &mut dest)? != (p.len, p.sha256) {
            return Err(invalid("Store image changed since review"));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn snapshot(dir: &std::path::Path) -> Result<Option<crate::VerifiedPayload>> {
    let raw = dir.join(crate::STORE_IMAGE_RAW);
    let framed = dir.join(crate::STORE_IMAGE_LZ4);
    let path = match (raw.try_exists()?, framed.try_exists()?) {
        (true, false) => raw,
        (false, true) => framed,
        (false, false) => return Ok(None),
        (true, true) => return Err(invalid("ambiguous Store image in the transfer")),
    };
    crate::verify_payload_file(&path, crate::PayloadKind::StoreImage).map(Some)
}

pub(crate) fn boot_entries<'a>(hostname: &'a str, time: &'a str, kernel: Option<&'a [u8]>) -> Vec<(&'static str, &'a [u8])> {
    let mut entries: Vec<(&str, &[u8])> = vec![
        ("/etc/hostname", hostname.as_bytes()), ("/etc/boot-time", time.as_bytes()),
        ("/etc/boot-app", b"wm"), ("/boot/active_slot", b"A"),
        ("/etc/desk-link.conf", b"enabled = on\nhost = 0.0.0.0\nport = 8790\ncodec = h265\nchroma = 420\nfps = 120\nsplit = off\n"),
    ];
    if let Some(bytes) = kernel { entries.push(("/boot/slot_a/Image", bytes)); }
    entries
}

#[cfg(any(test, target_os = "macos"))]
pub(crate) fn check_slice(p: &crate::PhysicalPartition, h: &crate::HostInfo, info: &crate::Plist, len: u64) -> Result<()> {
    use crate::{apfs::whole_of, dedicated_stub::refused, Plist};
    let guid = crate::store_type_guid();
    let boot = crate::stub::container(h)?;
    let guid_matches = |value: &str| value.eq_ignore_ascii_case(&guid);
    if !guid_matches(&p.content) || !info.str("Content").is_some_and(guid_matches)
        || info.str("PartitionType").is_some_and(|v| !guid_matches(v))
        || info.str("DeviceIdentifier") != Some(&p.device) || info.str("DiskUUID") != Some(&p.uuid)
        || info.str("ParentWholeDisk") != Some(&p.whole_disk) || whole_of(&p.device) != Some(&p.whole_disk)
        || whole_of(&boot.store) != Some(&p.whole_disk) || p.device == h.boot_volume.device
        || h.containers.iter().any(|c| c.store == p.device || c.reference == p.device || c.volumes.iter().any(|v| v.device == p.device))
        || info.get("Internal") != Some(&Plist::Bool(true)) || info.get("WholeDisk") != Some(&Plist::Bool(false))
        || info.get("APFSContainerReference").is_some() || info.str("FilesystemType").is_some_and(|s| !s.is_empty())
        || info.u64("TotalSize") != Some(p.size) || len == 0 || p.size < len {
        return Err(refused("refusing to write: MakepadOS-Store partition type, identity or size differs"));
    }
    Ok(())
}

pub(crate) fn unpack(input: &mut (impl Read + Seek), len: u64, capacity: u64, output: &mut impl Write) -> Result<u64> {
    match detect(input, len)? {
        StoreFormat::Lz4Frame(frame) => frame.unpack(input, capacity, output),
        StoreFormat::Mkplz4(hdr, prefix) => unpack_mkplz4(input, &hdr, &prefix, capacity, output),
        StoreFormat::Raw => {
            check_raw_header(input, len)?;
            if len > capacity { return Err(invalid("Store image exceeds the reviewed partition")); }
            input.rewind()?;
            let copied = io::copy(input, output)?;
            if copied != len { return Err(invalid("truncated raw Store image")); }
            Ok(copied)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{discover_payloads, verify_payload_file, PayloadKind::StoreImage, STORE_IMAGE_LZ4, STORE_IMAGE_RAW};

    fn pack_mkplz4_raw(raw: &[u8]) -> Vec<u8> {
        let block_size = makepad_os_core::lz4_boot::MKPLZ4_MIN_BLOCK_SIZE as usize;
        let block_count = raw.len().div_ceil(block_size);
        let hdr = Lz4BootHeader {
            version: makepad_os_core::lz4_boot::MKPLZ4_VERSION,
            flags: makepad_os_core::lz4_boot::MKPLZ4_FLAG_SHA256 | makepad_os_core::lz4_boot::MKPLZ4_FLAG_BLOCK_CRC,
            uncompressed_len: raw.len() as u64,
            block_size: block_size as u32,
            block_count: block_count as u32,
            payload_sha256: Sha256::digest(raw),
        };
        let mut out = vec![0u8; MKPLZ4_HEADER_LEN + block_count * MKPLZ4_BLOCK_ENTRY_LEN + raw.len()];
        let mut head = [0u8; MKPLZ4_HEADER_LEN];
        hdr.write_to(&mut head);
        out[..MKPLZ4_HEADER_LEN].copy_from_slice(&head);
        let mut data_off = MKPLZ4_HEADER_LEN + block_count * MKPLZ4_BLOCK_ENTRY_LEN;
        for (i, chunk) in raw.chunks(block_size).enumerate() {
            let entry = lz4_boot::encode_block_entry(
                chunk.len() as u32 | MKPLZ4_COMP_RAW_BIT,
                chunk.len() as u32,
                lz4_boot::crc32_ieee(chunk),
            );
            let tbl = MKPLZ4_HEADER_LEN + i * MKPLZ4_BLOCK_ENTRY_LEN;
            out[tbl..tbl + MKPLZ4_BLOCK_ENTRY_LEN].copy_from_slice(&entry);
            out[data_off..data_off + chunk.len()].copy_from_slice(chunk);
            data_off += chunk.len();
        }
        out
    }

    #[test]
    fn verifies_and_unpacks_mkplz401_store_containers() {
        let dir = crate::TestDir::new();
        let raw = crate::host_assets::format_empty_store_image(32);
        let packed = pack_mkplz4_raw(&raw);
        let lz4 = dir.0.join(STORE_IMAGE_LZ4);
        std::fs::write(&lz4, &packed).unwrap();
        let verified = verify_payload_file(&lz4, StoreImage).unwrap();
        assert_eq!((verified.len, verified.sha256), (packed.len(), Sha256::digest(&packed)));
        assert_eq!(discover_payloads(std::slice::from_ref(&dir.0)).store, Some(verified));

        let mut out = Vec::new();
        let written = unpack(&mut io::Cursor::new(&packed), packed.len() as u64, raw.len() as u64, &mut out).unwrap();
        assert_eq!(written, raw.len() as u64);
        assert_eq!(out, raw);

        // Exceeding capacity or corrupting a block CRC is rejected.
        assert!(unpack(&mut io::Cursor::new(&packed), packed.len() as u64, raw.len() as u64 - 1, &mut Vec::new()).is_err());
        let mut bad = packed;
        *bad.last_mut().unwrap() ^= 0xff;
        assert!(unpack(&mut io::Cursor::new(&bad), bad.len() as u64, raw.len() as u64, &mut Vec::new()).is_err());
    }

    #[test]
    fn verifies_store_headers_streams_hash_and_prefers_framed_image() {
        let dir = crate::TestDir::new();
        let raw = crate::host_assets::format_empty_store_image(32);
        let path = dir.0.join(STORE_IMAGE_RAW);
        std::fs::write(&path, &raw).unwrap();
        let p = verify_payload_file(&path, StoreImage).unwrap();
        assert_eq!((p.len, p.sha256), (raw.len(), Sha256::digest(&raw)));
        let fixture = crate::sim::payloads().store.unwrap();
        let frame = crate::sim::payload_bytes(&fixture).unwrap();
        let lz4 = dir.0.join(STORE_IMAGE_LZ4);
        std::fs::write(&lz4, &frame).unwrap();
        let preferred = discover_payloads(std::slice::from_ref(&dir.0)).store.unwrap();
        assert_eq!(preferred.path, lz4.canonicalize().unwrap());
        assert_eq!(preferred.sha256, fixture.sha256);
        let decode = |b: &[u8], capacity| {
            let mut out = Vec::new();
            unpack(&mut io::Cursor::new(b), b.len() as u64, capacity, &mut out)?;
            Ok::<_, InstallerError>(out)
        };
        assert_eq!(decode(&frame, raw.len() as u64).unwrap(), raw);
        assert!(decode(&frame, raw.len() as u64 - 1).is_err());
        assert!(decode(&frame[..frame.len() - 1], raw.len() as u64).is_err());
        let mut bad_frame = frame;
        bad_frame[6] ^= 1;
        std::fs::write(&lz4, bad_frame).unwrap();
        assert!(matches!(verify_payload_file(&lz4, StoreImage), Err(InstallerError::InvalidPayload(_))));
        assert_eq!(discover_payloads(std::slice::from_ref(&dir.0)).store, Some(p));
        for data in [&b"not an image"[..], &raw[..4096], &[0; 8192]] {
            std::fs::write(&path, data).unwrap();
            assert!(matches!(verify_payload_file(&path, StoreImage), Err(InstallerError::InvalidPayload(_))));
        }
        assert!(verify_payload_file(&dir.0, StoreImage).is_err());
        #[cfg(unix)]
        assert!(matches!(verify_payload_file(std::path::Path::new("/dev/null"), StoreImage), Err(InstallerError::InvalidPayload(_))));
    }
}
