//! `makepad-kvm disk gpt ...`: GPT disk images for the NVMe tests (lane 5A).
//!
//! `create` makes the disk an SSD shared with other operating systems looks like: a GPT with
//! an EFI system partition, a basic-data partition and a Linux partition, each filled with a
//! pattern seeded by its LBAs, and (unless `--no-store`) one MakepadOS partition holding a
//! formatted store. `verify` then answers the one question the NVMe gate asks: did anything
//! outside the MakepadOS partition change? Every such LBA is known in advance (the table is
//! made again from the image's size, the patterns from the LBA numbers, the gaps are zero), so
//! no reference copy is needed. `show` prints the table, the write window `gpt::examine`
//! grants and the store in it; `get` reads one of its keys.
//!
//! The layout depends only on the image's size and LBA size, in units of an eighth of the
//! image: a 1 MiB gap, three foreign partitions of an eighth each, the MakepadOS partition up
//! to the last MiB.

use makepad_os_core::gpt::{self, GptEntry, GptHeader, GptRefusal, LbaRead, LbaWrite, NsGeometry, WriteWindow, GPT_TABLE_ENTRIES, MAKEPADOS_STORE_TYPE_GUID};
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::FileExt;

const ESP_TYPE_GUID: [u8; 16] = [0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B];
const BASIC_DATA_TYPE_GUID: [u8; 16] = [0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7];
const LINUX_FS_TYPE_GUID: [u8; 16] = [0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4];
const FOREIGN_TYPES: [[u8; 16]; 3] = [ESP_TYPE_GUID, BASIC_DATA_TYPE_GUID, LINUX_FS_TYPE_GUID];
/// Test images all carry the same GUIDs: an image is told from another by its file.
const DISK_GUID: [u8; 16] = *b"MKPOS-TEST-DISK0";
const PART_GUID: [u8; 16] = *b"MKPOS-TEST-PART0";
const MIN_MEGABYTES: u64 = 8;
const MIB: u64 = 1 << 20;

/// A raw image file as a disk of 512 B or 4 KiB LBAs.
struct ImageFile {
    file: File,
    lba_shift: u8,
    lba_count: u64,
}

impl ImageFile {
    fn create(path: &str, megabytes: u64, lba_shift: u8) -> Result<Self, String> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path).map_err(|e| format!("{path}: {e}"))?;
        file.set_len(megabytes * MIB).map_err(|e| format!("{path}: {e}"))?;
        Ok(Self { file, lba_shift, lba_count: megabytes * MIB >> lba_shift })
    }

    /// Opens an image and finds its LBA size by where the GPT header is.
    fn open(path: &str) -> Result<Self, String> {
        let file = OpenOptions::new().read(true).write(true).open(path).map_err(|e| format!("{path}: {e}"))?;
        let len = file.metadata().map_err(|e| format!("{path}: {e}"))?.len();
        if len % MIB != 0 || len < MIN_MEGABYTES * MIB {
            return Err(format!("{path}: {len} bytes is not a GPT test image (whole MiB, at least {MIN_MEGABYTES})"));
        }
        let mut signature = [0u8; 8];
        for lba_shift in [9u8, 12] {
            if file.read_exact_at(&mut signature, 1 << lba_shift).is_ok() && signature == gpt::GPT_SIGNATURE {
                return Ok(Self { file, lba_shift, lba_count: len >> lba_shift });
            }
        }
        Err(format!("{path}: no GPT header at LBA 1, for 512 B or 4 KiB LBAs"))
    }

    fn geometry(&self) -> NsGeometry {
        NsGeometry { lba_count: self.lba_count, lba_shift: self.lba_shift }
    }

    fn megabytes(&self) -> u64 {
        (self.lba_count << self.lba_shift) / MIB
    }

    fn examine(&mut self) -> Result<WriteWindow, GptRefusal> {
        let geometry = self.geometry();
        let mut scratch = vec![0u8; 2 << self.lba_shift];
        gpt::examine(self, &geometry, &mut scratch)
    }

    /// The window as the store's block device.
    fn partition<'a>(&'a self, window: &WriteWindow) -> PartFile<'a> {
        PartFile { file: &self.file, base: window.first_lba() << self.lba_shift, blocks: window.blocks_4k() }
    }
}

