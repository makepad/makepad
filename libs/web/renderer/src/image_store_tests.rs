#![forbid(unsafe_code)]

use super::lru::{ImageEntry, ImageState};
use super::*;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};

fn register(vm: &mut ScriptVm) {
    makepad_widgets::script_mod(vm);
    crate::script_mod(vm);
}

/// A QOI file of `width x height` RGBA pixels, each stored whole (`QOI_OP_RGBA`).
fn encode_qoi(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = b"qoif".to_vec();
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[4, 0]);
    for px in rgba.chunks_exact(4) {
        out.push(0xff);
        out.extend_from_slice(px);
    }
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
    out
}

fn solid(width: u32, height: u32, px: [u8; 4]) -> Vec<u8> {
    px.repeat(width as usize * height as usize)
}

fn resident(store: &WebResourceStore, id: u64) -> bool {
    store.images.get(&ImageHandle(id)).is_some_and(|entry| entry.texture().is_some())
}

fn evicted(store: &WebResourceStore, id: u64) -> bool {
    matches!(store.images.get(&ImageHandle(id)).map(|entry| &entry.state), Some(ImageState::Evicted { .. }))
}

/// The store's counts against the ones recomputed from its entries.
fn assert_accounting(store: &WebResourceStore, step: &str) {
    let textures: Vec<&WebTexture> = store.images.values().filter_map(ImageEntry::texture).collect();
    let stats = store.image_memory_stats();
    assert_eq!(stats.resident_textures, textures.len(), "{step}: the resident texture count drifted");
    let bytes = textures.iter().map(|t| u64::from(t.width) * u64::from(t.height) * 4).sum::<u64>();
    assert_eq!(stats.resident_bytes, usize::try_from(bytes).unwrap_or(usize::MAX), "{step}: the resident byte count drifted");
    let compressed = store.images.values().filter_map(ImageEntry::compressed).map(|b| b.len()).sum::<usize>();
    assert_eq!(stats.compressed_bytes, compressed, "{step}: the compressed byte count drifted");
    assert_eq!(store.image_cache_counter().entries as usize, textures.len(), "{step}: the cache counter's entries are not the resident textures");
    let evictable = store.images.values().filter(|entry| entry.is_evictable()).count();
    assert_eq!(store.lru.evictable_textures, evictable, "{step}: the evictable texture count drifted");
}

