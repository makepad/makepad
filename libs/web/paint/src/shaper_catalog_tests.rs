#![forbid(unsafe_code)]
use super::*;

fn fixture(path: &str) -> Arc<[u8]> {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets").join(path))
        .expect("workspace font fixture").into()
}

fn face(data: Arc<[u8]>) -> FontFaceBytes {
    FontFaceBytes { data: data.into(), face_index: 0, weight: 400, italic: false, family_lower: "fixture".into() }
}

fn plex() -> Arc<[u8]> { fixture("resources/IBMPlexSans-Text.ttf") }
fn anton() -> Arc<[u8]> { fixture("sheets/resources/Anton-Regular.ttf") }
fn lexend() -> Arc<[u8]> { fixture("sheets/resources/LexendZetta-Variable.ttf") }

fn test_catalog() -> Arc<ShaperCatalog> {
    let face = face(plex());
    ShaperCatalog::new(std::array::from_fn(|_| face.clone()), FallbackOrder::BundledFirst)
}

/// A catalog without font bytes: every style's chain is empty.
fn empty_catalog() -> Arc<ShaperCatalog> {
    ShaperCatalog::new(std::array::from_fn(|_| FontFaceBytes::empty("sans-serif")), FallbackOrder::BundledFirst)
}

/// The ids of the faces `spec` resolves to, in fallback order.
fn chain(site: &mut SiteTextMeasurer, spec: &FontSpec) -> Vec<u64> {
    site.font_metrics(spec);
    site.last_font.as_ref().unwrap().style.faces.iter().map(|f| f.resolved.id).collect()
}

#[test]
fn shaper_catalog_and_site_measurer_are_send_sync() {
    fn _assert_send<T: Send>() {}
    fn _assert_sync<T: Send + Sync>() {}
    _assert_send::<SiteTextMeasurer>();
    _assert_sync::<ShaperCatalog>();
    let catalog = test_catalog();
    let calls = Arc::new(AtomicU64::new(0));
    let barrier = std::sync::Barrier::new(4);
    catalog.set_lookup_hook(Arc::new({
        let calls = calls.clone();
        move |_, _, _| { calls.fetch_add(1, Ordering::Relaxed); }
    }));
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..4).map(|i| {
            let (catalog, barrier) = (&catalog, &barrier);
            s.spawn(move || {
            let mut site = SiteTextMeasurer::new(catalog.clone());
            let font = FontSpec { families: FontSpec::families_from_strs(&["Shared"]), ..Default::default() };
            barrier.wait();
            let width = site.measure_width(&font, "AVATAR");
            barrier.wait();
            if i == 0 { catalog.register_system_family("Shared", false, false, None); }
            barrier.wait();
            assert!(width > 0.0);
            for i in 0..64 {
                let spec = FontSpec { size_px: (12 + i % 4) as f32, ..font.clone() };
                assert!((site.measure_width(&spec, "AVATAR") - width * spec.size_px / font.size_px).abs() < 0.01);
                assert!(site.font_metrics(&spec).ascent > 0.0);
            }
            width
            })
        }).collect();
        let widths: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert!(widths.windows(2).all(|pair| pair[0] == pair[1]));
    });
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn shaper_catalog_subset_face_filters_the_cmap_before_shaping_and_isolates_instances() {
    let catalog = test_catalog();
    let mut site = SiteTextMeasurer::new(catalog.clone());
    let mut other = SiteTextMeasurer::new(catalog);
    let spec = FontSpec::with_families(&["Subset"]);
    let text = "ABBA";
    let bytes = fixture("resources/RobotoFlex.ttf");
    let axes = [(u32::from_be_bytes(*b"wdth"), 50.0), (u32::from_be_bytes(*b"wght"), 650.0)];
    site.put_web_font_face("Subset".into(), 100, 900, false, bytes.clone(),
        Arc::from([(65, 65)]), Arc::from(axes));
    let shaped = site.shape_text(&spec, text);
    assert!(Arc::ptr_eq(&shaped, &site.shape_text(&spec, text)));
    assert_eq!(site.measure_width(&spec, text), shaped.width);
    assert_eq!(shaped.runs.len(), 3);
    assert!(shaped.runs[0].face.variations.contains(&axes[0]));
    assert!(shaped.runs[0].face.variations.contains(&axes[1]));
    assert_eq!(shaped.runs[0].face.id, face_id(&bytes));
    assert_eq!(shaped.runs[0].face, shaped.runs[2].face);
    assert_ne!(shaped.runs[0].face.id, shaped.runs[1].face.id);
    assert_eq!(other.shape_text(&spec, text).runs[0].face.id, shaped.runs[1].face.id);
    site.clear_web_fonts();
    let cleared = site.shape_text(&spec, text);
    assert_ne!(shaped.font_generation_id, cleared.font_generation_id);
    assert_eq!(cleared.runs.len(), 1);
    assert_eq!(shaped.runs.len(), 3, "the old result remains immutable");
}

