//! A tree bundle: files, folders and symlinks as one LZ4 stream. devhub ships job inputs as
//! bundles and names them by their bytes' hash, so a tree always makes the same bytes: entries are
//! in the byte order of their paths, and no time or owner is recorded.
//!
//! The format: [`MAGIC`], then one LZ4 frame (content checksum on) of entries, each
//!
//! ```text
//! kind u8 | mode u32 | path len u16 | path | body
//! ```
//!
//! with little-endian numbers and `/`-separated UTF-8 paths. A file's body is its size (u64) and
//! its bytes; a symlink's is its target (len u16, UTF-8); a folder has none. The byte 0 ends the
//! entries, the frame ends after it, and nothing follows the frame.
//!
//! A folder comes before what it holds, and each path once: the writer and the reader hold every
//! entry to that ([`Order`]). So an entry's parent is always a folder this unpack made, and no
//! write goes through a symlink.
#![forbid(unsafe_code)]

use makepad_lz4::{FrameDecoder, FrameEncoder};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::path::Path;

pub const MAGIC: &[u8; 8] = b"MKPLZ4D1";

const END: u8 = 0;
const FILE: u8 = 1;
const DIR: u8 = 2;
const LINK: u8 = 3;

/// LZ4 finds matches at most 64 KB back, so larger blocks pack no smaller; this one stays in a
/// core's L2 cache.
const BLOCK: usize = 256 << 10;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn at(path: &Path) -> impl Fn(io::Error) -> io::Error + '_ {
    move |e| io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// Whether the file at `path` starts as a bundle does.
pub fn is_bundle(path: &Path) -> io::Result<bool> {
    let mut head = Vec::new();
    File::open(path)?.take(MAGIC.len() as u64).read_to_end(&mut head)?;
    Ok(head == MAGIC)
}

/// A component of only dots and spaces is `.` or `..`, or one of them to Windows (`.. `).
fn dots(component: &str) -> bool {
    component.trim_end_matches(['.', ' ']).is_empty()
}

/// Neither rooted, a drive's or a stream's (`:`), nor with a separator of another system.
fn check(path: &str, component: impl Fn(&str) -> bool) -> io::Result<()> {
    if path.len() > u16::MAX as usize || path.contains(['\0', '\\', ':']) || !path.split('/').all(component) {
        return Err(invalid(format!("unsafe path {path:?}")));
    }
    Ok(())
}

fn check_path(path: &str) -> io::Result<()> {
    check(path, |c| !dots(c))
}

/// A symlink points down from its own folder.
fn check_target(target: &str) -> io::Result<()> {
    check(target, |c| c == "." || !dots(c))
}

/// The one order of a bundle's entries.
#[derive(Default)]
struct Order {
    last: String,
    /// each folder's mode
    dirs: BTreeMap<String, u32>,
}

impl Order {
    fn admit(&mut self, kind: u8, mode: u32, path: &str) -> io::Result<()> {
        check_path(path)?;
        if path <= self.last.as_str() {
            return Err(invalid(format!("{path:?} is out of order after {:?}", self.last)));
        }
        if let Some((parent, _)) = path.rsplit_once('/') {
            if !self.dirs.contains_key(parent) {
                return Err(invalid(format!("{path:?} is in no folder of the bundle")));
            }
        }
        if kind == DIR {
            self.dirs.insert(path.to_string(), mode);
        }
        self.last.clear();
        self.last.push_str(path);
        Ok(())
    }
}

/// Writes a bundle an entry at a time, in the byte order of their paths.
pub struct Writer<W: Write> {
    out: FrameEncoder<W>,
    order: Order,
}

impl<W: Write> Writer<W> {
    pub fn new(mut sink: W) -> io::Result<Self> {
        sink.write_all(MAGIC)?;
        Ok(Self { out: FrameEncoder::with_block_size(sink, BLOCK, None), order: Order::default() })
    }

    fn entry(&mut self, kind: u8, mode: u32, path: &str) -> io::Result<()> {
        let mode = mode & 0o777;
        self.order.admit(kind, mode, path)?;
        self.out.write_all(&[kind])?;
        self.out.write_all(&mode.to_le_bytes())?;
        self.text(path)
    }

    fn text(&mut self, text: &str) -> io::Result<()> {
        self.out.write_all(&(text.len() as u16).to_le_bytes())?;
        self.out.write_all(text.as_bytes())
    }

    pub fn dir(&mut self, path: &str, mode: u32) -> io::Result<()> {
        self.entry(DIR, mode, path)
    }

    pub fn symlink(&mut self, path: &str, target: &str) -> io::Result<()> {
        check_target(target)?;
        self.entry(LINK, 0o777, path)?;
        self.text(target)
    }

    /// A file of exactly `size` bytes, which `body` holds to its end.
    pub fn file(&mut self, path: &str, mode: u32, size: u64, mut body: impl Read) -> io::Result<()> {
        self.entry(FILE, mode, path)?;
        self.out.write_all(&size.to_le_bytes())?;
        if self.out.read_from(&mut body)? != size {
            return Err(io::Error::other("it changed while it was packed"));
        }
        Ok(())
    }

    /// The end of the bundle: the sink, flushed.
    pub fn finish(mut self) -> io::Result<W> {
        self.out.write_all(&[END])?;
        self.out.finish()
    }
}

