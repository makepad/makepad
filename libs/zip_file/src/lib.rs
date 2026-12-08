// zip fileformat reading

pub mod writer;
pub use writer::{Packed, ZipMethod, ZipWriteError, ZipWriter};

use makepad_fast_inflate::{
    crc32, deflate_decompress, inflate::decompress_to_vec, DecompressError,
};
use std::io::{Read, Seek, SeekFrom};

pub const COMPRESS_METHOD_UNCOMPRESSED: u16 = 0;
pub const COMPRESS_METHOD_DEFLATED: u16 = 8;

pub const LOCAL_FILE_HEADER_SIGNATURE: u32 = 0x04034b50;
pub const LOCAL_FILE_HEADER_SIZE: usize = 30;
#[derive(Clone, Debug)]
pub struct LocalFileHeader {
    pub signature: u32,
    pub version_needed_to_extract: u16,
    pub general_purpose_bit_flag: u16,
    pub compression_method: u16,
    pub last_mod_file_time: u16,
    pub last_mod_file_date: u16,
    pub crc32: u32,
    pub compressed_size: u32,
    pub uncompressed_size: u32,
    pub file_name_length: u16,
    pub extra_field_length: u16,
    pub file_name: String,
}

impl LocalFileHeader {
    pub fn from_stream(zip_data: &mut (impl Seek + Read)) -> Result<Self, ZipError> {
        let signature = read_u32(zip_data)?;
        if signature != LOCAL_FILE_HEADER_SIGNATURE {
            return Err(ZipError::LocalFileHeaderInvalid);
        }
        let version_needed_to_extract = read_u16(zip_data)?;
        let general_purpose_bit_flag = read_u16(zip_data)?;
        let compression_method = read_u16(zip_data)?;
        let last_mod_file_time = read_u16(zip_data)?;
        let last_mod_file_date = read_u16(zip_data)?;
        let crc32 = read_u32(zip_data)?;
        let compressed_size = read_u32(zip_data)?;
        let uncompressed_size = read_u32(zip_data)?;
        let file_name_length = read_u16(zip_data)?;
        let extra_field_length = read_u16(zip_data)?;

        let file_name = read_string(zip_data, file_name_length as usize)?;
        zip_data
            .seek(SeekFrom::Current(extra_field_length as i64))
            .map_err(|_| ZipError::CantSeekSkip)?;

        Ok(Self {
            signature,
            version_needed_to_extract,
            general_purpose_bit_flag,
            compression_method,
            last_mod_file_time,
            last_mod_file_date,
            crc32,
            compressed_size,
            uncompressed_size,
            file_name_length,
            extra_field_length,
            file_name,
        })
    }
}

pub const CENTRAL_DIR_FILE_HEADER_SIGNATURE: u32 = 0x02014b50;
pub const CENTRAL_DIR_FILE_HEADER_SIZE: usize = 46;
#[derive(Clone, Debug)]
pub struct CentralDirectoryFileHeader {
    pub signature: u32,
    pub version_made_by: u16,
    pub version_needed_to_extract: u16,
    pub general_purpose_bit_flag: u16,
    pub compression_method: u16,
    pub last_mod_file_time: u16,
    pub last_mod_file_date: u16,
    pub crc32: u32,
    pub compressed_size: u32,
    pub uncompressed_size: u32,
    pub file_name_length: u16,
    pub extra_field_length: u16,
    pub file_comment_length: u16,
    pub disk_number_start: u16,
    pub internal_file_attributes: u16,
    pub external_file_attributes: u32,
    pub relative_offset_of_local_header: u32,

    pub file_name: String,
    pub file_comment: String,
}

impl CentralDirectoryFileHeader {
    pub fn from_stream(zip_data: &mut (impl Seek + Read)) -> Result<Self, ZipError> {
        let signature = read_u32(zip_data)?;
        if signature != CENTRAL_DIR_FILE_HEADER_SIGNATURE {
            return Err(ZipError::CentralDirectoryFileHeaderInvalid);
        }
        let version_made_by = read_u16(zip_data)?;
        let version_needed_to_extract = read_u16(zip_data)?;
        let general_purpose_bit_flag = read_u16(zip_data)?;
        let compression_method = read_u16(zip_data)?;
        let last_mod_file_time = read_u16(zip_data)?;
        let last_mod_file_date = read_u16(zip_data)?;
        let crc32 = read_u32(zip_data)?;
        let compressed_size = read_u32(zip_data)?;
        let uncompressed_size = read_u32(zip_data)?;
        let file_name_length = read_u16(zip_data)?;
        let extra_field_length = read_u16(zip_data)?;
        let file_comment_length = read_u16(zip_data)?;
        let disk_number_start = read_u16(zip_data)?;
        let internal_file_attributes = read_u16(zip_data)?;
        let external_file_attributes = read_u32(zip_data)?;
        let relative_offset_of_local_header = read_u32(zip_data)?;
        let file_name = read_string(zip_data, file_name_length as usize)?;
        zip_data
            .seek(SeekFrom::Current(extra_field_length as i64))
            .map_err(|_| ZipError::CantSeekSkip)?;
        let file_comment = read_string(zip_data, file_comment_length as usize)?;

        Ok(Self {
            signature,
            version_made_by,
            version_needed_to_extract,
            general_purpose_bit_flag,
            compression_method,
            last_mod_file_time,
            last_mod_file_date,
            crc32,
            compressed_size,
            uncompressed_size,
            file_name_length,
            extra_field_length,
            file_comment_length,
            disk_number_start,
            internal_file_attributes,
            external_file_attributes,
            relative_offset_of_local_header,
            file_name,
            file_comment,
        })
    }
}

