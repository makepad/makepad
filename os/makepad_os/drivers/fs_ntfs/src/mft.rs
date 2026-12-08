//! Update Sequence Array fixups, `$MFT` runlist bootstrap and MFT record / inode loading
//! (including `$ATTRIBUTE_LIST` extension records, capped and cycle-checked).
#![forbid(unsafe_code)]

use crate::attr::{
    build_stream, parse_attr_list, parse_std_info, scan_attrs, Attr, AttrValue, StdInfo, Stream,
    AT_ATTRIBUTE_LIST, AT_DATA, AT_STANDARD_INFORMATION,
};
use crate::boot::{parse_boot, NtfsBoot, USA_STRIDE};
use alloc::vec;
use alloc::vec::Vec;
use fs_common::binary::{read_u16_le, read_u32_le, read_u64_le};
use fs_common::cache::BlockCache;
use fs_common::{BlockReader, FsError};

pub const REC_MFT: u64 = 0;
pub const REC_VOLUME: u64 = 3;
pub const REC_ROOT: u64 = 5;
pub const REC_BITMAP: u64 = 6;
pub const REC_UPCASE: u64 = 10;
/// Records below this number are reserved for NTFS metadata files.
pub const FIRST_USER_RECORD: u64 = 24;
/// The low 48 bits of an MFT reference are the record number; the top 16 its sequence.
pub const MFT_REF_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// At most this many distinct extension records are merged through one `$ATTRIBUTE_LIST`.
pub const MAX_ATTR_LIST_RECORDS: usize = 64;
/// Largest `$ATTRIBUTE_LIST` value the driver reads.
pub const MAX_ATTR_LIST_BYTES: u64 = 256 * 1024;

pub const FILE_MAGIC: &[u8; 4] = b"FILE";
pub const INDX_MAGIC: &[u8; 4] = b"INDX";
pub const MIN_FILE_USA_OFFSET: usize = 42;
pub const MIN_INDX_USA_OFFSET: usize = 40;

pub const RECORD_IN_USE: u16 = 0x0001;
pub const RECORD_IS_DIRECTORY: u16 = 0x0002;

/// Checks the record magic and applies the Update Sequence Array fixups in place.
///
/// Every 512-byte stride must end in the USN stored at `usa_offset`; a mismatch (a torn
/// write or corruption) returns `Corrupt`. The saved bytes are then restored.
pub fn apply_fixups(buf: &mut [u8], magic: &[u8; 4], min_usa_offset: usize) -> Result<(), FsError> {
    if buf.len() < USA_STRIDE || buf.len() % USA_STRIDE != 0 || buf.get(0..4) != Some(&magic[..]) {
        return Err(FsError::Corrupt);
    }
    let usa_offset = usize::from(read_u16_le(buf, 4)?);
    let usa_count = usize::from(read_u16_le(buf, 6)?);
    if usa_offset < min_usa_offset
        || usa_count != 1 + buf.len() / USA_STRIDE
        || usa_offset + usa_count * 2 > buf.len()
    {
        return Err(FsError::Corrupt);
    }
    let usn = [buf[usa_offset], buf[usa_offset + 1]];
    for i in 1..usa_count {
        let tail = i * USA_STRIDE - 2;
        if buf[tail..tail + 2] != usn {
            return Err(FsError::Corrupt);
        }
        let saved = usa_offset + i * 2;
        buf[tail] = buf[saved];
        buf[tail + 1] = buf[saved + 1];
    }
    Ok(())
}

/// The fixed header of a `FILE` record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordHeader {
    pub seq: u16,
    pub link_count: u16,
    pub attrs_offset: usize,
    pub flags: u16,
    pub bytes_in_use: usize,
    pub base_ref: u64,
}

pub fn parse_record_header(rec: &[u8]) -> Result<RecordHeader, FsError> {
    let hdr = RecordHeader {
        seq: read_u16_le(rec, 0x10)?,
        link_count: read_u16_le(rec, 0x12)?,
        attrs_offset: usize::from(read_u16_le(rec, 0x14)?),
        flags: read_u16_le(rec, 0x16)?,
        bytes_in_use: read_u32_le(rec, 0x18)? as usize,
        base_ref: read_u64_le(rec, 0x20)?,
    };
    if hdr.bytes_in_use > rec.len() || hdr.attrs_offset < 0x30 || hdr.attrs_offset > hdr.bytes_in_use {
        return Err(FsError::Corrupt);
    }
    Ok(hdr)
}

