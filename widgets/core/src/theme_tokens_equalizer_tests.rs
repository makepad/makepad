    use super::*;
    use crate::desktop_style::StyleSheet;
    use std::collections::BTreeMap;
    use std::sync::OnceLock;

    /// A theme invented for the maths: the tokens the role derivation reads,
    /// two numbers, and one member of each categorical palette. No VM, so the
    /// blending itself can be checked at speed and by hand.
    fn made_up(theme: BlendTheme, colors: &[(&str, u32)], numbers: &[(&str, f64)]) -> ThemeValues {
        let mut values = BTreeMap::new();
        for (key, rgba) in colors {
            values.insert(key.to_string(), BlendValue::Color(*rgba));
        }
        for (key, number) in numbers {
            values.insert(key.to_string(), BlendValue::Num(*number));
        }
        ThemeValues::new(theme, values)
    }

    const NEAR_BLACK: BlendTheme = BlendTheme::Base(Scheme::Dark);
    const CHARCOAL: BlendTheme = BlendTheme::Sheet("omarchy");

    /// Two dark themes far enough apart that a midpoint is obvious, and one
    /// light theme to be refused.
    fn bench() -> BlendCache {
        let mut cache = BlendCache::new();
        cache.insert(made_up(
            NEAR_BLACK,
            &[
                ("color_bg_app", 0x101010FF),
                ("color_fg_app", 0x202020FF),
                ("color_text", 0xEEEEEEFF),
                ("color_on_surface", 0xEEEEEEFF),
                ("color_on_surface_variant", 0xAAAAAAFF),
                ("color_u_3", 0x404040FF),
                ("color_u_15", 0x303030FF),
                ("color_opaque_u_6", 0xF0F0F0FF),
                ("color_opaque_d_5", 0x0A0A0AFF),
                ("color_opaque_u_1", 0x181818FF),
                ("color_opaque_u_2", 0x282828FF),
                ("color_primary", 0xFF5C39FF),
                ("color_map_1", 0x286CABFF),
                ("color_syntax_string", 0x00FF00FF),
            ],
            &[("space_factor", 8.0), ("radius_m", 6.0)],
        ));
        cache.insert(made_up(
            CHARCOAL,
            &[
                ("color_bg_app", 0x303030FF),
                ("color_fg_app", 0x404040FF),
                ("color_text", 0xCCCCCCFF),
                ("color_on_surface", 0xCCCCCCFF),
                ("color_on_surface_variant", 0xB0B0B0FF),
                ("color_u_3", 0x606060FF),
                ("color_u_15", 0x505050FF),
                ("color_opaque_u_6", 0xE0E0E0FF),
                ("color_opaque_d_5", 0x1A1A1AFF),
                ("color_opaque_u_1", 0x383838FF),
                ("color_opaque_u_2", 0x484848FF),
                ("color_primary", 0x39A5FFFF),
                ("color_map_1", 0x900000FF),
                ("color_syntax_string", 0x0000FFFF),
            ],
            &[("space_factor", 10.0), ("radius_m", 4.0)],
        ));
        cache.insert(made_up(
            BlendTheme::Base(Scheme::Light),
            &[("color_bg_app", 0xFFFFFFFF), ("color_fg_app", 0xF0F0F0FF)],
            &[("space_factor", 9.0)],
        ));
        cache
    }

    /// A slider at the top with every other at nought is not a blend of
    /// anything, and has to come back as the theme itself -- not the theme
    /// plus a rounding error, and not the theme with its inks second-guessed.
    #[test]
    fn a_mix_at_full_weight_is_exactly_that_theme() {
        let cache = bench();
        let theme = cache.get(NEAR_BLACK).unwrap();
        for weight in [1.0, 100.0, 0.001] {
            let blend = cache.blend(&[(NEAR_BLACK, weight), (CHARCOAL, 0.0)]).unwrap();
            assert_eq!(blend.argmax, NEAR_BLACK);
            for key in theme.keys() {
                let want = theme.get(key).unwrap();
                let got = match (blend.color(key), blend.num(key)) {
                    (Some(c), _) => BlendValue::Color(c),
                    (_, Some(n)) => BlendValue::Num(n),
                    _ => panic!("{key} is missing from the blend"),
                };
                assert_eq!(got, want, "{key} at weight {weight}");
            }
        }
    }

    /// Half of one and half of the other is the midpoint of every channel and
    /// of every number, with nothing else moved.
    #[test]
    fn half_and_half_is_the_midpoint_of_every_channel() {
        let cache = bench();
        let blend = cache.blend(&[(NEAR_BLACK, 50.0), (CHARCOAL, 50.0)]).unwrap();
        assert_eq!(blend.color("color_bg_app"), Some(0x202020FF));
        assert_eq!(blend.color("color_fg_app"), Some(0x303030FF));
        // (0xEE + 0xCC) / 2 and (0xFF5C39 + 0x39A5FF) / 2, per channel.
        assert_eq!(blend.color("color_text"), Some(0xDDDDDDFF));
        assert_eq!(blend.color("color_primary"), Some(0x9C819CFF));
        assert_eq!(blend.num("space_factor"), Some(9.0));
        assert_eq!(blend.num("radius_m"), Some(5.0));
        // And it is the same answer as the library's own two-colour mix.
        assert_eq!(blend.color("color_bg_app"), Some(mix_rgb(0x101010FF, 0x303030FF, 0.5)));
        // A weighting works out the same way: three parts to one.
        let quarter = cache.blend(&[(NEAR_BLACK, 75.0), (CHARCOAL, 25.0)]).unwrap();
        assert_eq!(quarter.color("color_bg_app"), Some(mix_rgb(0x101010FF, 0x303030FF, 0.25)));
    }

    /// An ink that is not opaque is most of the theme's text, and a mix that
    /// forgets its alpha comes back as a solid version of itself.
    #[test]
    fn a_mix_keeps_the_alpha_a_token_carries() {
        assert_eq!(mix_rgba(0xFFFFFF00, 0xFFFFFFFF, 0.5), 0xFFFFFF80);
        assert_eq!(mix_rgba(0x000000AA, 0x000000AA, 0.5), 0x000000AA);
        assert_eq!(mix_rgba(0x101010FF, 0x303030FF, 0.5), 0x202020FF);
    }

    /// The heaviest theme lends the mix everything an average means nothing
    /// for: the chart and syntax palettes, and -- through the object the
    /// script derives from -- the fonts, the eases and `mspace_1`.
    #[test]
    fn the_heaviest_theme_lends_its_palettes_and_its_fonts() {
        let cache = bench();
        let mine = cache.blend(&[(NEAR_BLACK, 70.0), (CHARCOAL, 30.0)]).unwrap();
        assert_eq!(mine.argmax, NEAR_BLACK);
        assert_eq!(mine.color("color_map_1"), Some(0x286CABFF));
        assert_eq!(mine.color("color_syntax_string"), Some(0x00FF00FF));
        assert_eq!(mine.base, Scheme::Dark);
        assert_eq!(mine.argmax_sheet(), None);
        // The palettes never meet in the middle, however close the weights.
        let theirs = cache.blend(&[(NEAR_BLACK, 49.0), (CHARCOAL, 51.0)]).unwrap();
        assert_eq!(theirs.argmax, CHARCOAL);
        assert_eq!(theirs.color("color_map_1"), Some(0x900000FF));
        assert_eq!(theirs.color("color_syntax_string"), Some(0x0000FFFF));
        assert_eq!(theirs.argmax_sheet(), Some("omarchy"));
        // The rest of the mix is still a mix, and barely moved by the swap.
        assert_eq!(mine.color("color_bg_app"), Some(mix_rgb(0x101010FF, 0x303030FF, 0.3)));
        assert_eq!(theirs.color("color_bg_app"), Some(mix_rgb(0x101010FF, 0x303030FF, 0.51)));
        // A tie keeps the first, so an even mix does not change its mind
        // about whose fonts it wears when the list is rebuilt.
        let even = cache.blend(&[(NEAR_BLACK, 50.0), (CHARCOAL, 50.0)]).unwrap();
        assert_eq!(even.argmax, NEAR_BLACK);
    }

    /// One script, deriving a new theme object. Never a run of assignments
    /// into `mod.theme`, which is shared with every widget already built.
    #[test]
    fn a_mix_is_one_script_that_derives_a_theme() {
        let cache = bench();
        let blend = cache.blend(&[(NEAR_BLACK, 50.0), (CHARCOAL, 50.0)]).unwrap();
        let script = blend.script("equalized");
        assert!(script.starts_with("mod.themes.equalized = mod.themes.dark{ "), "{script}");
        assert!(script.ends_with(" }\nmod.theme = mod.themes.equalized\ntrue\n"), "{script}");
        assert!(!script.contains("mod.theme."), "a mix must not assign into the shared theme: {script}");
        assert!(script.contains("color_bg_app: #x202020FF"), "{script}");
        assert!(script.contains("space_factor: 9.0"), "{script}");
        assert_eq!(script.lines().count(), 3, "{script}");
    }

    /// Nothing to divide by, and a theme nobody resolved, are both said out
    /// loud rather than guessed at.
    #[test]
    fn a_mix_of_nothing_is_an_error_not_a_guess() {
        let cache = bench();
        assert_eq!(cache.blend(&[]), Err(BlendError::NoWeight));
        assert_eq!(cache.blend(&[(NEAR_BLACK, 0.0)]), Err(BlendError::NoWeight));
        let absent = BlendTheme::Sheet("windows-2000");
        assert_eq!(cache.blend(&[(absent, 1.0)]), Err(BlendError::NotResolved(absent)));
    }

    /// A dark theme and a light one meet in a mid grey with mid grey text on
    /// it. The engine refuses rather than producing that.
    #[test]
    fn a_mix_never_crosses_the_appearance() {
        let cache = bench();
        let light = BlendTheme::Base(Scheme::Light);
        assert_eq!(
            cache.blend(&[(NEAR_BLACK, 50.0), (light, 50.0)]),
            Err(BlendError::MixedAppearance(NEAR_BLACK, light))
        );
        // A weight of nought is not in the mix at all, so it cannot spoil one.
        assert!(cache.blend(&[(NEAR_BLACK, 50.0), (light, 0.0)]).is_ok());
        // And the two groups are the two lists a panel offers.
        let dark = BlendTheme::group(Appearance::Dark);
        let pale = BlendTheme::group(Appearance::Light);
        assert_eq!(dark.len() + pale.len(), BlendTheme::all().len());
        assert!(dark.iter().all(|t| !pale.contains(t)));
        assert_eq!(dark.len(), 6, "{dark:?}");
        assert_eq!(pale.len(), 7, "{pale:?}");
    }

    /// The weights of a relative mix are a hundred parts shared out, so
    /// however they are dragged about they still add up to a hundred and none
    /// of them goes negative.
    #[test]
    fn a_relative_mix_always_adds_up_to_a_hundred() {
        let mut weights = to_relative(&[1.0, 0.0, 0.0, 0.0], 0);
        assert_eq!(weights, vec![100.0, 0.0, 0.0, 0.0]);
        // Raising the second takes from the theme the mix started from.
        relative_set(&mut weights, 0, 1, 30.0);
        assert_eq!(weights, vec![70.0, 30.0, 0.0, 0.0]);
        // Raising the third takes the anchor's last seventy and then ten more
        // from the second, which is all there is left to scale down.
        relative_set(&mut weights, 0, 2, 80.0);
        assert_eq!(weights, vec![0.0, 20.0, 80.0, 0.0]);
        // Lowering hands it back to the anchor.
        relative_set(&mut weights, 0, 2, 40.0);
        assert_eq!(weights, vec![40.0, 20.0, 40.0, 0.0]);
        // A slider cannot go past the whole budget.
        relative_set(&mut weights, 0, 3, 150.0);
        assert_eq!(weights, vec![0.0, 0.0, 0.0, 100.0]);
        // And it holds through any sequence of drags, including on the anchor
        // itself and in absolute mode, which conserves nothing on purpose.
        let mut weights = to_relative(&[3.0, 1.0, 1.0, 5.0, 0.0], 3);
        let mut state = 99u64;
        for step in 0..500 {
            let index = (next_u64(&mut state) % 5) as usize;
            let value = next_unit(&mut state) * RELATIVE_TOTAL;
            set_weight(WeightMode::Relative, &mut weights, 3, index, value);
            let total: f64 = weights.iter().sum();
            assert!((total - RELATIVE_TOTAL).abs() < 1e-9, "step {step}: {weights:?} adds up to {total}");
            assert!(weights.iter().all(|w| *w >= -1e-9), "step {step}: {weights:?}");
        }
        let mut absolute = vec![1.0, 1.0];
        set_weight(WeightMode::Absolute, &mut absolute, 0, 1, 7.0);
        assert_eq!(absolute, vec![1.0, 7.0]);
        assert_eq!(normalized(&absolute), vec![0.125, 0.875]);
        assert_eq!(normalized(&[0.0, 0.0]), vec![0.0, 0.0]);
    }

    /// The randomiser randomises the CURVE, not just the numbers: a sharp
    /// sigma is one theme with an influence behind it, a wide one is a spread.
    /// Same seed, same mix, so a mix somebody liked can be got back.
    #[test]
    fn random_weights_is_seeded_sums_to_one_and_reaches_both_ends() {
        assert_eq!(random_weights(7, 6), random_weights(7, 6));
        assert_ne!(random_weights(7, 6), random_weights(8, 6));
        assert!(random_weights(1, 0).is_empty());
        assert_eq!(random_weights(1, 1), vec![1.0]);
        for seed in 0..200u64 {
            for n in 1..10usize {
                let weights = random_weights(seed, n);
                assert_eq!(weights.len(), n);
                let total: f64 = weights.iter().sum();
                assert!((total - 1.0).abs() < 1e-12, "seed {seed} of {n}: {total}");
                assert!(weights.iter().all(|w| *w > 0.0 && w.is_finite()), "seed {seed}: {weights:?}");
            }
        }
        // Both ends of the sharpness range are actually reached.
        let mut sharpest: f64 = 0.0;
        let mut widest: f64 = 1.0;
        let mut firsts = std::collections::BTreeSet::new();
        for seed in 0..500u64 {
            let weights = random_weights(seed, 7);
            let top = weights.iter().copied().fold(0.0f64, f64::max);
            sharpest = sharpest.max(top);
            widest = widest.min(top);
            firsts.insert(weights.iter().position(|w| *w == top).unwrap());
        }
        assert!(sharpest > 0.85, "no seed gave one dominant theme: the best was {sharpest}");
        assert!(widest < 0.30, "no seed gave a spread: the flattest was {widest}");
        // The order is random too, so it is not always the first theme that
        // wins.
        assert_eq!(firsts.len(), 7, "the shuffle never reached {:?}", firsts);
    }

    /// Every sheet in the catalogue names the base theme it writes into, and
    /// the equalizer files it in the group of that base.
    #[test]
    fn every_sheet_names_its_base() {
        for entry in crate::desktop_style::catalogue() {
            let base = sheet_base(entry).unwrap_or_else(|| panic!("{} names no base theme", entry.id));
            let theme = BlendTheme::Sheet(entry.id);
            assert_eq!(StyleSheet::load(entry).name, theme.name(), "the name a sheet loads under");
            assert_eq!(theme.base(), base);
            let wanted = if base == Scheme::Dark { Appearance::Dark } else { Appearance::Light };
            assert_eq!(theme.appearance(), wanted, "{}", entry.id);
        }
    }

    /// The map, chart and syntax palettes, and nothing else. Half the colours in a
    /// theme file are `color_map_*`, which is why the exclusion is worth
    /// stating: the other four hundred tokens do blend.
    #[test]
    fn only_the_categorical_palettes_are_left_out() {
        assert!(is_categorical("color_map_1"));
        assert!(is_categorical("color_map_12_h"));
        assert!(is_categorical("color_syntax_string"));
        assert!(is_categorical("color_chart_3"));
        assert!(!is_categorical("color_chart_ground"));
        assert!(!is_categorical("color_chart_bad"));
        assert!(!is_categorical("color_mark_active"));
        assert!(!is_categorical("color_primary"));
        assert!(!is_categorical("color_surface"));
        // Both kinds are in the files, and the tokens that blend are the
        // larger share.
        let keys = base_theme_keys();
        let out = keys.iter().filter(|k| is_categorical(k)).count();
        assert!(out > 0, "the theme files have no categorical palette");
        assert!(keys.len() - out > out, "the categorical palettes are {out} of {} tokens", keys.len());
    }

    /// The keys a sheet introduces that no base theme file has, which a mix
    /// that read only the files would drop.
    #[test]
    fn a_sheets_own_keys_are_read_as_well() {
        let sheet = "mod.theme = mod.themes.light\nmod.theme.color_label = #f00\n  mod.theme.color_terminal_bg=#0f0\nmod.theme.color_x.y = #00f\nlet color_no = 1\n";
        assert_eq!(assigned_keys(sheet), vec!["color_label", "color_terminal_bg"]);
        let real = StyleSheet::named("windows-2000").unwrap();
        let keys = assigned_keys(&real.theme);
        assert!(keys.contains(&"color_bg_app"), "{keys:?}");
        assert!(keys.iter().any(|k| !base_theme_keys().contains(k)), "windows-2000 sets a key of its own");
    }

    /// Every theme the equalizer offers, resolved once. The reload per theme
    /// is the expensive part, so the tests that need real values share
    /// one cache.
    fn resolved() -> &'static BlendCache {
        static CACHE: OnceLock<BlendCache> = OnceLock::new();
        CACHE.get_or_init(|| {
            let mut cache = BlendCache::new();
            let mut cx = crate::Cx::new(Box::new(|_, _| {}));
            cx.with_vm(|vm| {
                crate::desktop_style::uninstall(vm);
                crate::script_mod(vm);
                cache.fill(vm, &BlendTheme::all());
            });
            cache
        })
    }

    #[test]
    fn theme_resolver_matches_resolve_theme_without_mutating_host_vm() {
        let mut cx = crate::Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::desktop_style::uninstall(vm);
            crate::script_mod(vm);
            crate::set_base_theme(vm.cx_mut(), crate::BaseTheme::Light);
            crate::desktop_style::install(vm, StyleSheet::named("macos-dark").unwrap());
            vm.with_reload(crate::script_mod);
        });
        let host_theme = |cx: &mut crate::Cx| {
            cx.with_vm(|vm| {
                let theme = vm.module(LiveId::from_str("theme"));
                (theme, vm.value(theme, LiveId::from_str("color_bg_app")).as_color(), crate::desktop_style::current_name(vm))
            })
        };
        let before = host_theme(&mut cx);
        assert_eq!(before.2.as_deref(), Some("macos-dark"), "host starts with its chosen sheet");
        let reference = resolved();
        for themes in [BlendTheme::all(), vec![BlendTheme::Sheet("omarchy"), BlendTheme::Base(Scheme::Dark)]] {
            let mut resolver = ThemeResolver::new(themes.clone());
            assert!(resolver.step(), "initialization must do work");
            assert!(resolver.cache().is_empty(), "initialization must leave every theme pending");
            for (index, theme) in themes.iter().enumerate() {
                assert_eq!(resolver.remaining(), themes.len() - index, "pending count before {theme:?}");
                assert!(resolver.step(), "one step must resolve {theme:?}");
                assert!(resolver.cache().get(*theme).is_some(), "missing cache entry for {theme:?}");
            }
            assert!(resolver.is_done() && !resolver.step(), "completed resolver must be idle");
            assert!(resolver.vm.is_none(), "completed resolver must release its scratch heap");
            let cache = resolver.into_cache();
            assert_eq!(cache.len(), themes.len(), "cache covers the requested themes");
            for theme in themes {
                assert_eq!(cache.get(theme), reference.get(theme), "{theme:?} must match a full reload");
            }
        }
        assert_eq!(host_theme(&mut cx), before, "host theme object, page and sheet must survive the resolve");
        assert_eq!(crate::base_theme(&mut cx), crate::BaseTheme::Light, "host base must survive the resolve");
        let pins = vec![("color_bg_app".to_string(), "#x112233FF".to_string())];
        crate::set_theme_pins(&mut cx, Some(pins.clone()));
        let theme = BlendTheme::Sheet("macos-dark");
        let unpinned = cx.with_vm(|vm| resolve_theme(vm, theme));
        assert_eq!(Some(&unpinned), reference.get(theme), "full resolver excludes installed pins");
        assert_eq!(crate::theme_pins(&mut cx), Some(pins), "full resolver restores installed pins");
    }

    /// The same promise as `a_mix_at_full_weight_is_exactly_that_theme`, but
    /// against the values a real theme actually resolves to, where the role
    /// derivation gets a chance to second-guess a theme's own inks.
    #[test]
    fn a_lone_resolved_theme_blends_into_itself() {
        let cache = resolved();
        assert_eq!(cache.len(), BlendTheme::all().len());
        for theme in BlendTheme::all() {
            let values = cache.get(theme).unwrap();
            // The skeleton is a shorter file than the other two and carries
            // 350 of the 557 tokens; the rest carry over 500.
            let least = if theme == BlendTheme::Base(Scheme::Skeleton) { 340 } else { 500 };
            assert!(values.len() > least, "{} resolved only {} tokens", theme.name(), values.len());
            let blend = cache.blend(&[(theme, 100.0)]).unwrap();
            let mut moved: Vec<String> = Vec::new();
            for key in values.keys() {
                let want = values.get(key).unwrap();
                let got = match (blend.color(key), blend.num(key)) {
                    (Some(c), _) => BlendValue::Color(c),
                    (_, Some(n)) => BlendValue::Num(n),
                    _ => {
                        moved.push(format!("{key} is missing"));
                        continue;
                    }
                };
                if got != want {
                    moved.push(format!("{key}: {want:?} became {got:?}"));
                }
            }
            assert!(moved.is_empty(), "{} did not survive its own blend:\n{}", theme.name(), moved.join("\n"));
        }
    }

    /// Whether the skeleton really belongs with the light group, and the dark
    /// group with the dark: measured off the resolved page rather than taken
    /// on trust from a name.
    #[test]
    fn the_groups_match_the_grounds() {
        let cache = resolved();
        for theme in BlendTheme::all() {
            let ground = cache.get(theme).unwrap().color("color_surface").unwrap();
            let dark = contrast(ground | 0xFF, 0xFFFFFFFF) > contrast(ground | 0xFF, 0x000000FF);
            let wanted = if dark { Appearance::Dark } else { Appearance::Light };
            assert_eq!(theme.appearance(), wanted, "{} has a {ground:08X} page", theme.name());
        }
    }

    /// A base theme has to resolve to ITSELF, whatever base the app is set
    /// to. `theme_mod` ends a reload by pointing `mod.theme` at the Cx's own
    /// base, so a resolve that trusts what the reload leaves behind reads the
    /// APP's theme and files it under the name it was asked for. One cache
    /// entry is then wrong for the rest of the run, and `blend` cannot catch
    /// it: appearance is read off the enum and not off the values, so a dark
    /// entry holding light tokens mixes happily with a real dark theme and
    /// lands on the mid-grey page the appearance split exists to prevent.
    /// `resolved()` above cannot see any of this: a fresh `Cx` is Dark, which
    /// is the one base the ambient answer agreed with.
    #[test]
    fn a_base_theme_resolves_to_itself_under_another_app_base() {
        fn resolve_all(vm: &mut ScriptVm, base: crate::BaseTheme) -> Vec<ThemeValues> {
            use crate::makepad_draw::ScriptVmCx;
            crate::set_base_theme(vm.cx_mut(), base);
            vm.with_reload(crate::script_mod);
            Scheme::ALL.iter().map(|s| resolve_theme(vm, BlendTheme::Base(*s))).collect()
        }
        // Its own context, not the pooled one: it reloads the library.
        let mut cx = crate::makepad_platform::Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let under_light = resolve_all(vm, crate::BaseTheme::Light);
            // A named token, so a failure reads as the thing it is rather
            // than as a map that differs somewhere. The dark theme's page is
            // near black and the light theme's near white; there is nothing
            // in between for this to be wrong about.
            let page = |scheme: Scheme| {
                under_light
                    .iter()
                    .find(|v| v.theme == BlendTheme::Base(scheme))
                    .and_then(|v| v.color("color_bg_app"))
                    .unwrap_or_else(|| panic!("{} resolved no page at all", scheme.theme_name()))
                    | 0xFF
            };
            let (dark, light) = (page(Scheme::Dark), page(Scheme::Light));
            assert!(
                contrast(dark, WHITE) > contrast(dark, BLACK),
                "the dark theme resolved a {dark:08X} page under a light app"
            );
            assert!(contrast(light, BLACK) > contrast(light, WHITE), "the light theme gave {light:08X}");
            assert!(contrast(dark, light) > READABLE, "{dark:08X} and {light:08X} are the same page");
            // And not that one token alone: all three themes, all five
            // hundred values, resolved again under the other base.
            assert_eq!(under_light, resolve_all(vm, crate::BaseTheme::Dark));
        });
    }

    /// The case the whole re-derivation is there for. The light theme draws
    /// BLACK on its green and macOS draws WHITE on its own, so half of one
    /// and half of the other meets at a mid grey, and a mid grey stands at
    /// 1.04:1 on the green underneath it: two themes whose success message
    /// reads perfectly well, blending into one whose does not. Thirty-six of
    /// the mixes tried in `every_blended_pair_still_reaches_its_bar` have that
    /// shape. Nothing is clamped to hide it -- the ink is simply asked again
    /// of the ground it will actually sit on, and comes back black at 5.10:1.
    /// The surface ladder, by contrast, blends safely on its own: not one of
    /// the 5184 pairs measured there needed its ink changed.
    #[test]
    fn two_readable_themes_can_blend_into_an_unreadable_one() {
        let cache = resolved();
        let light = BlendTheme::Base(Scheme::Light);
        let macos = BlendTheme::Sheet("macos");
        for theme in [light, macos] {
            let values = cache.get(theme).unwrap();
            let (ground, ink) = (values.color("color_success").unwrap(), values.color("color_on_success").unwrap());
            assert!(reads_on(ground | 0xFF, ink) >= READABLE, "{} starts out readable", theme.name());
        }
        let blend = cache.blend(&[(light, 50.0), (macos, 50.0)]).unwrap();
        let ground = blend.color("color_success").unwrap() | 0xFF;
        let naive = mix_rgba(
            cache.get(light).unwrap().color("color_on_success").unwrap(),
            cache.get(macos).unwrap().color("color_on_success").unwrap(),
            0.5,
        );
        assert_eq!(naive, 0x808080FF, "black and white average to a mid grey");
        let flat = reads_on(ground, naive);
        assert!(flat < 1.1, "the averaged ink stands at {flat:.2} on the blended green");
        let chosen = blend.color("color_on_success").unwrap();
        assert_eq!(chosen, 0x000000FF);
        assert!(reads_on(ground, chosen) >= READABLE, "and what the blend ships does read");
    }

    /// Two readable themes CAN blend into an unreadable one: the ink each of
    /// them chose was chosen against its own ground, and both the ink and the
    /// ground move when they are averaged, with no promise that they move
    /// apart. So every mix is put to the same bars the library holds itself
    /// to -- `READABLE` for body text, `LEGIBLE` for the second voice -- over
    /// every pair in a group at several weightings, and over a few dozen
    /// random mixes of the whole group.
    #[test]
    fn every_blended_pair_still_reaches_its_bar() {
        let cache = resolved();
        let mut bad: Vec<String> = Vec::new();
        let mut checked = 0usize;
        let mut measured = 0usize;
        let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
        let mut tightest = (f64::MAX, String::new());
        let mut check = |blend: &ThemeBlend, label: &str, bad: &mut Vec<String>| {
            for (pairs, need, held) in GROUPS {
                if *held == Held::NotYet {
                    continue;
                }
                let need = *need;
                for (ground, ink) in *pairs {
                    if let (Some(g), Some(i)) = (blend.color(ground), blend.color(ink)) {
                        let c = reads_on(g | 0xFF, i);
                        measured += 1;
                        seen.insert((*ground, *ink));
                        if c - need < tightest.0 {
                            tightest = (c - need, format!("{label}: {ink} on {ground} = {c:.2}, needs {need}"));
                        }
                        if c < need {
                            bad.push(format!("{label}: {ink} on {ground} = {c:.2}, wanted {need}"));
                        }
                    }
                }
            }
        };
        for appearance in Appearance::ALL {
            let group = BlendTheme::group(appearance);
            for (a, first) in group.iter().enumerate() {
                for second in &group[a + 1..] {
                    for (wa, wb) in [(50.0, 50.0), (25.0, 75.0), (75.0, 25.0), (90.0, 10.0)] {
                        let mix = [(*first, wa), (*second, wb)];
                        let blend = cache.blend(&mix).unwrap();
                        let label = format!("{} {wa} / {} {wb}", first.name(), second.name());
                        check(&blend, &label, &mut bad);
                        checked += 1;
                    }
                }
            }
            for seed in 0..64u64 {
                let weights = random_weights(seed, group.len());
                let mix: Vec<(BlendTheme, f64)> = group.iter().copied().zip(weights.iter().copied()).collect();
                let blend = cache.blend(&mix).unwrap();
                let label = format!(
                    "{} seed {seed}: {}",
                    appearance.label(),
                    mix.iter().map(|(t, w)| format!("{} {:.2}", t.name(), w)).collect::<Vec<_>>().join(" ")
                );
                check(&blend, &label, &mut bad);
                checked += 1;
            }
        }
        assert!(checked > 200, "only {checked} mixes were tried");
        // A pair that is never found is a pair that is never checked, and a
        // test that checks nothing passes beautifully. Counting the total is
        // not enough for that: a pair a blend simply does not carry drops out
        // silently and the other sixteen make the number up. So every named
        // pair has to have been reached at least once.
        assert!(measured > 3000, "only {measured} pairs were actually measured");
        let want: BTreeSet<(&str, &str)> = GROUPS
            .iter()
            .filter(|(_, _, held)| *held == Held::Yes)
            .flat_map(|(pairs, _, _)| pairs.iter().copied())
            .collect();
        assert_eq!(seen, want, "a pair the table names was never found in a blend");
        assert!(bad.is_empty(), "{} of {checked} mixes carry ink that does not hold (the tightest pair overall was {}):\n{}", bad.len(), tightest.1, bad.join("\n"));
    }

    /// A weight that has been spent is nought, and not the ulp or two that
    /// taking in proportion leaves behind. The difference is not cosmetic.
    /// Whatever is handed back is shared out in proportion to what each
    /// theme HOLDS, so six spent themes holding a few ulps of rounding each
    /// -- some of them under nought -- were handed nineteen parts in the
    /// ratio of their rounding errors: five of them got 4.75 and the sixth
    /// got -4.75, which a panel then drew as a slider at less than nothing.
    /// The total was right throughout, which is why a test of the total
    /// never saw it. It takes a few hundred moves of a slider to land on,
    /// which is what the loop below is for.
    #[test]
    fn a_spent_weight_is_nought_and_not_a_residue_to_be_shared_out() {
        let mut moves = 0;
        for seed in 0..40u64 {
            for n in [2usize, 3, 5, 7, 8] {
                let anchor = seed as usize % n;
                let mut weights = to_relative(&random_weights(seed, n), anchor);
                let mut state = seed ^ 0xABCD;
                for step in 0..400 {
                    let index = (next_u64(&mut state) % n as u64) as usize;
                    // The two ends as often as anything between them: the
                    // ends are what spends a weight outright, and what a
                    // click on a theme's name sends.
                    let value = match next_u64(&mut state) % 4 {
                        0 => 0.0,
                        1 => RELATIVE_TOTAL,
                        _ => (next_u64(&mut state) % 101) as f64,
                    };
                    relative_set(&mut weights, anchor, index, value);
                    moves += 1;
                    let total: f64 = weights.iter().sum();
                    assert!((total - RELATIVE_TOTAL).abs() < 1e-9, "seed {seed} of {n}, step {step}: {weights:?}");
                    assert!(
                        weights.iter().all(|w| *w >= 0.0 && *w <= RELATIVE_TOTAL + 1e-9),
                        "seed {seed} of {n}, step {step}: a weight left the slider: {weights:?}"
                    );
                }
            }
        }
        assert!(moves > 50_000);
        // The case itself, handed in as it was found: the anchor lowered over
        // six spent themes that hold nothing but rounding. They hold nothing
        // to speak of, so what comes back is shared evenly.
        let ulp = 1e-15;
        let mut weights = vec![RELATIVE_TOTAL, ulp, ulp, ulp, ulp, ulp, -ulp];
        relative_set(&mut weights, 0, 0, 81.0);
        assert!((weights[0] - 81.0).abs() < 1e-9, "{weights:?}");
        for weight in &weights[1..] {
            assert!((weight - 19.0 / 6.0).abs() < 1e-9, "{weights:?}");
        }
        // And a weight spent outright is nought to the bit, so that the blend
        // does not find a theme still in the mix at a share of an ulp.
        let mut weights = to_relative(&[1.0, 3.1666666666666665, 0.7, 2.2], 0);
        relative_set(&mut weights, 0, 3, RELATIVE_TOTAL);
        assert_eq!(weights, vec![0.0, 0.0, 0.0, RELATIVE_TOTAL]);
    }