pub const END_OF_CENTRAL_DIRECTORY_SIGNATURE: u32 = 0x06054b50;
pub const END_OF_CENTRAL_DIRECTORY_SIZE: usize = 22;
#[derive(Clone, Debug)]
pub struct EndOfCentralDirectory {
    pub signature: u32,
    pub number_of_disk: u16,
    pub number_of_start_central_directory_disk: u16,
    pub total_entries_this_disk: u16,
    pub total_entries_all_disk: u16,
    pub size_of_the_central_directory: u32,
    pub central_directory_offset: u32,
    pub zip_file_comment_length: u16,
}

impl EndOfCentralDirectory {
    pub fn from_stream(zip_data: &mut impl Read) -> Result<Self, ZipError> {
        let signature = read_u32(zip_data)?;
        if signature != END_OF_CENTRAL_DIRECTORY_SIGNATURE {
            return Err(ZipError::EndOfCentralDirectoryInvalid);
        }
        Ok(Self {
            signature,
            number_of_disk: read_u16(zip_data)?,
            number_of_start_central_directory_disk: read_u16(zip_data)?,
            total_entries_this_disk: read_u16(zip_data)?,
            total_entries_all_disk: read_u16(zip_data)?,
            size_of_the_central_directory: read_u32(zip_data)?,
            central_directory_offset: read_u32(zip_data)?,
            zip_file_comment_length: read_u16(zip_data)?,
        })
    }
}