#[test]
fn image_lru_evicts_oldest_textures_within_budget_and_preserves_compressed_backing() {
    let defaults = WebResourceStore::default();
    assert_eq!(defaults.lru.image_budget_bytes, DEFAULT_IMAGE_BUDGET_BYTES, "a default store must not budget zero bytes");
    assert_eq!(defaults.lru.compressed_budget_bytes, DEFAULT_COMPRESSED_BUDGET_BYTES);
    assert_eq!((DEFAULT_IMAGE_BUDGET_BYTES, DEFAULT_COMPRESSED_BUDGET_BYTES), (64 << 20, 32 << 20));
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        const PICTURE: usize = 4 * 4 * 4;
        let qoi = |shade: u8| encode_qoi(4, 4, &solid(4, 4, [shade, 0, 0, 255]));
        let qoi_len = qoi(0).len();

        // Three pictures fit; 1 has no encoded bytes. Looking 1 up makes it the most recent: 2, 3, 1.
        let mut store = WebResourceStore::new();
        store.set_image_budget_bytes(3 * PICTURE);
        store.put_image_rgba(&mut cx, ImageHandle(1), 4, 4, &solid(4, 4, [0, 0, 0, 255])).unwrap();
        for id in [2, 3] {
            assert_eq!(store.put_encoded_image(&mut cx, ImageHandle(id), &qoi(id as u8)), Ok((4, 4)));
        }
        assert!(store.image(ImageHandle(1)).is_some());
        let generation_2 = store.images[&ImageHandle(2)].texture().unwrap().generation;
        store.put_encoded_image(&mut cx, ImageHandle(4), &qoi(4)).unwrap();
        assert!(evicted(&store, 2), "the least recently used texture was not evicted to its encoded bytes");
        assert!([1, 3, 4].iter().all(|&id| resident(&store, id)), "a more recently used texture was evicted");
        assert!(store.image(ImageHandle(2)).is_none(), "image() cannot decode an evicted picture again");
        let stats = ImageMemoryStats { resident_textures: 3, resident_bytes: 3 * PICTURE, evicted_backed: 1, compressed_bytes: 3 * qoi_len, evictions: 1 };
        assert_eq!(store.image_memory_stats(), stats);
        assert_accounting(&store, "first eviction");

        // Lookups make 1 the oldest, but without encoded bytes it cannot decode again: it stays
        // on the GPU, and the oldest picture that can (3) is evicted instead.
        assert!(store.image(ImageHandle(3)).is_some() && store.image(ImageHandle(4)).is_some());
        store.put_encoded_image(&mut cx, ImageHandle(5), &qoi(5)).unwrap();
        assert!(resident(&store, 1), "eviction dropped a picture without encoded bytes");
        assert!(evicted(&store, 3) && [4, 5].iter().all(|&id| resident(&store, id)), "the oldest backed texture was not the one evicted");
        assert_eq!(store.image_memory_stats().evictions, 2);
        assert_accounting(&store, "keeping an unbacked picture");

        // Scrolling back to 2 decodes it again with its generation, evicting the oldest other
        // backed picture (4, as 3 is already off the GPU); 1 stays.
        let texture = store.ensure_image(&mut cx, ImageHandle(2)).expect("an evicted picture with encoded bytes decodes again");
        assert_eq!((texture.width, texture.height, texture.generation), (4, 4, generation_2));
        assert!([3, 4].iter().all(|&id| evicted(&store, id)) && [1, 2, 5].iter().all(|&id| resident(&store, id)));
        assert_eq!(store.image_memory_stats().evictions, 3);
        assert!(store.ensure_image(&mut cx, ImageHandle(5)).is_some(), "a resident picture is returned as it is");
        assert!(store.ensure_image(&mut cx, ImageHandle(1)).is_some(), "a resident picture without encoded bytes is returned as it is");
        assert!(store.ensure_image(&mut cx, ImageHandle(99)).is_none());
        assert_eq!(store.image_memory_stats().evictions, 3, "ensuring resident pictures evicted another");
        assert_accounting(&store, "decoding again");

        // A picture larger than the whole budget stays: every backed picture is evicted for it,
        // and the unbacked ones (1, 6) stay on the GPU over the budget, never dropped.
        store.put_image_rgba(&mut cx, ImageHandle(6), 16, 16, &solid(16, 16, [9, 9, 9, 255])).unwrap();
        assert!([1, 6].iter().all(|&id| resident(&store, id)), "eviction dropped a picture without encoded bytes");
        assert!([2, 3, 4, 5].iter().all(|&id| evicted(&store, id)), "a backed texture stayed over the budget");
        assert_eq!(store.image_memory_stats().evictions, 5);
        assert_eq!(store.lru.evictable_textures, 0);
        assert_accounting(&store, "an oversized picture");
        store.set_image_budget_bytes(3 * PICTURE);
        assert!([1, 6].iter().all(|&id| resident(&store, id)), "setting the budget dropped a picture without encoded bytes");
        assert_eq!(store.image_memory_stats().evictions, 5, "setting the budget evicted with nothing evictable");
        assert_accounting(&store, "a budget only unbacked pictures pass");
        // Replacing a stub, removing pictures and clearing all keep the counts exact. The new 2
        // is the only evictable picture and is kept, so nothing is evicted for it.
        store.put_encoded_image(&mut cx, ImageHandle(2), &encode_qoi(2, 2, &solid(2, 2, [7, 7, 7, 255]))).unwrap();
        assert!(resident(&store, 2));
        assert_eq!(store.image_memory_stats().evictions, 5, "the picture just put was evicted");
        assert_accounting(&store, "replacing a stub");
        store.remove_image(ImageHandle(2));
        store.remove_image(ImageHandle(3));
        assert_accounting(&store, "removing");
        let evictions_before_clear = store.image_memory_stats().evictions;
        store.clear();
        assert_eq!(store.image_memory_stats(), ImageMemoryStats { evictions: evictions_before_clear, ..Default::default() });

        // Discriminating recency test on backed entries: touching the older backed entry via
        // `image()` makes the newer backed entry the LRU victim when a third backed entry arrives.
        let mut lru_store = WebResourceStore::new();
        lru_store.set_image_budget_bytes(2 * PICTURE);
        lru_store.put_encoded_image(&mut cx, ImageHandle(20), &qoi(20)).unwrap();
        lru_store.put_encoded_image(&mut cx, ImageHandle(21), &qoi(21)).unwrap();
        assert!(lru_store.image(ImageHandle(20)).is_some());
        lru_store.put_encoded_image(&mut cx, ImageHandle(22), &qoi(22)).unwrap();
        assert!(evicted(&lru_store, 21), "image() touch did not refresh recency of backed entry 20");
        assert!(resident(&lru_store, 20) && resident(&lru_store, 22));
        assert_accounting(&lru_store, "discriminating backed recency");

        // Encoded bytes over their budget: an evicted picture without them is gone, a resident
        // one only loses them; the picture just put keeps its own.
        let mut store = WebResourceStore::new();
        store.lru.compressed_budget_bytes = 2 * qoi_len;
        store.set_image_budget_bytes(PICTURE);
        for id in [10, 11, 12] {
            store.put_encoded_image(&mut cx, ImageHandle(id), &qoi(id as u8)).unwrap();
        }
        assert!(!store.images.contains_key(&ImageHandle(10)), "an evicted picture outlived its encoded bytes");
        assert!(evicted(&store, 11) && resident(&store, 12));
        store.set_image_budget_bytes(8 * PICTURE);
        assert!(store.ensure_image(&mut cx, ImageHandle(11)).is_some());
        assert!(store.image(ImageHandle(12)).is_some());
        store.put_encoded_image(&mut cx, ImageHandle(13), &qoi(13)).unwrap();
        assert!(resident(&store, 11) && store.images[&ImageHandle(11)].compressed().is_none(), "the oldest resident picture should only lose its encoded bytes");
        assert!([12, 13].iter().all(|id| store.images[&ImageHandle(*id)].compressed().is_some()));
        assert_accounting(&store, "compressed budget");
        store.lru.compressed_budget_bytes = qoi_len - 1;
        store.put_encoded_image(&mut cx, ImageHandle(14), &qoi(14)).unwrap();
        assert!(store.images[&ImageHandle(14)].compressed().is_none(), "bytes larger than their whole budget were kept");
        assert_accounting(&store, "bytes over their budget");
    });
}