#[test]
fn shaper_catalog_site_measurer_web_font_and_generation_invalidation() {
    let catalog = test_catalog();
    let mut site = SiteTextMeasurer::new(catalog.clone());
    let spec = FontSpec { families: FontSpec::families_from_strs(&[" 'Brand' "]), ..Default::default() };
    let calls = Arc::new(AtomicU64::new(0));
    let baseline = site.measure_width(&spec, "Office");
    catalog.set_lookup_hook(Arc::new({
        let calls = calls.clone();
        move |family, weight, italic| {
            assert_eq!((family, weight, italic), ("brand", 400, false));
            calls.fetch_add(1, Ordering::Relaxed);
        }
    }));
    assert!(catalog.lookup_system_family("BrAnD", 450, false).is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 1, "one request per pending bucket");
    site.font_metrics(&spec);
    assert_eq!((site.width_cache.len(), site.metrics_cache.len()), (1, 1), "a pending family leaves the fallback's results standing");
    catalog.register_system_family("brand", false, false, None);
    assert!(catalog.lookup_system_family("Brand", 400, false).unwrap().is_empty());
    assert!(site.catalog_generation_changed() && site.sync_generation() && !site.sync_generation());
    assert_eq!(site.measure_width(&spec, "Office"), baseline);
    assert_eq!(site.width_cache.len(), 1);
    site.measure_width(&spec, "\u{10ffff}");
    assert_eq!(site.width_cache.len(), 2, "a face that draws a missing glyph would bring a new generation");
    catalog.register_system_family("BRAND", false, false, Some(vec![face(anton())]));
    assert!(site.catalog_generation_changed());
    let installed = site.measure_width(&spec, "Office");
    assert!((installed - baseline).abs() > 1.0, "registered face invalidates warm width");
    let other_site = &mut SiteTextMeasurer::new(catalog);
    site.put_web_font("brand".into(), 400, false, lexend());
    assert!((site.measure_width(&spec, "Office") - installed).abs() > 1.0);
    assert_eq!(other_site.measure_width(&spec, "Office"), installed, "document fonts are isolated");
    site.clear_web_fonts();
    assert_eq!(site.measure_width(&spec, "Office"), installed);
}

#[test]
fn shaper_catalog_site_measurer_handles_corrupt_font_bytes_without_panic() {
    let catalog = test_catalog();
    let mut site = SiteTextMeasurer::new(catalog.clone());
    let valid = &catalog.bundled_faces()[0].data;
    let short = Arc::<[u8]>::from(&valid[..32]);
    let spec = FontSpec { families: FontSpec::families_from_strs(&["broken"]), ..Default::default() };
    let baseline = site.measure_width(&FontSpec::default(), "A");
    catalog.register_system_family("broken", false, false, Some(vec![face(short.clone())]));
    site.put_web_font("broken".into(), 400, false, Arc::from(&b"bad"[..]));
    assert_eq!(site.measure_width(&spec, "A"), baseline);
    assert_eq!(site.font_metrics(&spec), site.font_metrics(&FontSpec::default()));
    let mut site = SiteTextMeasurer::new(ShaperCatalog::new(std::array::from_fn(|_| face(short.clone())), FallbackOrder::BundledFirst));
    assert_eq!(site.measure_width(&spec, "A"), 0.0);
    assert_eq!(site.font_metrics(&spec).line_height, spec.size_px * 1.2);
    for size_px in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let metrics = site.font_metrics(&FontSpec { size_px, ..spec.clone() });
        assert_eq!((metrics.ascent, metrics.descent, metrics.line_height), (0.0, 0.0, 0.0));
    }
}