fn read_u16(zip_data: &mut impl Read) -> Result<u16, ZipError> {
    let mut bytes = [0; 2];
    zip_data
        .read_exact(&mut bytes)
        .map_err(|_| ZipError::DataReadError)?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32(zip_data: &mut impl Read) -> Result<u32, ZipError> {
    let mut bytes = [0; 4];
    zip_data
        .read_exact(&mut bytes)
        .map_err(|_| ZipError::DataReadError)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_string(zip_data: &mut impl Read, len: usize) -> Result<String, ZipError> {
    String::from_utf8(read_binary(zip_data, len)?).map_err(|_| ZipError::ReadStringError)
}

fn read_binary(zip_data: &mut impl Read, len: usize) -> Result<Vec<u8>, ZipError> {
    let mut bytes = Vec::new();
    zip_data
        .take(len as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| ZipError::DataReadError)?;
    if bytes.len() != len {
        return Err(ZipError::DataReadError);
    }
    Ok(bytes)
}

pub struct ZipCentralDirectory {
    pub eocd: EndOfCentralDirectory,
    pub file_headers: Vec<CentralDirectoryFileHeader>,
}

impl CentralDirectoryFileHeader {
    // lets read and unzip specific files.
    pub fn extract(&self, zip_data: &mut (impl Seek + Read)) -> Result<Vec<u8>, ZipError> {
        zip_data
            .seek(SeekFrom::Start(self.relative_offset_of_local_header as u64))
            .map_err(|_| ZipError::CantSeekToFileHeader)?;
        let header = LocalFileHeader::from_stream(zip_data)?;
        if header.compression_method == COMPRESS_METHOD_UNCOMPRESSED {
            let decompressed = read_binary(zip_data, self.uncompressed_size as usize)?;
            return Ok(decompressed);
        } else if header.compression_method == COMPRESS_METHOD_DEFLATED {
            let compressed = read_binary(zip_data, self.compressed_size as usize)?;
            if let Ok(decompressed) = decompress_to_vec(&compressed) {
                return Ok(decompressed);
            } else {
                return Err(ZipError::DecompressionError);
            }
        }
        Err(ZipError::UnsupportedCompressionMethod)
    }

    /// Extract into at most the declared output size, checking both the caller's
    /// budget and the actual stream extent before allocating payload buffers.
    pub fn extract_bounded(
        &self,
        zip_data: &mut (impl Seek + Read),
        max_bytes: usize,
    ) -> Result<Vec<u8>, ZipError> {
        if self.general_purpose_bit_flag & 1 != 0 {
            return Err(ZipError::EncryptedEntry);
        }
        let declared =
            usize::try_from(self.uncompressed_size).map_err(|_| ZipError::OutputLimitExceeded)?;
        if declared > max_bytes {
            return Err(ZipError::OutputLimitExceeded);
        }
        match self.compression_method {
            COMPRESS_METHOD_UNCOMPRESSED => {
                if self.compressed_size != self.uncompressed_size {
                    return Err(ZipError::SizeMismatch);
                }
            }
            COMPRESS_METHOD_DEFLATED => {
                if self.compressed_size == 0 {
                    return Err(ZipError::DecompressionError);
                }
                let compressed_limit = (max_bytes as u64).saturating_mul(2).saturating_add(65_536);
                if u64::from(self.compressed_size) > compressed_limit {
                    return Err(ZipError::OutputLimitExceeded);
                }
            }
            _ => return Err(ZipError::UnsupportedCompressionMethod),
        }
        let len = zip_data
            .seek(SeekFrom::End(0))
            .map_err(|_| ZipError::CantSeekToFileHeader)?;
        let offset = u64::from(self.relative_offset_of_local_header);
        if offset >= len {
            return Err(ZipError::CantSeekToFileHeader);
        }
        zip_data
            .seek(SeekFrom::Start(offset))
            .map_err(|_| ZipError::CantSeekToFileHeader)?;
        let local = LocalFileHeader::from_stream(zip_data)?;
        if local.general_purpose_bit_flag & 1 != 0 {
            return Err(ZipError::EncryptedEntry);
        }
        if local.compression_method != self.compression_method {
            return Err(ZipError::HeaderMismatch);
        }
        // Data-descriptor writers leave local sizes and checksums unset.
        let start = zip_data
            .stream_position()
            .map_err(|_| ZipError::CantSeekToFileHeader)?;
        let end = start
            .checked_add(u64::from(self.compressed_size))
            .ok_or(ZipError::DataReadError)?;
        if end > len {
            return Err(ZipError::DataReadError);
        }
        let mut out = vec![0; declared];
        if self.compression_method == COMPRESS_METHOD_UNCOMPRESSED {
            zip_data
                .read_exact(&mut out)
                .map_err(|_| ZipError::DataReadError)?;
        } else {
            let size =
                usize::try_from(self.compressed_size).map_err(|_| ZipError::OutputLimitExceeded)?;
            let mut compressed = vec![0; size];
            zip_data
                .read_exact(&mut compressed)
                .map_err(|_| ZipError::DataReadError)?;
            match deflate_decompress(&compressed, &mut out) {
                Ok((_, written)) if written == declared => {}
                Ok(_) => return Err(ZipError::SizeMismatch),
                Err(DecompressError::InsufficientSpace) => {
                    return Err(ZipError::OutputLimitExceeded)
                }
                Err(_) => return Err(ZipError::DecompressionError),
            }
        }
        if crc32(&out) != self.crc32 {
            return Err(ZipError::CrcMismatch);
        }
        Ok(out)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZipError {
    LocalFileHeaderInvalid,
    CentralDirectoryFileHeaderInvalid,
    EndOfCentralDirectoryInvalid,
    CantSeekToDirEnd,
    CantSeekToFileHeader,
    CantSeekSkip,
    ParseError,
    ReadStringError,
    CantSeekToDirStart,
    UnsupportedCompressionMethod,
    DecompressionError,
    DataReadError,
    OutputLimitExceeded,
    SizeMismatch,
    CrcMismatch,
    EncryptedEntry,
    HeaderMismatch,
}

pub fn zip_read_central_directory(
    zip_data: &mut (impl Seek + Read),
) -> Result<ZipCentralDirectory, ZipError> {
    // The end record is the last 22 bytes unless the archive carries a
    // comment after it (GitHub's generated zips hold the commit id there),
    // so search back through the largest possible comment for its signature.
    let len = zip_data
        .seek(SeekFrom::End(0))
        .map_err(|_| ZipError::CantSeekToDirEnd)?;
    if len < END_OF_CENTRAL_DIRECTORY_SIZE as u64 {
        return Err(ZipError::EndOfCentralDirectoryInvalid);
    }
    let window = len.min(END_OF_CENTRAL_DIRECTORY_SIZE as u64 + u16::MAX as u64);
    zip_data
        .seek(SeekFrom::Start(len - window))
        .map_err(|_| ZipError::CantSeekToDirEnd)?;
    let tail = read_binary(zip_data, window as usize)?;
    let signature = END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes();
    let found = (0..=tail.len() - END_OF_CENTRAL_DIRECTORY_SIZE)
        .rev()
        .find(|&i| {
            tail[i..i + 4] == signature
                // The comment length must reach exactly to the end.
                && i + END_OF_CENTRAL_DIRECTORY_SIZE
                    + u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize
                    == tail.len()
        })
        .ok_or(ZipError::EndOfCentralDirectoryInvalid)?;
    zip_data
        .seek(SeekFrom::Start(len - window + found as u64))
        .map_err(|_| ZipError::CantSeekToDirEnd)?;
    let eocd = EndOfCentralDirectory::from_stream(zip_data)?;
    zip_data
        .seek(SeekFrom::Start(eocd.central_directory_offset as u64))
        .map_err(|_| ZipError::CantSeekToDirStart)?;
    let mut file_headers = Vec::new();
    for _ in 0..eocd.total_entries_all_disk as usize {
        file_headers.push(CentralDirectoryFileHeader::from_stream(zip_data)?);
    }
    Ok(ZipCentralDirectory { eocd, file_headers })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    // A seekable reader may return short reads even with more input available.
    struct ShortReads(Cursor<Vec<u8>>);
    impl Read for ShortReads {
        fn read(&mut self, dest: &mut [u8]) -> std::io::Result<usize> {
            let count = dest.len().min(2);
            self.0.read(&mut dest[..count])
        }
    }
    impl Seek for ShortReads {
        fn seek(&mut self, at: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(at)
        }
    }

    fn member(text: &[u8], method: ZipMethod) -> (CentralDirectoryFileHeader, Cursor<Vec<u8>>) {
        let mut writer = ZipWriter::new();
        if method == ZipMethod::Deflate {
            writer
                .add_deflated(
                    "sheet",
                    text.len() as u64,
                    &Packed::new(text),
                    &[1, 0, 0, 0],
                )
                .unwrap();
        } else {
            writer.add("sheet", text, method).unwrap();
        }
        let mut source = Cursor::new(writer.finish().unwrap());
        let header = zip_read_central_directory(&mut source)
            .unwrap()
            .file_headers
            .remove(0);
        (header, source)
    }

    #[test]
    fn extract_bounded_handles_store_deflate_empty_local_extra_and_data_descriptor() {
        for method in [ZipMethod::Deflate, ZipMethod::Store] {
            for payload in [&b"invoice"[..], &[]] {
                let (mut h, mut src) = member(payload, method);
                h.general_purpose_bit_flag |= 8;
                let local = src.get_mut();
                local[6] |= 8;
                local[14..26].fill(0);
                let mut stream = ShortReads(src);
                assert_eq!(
                    zip_read_central_directory(&mut stream)
                        .unwrap()
                        .file_headers
                        .len(),
                    1
                );
                assert_eq!(
                    h.extract_bounded(&mut stream, payload.len()).unwrap(),
                    payload
                );
            }
        }
    }

    #[test]
    fn extract_bounded_rejects_declared_oversize_and_lying_deflate_bomb() {
        // The archive is valid. Vary only the decoded directory entry passed
        // to the bounded extractor to exercise its output-buffer contract.
        let payload = b"invoice ".repeat(100 * 1024 / 8);
        let (mut h, mut src) = member(&payload, ZipMethod::Deflate);
        assert_eq!(
            h.extract_bounded(&mut src, 2),
            Err(ZipError::OutputLimitExceeded)
        );
        h.uncompressed_size = 100;
        assert_eq!(
            h.extract_bounded(&mut src, 100),
            Err(ZipError::OutputLimitExceeded)
        );
    }

    #[test]
    fn extract_bounded_rejects_crc_mismatch_short_output_encrypted_header_mismatch_and_truncated_payload(
    ) {
        let (h, mut src) = member(b"invoice", ZipMethod::Deflate);
        let check = |header: CentralDirectoryFileHeader, source: &mut Cursor<Vec<u8>>, error| {
            assert_eq!(header.extract_bounded(source, usize::MAX), Err(error));
        };
        check(
            CentralDirectoryFileHeader {
                crc32: 0,
                ..h.clone()
            },
            &mut src,
            ZipError::CrcMismatch,
        );
        check(
            CentralDirectoryFileHeader {
                uncompressed_size: 8,
                ..h.clone()
            },
            &mut src,
            ZipError::SizeMismatch,
        );
        check(
            CentralDirectoryFileHeader {
                general_purpose_bit_flag: 1,
                ..h.clone()
            },
            &mut src,
            ZipError::EncryptedEntry,
        );
        check(
            CentralDirectoryFileHeader {
                compressed_size: u32::MAX,
                ..h.clone()
            },
            &mut src,
            ZipError::DataReadError,
        );
        src.get_mut()[8] = 0;
        check(h, &mut src, ZipError::HeaderMismatch);
        let (h, mut src) = member(b"", ZipMethod::Store);
        src.get_mut()[28..30].copy_from_slice(&u16::MAX.to_le_bytes());
        check(h, &mut src, ZipError::DataReadError);
    }
}