#[test]
fn decode_image_bounded_downscales_preserving_aspect_ratio_and_color() {
    let colour = [10, 200, 30, 255];
    let wide = encode_qoi(300, 100, &solid(300, 100, colour));
    let image = decode_image_bounded(&wide, 64).unwrap();
    assert_eq!((image.width, image.height, image.rgba.len()), (64, 21, 64 * 21 * 4), "300x100 into 64: the aspect ratio, rounded");
    assert!(image.rgba.chunks_exact(4).all(|px| px == colour), "a flat colour changed");
    let tall = decode_image_bounded(&encode_qoi(10, 40, &solid(10, 40, colour)), 8).unwrap();
    assert_eq!((tall.width, tall.height), (2, 8));
    let line = decode_image_bounded(&encode_qoi(300, 1, &solid(300, 1, colour)), 2).unwrap();
    assert_eq!((line.width, line.height), (2, 1), "a side went below one pixel");
    assert_eq!(decode_image_bounded(&wide, 0), decode_image(&wide), "no bound changed the picture");
    assert_eq!(decode_image_bounded(&wide, 300), decode_image(&wide), "a picture within its bound changed");

    // Area weights: [0, 90, 180] into two pixels of 1.5 each gives 90/2 / 1.5 = 30 and
    // (90/2 + 180) / 1.5 = 150.
    let ramp = [0, 0, 0, 255, 90, 90, 90, 255, 180, 180, 180, 255];
    let image = decode_image_bounded(&encode_qoi(3, 1, &ramp), 2).unwrap();
    assert_eq!(image.rgba, [30, 30, 30, 255, 150, 150, 150, 255]);
    // Colour is weighted by alpha: red beside transparent black is half-transparent red, not
    // dark red; transparent pixels average to transparent.
    let edge = [255, 0, 0, 255, 0, 0, 0, 0];
    assert_eq!(decode_image_bounded(&encode_qoi(2, 1, &edge), 1).unwrap().rgba, [255, 0, 0, 128]);
    let clear = [50, 60, 70, 0, 80, 90, 100, 0];
    assert_eq!(decode_image_bounded(&encode_qoi(2, 1, &clear), 1).unwrap().rgba, [0, 0, 0, 0]);
    assert!(decode_image_bounded(b"not a picture", 16).is_err());
}

