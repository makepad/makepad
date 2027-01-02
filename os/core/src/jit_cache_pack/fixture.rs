//! A small archive for the tests of everything that carries one. Its apps state real seals over
//! code no CPU should run.

use alloc::{format, string::String, vec, vec::Vec};
use super::{hex, wire_sha, ArchiveApp, ArchiveInfo, SlabsBundle, SLABS_DIR};
use crate::pool_wire::page::seal_digest;
use crate::pool_wire::recipe::AppSeal;
use crate::pool_wire::record::{BodyFeatureStamp, TargetArch};
use crate::pool_wire::slab::{slab_file_digest, SlabArch, SlabKind, SlabLaunchHead, SlabView};
use crate::pool_wire::v3::{App, Body, BootItem, Code, Function, Key, Lines, Model, Node, Stamp, Tier, Verdict, GREEDY};
use crate::pool_wire::{Digest32, LoweringMode};

/// An archive of `seals` for `arch`, complete at O3. Another `revision` holds other code.
pub fn archive(arch: TargetArch, seals: &[AppSeal], revision: u8) -> Vec<u8> { archive_with(arch, seals, revision, 16, true) }

/// As [`archive`], with `functions` bodies of a kilobyte each that do not compress.
pub fn archive_with(arch: TargetArch, seals: &[AppSeal], revision: u8, functions: u32, complete: bool) -> Vec<u8> {
    // A stamp names only bits its CPU has. A seal may state others, which a receiver refuses.
    let abi_flags = seals.first().map_or(0, |s| s.feature_flags as u32) & arch.abi_flags();
    let mut noise = 0x9e37_79b9_7f4a_7c15u64 ^ u64::from(revision);
    let bodies = (0..functions).map(|i| {
        let code: Vec<u8> = (0..1024).map(|_| {
            noise = noise.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (noise >> 40) as u8
        }).collect();
        let mut key = [revision; 16];
        key[..4].copy_from_slice(&i.to_be_bytes());
        let verdict = Verdict { tier: if complete { Tier::O3 } else { Tier::O1 }, mode: LoweringMode::Normal, verified: true, provisional: false,
            counting: false, capped: false, profile_gen: 0 };
        Function { key: Key(key), node: i, name: 0, edges: Vec::new(), lines: Lines::default(),
            body: Body::Code(Code { verdict, stamp: 0, align: 16, frame_size: 0, entry: 0, text_len: 1024, code, unwind: Vec::new(), part: None,
                relocs: Vec::new() }) }
    }).collect();
    let mut apps: Vec<App> = seals.iter().map(|seal| {
        let mut stated = Vec::new();
        seal.encode(&mut stated).expect("a seal");
        let mut boot = vec![BootItem { tag: BootItem::SEAL, refs: Vec::new(), payload: stated }];
        if complete { boot.push(BootItem { tag: BootItem::COMPLETE, refs: Vec::new(), payload: Vec::new() }); }
        App { id: seal.key.app_id_digest, seal: seal_digest(seal, &wire_sha).expect("a seal"), label: 0, entry: 0, main: 0, lang_item: None,
            ctors: Vec::new(), callbacks: Vec::new(), startup: vec![0], data: Vec::new(), boot, slots: (0..functions).collect() }
    }).collect();
    apps.sort_by_key(|a| a.id);
    Model { arch, domain: Digest32([0x5a; 32]), strings: vec!["fixture".into()],
        nodes: (0..functions).map(|i| Node { bytes: format!("fixture {i}").into_bytes(), children: Vec::new() }).collect(),
        stamps: vec![Stamp { abi_flags, features: BodyFeatureStamp { ir_feature_mask: 1, feature_epoch: Digest32([1; 32]), core_abi: 3 } }],
        functions: bodies, descs: Vec::new(), data: Vec::new(), apps }.encode(&wire_sha, GREEDY).expect("a fixture archive")
}

/// A slab without functions, keyed `key`, on the Base slab keyed `base`: its store key and bytes.
pub fn slab(kind: SlabKind, key: u8, base: u8) -> (String, Vec<u8>) {
    let view = SlabView { slab_key: Digest32([key; 32]), base_slab_key: Digest32([base; 32]), code: &[0; 16], ..SlabView::new(SlabArch::Arm64, kind, 16384) };
    let mut out = vec![0; view.encoded_len().expect("a slab") as usize];
    view.encode(&mut crate::pool_wire::SliceWriter::new(&mut out)).expect("a slab");
    (format!("{SLABS_DIR}{}-{}.slab", if kind == SlabKind::Base { "base" } else { "app" }, hex(&view.slab_key)), out)
}

/// `app`'s launch record for `image` and the [`slab`]s keyed `keys`, App's on Base's: its store key and
/// bytes. It gives one slot no body and has no other rows.
pub fn slab_launch(app: &ArchiveApp, image: Digest32, keys: [u8; 2]) -> (String, Vec<u8>) {
    let files = [slab(SlabKind::Base, keys[0], 0), slab(SlabKind::App, keys[1], keys[0])].map(|(_, bytes)| slab_file_digest(&bytes, &wire_sha));
    let head = SlabLaunchHead { seal: seal_digest(&app.seal, &wire_sha).expect("a seal"), image, keys: keys.map(|k| Digest32([k; 32])), files, statics_end: 64 };
    let mut sections: [&[u8]; 13] = [&[]; 13];
    sections[0] = &[0xff; 4];
    (format!("{SLABS_DIR}launch-{}", hex(&app.seal.key.app_id_digest)), head.encode(sections, &wire_sha).expect("a launch record"))
}

/// A slabs bundle of the apps of the archive `info`: one Base slab, and an App slab for each.
pub fn slabs(info: &ArchiveInfo) -> Vec<u8> {
    let apps = info.apps.iter().zip(2..).flat_map(|(app, key)| [slab(SlabKind::App, key, 1), slab_launch(app, info.root(), [1, key])]);
    SlabsBundle::encode(&apps.chain([slab(SlabKind::Base, 1, 0)]).collect::<Vec<_>>()).expect("a fixture bundle")
}
