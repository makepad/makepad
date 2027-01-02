//! Injects key-value files into an existing MakepadOS store image (`store.img` or `MKPLZ401`
//! `store.img.lz4`), delegating to [`makepad_os_apple_installer::host_assets`].
use crate::{input, ota_key, output, Result};
use makepad_os_apple_installer::host_assets;
use makepad_os_core::lz4_boot;
use makepad_os_core::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE, STORE_MIN_BLOCKS};
use std::path::{Path, PathBuf};

pub fn put_kv_into_store_file(store_path: &Path, entries: &[(&str, &[u8])]) -> Result<()> {
    host_assets::put_kv_into_store_file(store_path, entries)
        .map_err(|e| e.to_string())
}

/// Publish the cache and any companion keys together in one private store copy.
pub fn patch_store_cmd(args: &[std::ffi::OsString], out: &mut impl std::io::Write) -> Result<()> {
    let mut store: Option<std::path::PathBuf> = None;
    let mut owned: Vec<(String, Vec<u8>)> = Vec::new();
    let (mut cache_path, mut slabs) = (None, None);
    let mut ota_key = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--store") => {
                let p = it.next().ok_or("--store needs a path")?;
                store = Some(std::path::PathBuf::from(p));
            }
            Some("--jit-cache") => {
                if cache_path.is_some() { return Err("duplicate --jit-cache".into()); }
                cache_path = Some(Path::new(it.next().ok_or("--jit-cache needs a pack")?));
            }
            Some("--slabs") => {
                if slabs.is_some() { return Err("duplicate --slabs".into()); }
                slabs = Some(Path::new(it.next().ok_or("--slabs needs a bundle")?));
            }
            Some("--put") => {
                let spec = it.next().and_then(|v| v.to_str()).ok_or("--put needs <key>=<file>")?;
                let (key, file) = spec.split_once('=').ok_or("--put expects <key>=<file>")?;
                let (_, bytes) = input(Path::new(file))?;
                owned.push((key.to_string(), bytes));
            }
            Some("--put-str") => {
                let spec = it.next().and_then(|v| v.to_str()).ok_or("--put-str needs <key>=<text>")?;
                let (key, text) = spec.split_once('=').ok_or("--put-str expects <key>=<text>")?;
                owned.push((key.to_string(), text.as_bytes().to_vec()));
            }
            Some("--ota-key") => {
                if ota_key.is_some() { return Err("duplicate --ota-key".into()); }
                ota_key = Some(ota_key::Provisioned::take(it.next().ok_or("--ota-key needs six words, 64 hex digits or random")?)?);
            }
            _ => return Err(format!("unknown patch-store option {}", arg.to_string_lossy())),
        }
    }
    let store = store.ok_or("patch-store needs --store <store.img[.lz4]>")?;
    if let Some(key) = ota_key {
        key.announce(out)?;
        owned.push(("/etc/ota.key".into(), key.text.as_str().into()));
    }
    if owned.is_empty() && cache_path.is_none() {
        return Err("patch-store needs --jit-cache, --ota-key, --put or --put-str".into());
    }
    if slabs.is_some() && cache_path.is_none() { return Err("--slabs needs the archive it was made from: --jit-cache".into()); }
    let refs: Vec<(&str, &[u8])> = owned.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
    let count = if let Some(path) = cache_path {
        match host_assets::put_jit_cache_into_store_file(&store, path, slabs, &refs).map_err(|e| format!("--jit-cache: {e}"))? {
            host_assets::JitCacheInstall::CodeDb { keys } => refs.len() + keys,
            host_assets::JitCacheInstall::Archive => {
                return writeln!(out, "installed the WM's archive and {} other key(s) into {}", refs.len(), store.display())
                    .map_err(|e| e.to_string());
            }
        }
    } else {
        put_kv_into_store_file(&store, &refs)?;
        refs.len()
    };
    writeln!(out, "patched {count} key(s) into {}", store.display()).map_err(|e| e.to_string())
}

/// CLI handler for `apple-img unpack-store <in.store[.lz4]> <out.store.img>`: verifies and unpacks
/// an `MKPLZ401` store (or copies a verified raw `MKPSTORE`) into an uncompressed raw store image.
pub fn unpack_store_cmd(args: &[std::ffi::OsString], out: &mut impl std::io::Write) -> Result<()> {
    let [src, dst] = args else {
        return Err("usage: apple-img unpack-store <in.store[.lz4]> <out.store.img>".into());
    };
    let (src_canon, raw) = unpack_store(Path::new(src))?;
    output(Path::new(dst), &[src_canon], &raw)?;
    writeln!(out, "unpacked {} MiB raw MKPSTORE to {}", raw.len() >> 20, Path::new(dst).display())
        .map_err(|e| e.to_string())
}

