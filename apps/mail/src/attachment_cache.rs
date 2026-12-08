//! Attachments the AI scanner has downloaded, kept per account so that a
//! PDF is fetched once and a spreadsheet row can link to its file. Every
//! path stays inside the account's folder whatever a message names its
//! attachment, and the folder goes when the account signs out.
use crate::{
    credentials::{private_dir, write_private_atomic, AccountConfigStore},
    gmail::encoding::sha256_hex,
};
use std::path::{Path, PathBuf};

/// The largest attachment the scanner keeps or reads.
pub const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
/// A file name component stays well inside what file systems take.
const MAX_FILENAME_BYTES: usize = 120;

pub struct AttachmentCache {
    account_dir: PathBuf,
}

impl AttachmentCache {
    pub fn for_account(accounts: &AccountConfigStore, email: &str) -> Self {
        Self::at_dir(accounts.attachment_cache_dir_for(email))
    }
    pub fn at_dir(dir: PathBuf) -> Self {
        Self { account_dir: dir }
    }
    pub fn dir(&self) -> &Path {
        &self.account_dir
    }

    /// Where `(msg_key, att_key, filename)` is kept:
    /// `<account>/<message>/<hash of att_key>-<safe filename>`. A message
    /// key of letters, digits, `_` and `-` names its folder; any other key
    /// is hashed, and so is one that Windows reads as a device (`NUL`,
    /// `COM1`).
    pub fn path_for(&self, msg_key: &str, att_key: &str, filename: &str) -> PathBuf {
        let plain = !msg_key.is_empty()
            && msg_key.len() <= 64
            && msg_key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && !is_windows_device_name(msg_key);
        let folder = if plain { msg_key.to_owned() } else { format!("h{}", &sha256_hex(msg_key.as_bytes())[..32]) };
        self.account_dir.join(folder).join(format!(
            "{}-{}",
            &sha256_hex(att_key.as_bytes())[..16],
            sanitize_attachment_filename(filename)
        ))
    }