#[test]
fn shaper_catalog_rtl_run_splitting_handles_multibyte_arabic_and_mixed_bidi() {
    fn split_runs(text: &str) -> Vec<(&str, Direction)> {
        let mut runs = Vec::new();
        let mut pos = 0;
        while pos < text.len() {
            let (run, dir) = next_bidi_run(&text[pos..]);
            runs.push((run, dir));
            pos += run.len();
        }
        runs
    }

    assert_eq!(split_runs("العربية"), vec![("العربية", Direction::RightToLeft)]);
    assert_eq!(
        split_runs("العربية (Arabic) 123 עברית"),
        vec![
            ("العربية", Direction::RightToLeft),
            (" (Arabic) 123 ", Direction::LeftToRight),
            ("עברית", Direction::RightToLeft),
        ]
    );
    assert_eq!(
        split_runs("العربية 123 עברית!"),
        vec![
            ("العربية 123 עברית", Direction::RightToLeft),
            ("!", Direction::LeftToRight),
        ]
    );
    assert_eq!(
        split_runs("abc العربية def"),
        vec![
            ("abc ", Direction::LeftToRight),
            ("العربية", Direction::RightToLeft),
            (" def", Direction::LeftToRight),
        ]
    );

    let mut site = SiteTextMeasurer::new(test_catalog());
    let spec = FontSpec::default();
    for text in ["العربية", "العربية (Arabic) 123 עברית", "العربية 123 עברית!", "abc العربية def"] {
        let width = site.measure_width(&spec, text);
        assert!(width.is_finite() && width >= 0.0, "unexpected width {width} for {text:?}");
    }
}

#[test]
fn shaper_catalog_face_lookup_prefers_document_fonts_then_installed_families_then_bundled() {
    let catalog = test_catalog();
    let mut site = SiteTextMeasurer::new(catalog.clone());
    let brand = FontSpec::with_families(&["Brand", "sans-serif"]);
    let (plex, anton, lexend) = (face_id(&plex()), face_id(&anton()), face_id(&lexend()));
    assert_eq!(chain(&mut site, &brand), [plex], "a family still being looked up leaves the bundled face");
    catalog.register_system_family("brand", false, false, Some(vec![face(self::anton())]));
    assert_eq!(chain(&mut site, &brand), [anton, plex], "the installed family, the bundled face behind it");
    site.put_web_font("Brand".into(), 400, false, self::lexend());
    assert_eq!(chain(&mut site, &brand), [lexend, plex], "the document's own font hides the installed one");
    assert_eq!(site.shape_text(&brand, "Office").runs[0].face.id, lexend);

    // CSS Fonts 4 §5.2: an exact weight, else lighter first below 400, heavier first above 500.
    site.put_web_font("Ranked".into(), 400, false, self::anton());
    site.put_web_font("Ranked".into(), 700, false, self::lexend());
    for (weight, expected) in [(400, anton), (700, lexend), (300, anton), (500, anton), (600, lexend), (900, lexend)] {
        let spec = FontSpec { weight, ..FontSpec::with_families(&["Ranked"]) };
        assert_eq!(chain(&mut site, &spec)[0], expected, "weight {weight}");
    }
    let italic = FontSpec { italic: true, ..FontSpec::with_families(&["Ranked"]) };
    site.put_web_font("Ranked".into(), 900, true, self::plex());
    assert_eq!(chain(&mut site, &italic)[0], plex, "a matching slant outranks a nearer weight");
}