impl LbaRead for ImageFile {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.file.read_exact_at(buf, lba << self.lba_shift).map_err(|_| HalError::Io)
    }
}

impl LbaWrite for ImageFile {
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
        self.file.write_all_at(buf, lba << self.lba_shift).map_err(|_| HalError::Io)
    }
}

/// The 4 KiB blocks of the write window inside an image file.
struct PartFile<'a> {
    file: &'a File,
    base: u64,
    blocks: u64,
}

impl PartFile<'_> {
    fn offset(&self, start_block: u64, len: usize) -> Result<u64, HalError> {
        if len % STORE_BLOCK_SIZE != 0 || start_block.checked_add((len / STORE_BLOCK_SIZE) as u64).is_none_or(|end| end > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        Ok(self.base + start_block * STORE_BLOCK_SIZE as u64)
    }
}

impl BlockDevice for PartFile<'_> {
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let at = self.offset(start_block, buf.len())?;
        self.file.read_exact_at(buf, at).map_err(|_| HalError::Io)
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        let at = self.offset(start_block, buf.len())?;
        self.file.write_all_at(buf, at).map_err(|_| HalError::Io)
    }
    fn flush(&mut self) -> Result<(), HalError> {
        self.file.sync_data().map_err(|_| HalError::Io)
    }
}

/// The table of a test image of `megabytes`: three foreign partitions, then the MakepadOS one.
fn layout(megabytes: u64, lba_shift: u8, with_store: bool) -> Vec<GptEntry> {
    let lbas_per_mib = MIB >> lba_shift;
    let eighth = megabytes / 8;
    let range = |first_mib: u64, end_mib: u64| (first_mib * lbas_per_mib, end_mib * lbas_per_mib - 1);
    let mut unique = PART_GUID;
    let mut entries = Vec::new();
    let mut add = |type_guid: [u8; 16], (first_lba, last_lba): (u64, u64)| {
        unique[15] = b'0' + entries.len() as u8;
        entries.push(GptEntry { type_guid, unique_guid: unique, first_lba, last_lba, attrs: 0 });
    };
    for (n, type_guid) in FOREIGN_TYPES.into_iter().enumerate() {
        add(type_guid, range(1 + n as u64 * eighth, 1 + (n as u64 + 1) * eighth));
    }
    if with_store {
        add(MAKEPADOS_STORE_TYPE_GUID, range(1 + 3 * eighth, megabytes - 1));
    }
    entries
}

/// What a foreign partition holds at `lba`: bytes that depend on the LBA alone.
fn pattern(lba: u64, out: &mut [u8]) {
    let mut x = (lba + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    for chunk in out.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        chunk.copy_from_slice(&x.to_le_bytes()[..chunk.len()]);
    }
}

/// The GPT's own LBAs as `write_table` makes them, kept in memory.
struct TableLbas(BTreeMap<u64, Vec<u8>>);

impl LbaWrite for TableLbas {
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
        self.0.insert(lba, buf.to_vec());
        Ok(())
    }
}