/// A base MFT record with every attribute it owns, merged from its extension records.
#[derive(Clone, Debug)]
pub struct Inode {
    pub rec_no: u64,
    pub hdr: RecordHeader,
    pub attrs: Vec<Attr>,
}

impl Inode {
    pub fn is_dir(&self) -> bool {
        self.hdr.flags & RECORD_IS_DIRECTORY != 0
    }

    /// All extents of the attribute `(ty, name)`.
    pub fn parts(&self, ty: u32, name: &[u16]) -> Vec<&Attr> {
        self.attrs.iter().filter(|a| a.ty == ty && a.name == name).collect()
    }

    pub fn find(&self, ty: u32, name: &[u16]) -> Option<&Attr> {
        self.attrs.iter().filter(|a| a.ty == ty && a.name == name).min_by_key(|a| a.lowest_vcn())
    }

    pub fn std_info(&self) -> Option<StdInfo> {
        match &self.find(AT_STANDARD_INFORMATION, &[])?.value {
            AttrValue::Resident(v) => parse_std_info(v).ok(),
            AttrValue::NonResident(_) => None,
        }
    }
}

/// A mounted NTFS volume: the block cache, the boot geometry and the `$MFT` runlist.
pub struct Volume<B: BlockReader> {
    pub dev: BlockCache<B>,
    pub boot: NtfsBoot,
    pub mft: Stream,
    pub mft_records: u64,
    mft_hint: usize,
}

impl<B: BlockReader> Volume<B> {
    /// Validates the boot sector and bootstraps the `$MFT` runlist from record 0 (and, for a
    /// heavily fragmented `$MFT`, from the extension records its `$ATTRIBUTE_LIST` names).
    pub fn open(mut dev: BlockCache<B>) -> Result<Self, FsError> {
        let mut sector = [0u8; 512];
        dev.read_meta_at(0, &mut sector).map_err(|_| FsError::Corrupt)?;
        let boot = parse_boot(&sector, dev.volume_bytes())?;
        let rs = boot.mft_record_size as usize;
        let rec0_off = boot.mft_lcn.checked_mul(u64::from(boot.cluster_size)).ok_or(FsError::Corrupt)?;
        let mut rec0 = vec![0u8; rs];
        dev.read_meta_at(rec0_off, &mut rec0).map_err(|_| FsError::Corrupt)?;
        apply_fixups(&mut rec0, FILE_MAGIC, MIN_FILE_USA_OFFSET)?;
        let hdr = parse_record_header(&rec0)?;
        if hdr.flags & RECORD_IN_USE == 0 || hdr.base_ref & MFT_REF_MASK != 0 {
            return Err(FsError::Corrupt);
        }
        let mut attrs = Vec::new();
        scan_attrs(&rec0, hdr.attrs_offset, hdr.bytes_in_use, &mut attrs)?;
        let base_parts: Vec<&Attr> = attrs.iter().filter(|a| a.ty == AT_DATA && a.name.is_empty()).collect();
        let base_first: Vec<&Attr> = base_parts.iter().copied().filter(|a| a.lowest_vcn() == 0).take(1).collect();
        let mft = build_stream(&base_first, boot.total_clusters).map_err(|_| FsError::Corrupt)?;
        if !matches!(mft, Stream::NonResident(_)) {
            return Err(FsError::Corrupt);
        }
        let mut vol = Volume { dev, boot, mft_records: 0, mft, mft_hint: 0 };
        vol.mft_records = vol.mft.len() / rs as u64;
        let has_list = attrs.iter().any(|a| a.ty == AT_ATTRIBUTE_LIST);
        if has_list || base_parts.len() > 1 {
            let inode = vol.load_inode(REC_MFT)?;
            vol.mft = build_stream(&inode.parts(AT_DATA, &[]), boot.total_clusters)?;
            vol.mft_records = vol.mft.len() / rs as u64;
        }
        if vol.mft_records <= REC_ROOT {
            return Err(FsError::Corrupt);
        }
        Ok(vol)
    }

