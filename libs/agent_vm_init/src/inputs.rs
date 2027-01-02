// SPDX-License-Identifier: MIT OR Apache-2.0
//! Expand authenticated job archives in the disposable Linux clone. The
//! PTY child owns extraction, so cancellation and output keep working.
#![forbid(unsafe_code)]

use crate::pty::SpawnSpec;
use makepad_agent_vm_proto::{build_input, BUILD_ARCHIVES};
use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

pub const EXEC: &str = "--devhub-inputs";

pub(crate) fn with_inputs(mut spec: SpawnSpec) -> SpawnSpec {
    if spec.env.iter().any(|(_, path)| build_input(path).is_some()) {
        let bin = std::mem::replace(&mut spec.bin, "/proc/self/exe".into());
        spec.args.splice(..0, [EXEC.into(), bin]);
    }
    spec
}

pub fn exec(bin: &str, args: &[String]) -> io::Error {
    let source = Path::new("/lease").join(BUILD_ARCHIVES);
    for (_, value) in std::env::vars_os() {
        let Some(hash) = value.to_str().and_then(build_input) else { continue };
        if let Err(e) = unpack(&source.join(hash), Path::new(&value)) {
            return io::Error::new(e.kind(), format!("input {hash}: {e}"));
        }
    }
    Command::new(bin).args(args).exec()
}

fn unpack(archive: &Path, dest: &Path) -> io::Result<()> {
    if dest.is_dir() { return Ok(()); }
    let file = fs::File::open(archive)?;
    let parent = dest.parent().ok_or_else(|| io::Error::other("missing input root"))?;
    fs::create_dir_all(parent)?;
    let stage = parent.join(format!(".unpacking-{}", std::process::id()));
    fs::create_dir(&stage)?;
    let extract = || {
        if makepad_tree_bundle::is_bundle(archive)? {
            makepad_tree_bundle::unpack(file, &stage)?;
        } else {
            relax_base::tar::unpack_archive(file, &stage)?;
        }
        fs::rename(&stage, dest)
    };
    match extract() {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_dir_all(&stage);
            if dest.is_dir() { Ok(()) } else { Err(e) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_agent_vm_proto::{BUILD_INPUTS, BUILD_HOMES};

    #[test]
    fn only_a_private_hash_path_adds_a_cancellable_input_step() {
        let spec = |path: String| SpawnSpec { bin: "cargo".into(), args: vec!["check".into(), "--offline".into()],
            cwd: "/src".into(), env: vec![("DATA".into(), path)], rows: 24, cols: 80 };
        for root in [BUILD_INPUTS, BUILD_HOMES] {
            let path = format!("{root}/{}", "ab".repeat(32));
            let prepared = with_inputs(spec(path.clone()));
            assert_eq!(prepared.bin, "/proc/self/exe");
            assert_eq!(prepared.args, [EXEC, "cargo", "check", "--offline"]);
            for other in [format!("{path}/file"), format!("{root}/../data"), format!("{root}/{}", "A".repeat(64))] {
                assert_eq!(with_inputs(spec(other)).bin, "cargo");
            }
        }
    }

    #[test]
    fn inputs_unpack_privately_and_never_publish_truncated_data() {
        let dir = std::env::temp_dir().join(format!("build-archive-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let archive = dir.join("archive");
        let target = dir.join("inputs/item");
        let home = dir.join("homes/item");
        let mut tar = vec![0u8; 2048];
        tar[..3].copy_from_slice(b"key");
        tar[100..108].copy_from_slice(b"0000644\0");
        tar[124..136].copy_from_slice(b"00000000003\0");
        tar[148..156].fill(b' ');
        tar[156] = b'0';
        let sum: usize = tar[..512].iter().map(|&b| b as usize).sum();
        tar[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar[512..515].copy_from_slice(b"one");
        let mut compressed = makepad_fast_inflate::gzip_compress(&tar[..513], 1);
        tar.resize(32768, 0);
        compressed.extend(makepad_fast_inflate::gzip_compress(&tar[513..], 1));
        let mut bad_crc = compressed.clone();
        bad_crc[compressed.len() - 8] ^= 1;
        for bad in [&tar[..513], &compressed[..compressed.len() - 3], &bad_crc] {
            fs::write(&archive, bad).unwrap();
            assert!(unpack(&archive, &target).is_err());
            assert!(!target.exists());
        }
        fs::write(&archive, &tar).unwrap();
        unpack(&archive, &target).unwrap();
        fs::write(&archive, &compressed).unwrap();
        unpack(&archive, &home).unwrap();
        assert_eq!(fs::read(home.join("key")).unwrap(), b"one");
        fs::write(home.join("key"), b"two").unwrap();
        unpack(&archive, &home).unwrap();
        assert_eq!(fs::read(target.join("key")).unwrap(), b"one");
        assert_eq!(fs::read(home.join("key")).unwrap(), b"two");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_bundle_unpacks_whole_or_not_at_all() {
        let dir = std::env::temp_dir().join(format!("build-bundle-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let (archive, target) = (dir.join("archive"), dir.join("inputs/item"));
        let mut bundle = makepad_tree_bundle::Writer::new(Vec::new()).unwrap();
        bundle.dir("bin", 0o755).unwrap();
        bundle.file("bin/tool", 0o755, 4, &b"seed"[..]).unwrap();
        let bundle = bundle.finish().unwrap();
        let mut flipped = bundle.clone();
        flipped[bundle.len() - 1] ^= 1;
        // the same bundle with `bin/tool` renamed to a path outside it, its content checksum kept true
        let start = makepad_tree_bundle::MAGIC.len();
        let mut content = makepad_lz4::frame_decompress(&bundle[start..]).unwrap();
        let name = content.windows(8).position(|w| w == b"bin/tool").unwrap();
        content[name..name + 8].copy_from_slice(b"../../up");
        let escape = [&bundle[..start], &makepad_lz4::frame_compress(&content)].concat();
        for bad in [&bundle[..bundle.len() - 5], &flipped, &escape] {
            fs::write(&archive, bad).unwrap();
            assert!(unpack(&archive, &target).is_err());
            assert_eq!(fs::read_dir(dir.join("inputs")).unwrap().count(), 0, "nothing published, no stage left");
            assert!(!dir.join("up").exists());
        }
        fs::write(&archive, &bundle).unwrap();
        unpack(&archive, &target).unwrap();
        assert_eq!(fs::read(target.join("bin/tool")).unwrap(), b"seed");
        fs::remove_dir_all(&dir).unwrap();
    }
}