/// Makes the image: the table, the foreign partitions' patterns, and in the MakepadOS
/// partition a formatted store, or with `format_request` only a request to format it.
fn create(path: &str, megabytes: u64, lba_shift: u8, with_store: bool, format_request: bool) -> Result<(), String> {
    if megabytes < MIN_MEGABYTES {
        return Err(format!("size {megabytes}: a GPT test image is at least {MIN_MEGABYTES} MiB"));
    }
    let mut image = ImageFile::create(path, megabytes, lba_shift)?;
    let entries = layout(megabytes, lba_shift, with_store);
    let geometry = image.geometry();
    gpt::write_table(&mut image, &geometry, DISK_GUID, &entries).map_err(|e| format!("{path}: the table was not written: {e:?}"))?;
    let lba_size = 1usize << lba_shift;
    let mut chunk = vec![0u8; MIB as usize];
    for entry in entries.iter().filter(|entry| entry.type_guid != MAKEPADOS_STORE_TYPE_GUID) {
        let mut lba = entry.first_lba;
        while lba <= entry.last_lba {
            let lbas = (entry.last_lba - lba + 1).min((chunk.len() / lba_size) as u64);
            let bytes = &mut chunk[..lbas as usize * lba_size];
            for (n, out) in bytes.chunks_mut(lba_size).enumerate() {
                pattern(lba + n as u64, out);
            }
            image.write(lba, bytes).map_err(|e| format!("{path}: partition data was not written: {e:?}"))?;
            lba += lbas;
        }
    }
    if with_store {
        let window = image.examine().map_err(|refusal| format!("{path}: the table just written is refused: {refusal:?}"))?;
        let mut partition = image.partition(&window);
        if format_request {
            let mut block = vec![0u8; STORE_BLOCK_SIZE];
            let (disk_guid, part_guid) = window.guids();
            gpt::encode_format_request(&mut block, disk_guid, part_guid);
            partition.write_blocks(0, &block).map_err(|e| format!("{path}: the format request was not written: {e:?}"))?;
        } else {
            let mut workspace = vec![0u8; workspace_len(partition.block_count())];
            Store::format(&mut partition, &mut workspace).map_err(|e| format!("{path}: the store was not formatted: {e:?}"))?;
        }
    }
    image.file.sync_data().map_err(|e| format!("{path}: {e}"))
}

struct Verdict {
    lbas_checked: u64,
    with_store: bool,
    foreign_changed: u64,
    /// The first few changed LBAs.
    examples: Vec<u64>,
}

/// Compares every LBA outside the MakepadOS partition with what `create` put there.
fn verify(path: &str) -> Result<Verdict, String> {
    let mut image = ImageFile::open(path)?;
    let with_store = match image.examine() {
        Ok(_) => true,
        Err(GptRefusal::NoStorePartition) => false,
        Err(refusal) => return Err(format!("{path}: the GPT is refused: {refusal:?}")),
    };
    let entries = layout(image.megabytes(), image.lba_shift, with_store);
    let mut table = TableLbas(BTreeMap::new());
    gpt::write_table(&mut table, &image.geometry(), DISK_GUID, &entries).map_err(|e| format!("{path}: no table for this size: {e:?}"))?;
    let (foreign, store): (Vec<&GptEntry>, Vec<&GptEntry>) = entries.iter().partition(|entry| entry.type_guid != MAKEPADOS_STORE_TYPE_GUID);

    let lba_size = 1usize << image.lba_shift;
    let mut chunk = vec![0u8; MIB as usize];
    let mut want = vec![0u8; lba_size];
    let mut verdict = Verdict { lbas_checked: 0, with_store, foreign_changed: 0, examples: Vec::new() };
    let mut lba = 0;
    while lba < image.lba_count {
        let lbas = (image.lba_count - lba).min((chunk.len() / lba_size) as u64);
        let bytes = &mut chunk[..lbas as usize * lba_size];
        image.read(lba, bytes).map_err(|e| format!("{path}: LBA {lba} was not read: {e:?}"))?;
        for (n, got) in bytes.chunks(lba_size).enumerate() {
            let at = lba + n as u64;
            if store.iter().any(|entry| (entry.first_lba..=entry.last_lba).contains(&at)) {
                continue;
            }
            let expected: &[u8] = if let Some(table_lba) = table.0.get(&at) {
                table_lba
            } else if foreign.iter().any(|entry| (entry.first_lba..=entry.last_lba).contains(&at)) {
                pattern(at, &mut want);
                &want
            } else {
                want.fill(0);
                &want
            };
            verdict.lbas_checked += 1;
            if got != expected {
                verdict.foreign_changed += 1;
                if verdict.examples.len() < 8 {
                    verdict.examples.push(at);
                }
            }
        }
        lba += lbas;
    }
    Ok(verdict)
}