#[test]
fn shaper_catalog_fallback_chain_follows_the_bundled_face_in_the_catalogs_order() {
    let mono = fixture("resources/LiberationMono-Regular.ttf");
    let ids = [face_id(&plex()), face_id(&anton()), face_id(&lexend()), face_id(&mono)];
    let script = || -> [Arc<[ScriptFace]>; 2] {
        [anton(), lexend()].map(|data| Arc::from([ScriptFace { face: face(data), settings: Arc::default() }]))
    };
    let (regular, bold) = (FontSpec::default(), FontSpec { weight: 700, ..Default::default() });
    for (order, expected) in [
        (FallbackOrder::BundledFirst, [[ids[0], ids[3], ids[1]], [ids[0], ids[3], ids[2]]]),
        (FallbackOrder::SystemFirst, [[ids[0], ids[1], ids[3]], [ids[0], ids[2], ids[3]]]),
    ] {
        let bundled = face(plex());
        let catalog = ShaperCatalog::new(std::array::from_fn(|_| bundled.clone()), order);
        catalog.set_fallback_faces(vec![face(mono.clone())]);
        catalog.set_script_faces(script());
        let mut site = SiteTextMeasurer::new(catalog.clone());
        assert_eq!(chain(&mut site, &regular), expected[0], "{order:?}");
        assert_eq!(chain(&mut site, &bold), expected[1], "{order:?}: bold text takes the bold script faces");
        let generation = catalog.generation();
        catalog.set_script_faces(script());
        assert_eq!(catalog.generation(), generation, "equal faces from fresh allocations are the faces held");
        let [regular_faces, _] = script();
        catalog.set_script_faces([regular_faces.clone(), regular_faces]);
        assert_eq!(catalog.generation(), generation + 1);
        assert_eq!(chain(&mut site, &bold), expected[0], "{order:?}: the new bold list");
    }
}

#[test]
fn shaper_catalog_generation_moves_with_every_face_change_and_sites_agree() {
    let catalog = test_catalog();
    let (mut a, mut b) = (SiteTextMeasurer::new(catalog.clone()), SiteTextMeasurer::new(catalog.clone()));
    let spec = FontSpec::with_families(&["Installed"]);
    let agree = |a: &mut SiteTextMeasurer, b: &mut SiteTextMeasurer| {
        let (shaped, other) = (a.shape_text(&spec, "Wave"), b.shape_text(&spec, "Wave"));
        assert_eq!(shaped.runs.iter().map(|r| r.face.id).collect::<Vec<_>>(), other.runs.iter().map(|r| r.face.id).collect::<Vec<_>>());
        assert_eq!((shaped.width, a.font_metrics(&spec)), (other.width, b.font_metrics(&spec)));
        shaped.width
    };
    let pending = agree(&mut a, &mut b);
    let request = FontLookupRequest { family: "installed".into(), weight: 400, italic: false };
    assert_eq!(catalog.pending_lookups(), [request.clone()]);
    let start = catalog.generation();
    assert!(catalog.settle_system_family(&request, vec![face(anton())]));
    assert_eq!(catalog.generation(), start + 1);
    assert!(!catalog.settle_system_family(&request, Vec::new()), "an answered lookup is not answered again");
    assert_eq!((catalog.generation(), catalog.pending_lookups().len()), (start + 1, 0));
    assert_eq!(catalog.lookup_system_family("Installed", 400, false).unwrap().len(), 1);
    assert!(a.catalog_generation_changed() && b.catalog_generation_changed());
    assert!((agree(&mut a, &mut b) - pending).abs() > 1.0, "both sites drop the widths of the old generation");
    assert!(!a.catalog_generation_changed() && !a.sync_generation());

    catalog.set_fallback_faces(vec![face(lexend())]);
    catalog.register_system_family("other", true, false, None);
    assert_eq!(catalog.generation(), start + 3);
    assert_eq!(catalog.fallback_faces().len(), 1);
    assert!(b.sync_generation() && !b.sync_generation());
    agree(&mut a, &mut b);
}