    /// Whether `path` is a file this cache may hand out: a file itself,
    /// never a link to one, and within [`MAX_ATTACHMENT_BYTES`].
    pub fn is_kept_file(path: &Path) -> bool {
        path.symlink_metadata().is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_ATTACHMENT_BYTES as u64)
    }

    /// Where the attachment is kept, when it is there as [`Self::is_kept_file`] wants it.
    pub fn existing_path(&self, msg_key: &str, att_key: &str, filename: &str) -> Option<PathBuf> {
        Some(self.path_for(msg_key, att_key, filename)).filter(|path| Self::is_kept_file(path))
    }

    /// The cached bytes and their path, when the file is there and within
    /// [`MAX_ATTACHMENT_BYTES`].
    pub fn get(&self, msg_key: &str, att_key: &str, filename: &str) -> Option<(PathBuf, Vec<u8>)> {
        let path = self.existing_path(msg_key, att_key, filename)?;
        let bytes = std::fs::read(&path).ok()?;
        Some((path, bytes))
    }

    /// Keep `bytes`, written whole or not at all, readable by this user only.
    pub fn put(&self, msg_key: &str, att_key: &str, filename: &str, bytes: &[u8]) -> Result<PathBuf, String> {
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!("The attachment is larger than {} MiB", MAX_ATTACHMENT_BYTES / (1024 * 1024)));
        }
        let path = self.path_for(msg_key, att_key, filename);
        private_dir(&self.account_dir)?;
        private_dir(path.parent().ok_or("Invalid attachment path")?)?;
        write_private_atomic(&path, bytes)?;
        Ok(path)
    }

    /// Delete everything kept for the account (on Sign Out).
    pub fn remove_all(&self) -> Result<(), String> {
        match std::fs::remove_dir_all(&self.account_dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// Whether Windows resolves `name` to a device, whatever its extension.
fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
}

/// A file name that is one path component on every system: no separators,
/// no control characters, no leading or trailing dots and spaces, no
/// Windows device name, and at most 120 bytes with its extension kept.
pub fn sanitize_attachment_filename(raw: &str) -> String {
    let cleaned: String =
        raw.chars().map(|c| if c.is_control() || r#"/\:<>"|?*"#.contains(c) { '_' } else { c }).collect();
    let cleaned = cleaned.replace("..", "_");
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let mut name = if trimmed.is_empty() { "attachment".to_owned() } else { trimmed.to_owned() };
    if is_windows_device_name(&name) {
        name.insert(0, '_');
    }
    if name.len() > MAX_FILENAME_BYTES {
        let ext = name.rsplit_once('.').map(|(_, ext)| ext).filter(|ext| !ext.is_empty() && ext.len() <= 16).map(str::to_owned);
        let keep = MAX_FILENAME_BYTES - ext.as_ref().map_or(0, |ext| ext.len() + 1);
        let mut end = keep.min(name.len());
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
        if let Some(ext) = ext {
            name.push('.');
            name.push_str(&ext);
        }
    }
    name
}

/// Whether an attachment is a PDF by its type or, when the sender gave a
/// generic type, by its name.
pub fn is_pdf_attachment(name: &str, mime_type: &str) -> bool {
    let kind = mime_type.trim().to_ascii_lowercase();
    kind == "application/pdf"
        || kind == "application/x-pdf"
        || (matches!(kind.as_str(), "" | "application/octet-stream" | "binary/octet-stream")
            && name.trim().to_ascii_lowercase().ends_with(".pdf"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::testutil::TempDir;

    #[test]
    fn sanitizes_hostile_names_enforces_size_cap_and_cleans_up() {
        let dir = TempDir::new("attachment-cache");
        let root = dir.path().join("account");
        let cache = AttachmentCache::at_dir(root.clone());
        let hostile = ["../../etc/passwd", "CON.pdf", "a:b\\c\0.pdf", "", "..", "/abs/olute.pdf", "com1", &"é".repeat(400)];
        for (i, name) in hostile.iter().enumerate() {
            // A hostile message key and attachment key stay inside too.
            let path = cache.put("../../outside", &format!("../att/{i}"), name, b"%PDF-1.4 fixture").unwrap();
            assert!(path.starts_with(&root), "{name:?} stays inside the account folder: {path:?}");
            assert_eq!(path.strip_prefix(&root).unwrap().components().count(), 2, "{name:?}: one folder per message, one file");
            let file = path.file_name().unwrap().to_str().unwrap();
            assert!(file.len() <= 16 + 1 + MAX_FILENAME_BYTES && !file.contains(".."), "{file}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600, "{name:?} is readable by its owner only");
                assert_eq!(path.parent().unwrap().metadata().unwrap().permissions().mode() & 0o777, 0o700);
            }
        }
        assert_eq!(sanitize_attachment_filename("../../etc/passwd"), "____etc_passwd");
        assert_eq!(sanitize_attachment_filename("CON.pdf"), "_CON.pdf");
        assert_eq!(sanitize_attachment_filename("a:b\\c\0.pdf"), "a_b_c_.pdf");
        assert_eq!(sanitize_attachment_filename(" . "), "attachment");
        let long = sanitize_attachment_filename(&format!("{}.pdf", "é".repeat(400)));
        assert!(long.len() <= MAX_FILENAME_BYTES && long.ends_with(".pdf"), "a long name keeps its extension: {long}");
        assert!(!root.parent().unwrap().join("outside").exists() && !dir.path().join("etc").exists());

        // A plain message key names its folder; the same attachment is read back without a rewrite.
        let path = cache.put("18c2f0a1b2c3d4e5", "ANGjdJ8abc_-", "invoice.pdf", b"%PDF-1.4 one").unwrap();
        assert_eq!(path.parent().unwrap().file_name().unwrap(), "18c2f0a1b2c3d4e5");
        let written = path.metadata().unwrap().modified().unwrap();
        let (hit, bytes) = cache.get("18c2f0a1b2c3d4e5", "ANGjdJ8abc_-", "invoice.pdf").unwrap();
        assert_eq!((hit.as_path(), bytes.as_slice()), (path.as_path(), b"%PDF-1.4 one".as_slice()));
        assert_eq!(path.metadata().unwrap().modified().unwrap(), written, "a hit rewrites nothing");
        assert!(cache.get("18c2f0a1b2c3d4e5", "another", "invoice.pdf").is_none(), "another attachment of that name is its own file");

        // A message key that Windows reads as a device never names a folder.
        for device in ["CON", "nul", "Com1", "LPT9", "aux", "PRN"] {
            let folder = cache.path_for(device, "a", "x.pdf").parent().unwrap().file_name().unwrap().to_string_lossy().into_owned();
            assert!(folder.len() == 33 && folder.starts_with('h') && !folder.eq_ignore_ascii_case(device), "{device}: {folder}");
        }
        for plain in ["CONSOLE", "COM10", "null", "18c2f0a1b2c3d4e5"] {
            assert_eq!(cache.path_for(plain, "a", "x.pdf").parent().unwrap().file_name().unwrap(), plain);
        }

        // Only a file of the cache's own, within the cap, is handed out: no link to a file elsewhere, nothing larger.
        assert_eq!(cache.existing_path("18c2f0a1b2c3d4e5", "ANGjdJ8abc_-", "invoice.pdf").as_deref(), Some(path.as_path()));
        assert_eq!(cache.existing_path("18c2f0a1b2c3d4e5", "another", "invoice.pdf"), None, "nothing is there");
        let big = cache.path_for("18c2f0a1b2c3d4e5", "big", "big.pdf");
        std::fs::File::create(&big).unwrap().set_len(MAX_ATTACHMENT_BYTES as u64 + 1).unwrap();
        assert!(big.is_file() && cache.existing_path("18c2f0a1b2c3d4e5", "big", "big.pdf").is_none() && cache.get("18c2f0a1b2c3d4e5", "big", "big.pdf").is_none());
        #[cfg(unix)]
        {
            let secret = dir.path().join("elsewhere.pdf");
            std::fs::write(&secret, b"%PDF-1.4 not the cache's").unwrap();
            let link = cache.path_for("18c2f0a1b2c3d4e5", "linked", "link.pdf");
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            assert!(link.is_file(), "a plain check follows the link");
            assert!(!AttachmentCache::is_kept_file(&link) && cache.existing_path("18c2f0a1b2c3d4e5", "linked", "link.pdf").is_none() && cache.get("18c2f0a1b2c3d4e5", "linked", "link.pdf").is_none());
        }

        let too_large = vec![0u8; MAX_ATTACHMENT_BYTES + 1];
        assert!(cache.put("m1", "big", "big.pdf", &too_large).unwrap_err().contains("25 MiB"));
        assert!(!cache.path_for("m1", "big", "big.pdf").exists(), "nothing is written of what is refused");

        assert!(is_pdf_attachment("x.bin", "Application/PDF") && is_pdf_attachment("Invoice.PDF", "application/octet-stream"));
        assert!(!is_pdf_attachment("invoice.pdf", "image/png") && !is_pdf_attachment("notes.txt", ""));

        cache.remove_all().unwrap();
        assert!(!root.exists(), "signing out removes the account's attachments");
        cache.remove_all().unwrap();
    }
}
