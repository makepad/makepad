//! Exercise the scheduler without linking the resident JIT and its allocator.
#[cfg(not(feature = "relax"))]
#[path = "../src/o3_prewarm.rs"]
mod o3_prewarm;
#[cfg(not(feature = "relax"))]
#[path = "../src/wm_authority.rs"]
pub mod wm_authority;

/// The Relax domain a test thread is in, and the resident unit's block.
#[cfg(not(feature = "relax"))]
pub mod domain {
    pub const UNIT: u64 = 0x4000_0000;
    thread_local!(pub static CURRENT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
    pub fn relax_domain_base() -> u64 { CURRENT.get() }
    pub fn default_base() -> u64 { UNIT }
}

#[cfg(not(feature = "relax"))]
mod pool {
    use makepad_os_core::jit_manifest::{pool_app_digest, PoolTarget};
    use makepad_os_core::pool_wire::{
        index::{encode_index, sha256, AppEntry, Binding, FunctionEntry, Identity, PackEntry, Page, Section},
        recipe::{AppKey, AppRecipe, AppSeal, Ordinals},
        Digest32, FileId16, FrameLocator, GenTuple, LoweringMode, NeverCancel, PoolFeatureFlags,
        TierRank, TierVerdict, WireWriter,
    };

    pub fn seal(id: &str) -> AppSeal {
        let d = Digest32([7; 32]);
        let key = AppKey { app_id_digest: pool_app_digest(id),
            target_triple_digest: PoolTarget::Aarch64LinuxLlsc.digest(), profile_digest: d };
        AppSeal { key, source_seal: d, std_digest: d, abi: d, codegen_id: d, host_provided_abi: d,
            feature_flags: 0, profile_flags: 0, build_env_digest: d }
    }

    pub fn verdict(rank: TierRank) -> TierVerdict {
        let profile_present = rank == TierRank::O3Pgo;
        TierVerdict { rank, mode: LoweringMode::Normal, verified: true, provisional: false,
            counting_eligible: !profile_present, capped: false, profile_present, profile_gen: u64::from(profile_present) }
    }

    // Both apps bind the same first family. Distinct tiers have distinct certificates.
    // The second family belongs to just one app. The final slot is a cold soft miss.
    pub fn generation(mut apps: Vec<(AppSeal, [TierVerdict; 2])>) -> (Vec<u8>, GenTuple) {
        let pack_id = FileId16([1; 16]);
        let mut packs = Vec::new();
        PackEntry { pack_id, file_len: 4096, sha256: Digest32([2; 32]), pack_flags: 0 }.encode(&mut packs).unwrap();
        let mut functions = std::collections::BTreeMap::new();
        let [mut bindings, mut symbols, mut identities, mut recipes, mut table] = [const { Vec::<u8>::new() }; 5];
        apps.sort_by_key(|(seal, _)| seal.key);
        for (i, (seal, tiers)) in apps.into_iter().enumerate() {
            let mut order = Vec::new();
            for (slot, family) in [1, i as u8 + 2, 9].into_iter().enumerate() {
                let key = Digest32([family; 32]);
                let start = identities.len();
                Identity { namespace: key, tag: 1, payload: &[family] }.encode(&mut identities).unwrap();
                let symbol = sha256(&identities[start..], &NeverCancel).unwrap();
                order.push((symbol, slot as u64));
                let selected = tiers.get(slot).map(|&v| {
                    let cert = Digest32([10 + v.rank as u8; 32]);
                    let row = FunctionEntry { fn_code_key: key, cert_digest: cert,
                        object_id: Digest32([family * 10 + v.rank as u8; 32]), verdict: v,
                        locator: FrameLocator { pack_id, frame_id: 0, raw_offset: family as u64, raw_len: 1 },
                        cert_locator: None, dep_summary_digest: key };
                    functions.insert((key, cert), row);
                    row.selection()
                });
                Binding { symbol, identity_off: start as u64, identity_len: (identities.len() - start) as u64,
                    fn_code_key: key, mode: LoweringMode::Normal, selected }.encode(&mut bindings).unwrap();
            }
            order.sort();
            for (_, slot) in order { symbols.put_u64(slot).unwrap(); }
            let recipe_off = recipes.len() as u64;
            let empty = Ordinals::new(&[]);
            AppRecipe { seal, entry: 0, main: 0, lang_item: None, startup: Ordinals::new(&[0, 1]),
                cold: Ordinals::new(&[2]), data: empty, statics: empty, vtables: empty, ctors: empty, order: empty }
                .encode(&mut recipes).unwrap();
            AppEntry { key: seal.key, first_binding: i as u64 * 3, binding_count: 3, recipe_off,
                recipe_len: recipes.len() as u64 - recipe_off }.encode(&mut table).unwrap();
        }
        let mut rows = Vec::new();
        for row in functions.values() { row.encode(&mut rows).unwrap(); }
        let pages = [(Section::Packs, packs), (Section::Functions, rows), (Section::Bindings, bindings),
            (Section::Symbols, symbols), (Section::Identities, identities), (Section::Apps, table), (Section::Recipes, recipes)];
        let pages: Vec<_> = pages.iter().map(|(section, bytes)| Page { section: *section, bytes }).collect();
        let mut bytes = Vec::new();
        encode_index(1, PoolFeatureFlags::NONE, PoolFeatureFlags::NONE, &pages, &mut bytes, &NeverCancel).unwrap();
        let tuple = GenTuple { generation: 1, index_id: FileId16([3; 16]), root_len: bytes.len() as u64,
            root_sha256: sha256(&bytes, &NeverCancel).unwrap() };
        (bytes, tuple)
    }
}