#[test]
fn settled_misses_leave_the_already_measured_fallback_cached() {
    let catalog = test_catalog();
    let mut site = SiteTextMeasurer::new(catalog.clone());
    let spec = FontSpec::with_families(&["Brand", "Alternate", "sans-serif"]);
    let shape = |site: &mut SiteTextMeasurer| (chain(site, &spec), site.font_metrics(&spec), site.measure_width(&spec, "Office"));
    let initial = shape(&mut site);
    let requests = catalog.pending_lookups();
    assert_eq!(requests.len(), 2);
    let before = catalog.face_generation();
    for request in &requests {
        assert!(catalog.settle_system_family(request, Vec::new()));
        assert!(!site.catalog_generation_changed());
        assert_eq!(shape(&mut site), initial);
        assert_eq!(catalog.face_generation(), before);
    }
    assert_eq!(site.width_cache.len(), 1);
    assert_eq!(catalog.generation(), before + 2);
    catalog.register_system_family("Brand", false, false, Some(vec![face(anton())]));
    assert_eq!(catalog.face_generation(), catalog.generation());
    assert_ne!(shape(&mut site), initial);
    catalog.register_system_family("Brand", false, false, None);
    assert_eq!(catalog.face_generation(), catalog.generation());
    assert_eq!(shape(&mut site), initial);
}

#[test]
fn without_system_fonts_only_a_registered_family_is_installed_and_nothing_is_asked() {
    let catalog = test_catalog();
    catalog.set_no_system_fonts();
    catalog.set_lookup_hook(Arc::new(|family, _, _| panic!("asked for {family}")));
    let generation = catalog.generation();
    assert!(catalog.lookup_system_family("Brand", 400, false).unwrap().is_empty());
    let mut site = SiteTextMeasurer::new(catalog.clone());
    assert_eq!(chain(&mut site, &FontSpec::with_families(&["Brand", "serif"])), [face_id(&plex())]);
    assert!(catalog.pending_lookups().is_empty() && catalog.generation() == generation);
    catalog.register_system_family("Brand", false, false, Some(vec![face(anton())]));
    assert_eq!(catalog.lookup_system_family("Brand", 400, false).unwrap().len(), 1);
}

#[test]
fn a_face_id_names_the_bytes_of_a_file_at_its_start_its_end_and_between() {
    let file = anton().to_vec();
    assert_eq!(face_id(&file), face_id(&file.clone()));
    let last = file.len() - 1;
    let mut ids: Vec<_> = [0, 1000, last - 500, last].map(|at| {
        let mut other = file.clone();
        other[at] ^= 1;
        face_id(&other)
    }).into();
    ids.extend([face_id(&file), face_id(&file[..last]), face_id(&[]), face_id(b"a")]);
    let distinct: HashSet<_> = ids.iter().collect();
    assert_eq!(distinct.len(), ids.len());
}

#[test]
fn shaper_catalog_interned_fonts_keep_their_index_across_generations_and_mirror_into_a_peer() {
    let catalog = empty_catalog();
    let body = FontSpec::default();
    let title = FontSpec { size_px: 32.0, weight: 700, ..FontSpec::with_families(&["Brand", "serif"]) };
    let first = catalog.intern_font(&body);
    assert_eq!((first, catalog.intern_font(&title).index), (InternedFontId { catalog_gen: 0, index: 0 }, 1));
    assert_eq!(catalog.intern_font(&FontSpec::default()), first, "an equal spec built again");
    catalog.set_fallback_faces(Vec::new());
    assert_eq!(catalog.intern_font(&body), InternedFontId { catalog_gen: 1, index: 0 }, "the index outlives a generation");
    assert_eq!(catalog.interned_font(first), Some(body.clone()), "an id of an older generation still names its spec");
    assert_eq!(catalog.interned_font(InternedFontId { catalog_gen: 1, index: 2 }), None);
    // Bits tell specs apart: a NaN keeps one index, and the two zeros are two specs.
    let nan = FontSpec { size_px: f32::NAN, ..FontSpec::default() };
    let negative_zero = FontSpec { letter_spacing: -0.0, ..FontSpec::default() };
    assert_eq!((catalog.intern_font(&nan).index, catalog.intern_font(&nan).index, catalog.intern_font(&negative_zero).index), (2, 2, 3));

    let peer = empty_catalog();
    assert!(!peer.adopt_interned_fonts(1, &catalog.interned_fonts_from(1)), "a gap would shift every later index");
    assert!(peer.adopt_interned_fonts(0, &catalog.interned_fonts_from(0)));
    assert!(!peer.adopt_interned_fonts(0, &catalog.interned_fonts_from(0)), "the same specs sent twice");
    assert_eq!((peer.intern_font(&title).index, peer.interned_font(first)), (1, Some(body)));
    assert_eq!(peer.intern_font(&nan).index, 2);
    let late = FontSpec { italic: true, ..title.clone() };
    assert_eq!(catalog.intern_font(&late).index, 4);
    assert_eq!(catalog.interned_fonts_from(4), [late.clone()]);
    assert!(peer.adopt_interned_fonts(4, &[late.clone()]));
    assert_eq!((peer.intern_font(&late).index, catalog.interned_fonts_from(9).len()), (4, 0));

    // A catalog without bytes still answers: no advance, and metrics from the size alone.
    let mut site = SiteTextMeasurer::new(catalog);
    assert_eq!((site.measure_width(&title, "Wave"), site.font_metrics(&title).line_height), (0.0, 32.0 * 1.2));
}