#[test]
fn shed_background_memory_frees_resident_bytes_and_retains_evicted_stubs() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut store = WebResourceStore::new();
        // Grow the table and empty it again, so it has capacity to shed.
        for id in 100..200 {
            store.put_image_rgba(&mut cx, ImageHandle(id), 1, 1, &[0, 0, 0, 255]).unwrap();
        }
        for id in 100..200 {
            store.remove_image(ImageHandle(id));
        }
        let grown = store.images.capacity();
        let large = encode_qoi(40, 20, &solid(40, 20, [1, 2, 3, 255]));
        let small = encode_qoi(4, 4, &solid(4, 4, [4, 5, 6, 255]));
        assert_eq!(store.put_encoded_image_bounded(&mut cx, ImageHandle(1), &large, 10), Ok((10, 5)));
        assert_eq!(store.put_encoded_image(&mut cx, ImageHandle(2), &small), Ok((4, 4)));
        store.put_image_rgba(&mut cx, ImageHandle(3), 2, 2, &solid(2, 2, [7, 8, 9, 255])).unwrap();
        assert!(store.image(ImageHandle(1)).is_some() && store.image(ImageHandle(9)).is_none());

        assert_eq!(store.shed_background_memory(), 10 * 5 * 4 + 4 * 4 * 4, "the bytes of the pictures that decode again");
        let stats = ImageMemoryStats {
            resident_textures: 1, resident_bytes: 2 * 2 * 4, evicted_backed: 2,
            compressed_bytes: large.len() + small.len(), evictions: 2,
        };
        assert_eq!(store.image_memory_stats(), stats);
        assert!(evicted(&store, 1) && evicted(&store, 2) && resident(&store, 3), "a picture without encoded bytes was shed");
        let counter = store.image_cache_counter();
        assert_eq!((counter.hits, counter.misses, counter.entries), (0, 0, 1), "the lookups were not reset");
        assert!(store.images.capacity() < grown, "the image table kept its capacity ({grown})");
        assert_eq!(store.shed_background_memory(), 0, "a second shed freed bytes");
        assert_accounting(&store, "shed");

        let texture = store.ensure_image(&mut cx, ImageHandle(1)).expect("a shed picture decodes again");
        assert_eq!((texture.width, texture.height), (10, 5), "it decoded again without the bound it was put with");
        assert_eq!(store.image_cache_counter().hits, 1);
        assert_accounting(&store, "decoding a shed picture again");
    });
}