/// Packs what `path` names: a folder's entries, or a file under its own name. The sink, flushed.
pub fn pack<W: Write>(path: &Path, sink: W) -> io::Result<W> {
    let mut bundle = Writer::new(sink)?;
    if fs::metadata(path).map_err(at(path))?.is_dir() {
        let mut found = Vec::new();
        list(path, "", &mut found)?;
        found.sort_unstable();
        for (name, kind) in &found {
            let from = path.join(name);
            pack_entry(&mut bundle, &from, name, *kind).map_err(at(&from))?;
        }
    } else {
        let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| at(path)(invalid("its name is not UTF-8")))?;
        pack_entry(&mut bundle, path, name, FILE).map_err(at(path))?;
    }
    bundle.finish()
}

fn list(dir: &Path, prefix: &str, found: &mut Vec<(String, u8)>) -> io::Result<()> {
    for entry in fs::read_dir(dir).map_err(at(dir))? {
        let entry = entry.map_err(at(dir))?;
        let from = entry.path();
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| at(&from)(invalid("its name is not UTF-8")))?;
        let name = format!("{prefix}{name}");
        let kind = entry.file_type().map_err(at(&from))?;
        if kind.is_dir() {
            list(&from, &format!("{name}/"), found)?;
            found.push((name, DIR));
        } else if kind.is_symlink() {
            found.push((name, LINK));
        } else if kind.is_file() {
            found.push((name, FILE));
        } else {
            return Err(at(&from)(invalid("neither a file, a folder nor a symlink")));
        }
    }
    Ok(())
}

fn pack_entry<W: Write>(bundle: &mut Writer<W>, from: &Path, name: &str, kind: u8) -> io::Result<()> {
    match kind {
        DIR => bundle.dir(name, mode_of(&fs::metadata(from)?)),
        LINK => {
            let target = fs::read_link(from)?;
            let target = target.to_str().ok_or_else(|| invalid("its target is not UTF-8"))?;
            bundle.symlink(name, target)
        }
        _ => {
            let file = File::open(from)?;
            let meta = file.metadata()?;
            bundle.file(name, mode_of(&meta), meta.len(), file)
        }
    }
}

#[cfg(unix)]
fn mode_of(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode()
}

/// No executable bit to read here: each file may be a program where it unpacks.
#[cfg(not(unix))]
fn mode_of(_: &fs::Metadata) -> u32 {
    0o755
}

/// Unpacks the bundle `source` holds, to its end, into `dest`: a new or empty folder. After an
/// error `dest` holds a part of the tree: a caller unpacks beside its final place and moves it
/// there whole.
pub fn unpack(mut source: impl Read, dest: &Path) -> io::Result<()> {
    let mut magic = [0u8; MAGIC.len()];
    source.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("not a tree bundle"));
    }
    fs::create_dir_all(dest)?;
    if fs::read_dir(dest)?.next().is_some() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} is not empty", dest.display())));
    }
    let mut source = FrameDecoder::single(source)?;
    let mut order = Order::default();
    loop {
        let kind = u8::from_le_bytes(bytes(&mut source)?);
        if kind == END {
            break;
        }
        let mode = u32::from_le_bytes(bytes(&mut source)?) & 0o777;
        let path = text(&mut source)?;
        order.admit(kind, mode, &path)?;
        unpack_entry(&mut source, kind, mode, &dest.join(&path)).map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?;
    }
    // (its content checksum is checked at the frame's end)
    if !source.fill_buf()?.is_empty() {
        return Err(invalid("data after the bundle's last entry"));
    }
    // last, and the innermost first: a folder may be read-only. Its owner keeps the rights to
    // read, move and delete it.
    #[cfg(unix)]
    for (path, mode) in order.dirs.iter().rev() {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dest.join(path), fs::Permissions::from_mode(mode | 0o700))?;
    }
    Ok(())
}

fn unpack_entry(source: &mut impl BufRead, kind: u8, mode: u32, to: &Path) -> io::Result<()> {
    // each is made new, so a name that is another's on this file system (its case) is an error
    match kind {
        FILE => {
            let mut left = u64::from_le_bytes(bytes(source)?);
            let mut file = File::options().write(true).create_new(true).open(to)?;
            while left > 0 {
                let data = source.fill_buf()?;
                if data.is_empty() {
                    return Err(invalid("truncated"));
                }
                let n = data.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                file.write_all(&data[..n])?;
                source.consume(n);
                left -= n as u64;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            #[cfg(not(unix))]
            let _ = mode;
            Ok(())
        }
        DIR => fs::create_dir(to),
        LINK => {
            let target = text(source)?;
            check_target(&target)?;
            #[cfg(unix)]
            return std::os::unix::fs::symlink(target, to);
            #[cfg(not(unix))]
            Err(io::Error::new(io::ErrorKind::Unsupported, format!("no symlinks here (to {target})")))
        }
        _ => Err(invalid(format!("unknown entry kind {kind}"))),
    }
}

fn bytes<const N: usize>(source: &mut impl Read) -> io::Result<[u8; N]> {
    let mut out = [0u8; N];
    source.read_exact(&mut out)?;
    Ok(out)
}

fn text(source: &mut impl Read) -> io::Result<String> {
    let mut out = vec![0u8; u16::from_le_bytes(bytes(source)?) as usize];
    source.read_exact(&mut out)?;
    String::from_utf8(out).map_err(|_| invalid("a name that is not UTF-8"))
}

#[cfg(test)]
mod tests;