    pub fn cluster_size(&self) -> u32 {
        self.boot.cluster_size
    }

    /// Reads from an attribute stream on this volume.
    pub fn read_stream(&mut self, s: &Stream, off: u64, dst: &mut [u8], hint: &mut usize) -> Result<usize, FsError> {
        s.read_at(&mut self.dev, self.boot.cluster_size, off, dst, hint)
    }

    /// Reads a whole stream of at most `max` bytes.
    pub fn read_stream_all(&mut self, s: &Stream, max: u64) -> Result<Vec<u8>, FsError> {
        if s.len() > max {
            return Err(FsError::Corrupt);
        }
        let mut buf = vec![0u8; s.len() as usize];
        let mut hint = 0usize;
        let n = self.read_stream(s, 0, &mut buf, &mut hint)?;
        if n != buf.len() {
            return Err(FsError::Corrupt);
        }
        Ok(buf)
    }

    /// Reads MFT record `rec_no` through the `$MFT` runlist and applies its USA fixups.
    pub fn read_record(&mut self, rec_no: u64) -> Result<Vec<u8>, FsError> {
        if rec_no >= self.mft_records {
            return Err(FsError::NotFound);
        }
        let rs = self.boot.mft_record_size as usize;
        let off = rec_no.checked_mul(rs as u64).ok_or(FsError::NotFound)?;
        let mut buf = vec![0u8; rs];
        let n = self.mft.read_at(&mut self.dev, self.boot.cluster_size, off, &mut buf, &mut self.mft_hint)?;
        if n != rs {
            return Err(FsError::Corrupt);
        }
        apply_fixups(&mut buf, FILE_MAGIC, MIN_FILE_USA_OFFSET)?;
        Ok(buf)
    }

    /// Loads in-use base record `rec_no` with all of its attributes. Attributes stored in
    /// extension records are merged through `$ATTRIBUTE_LIST`: at most
    /// `MAX_ATTR_LIST_RECORDS` distinct records, each read once, never recursively, and each
    /// required to name `rec_no` as its base (so list cycles end in `Corrupt`, never a loop).
    pub fn load_inode(&mut self, rec_no: u64) -> Result<Inode, FsError> {
        if rec_no > MFT_REF_MASK {
            return Err(FsError::NotFound);
        }
        let rec = self.read_record(rec_no)?;
        let hdr = parse_record_header(&rec)?;
        if hdr.flags & RECORD_IN_USE == 0 || hdr.base_ref & MFT_REF_MASK != 0 {
            return Err(FsError::NotFound);
        }
        let mut attrs = Vec::new();
        scan_attrs(&rec, hdr.attrs_offset, hdr.bytes_in_use, &mut attrs)?;
        let list = match attrs.iter().find(|a| a.ty == AT_ATTRIBUTE_LIST) {
            None => return Ok(Inode { rec_no, hdr, attrs }),
            Some(a) => match &a.value {
                AttrValue::Resident(v) => v.clone(),
                AttrValue::NonResident(_) => {
                    let s = build_stream(&[a], self.boot.total_clusters)?;
                    self.read_stream_all(&s, MAX_ATTR_LIST_BYTES)?
                }
            },
        };
        let mut ext_recs: Vec<u64> = Vec::new();
        for e in parse_attr_list(&list)? {
            let r = e.mft_ref & MFT_REF_MASK;
            if r == rec_no || ext_recs.contains(&r) {
                continue;
            }
            if ext_recs.len() >= MAX_ATTR_LIST_RECORDS {
                return Err(FsError::Corrupt);
            }
            ext_recs.push(r);
        }
        for r in ext_recs {
            let xrec = self.read_record(r).map_err(|_| FsError::Corrupt)?;
            let xhdr = parse_record_header(&xrec)?;
            if xhdr.flags & RECORD_IN_USE == 0 || xhdr.base_ref & MFT_REF_MASK != rec_no {
                return Err(FsError::Corrupt);
            }
            let mut xattrs = Vec::new();
            scan_attrs(&xrec, xhdr.attrs_offset, xhdr.bytes_in_use, &mut xattrs)?;
            attrs.extend(xattrs.into_iter().filter(|a| a.ty != AT_ATTRIBUTE_LIST));
        }
        Ok(Inode { rec_no, hdr, attrs })
    }
}