/// A GUID as text: the first three fields are stored little-endian.
fn guid_text(g: &[u8; 16]) -> String {
    let mut text = String::new();
    for (n, &i) in [3usize, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15].iter().enumerate() {
        if matches!(n, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        let _ = write!(text, "{:02X}", g[i]);
    }
    text
}

fn type_name(type_guid: &[u8; 16]) -> String {
    match *type_guid {
        ESP_TYPE_GUID => "esp".into(),
        BASIC_DATA_TYPE_GUID => "basic-data".into(),
        LINUX_FS_TYPE_GUID => "linux-fs".into(),
        MAKEPADOS_STORE_TYPE_GUID => "makepados-store".into(),
        _ => guid_text(type_guid),
    }
}

/// The table, the write window, and the store in it, one item a line.
fn show(path: &str) -> Result<String, String> {
    let mut image = ImageFile::open(path)?;
    let lba_size = 1usize << image.lba_shift;
    let mut lba = vec![0u8; lba_size];
    image.read(1, &mut lba).map_err(|e| format!("{path}: LBA 1 was not read: {e:?}"))?;
    let header = GptHeader::decode(&lba).ok_or_else(|| format!("{path}: the primary GPT header is not valid"))?;
    let entry_size = header.entry_size as usize;
    if header.num_entries > GPT_TABLE_ENTRIES || entry_size < gpt::GPT_ENTRY_LEN || entry_size > lba_size || lba_size % entry_size != 0 {
        return Err(format!("{path}: a table of {} entries of {} bytes is not one of a test image", header.num_entries, header.entry_size));
    }
    let mut text = String::new();
    let _ = writeln!(text, "gpt: lba_size={lba_size} lbas={} disk_guid={} usable={}..{}", image.lba_count, guid_text(&header.disk_guid), header.first_usable, header.last_usable);
    for index in 0..header.num_entries as usize {
        if index * entry_size % lba_size == 0 {
            let at = header.entries_lba + (index * entry_size / lba_size) as u64;
            image.read(at, &mut lba).map_err(|e| format!("{path}: LBA {at} was not read: {e:?}"))?;
        }
        let entry = GptEntry::decode(&lba[index * entry_size % lba_size..]);
        if !entry.is_unused() {
            let kib = (entry.last_lba + 1).saturating_sub(entry.first_lba) << image.lba_shift >> 10;
            let _ = writeln!(text, "partition: index={index} type={} first_lba={} last_lba={} kib={kib} guid={}", type_name(&entry.type_guid), entry.first_lba, entry.last_lba, guid_text(&entry.unique_guid));
        }
    }
    let window = match image.examine() {
        Ok(window) => window,
        Err(refusal) => {
            let _ = writeln!(text, "window: refused ({refusal:?})");
            return Ok(text);
        }
    };
    let _ = writeln!(text, "window: first_lba={} last_lba={} blocks_4k={}", window.first_lba(), window.last_lba(), window.blocks_4k());
    let mut partition = image.partition(&window);
    let mut block = vec![0u8; STORE_BLOCK_SIZE];
    partition.read_blocks(0, &mut block).map_err(|e| format!("{path}: the window's first block was not read: {e:?}"))?;
    let _ = writeln!(text, "format_request: {}", if gpt::decode_format_request(&block, &window) { "yes" } else { "no" });
    let mut workspace = vec![0u8; workspace_len(partition.block_count())];
    let mut store = match Store::mount(&mut partition, &mut workspace) {
        Ok(store) => store,
        Err(HalError::NotFound) => {
            let _ = writeln!(text, "store: none");
            return Ok(text);
        }
        Err(e) => return Err(format!("{path}: store: {e:?}")),
    };
    let sb = *store.superblock();
    let _ = writeln!(text, "store: generation={} blocks={} free={} keys={} extents={}", sb.generation, sb.total_blocks, store.free_blocks(), store.kv_count(), store.extent_count());
    let mut keys = Vec::new();
    store.for_each_kv(b"", |rec| keys.push(*rec)).map_err(|e| format!("{path}: key directory: {e:?}"))?;
    for rec in &keys {
        let _ = writeln!(text, "key: name={} bytes={} crc32={:#010x}", String::from_utf8_lossy(rec.key()), rec.byte_len, rec.payload_crc32);
    }
    Ok(text)
}

/// Runs `f` on the store in the image's MakepadOS partition.
fn with_store<R>(path: &str, f: impl FnOnce(&mut Store<&mut PartFile>) -> Result<R, HalError>) -> Result<R, String> {
    let mut image = ImageFile::open(path)?;
    let window = image.examine().map_err(|refusal| format!("{path}: no write window: {refusal:?}"))?;
    let mut partition = image.partition(&window);
    let mut workspace = vec![0u8; workspace_len(partition.block_count())];
    let mut store = Store::mount(&mut partition, &mut workspace).map_err(|e| format!("{path}: store: {e:?}"))?;
    f(&mut store).map_err(|e| format!("{path}: store: {e:?}"))
}

/// The value of `key` in the image's store.
fn get(path: &str, key: &str) -> Result<Vec<u8>, String> {
    with_store(path, |store| {
        let rec = store.stat_kv(key.as_bytes())?.ok_or(HalError::NotFound)?;
        let mut value = vec![0u8; rec.byte_len as usize];
        let len = store.get_kv(key.as_bytes(), &mut value)?;
        value.truncate(len);
        Ok(value)
    })
    .map_err(|why| format!("{key}: {why}"))
}

pub const USAGE: &str = "makepad-kvm disk gpt create <image> <megabytes> [--lba 512|4096] [--no-store | --format-request]
makepad-kvm disk gpt show <image>
makepad-kvm disk gpt verify <image>
makepad-kvm disk gpt get <image> <key>";

/// `makepad-kvm disk gpt ...`.
pub fn command(args: &[String]) -> Result<i32, String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["create", path, megabytes, ref flags @ ..] => {
            let megabytes: u64 = megabytes.parse().map_err(|_| format!("size `{megabytes}`: expected megabytes"))?;
            let (mut lba_shift, mut with_store, mut format_request) = (9u8, true, false);
            let mut flags = flags.iter();
            while let Some(&flag) = flags.next() {
                match (flag, flags.as_slice().first()) {
                    ("--lba", Some(&"512")) => lba_shift = 9,
                    ("--lba", Some(&"4096")) => lba_shift = 12,
                    ("--no-store", _) => with_store = false,
                    ("--format-request", _) => format_request = true,
                    _ => return Err(format!("usage:\n{USAGE}")),
                }
                if flag == "--lba" {
                    flags.next();
                }
            }
            if format_request && !with_store {
                return Err("--format-request needs the MakepadOS partition: it cannot go with --no-store".into());
            }
            create(path, megabytes, lba_shift, with_store, format_request)?;
            print!("{}", show(path)?);
        }
        ["show", path] => print!("{}", show(path)?),
        ["verify", path] => {
            let verdict = verify(path)?;
            for lba in &verdict.examples {
                eprintln!("gpt verify: LBA {lba} outside the MakepadOS partition is not what the image was made with");
            }
            println!("gpt verify: lbas_checked={} store_partition={} foreign_changed={}", verdict.lbas_checked, if verdict.with_store { "yes" } else { "no" }, verdict.foreign_changed);
            return Ok(i32::from(verdict.foreign_changed != 0));
        }
        ["get", path, key] => std::io::stdout().write_all(&get(path, key)?).map_err(|e| e.to_string())?,
        _ => return Err(format!("usage:\n{USAGE}")),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test image in the temporary folder, removed when the test ends.
    struct TempImage(String);

    impl TempImage {
        fn new(tag: &str) -> Self {
            Self(std::env::temp_dir().join(format!("makepad_gpt_image_{}_{tag}.img", std::process::id())).to_string_lossy().into_owned())
        }
        /// Flips one bit of the byte at `offset`.
        fn flip(&self, offset: u64) {
            let file = OpenOptions::new().read(true).write(true).open(&self.0).expect("the image opens");
            let mut byte = [0u8; 1];
            file.read_exact_at(&mut byte, offset).expect("the byte is read");
            file.write_all_at(&[byte[0] ^ 0x10], offset).expect("the byte is written");
        }
    }

    impl Drop for TempImage {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn gpt_image_create_show_verify_roundtrip() {
        // 8 MiB of 512 B LBAs: foreign partitions of 1 MiB at 1, 2 and 3 MiB, the store's
        // from 4 MiB to 7 MiB.
        let image = TempImage::new("512");
        let path = image.0.as_str();
        create(path, 8, 9, true, false).expect("the image is made");
        let text = show(path).expect("the image is shown");
        for line in [
            "gpt: lba_size=512 lbas=16384 disk_guid=4F504B4D-2D53-4554-5354-2D4449534B30 usable=34..16350\n",
            "partition: index=0 type=esp first_lba=2048 last_lba=4095 kib=1024 ",
            "partition: index=1 type=basic-data first_lba=4096 last_lba=6143 kib=1024 ",
            "partition: index=2 type=linux-fs first_lba=6144 last_lba=8191 kib=1024 ",
            "partition: index=3 type=makepados-store first_lba=8192 last_lba=14335 kib=3072 ",
            "window: first_lba=8192 last_lba=14335 blocks_4k=768\n",
            "format_request: no\n",
            "store: generation=1 blocks=768 ",
        ] {
            assert!(text.contains(line), "`show` prints `{}`; it printed:\n{text}", line.trim_end());
        }
        let verdict = verify(path).expect("the image is verified");
        assert!(verdict.with_store, "the store partition is found");
        assert_eq!(verdict.foreign_changed, 0, "a fresh image has nothing changed outside the store partition");
        assert_eq!(verdict.lbas_checked, 16384 - 6144, "every LBA outside the store partition is checked");

        // The store in the partition works, and using it changes nothing outside.
        with_store(path, |store| store.put_kv(b"/test/key", b"written through the window")).expect("a key is put");
        assert_eq!(get(path, "/test/key").expect("the key is read"), b"written through the window", "the key reads back");
        assert!(show(path).expect("shown again").contains("key: name=/test/key bytes=26 "), "`show` lists the key");
        assert!(get(path, "/test/none").is_err(), "a missing key is an error");
        assert_eq!(verify(path).expect("verified again").foreign_changed, 0, "writes inside the store partition are not foreign changes");

        // One changed bit anywhere outside it is counted: a foreign partition, a gap, the
        // protective MBR. Put back, the image is clean again.
        for (offset, what) in [(3 * MIB + 5, "a foreign partition"), (100 * 512 + 1, "the gap before the first partition"), (7 * MIB + 9, "the gap after the store partition"), (446, "the protective MBR")] {
            image.flip(offset);
            let verdict = verify(path).expect("a changed image is still verified");
            assert_eq!((verdict.foreign_changed, verdict.examples.as_slice()), (1, &[offset / 512][..]), "one changed LBA in {what}");
            image.flip(offset);
        }
        assert_eq!(verify(path).expect("verified after the repairs").foreign_changed, 0, "the repaired image is clean");
        // A damaged table is no image to count in: the GPT is refused.
        image.flip(2 * 512 + 3 * 128 + 40);
        assert!(verify(path).is_err_and(|why| why.contains("EntriesCrc")), "a changed partition entry is refused, not counted");

        // 4 KiB LBAs: the same bytes for the store partition.
        let image_4k = TempImage::new("4k");
        create(&image_4k.0, 8, 12, true, false).expect("the 4 KiB image is made");
        let text = show(&image_4k.0).expect("the 4 KiB image is shown");
        assert!(text.contains("gpt: lba_size=4096 lbas=2048 ") && text.contains("window: first_lba=1024 last_lba=1791 blocks_4k=768\n"), "the 4 KiB image has the same window:\n{text}");
        assert_eq!(verify(&image_4k.0).expect("the 4 KiB image is verified").foreign_changed, 0, "a fresh 4 KiB image is clean");

        // Without the MakepadOS partition there is no window, and every LBA is checked.
        create(path, 8, 9, false, false).expect("an image without a store partition");
        assert!(show(path).expect("shown").contains("window: refused (NoStorePartition)\n"), "no store partition, no window");
        let verdict = verify(path).expect("verified");
        assert_eq!((verdict.with_store, verdict.foreign_changed, verdict.lbas_checked), (false, 0, 16384), "an image without a store partition is clean as a whole");

        // A format request instead of a store.
        create(path, 8, 9, true, true).expect("an image with a format request");
        let text = show(path).expect("shown");
        assert!(text.contains("format_request: yes\n") && text.contains("store: none\n"), "the partition holds a request and no store:\n{text}");
        assert_eq!(verify(path).expect("verified").foreign_changed, 0, "a format request is inside the store partition");
        assert!(create(path, 7, 9, true, false).is_err(), "an image below 8 MiB is refused");
    }
}
