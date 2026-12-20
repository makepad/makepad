use makepad_zip_file::{
    CentralDirectoryFileHeader, EndOfCentralDirectory, END_OF_CENTRAL_DIRECTORY_SIGNATURE,
    END_OF_CENTRAL_DIRECTORY_SIZE,
};
use std::{
    fmt::Write,
    fs,
    io::{self, Cursor, Read, Seek, SeekFrom},
    path::Path,
};

use crate::{check, WINDOW_BYTES};

#[derive(Debug)]
pub struct Entry {
    pub name: String,
    pub size: Option<u64>,
}

#[derive(Debug, Default)]
pub struct DirectorySummary {
    pub entries: usize,
    pub folders: usize,
    pub bytes: u64,
    pub partial: bool,
    pub children: Vec<Entry>,
}

// Keep only the first screen of names. The recursive budget counts all
// visited entries (including errors), never following a directory symlink.
const CHILDREN: usize = 64;
const WALK_ENTRIES: usize = 4096;

pub(crate) fn directory(path: &Path, stale: &dyn Fn() -> bool) -> io::Result<DirectorySummary> {
    let mut summary = DirectorySummary::default();
    let mut pending = vec![path.to_owned()];
    let mut visited = 0;
    while let Some(dir) = pending.pop() {
        check(stale)?;
        let children = match fs::read_dir(&dir) {
            Ok(children) => children,
            Err(e) if dir == path => return Err(e),
            Err(_) => {
                summary.partial = true;
                continue;
            }
        };
        for item in children {
            check(stale)?;
            if visited == WALK_ENTRIES {
                summary.partial = true;
                return Ok(summary);
            }
            visited += 1;
            let Ok(item) = item else {
                summary.partial = true;
                continue;
            };
            let Ok(meta) = item.metadata() else {
                summary.partial = true;
                continue;
            };
            let size = meta.is_file().then(|| meta.len());
            if dir == path {
                summary.entries += 1;
                summary.folders += usize::from(meta.is_dir());
                if summary.children.len() < CHILDREN {
                    summary.children.push(Entry { name: item.file_name().to_string_lossy().into_owned(), size });
                }
            }
            if meta.is_dir() {
                pending.push(item.path());
            } else if let Some(size) = size {
                summary.bytes = summary.bytes.saturating_add(size);
            }
        }
    }
    Ok(summary)
}

pub struct Archive {
    pub total: usize,
    pub entries: Vec<Entry>,
}

/// Read the end record and one bounded central-directory page. Never
/// follow local header offsets or allocate from uncompressed file sizes.
pub(crate) fn archive(reader: &mut (impl Read + Seek), len: u64, stale: &dyn Fn() -> bool) -> io::Result<Archive> {
    let invalid = || io::Error::other("Invalid or unsupported ZIP directory");
    let end = END_OF_CENTRAL_DIRECTORY_SIZE;
    let tail_len = len.min((end + u16::MAX as usize) as u64);
    reader.seek(SeekFrom::Start(len - tail_len))?;
    let mut tail = vec![0; tail_len as usize];
    reader.read_exact(&mut tail)?;
    let at = (0..=tail.len().checked_sub(end).ok_or_else(invalid)?).rev().find(|&i| {
        let w = &tail[i..i + end];
        w.starts_with(&END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes())
            && i + end + u16::from_le_bytes([w[20], w[21]]) as usize == tail.len()
    }).ok_or_else(invalid)?;
    let header = EndOfCentralDirectory::from_stream(&mut &tail[at..]).map_err(|_| invalid())?;
    let start = u64::from(header.central_directory_offset);
    let size = u64::from(header.size_of_the_central_directory);
    if header.number_of_disk != 0 || header.number_of_start_central_directory_disk != 0
        || start + size > len - tail_len + at as u64 {
        return Err(invalid());
    }
    let mut page = vec![0; size.min(WINDOW_BYTES as u64) as usize];
    reader.seek(SeekFrom::Start(start))?;
    reader.read_exact(&mut page)?;
    let mut cursor = Cursor::new(page);
    let total = header.total_entries_all_disk as usize;
    let mut entries = Vec::new();
    for _ in 0..total {
        check(stale)?;
        let item = match CentralDirectoryFileHeader::from_stream(&mut cursor) {
            Ok(item) if cursor.position() <= cursor.get_ref().len() as u64 => item,
            _ if size > WINDOW_BYTES as u64 => break,
            _ => return Err(invalid()),
        };
        entries.push(Entry { name: item.file_name, size: Some(u64::from(item.uncompressed_size)) });
    }
    Ok(Archive { total, entries })
}

pub fn hex_dump(data: &[u8]) -> String {
    let mut text = String::new();
    for (row, chunk) in data.chunks(16).enumerate() {
        let _ = write!(text, "{:08X}  ", row * 16);
        for col in 0..16 {
            if col == 8 { text.push(' '); }
            if let Some(byte) = chunk.get(col) {
                let _ = write!(text, "{byte:02X} ");
            } else {
                text.push_str("   ");
            }
        }
        text.push_str(" |");
        for &byte in chunk {
            text.push(if (32..127).contains(&byte) { byte as char } else { '.' });
        }
        text.push_str("|\n");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_zip_file::{ZipMethod, ZipWriter};

    #[test]
    fn zip_only_needs_the_directory() {
        let mut writer = ZipWriter::new();
        writer.add("dir/file", b"sample", ZipMethod::Store).unwrap();
        let mut zip = writer.finish().unwrap();
        zip[..4].fill(0);
        let len = zip.len() as u64;
        let listing = archive(&mut Cursor::new(zip), len, &|| false).unwrap();
        assert_eq!(listing.total, 1);
        assert_eq!(listing.entries[0].name, "dir/file");
        assert_eq!(listing.entries[0].size, Some(6));
        assert!(archive(&mut Cursor::new(b"PK"), 2, &|| false).is_err());
    }

    #[test]
    fn hex_rows_align_the_ascii_column() {
        let dump = hex_dump(b"0123456789abcdefZ\0");
        let mut lines = dump.lines();
        let first = lines.next().unwrap();
        let last = lines.next().unwrap();
        assert!(first.starts_with("00000000  30 31 32"));
        assert!(last.starts_with("00000010  5A 00"));
        assert_eq!(first.find('|'), last.find('|'));
        assert!(last.ends_with("|Z.|"));
    }

    #[test]
    fn count_top_level_and_sum_descendants() {
        let root = std::env::temp_dir().join(format!("preview-summary-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("folder")).unwrap();
        fs::write(root.join("folder/b"), b"three").unwrap();
        fs::write(root.join("a"), b"one").unwrap();
        let summary = directory(&root, &|| false).unwrap();
        let cancelled = directory(&root, &|| true);
        fs::remove_dir_all(root).unwrap();
        assert_eq!((summary.entries, summary.folders, summary.bytes), (2, 1, 8));
        assert!(!summary.partial);
        assert_eq!(cancelled.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }
}