/// The raw `MKPSTORE` image in an `MKPLZ401` store (or a raw one), checked to mount.
pub(crate) fn unpack_store(src: &Path) -> Result<(PathBuf, Vec<u8>)> {
    let (src_canon, bytes) = input(src)?;
    let raw = if lz4_boot::is_mkplz4(&bytes) {
        host_assets::unpack_lz4_store(&bytes).map_err(|e| e.to_string())?.1
    } else {
        bytes
    };
    if raw.len() < STORE_MIN_BLOCKS as usize * STORE_BLOCK_SIZE || raw.len() % STORE_BLOCK_SIZE != 0 {
        return Err(format!("{}: not a valid MKPSTORE image ({} bytes)", src_canon.display(), raw.len()));
    }
    let mut ws = vec![0u8; workspace_len(raw.block_count())];
    Store::mount(raw.as_slice(), &mut ws).map_err(|e| format!("invalid MKPSTORE image: {e:?}"))?;
    Ok((src_canon, raw))
}

#[cfg(test)]
pub(crate) fn format_empty_store_for_test(blocks: u64) -> Vec<u8> {
    host_assets::format_empty_store_image(blocks)
}

#[cfg(test)]
pub(crate) fn read_kv_from_raw_store_for_test(raw: Vec<u8>, key: &str) -> Vec<u8> {
    host_assets::read_kv_from_raw_store_image(raw, key)
        .unwrap_or_else(|| panic!("missing key {key} in test store"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use makepad_os_core::lz4_boot::{
        self, crc32_ieee, encode_block_entry, Lz4BootHeader, MKPLZ4_BLOCK_ENTRY_LEN,
        MKPLZ4_COMP_RAW_BIT, MKPLZ4_FLAG_BLOCK_CRC, MKPLZ4_FLAG_SHA256, MKPLZ4_HEADER_LEN,
        MKPLZ4_VERSION,
    };
    use makepad_os_core::jit_cache_pack::{fixture, RELEASE_SELECTOR_KEY};
    use makepad_os_core::jit_manifest::{PoolTarget, POOL_SELECTOR_KEY};
    use makepad_os_core::pool_wire::{record::ABI_A64_LSE, SelectorV2};
    use makepad_os_core::ota::Sha256;
    use std::fs;
    use std::path::PathBuf;

    pub(crate) fn make_lz4_container(raw: &[u8]) -> Vec<u8> {
        let bs = lz4_boot::MKPLZ4_MIN_BLOCK_SIZE as usize;
        let count = raw.len().div_ceil(bs) as u32;
        let hdr = Lz4BootHeader {
            version: MKPLZ4_VERSION,
            flags: MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC,
            uncompressed_len: raw.len() as u64,
            block_size: bs as u32,
            block_count: count,
            payload_sha256: Sha256::digest(raw),
        };
        let mut out = vec![0u8; MKPLZ4_HEADER_LEN];
        hdr.write_to((&mut out[..MKPLZ4_HEADER_LEN]).try_into().unwrap());
        let mut data = Vec::new();
        for chunk in raw.chunks(bs) {
            let entry = encode_block_entry(
                (chunk.len() as u32) | MKPLZ4_COMP_RAW_BIT,
                chunk.len() as u32,
                crc32_ieee(chunk),
            );
            out.extend_from_slice(&entry);
            data.extend_from_slice(chunk);
        }
        out.extend_from_slice(&data);
        out
    }

    fn decode_lz4(raw: &[u8]) -> Vec<u8> {
        let count = u32::from_le_bytes(raw[28..32].try_into().unwrap()) as usize;
        let table_end = MKPLZ4_HEADER_LEN + count * MKPLZ4_BLOCK_ENTRY_LEN;
        let hdr = lz4_boot::parse_header_prefix(&raw[..table_end], raw.len(), 64 << 20).unwrap();
        let mut out = vec![0u8; hdr.uncompressed_len as usize];
        for b in lz4_boot::blocks(raw, &hdr) {
            lz4_boot::decode_block(&b, raw, &mut out[b.raw_off..b.raw_off + b.raw_len]).unwrap();
        }
        assert_eq!(Sha256::digest(&out), hdr.payload_sha256);
        out
    }

    pub(crate) struct Temp(pub PathBuf);

    impl Temp {
        pub(crate) fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("apple-img-{name}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    /// An archive of `app` with code of its own for each `revision`.
    pub(crate) fn pool_archive(target: PoolTarget, app: &str, features: u32, revision: u8) -> Vec<u8> {
        use makepad_os_core::{jit_manifest::pool_app_digest, pool_wire::{recipe::{AppKey, AppSeal}, Digest32}};
        let id = |n| Digest32([n; 32]);
        fixture::archive(target.arch(), &[AppSeal {
            key: AppKey { app_id_digest: pool_app_digest(app), target_triple_digest: target.digest(), profile_digest: id(1) },
            source_seal: id(revision), std_digest: id(3), abi: id(4), codegen_id: id(5), host_provided_abi: id(6),
            feature_flags: u64::from(features), profile_flags: 0, build_env_digest: id(7),
        }], revision)
    }

    /// [`pool_archive`] of an app sealed as `seal`, with its CPU features.
    pub(crate) fn sealed_pool_archive(target: PoolTarget, seal: makepad_os_core::pool_wire::recipe::AppSeal) -> Vec<u8> {
        fixture::archive(target.arch(), &[seal], 1)
    }

    #[test]
    fn pool_install_is_private_preserves_bonds_and_retries_without_advancing() {
        let root = Temp::new("pool");
        let archive = root.0.join("cache.pack");
        let lse = PoolTarget::Aarch64LinuxLse;
        let good = pool_archive(lse, "wm", ABI_A64_LSE, 1);
        for compressed in [false, true] {
            let store = root.0.join(if compressed { "store.img.lz4" } else { "store.img" });
            fs::write(&store, format_empty_store_for_test(32)).unwrap();
            put_kv_into_store_file(&store, &[("/etc/bt/paired.bin", b"bonds"), ("/etc/bt/bd_addr", b"abcdef")]).unwrap();
            if compressed {
                let mut packed = make_lz4_container(&fs::read(&store).unwrap());
                let mut hdr = lz4_boot::parse_header(&packed, 1 << 20).unwrap();
                hdr.flags |= lz4_boot::MKPLZ4_FLAG_ARM64_BRANCHES;
                hdr.write_to((&mut packed[..MKPLZ4_HEADER_LEN]).try_into().unwrap());
                fs::write(&store, packed).unwrap();
            }
            let run = |bytes: &[u8]| {
                fs::write(&archive, bytes).unwrap();
                patch_store_cmd(&["--store".into(), store.clone().into_os_string(), "--jit-cache".into(),
                    archive.clone().into_os_string(), "--put-str".into(), "/extra=ok".into()], &mut Vec::new())
            };
            let before = fs::read(&store).unwrap();
            let mut corrupt = good.clone();
            *corrupt.last_mut().unwrap() ^= 1;
            for invalid in [corrupt, good[..good.len()-1].to_vec(), pool_archive(lse, "wm", 1 << 31, 1)] {
                assert!(run(&invalid).is_err());
                assert_eq!(fs::read(&store).unwrap(), before);
            }
            run(&good).unwrap();
            let installed = fs::read(&store).unwrap();
            let raw = if compressed {
                let hdr = lz4_boot::parse_header(&installed, 1 << 20).unwrap();
                assert_ne!(hdr.flags & lz4_boot::MKPLZ4_FLAG_ARM64_BRANCHES, 0);
                decode_lz4(&installed)
            } else { installed.clone() };
            host_assets::validate_apple_store(&raw).unwrap();
            let read = |key| read_kv_from_raw_store_for_test(raw.clone(), key);
            let selector = read(RELEASE_SELECTOR_KEY);
            assert_eq!(SelectorV2::decode(&selector).unwrap().current.generation, 1);
            assert_eq!(read("/etc/bt/paired.bin"), b"bonds");
            assert_eq!(read("/etc/bt/bd_addr"), b"abcdef");
            assert_eq!(read("/extra"), b"ok");
            for (target, app, bits) in [
                (PoolTarget::Aarch64LinuxLlsc, "wm", 0), (PoolTarget::X86_64Linux, "wm", 0),
                (PoolTarget::Aarch64MacosLse, "desktop", ABI_A64_LSE), (PoolTarget::X86_64Macos, "desktop", 0),
                (lse, "dso", ABI_A64_LSE),
            ] {
                assert!(run(&pool_archive(target, app, bits, 1)).is_err(), "{target:?} {app}");
                assert_eq!(fs::read(&store).unwrap(), installed);
            }
            fs::write(&archive, &good).unwrap();
            let install = |keys: &[(&str, &[u8])]| host_assets::put_jit_cache_into_store_file(&store, &archive, None, keys);
            assert!(install(&[("/cache/other", b"bad")]).is_err());
            assert_eq!(fs::read(&store).unwrap(), installed);
            install(&[]).unwrap();
            assert_eq!(fs::read(&store).unwrap(), installed);
            fs::write(&store, &before).unwrap();
            let error = install(&[("/large", &vec![0; raw.len()])]).unwrap_err().to_string();
            assert!(error.contains("NoSpace"), "{error}");
            assert_eq!(fs::read(&store).unwrap(), before);
        }
    }

    #[test]
    fn patch_store_installs_a_checked_codedb_bundle_and_refuses_retired_keys_before_publishing() {
        use makepad_os_core::store::{bundle_encode, bundle_len};
        let seal = "ab".repeat(32);
        let (meta, root) = (format!("/cache/codedb/{seal}/{seal}.meta"), format!("/cache/codedb/{seal}/root"));
        let dir = Temp::new("cache");
        let root_dir = &dir.0;
        let store = root_dir.join("store.img.lz4");
        let pack = root_dir.join("jit-cache.pack");
        fs::write(&store, make_lz4_container(&format_empty_store_for_test(64))).unwrap();
        let run = |keys: &[(&str, &[u8])]| {
            let mut files: Vec<_> = keys.iter().map(|&(key, value)| (key.strip_prefix("/cache/codedb/").unwrap_or(key).as_bytes(), value)).collect();
            files.sort_unstable();
            let mut bundle = vec![0; bundle_len(files.iter().map(|(p, d)| (p.len(), d.len())))];
            bundle_encode(&files, &mut bundle).unwrap();
            fs::write(&pack, bundle).unwrap();
            let options = ["--store".into(), store.clone().into_os_string(), "--jit-cache".into(), pack.clone().into_os_string()];
            patch_store_cmd(&options, &mut Vec::new())
        };
        let set_key = |key: &str, out: &mut Vec<u8>| patch_store_cmd(&["--store".into(), store.clone().into_os_string(), "--ota-key".into(), key.into()], out);
        let held = || String::from_utf8(read_kv_from_raw_store_for_test(decode_lz4(&fs::read(&store).unwrap()), "/etc/ota.key")).unwrap();
        let mut said = Vec::new();
        set_key("Abacus ability above absorb zoology zucchini", &mut said).unwrap();
        assert_eq!(held(), "abacus-ability-above-absorb-zoology-zucchini");
        assert!(!String::from_utf8(said).unwrap().contains("abacus"));
        assert!(set_key("abacus", &mut Vec::new()).unwrap_err().contains("six words"));
        #[cfg(unix)]
        {
            let mut said = Vec::new();
            set_key("random", &mut said).unwrap();
            assert_eq!(String::from_utf8(said).unwrap().matches(&held()).count(), 1, "shown once");
        }
        run(&[(&meta, b"meta"), (&root, b"root")]).unwrap();
        let before = fs::read(&store).unwrap();
        let raw = decode_lz4(&before);
        assert_eq!(read_kv_from_raw_store_for_test(raw.clone(), &meta), b"meta");
        assert_eq!(read_kv_from_raw_store_for_test(raw, &root), b"root");
        for other in ["cache/jit_code_snap.bin", "cache/relax/app.rcs", &POOL_SELECTOR_KEY[1..], &RELEASE_SELECTOR_KEY[1..]] {
            assert!(run(&[(other, b"x")]).unwrap_err().contains("not a CodeDB file"), "{other}");
            assert!(run(&[(&root, b"root"), (other, b"x")]).unwrap_err().contains("not a CodeDB file"), "{other}");
            assert_eq!(fs::read(&store).unwrap(), before);
        }

        let mut previous = None;
        for revision in [1, 2] {
            fs::write(&pack, pool_archive(PoolTarget::Aarch64LinuxLse, "wm", ABI_A64_LSE, revision)).unwrap();
            host_assets::put_jit_cache_into_store_file(&store, &pack, None, &[]).unwrap();
            let raw = decode_lz4(&fs::read(&store).unwrap());
            let bytes = read_kv_from_raw_store_for_test(raw.clone(), RELEASE_SELECTOR_KEY);
            let selector = SelectorV2::decode(&bytes).unwrap();
            assert_eq!(selector.current.generation, u64::from(revision));
            assert_eq!(selector.previous, previous);
            previous = Some(selector.current);
            assert_eq!(read_kv_from_raw_store_for_test(raw.clone(), &meta), b"meta");
            assert_eq!(read_kv_from_raw_store_for_test(raw, &root), b"root");
        }
    }

    #[test]
    fn patch_store_installs_an_archives_slabs_with_it_or_neither() {
        use makepad_os_core::jit_cache_pack::{inspect_archive, SlabsBundle, SLABS_DIR};
        let dir = Temp::new("slabs");
        let [store, pack, bundle] = ["store.img", "cache.pack", "slabs.bundle"].map(|name| dir.0.join(name));
        fs::write(&store, format_empty_store_for_test(256)).unwrap();
        let archives = [1, 2].map(|revision| pool_archive(PoolTarget::Aarch64LinuxLse, "wm", ABI_A64_LSE, revision));
        let slabs = archives.each_ref().map(|archive| fixture::slabs(&inspect_archive(&archive[..], PoolTarget::Aarch64LinuxLse, None,
            &mut vec![0; 1 << 16], &makepad_os_core::pool_wire::NeverCancel).unwrap()));
        let run = |archive: Option<&[u8]>, slabs: &[u8]| {
            fs::write(&bundle, slabs).unwrap();
            let mut args = vec!["--store".into(), store.clone().into_os_string(), "--slabs".into(), bundle.clone().into_os_string(), "--put-str".into(), "/extra=ok".into()];
            if let Some(archive) = archive {
                fs::write(&pack, archive).unwrap();
                args.extend(["--jit-cache".into(), pack.clone().into_os_string()]);
            }
            patch_store_cmd(&args, &mut Vec::new())
        };
        for (archive, slabs) in archives.iter().zip(&slabs) {
            run(Some(archive), slabs).unwrap();
            let raw = fs::read(&store).unwrap();
            host_assets::validate_apple_store(&raw).unwrap();
            for (key, value) in SlabsBundle::open(slabs.clone()).unwrap().files() {
                assert_eq!(read_kv_from_raw_store_for_test(raw.clone(), &key), value, "{key}");
            }
        }
        let before = fs::read(&store).unwrap();
        assert!(run(Some(&archives[0]), &slabs[1]).unwrap_err().contains("another archive"));
        assert!(run(None, &slabs[1]).unwrap_err().contains("--jit-cache"));
        let mut damaged = slabs[1].clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(run(Some(&archives[1]), &damaged).is_err());
        assert!(put_kv_into_store_file(&store, &[(&format!("{SLABS_DIR}launch-{}", "ab".repeat(32)), b"x")]).is_err());
        assert_eq!(fs::read(&store).unwrap(), before);
    }

    #[test]
    fn patch_store_updates_raw_and_lz4_stores_preserving_existing_keys() {
        let dir = Temp::new("store-patch");
        let root = &dir.0;
        for (name, compressed) in [("store.img", false), ("store.img.lz4", true)] {
            let p = root.join(name);
            let raw = format_empty_store_for_test(64);
            fs::write(&p, &raw).unwrap();
            put_kv_into_store_file(&p, &[("/keep/me", b"preserved")]).unwrap();
            if compressed {
                let seeded = fs::read(&p).unwrap();
                fs::write(&p, make_lz4_container(&seeded)).unwrap();
            }

            put_kv_into_store_file(
                &p,
                &[
                    ("/firmware/brcm/brcmbt4388c2-sakhalin.bin", b"fw-bytes"),
                    ("/etc/bt/paired.bin", b"MKPBT001-stub"),
                ],
            )
            .unwrap();

            let patched = fs::read(&p).unwrap();
            let decoded = if compressed { decode_lz4(&patched) } else { patched };
            assert_eq!(read_kv_from_raw_store_for_test(decoded.clone(), "/keep/me"), b"preserved");
            assert_eq!(
                read_kv_from_raw_store_for_test(decoded.clone(), "/firmware/brcm/brcmbt4388c2-sakhalin.bin"),
                b"fw-bytes"
            );
            assert_eq!(read_kv_from_raw_store_for_test(decoded, "/etc/bt/paired.bin"), b"MKPBT001-stub");
        }
    }
}