#[test]
fn shaper_catalog_web_font_files_are_shared_by_content_and_forgotten_when_unheld() {
    let catalog = empty_catalog();
    let site = SiteTextMeasurer::new(catalog.clone());
    let one = catalog.intern_web_font_bytes(b"font file one");
    assert!(Arc::ptr_eq(&one, &site.intern_web_font_bytes(b"font file one")), "every site holds the same copy");
    let two = catalog.intern_web_font_bytes(b"font file two");
    assert!(!Arc::ptr_eq(&one, &two));
    assert_eq!(catalog.web_fonts.len(), 2);
    drop(two);
    site.prune_web_fonts();
    assert_eq!((catalog.web_fonts.len(), catalog.web_fonts.files.lock().unwrap().len()), (1, 1));
    assert_eq!(&*one, b"font file one");
}

#[test]
fn shaper_catalog_emoji_presentation_follows_the_unicode_property_and_the_cluster_rules() {
    // First and last code points of ranges in Unicode 17's Emoji_Presentation, and the code
    // points just outside them.
    for (range, inside) in [
        (0x231A..=0x231B, true), (0x2319..=0x2319, false), (0x231C..=0x231C, false),
        (0x23E9..=0x23EC, true), (0x23E8..=0x23E8, false), (0x23ED..=0x23EF, false),
        (0x2B55..=0x2B55, true), (0x2B54..=0x2B54, false), (0x2B56..=0x2B56, false),
        (0x1F004..=0x1F004, true), (0x1F003..=0x1F003, false), (0x1F005..=0x1F005, false),
        (0x1F1E6..=0x1F1FF, true), (0x1F1E5..=0x1F1E5, false), (0x1F200..=0x1F200, false),
        (0x1F3F4..=0x1F3F4, true), (0x1F3F3..=0x1F3F3, false), (0x1F3F5..=0x1F3F7, false),
        (0x1F3F8..=0x1F43E, true), (0x1F43F..=0x1F43F, false), (0x1F440..=0x1F440, true), (0x1F441..=0x1F441, false),
        (0x1FAC8..=0x1FAC8, true), (0x1FAC7..=0x1FAC7, false), (0x1FAC9..=0x1FACC, false),
        (0x1FAEF..=0x1FAF8, true), (0x1FAEB..=0x1FAEE, false), (0x1FAF9..=0x1FAFF, false),
    ] {
        for code in range {
            let ch = char::from_u32(code).unwrap();
            assert_eq!(has_emoji_presentation(ch), inside, "U+{code:04X}");
        }
    }
    assert_eq!(('\0'..=char::MAX).filter(|&ch| has_emoji_presentation(ch)).count(), 1219);

    for (cluster, emoji) in [
        ("", false), ("A", false), ("\u{2744}", false), ("\u{2744}\u{fe0f}", true), ("\u{231a}", true),
        ("\u{231a}\u{fe0e}", false), ("\u{261d}\u{1f3fd}", true), ("1\u{20e3}", true), ("\u{1f1f3}\u{1f1f1}", true),
        ("\u{1f680}", true), ("\u{4e2d}", false),
    ] {
        assert_eq!(needs_emoji_presentation(cluster), emoji, "{cluster:?}");
    }
}
