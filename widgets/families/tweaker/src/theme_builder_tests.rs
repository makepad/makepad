    use super::*;
    use crate::desktop_style::StyleSheet;
    use crate::makepad_platform::Cx;
    use crate::theme_lab::ThemeLab;
    use crate::theme_tokens::{assigned_keys, theme_keys, BlendCache, BlendValue, ThemeValues};

    /// The tick a `cx.request_style_reload()` lands on, driven by hand, and a
    /// failure if nothing asked for one: an install IS the reload it asks
    /// for, so an apply that forgot to ask installed nothing.
    fn the_reload_lands(vm: &mut ScriptVm) {
        assert!(
            std::mem::take(&mut vm.cx_mut().pending_style_reload),
            "nothing asked for the style reload that carries an install to the app"
        );
        vm.cx_mut().pending_live_edit_request = false;
        vm.with_reload(crate::script_mod);
    }

    fn evaluate(vm: &mut ScriptVm, name: &str, code: String) {
        vm.capture_errors();
        vm.eval(ScriptMod::new(&crate::widgets_dir(), &format!("theme_builder_test_{name}"), &format!("{name}.splash"), 0, 0, &code, &[]));
        let errors = vm.take_errors();
        assert!(errors.is_empty(), "{name}: {errors:?}");
    }

    fn filed(vm: &mut ScriptVm, name: &str) -> ScriptObject {
        let themes = vm.module(LiveId::from_str("themes"));
        vm.value(themes, LiveId::from_str(name))
            .as_object()
            .unwrap_or_else(|| panic!("mod.themes.{name} was never built"))
    }

    fn worn(vm: &mut ScriptVm) -> ScriptObject {
        vm.module(LiveId::from_str("theme"))
    }

    fn token(vm: &mut ScriptVm, theme: ScriptObject, key: &str) -> Option<TokenValue> {
        let value = vm.value(theme, LiveId::from_str(key));
        match (value.as_color(), value.as_number()) {
            (Some(rgba), _) => Some(TokenValue::Color(rgba)),
            (_, Some(number)) => Some(TokenValue::Num(number)),
            _ => None,
        }
    }

    fn color(vm: &mut ScriptVm, theme: ScriptObject, key: &str) -> Option<u32> {
        vm.value(theme, LiveId::from_str(key)).as_color()
    }

    /// A number inside a token that is an object: the `font_size` of a
    /// `TextStyle`.
    fn inner(vm: &mut ScriptVm, theme: ScriptObject, key: &str, field: &str) -> Option<f64> {
        let object = vm.value(theme, LiveId::from_str(key)).as_object()?;
        vm.value(object, LiveId::from_str(field)).as_number()
    }

    /// The theme object the widget module was handed, which is what every
    /// `theme.color_x` in a template was baked from.
    fn widget_theme(vm: &mut ScriptVm) -> ScriptObject {
        let prelude = vm.module(LiveId::from_str("prelude"));
        let internal = vm.value(prelude, LiveId::from_str("widgets_internal"))
            .as_object()
            .expect("the widget prelude");
        vm.value(internal, LiveId::from_str("theme")).as_object().expect("its theme")
    }

    /// A blue nobody would mistake for the house orange.
    const BLUE: u32 = 0x2060E0FF;

    fn blue(dark: bool) -> BuilderParams {
        BuilderParams { favourite: BLUE, ..BuilderParams::house(dark) }
    }

    /// How far apart two hues are, the short way round.
    fn apart(a: f64, b: f64) -> f64 {
        let d = (a - b).rem_euclid(360.0);
        d.min(360.0 - d)
    }

    /// The builder's idea of "untouched" is read off the theme files, so it
    /// has to be able to read them: a file that starts writing `6.0 * 1` or
    /// moves a global under a different indent would otherwise hand every
    /// build a fallback nobody chose, silently.
    #[test]
    fn the_house_numbers_are_read_off_the_theme_files() {
        for scheme in [Scheme::Dark, Scheme::Light] {
            for (key, want) in [
                ("space_factor", 6.0),
                ("corner_radius", 2.5),
                ("font_size_base", 10.0),
                ("font_size_contrast", 2.5),
                ("color_contrast", 1.0),
            ] {
                assert_eq!(file_number(scheme, key), Some(want), "{key} in {}", scheme.theme_name());
            }
            for key in ["color_on_surface", "color_on_surface_variant", "color_primary"] {
                assert!(file_color(scheme, key).is_some(), "{key} in {}", scheme.theme_name());
            }
            // A derived key is not a number the file states.
            assert_eq!(file_number(scheme, "space_2"), None);
        }
        assert_eq!(file_color(Scheme::Dark, "color_on_surface_variant"), Some(0xFFFFFFA8));
        // Every dimension the sliders drive has a registered range to be
        // clamped into, and the house value is inside it.
        let house = BuilderParams::house(true);
        for key in DIMENSIONS {
            let spec = token_spec(key).unwrap_or_else(|| panic!("{key} is not registered"));
            assert!(spec.min < spec.max && (spec.min..=spec.max).contains(&house.dimension(key)), "{key}");
        }
    }

    /// The settings a builder opens on are the theme the library ships: the
    /// same seed, the same tuning to the last bit, the same roles, no global
    /// moved, and a script that pins nothing the base theme does not already
    /// say.
    #[test]
    fn the_house_settings_build_the_house_theme() {
        assert_eq!(BuilderParams::default(), BuilderParams::house(true));
        for dark in [true, false] {
            let built = build(&BuilderParams::house(dark));
            let scheme = built.scheme;
            assert_eq!(scheme, if dark { Scheme::Dark } else { Scheme::Light });
            assert_eq!(built.seed, SeedColors::HOUSE);
            assert_eq!(built.tuning, RoleTuning::HOUSE, "the middle of the sliders is not the house rule");
            assert_eq!(built.roles, roles_for(scheme));
            assert!(built.globals.is_empty(), "{:?}", built.globals);
            assert!(!built.script.contains("use mod."), "an untouched theme was built again from source");
            assert_eq!(built.script, theme_module_script(BUILT_NAME, scheme.theme_name(), &built.overrides));
            assert_eq!(built.overrides.len(), 27, "the roles, less the two every theme keeps");
            for (key, value) in &built.overrides {
                let TokenValue::Color(rgba) = value else { panic!("{key} is not a colour") };
                assert_eq!(file_color(scheme, key), Some(*rgba), "{key} is pinned off the base theme's own value");
            }
            assert!(built.readability.holds(), "{:#?}", built.readability);
            assert_eq!(built.readability.measured, held_pairs().len());
        }
    }

    /// The same, asked of the VM: the house script evaluated over the real
    /// module leaves every colour and every number of the base theme exactly
    /// where it was.
    #[test]
    fn the_house_script_moves_no_token() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            for dark in [true, false] {
                let built = build(&BuilderParams::house(dark));
                evaluate(vm, "house", built.script_as("house_source", "house", false));
                let (mine, base) = (filed(vm, "house"), filed(vm, built.scheme.theme_name()));
                let mut compared = 0;
                for key in base_theme_keys() {
                    let theirs = token(vm, base, key);
                    assert_eq!(token(vm, mine, key), theirs, "{key} in {}", built.scheme.theme_name());
                    compared += theirs.is_some() as usize;
                }
                assert!(compared > 400, "only {compared} tokens were compared");
            }
        });
    }

    /// The reading `build` hands back is taken with no VM, off colours it
    /// worked out for itself, so it is only worth anything if those are the
    /// colours the VM makes. Exactly, not nearly: the page's brightest rung
    /// clears its bar by four hundredths in the dark theme, and a channel one
    /// step out is a pair that passes here and fails on the screen.
    ///
    /// Over both background sliders at the places that matter -- both ends
    /// of each appearance's half of the lightness slider, the house pages,
    /// no colour and all of it -- both ends of the text contrast, and a
    /// palette off the strip as well as one the rule grew.
    #[test]
    fn what_build_predicts_is_what_the_vm_resolves() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let mut evaluated = 0;
            let mut check = |vm: &mut ScriptVm, params: BuilderParams| {
                let built = build(&params);
                evaluate(vm, "predicted", built.script_as("predicted_source", "predicted", false));
                let theme = filed(vm, "predicted");
                for (key, want) in &built.colors {
                    assert_eq!(
                        color(vm, theme, key).map(|c| format!("{c:08X}")),
                        Some(format!("{want:08X}")),
                        "{key} under {params:?}"
                    );
                }
                evaluated += 1;
            };
            for step in 0..12 {
                for saturation in [0.0, 1.0] {
                    for lightness in [0.0, 0.5, 0.500001, house_lightness(false), 1.0] {
                        let params = BuilderParams {
                            favourite: hsl_to_rgb(step as f64 * 30.0 + 7.0, 0.8, 0.5),
                            harmony: Harmony::ALL[step % Harmony::ALL.len()],
                            saturation,
                            lightness,
                            ..BuilderParams::house(true)
                        };
                        check(vm, params);
                    }
                }
            }
            for dark in [true, false] {
                let chip = suggestions(BLUE)[8].params(BuilderParams::house(dark));
                check(vm, BuilderParams { saturation: 0.5, ..chip });
                let (least, most) = chip.text_contrast_range();
                check(vm, BuilderParams { text_contrast: least, ..chip });
                check(vm, BuilderParams { text_contrast: most, ..chip });
                // The house palette on a page the lightness slider moved.
                check(vm, BuilderParams { lightness: if dark { 0.1 } else { 0.95 }, ..BuilderParams::house(dark) });
                // And the words in a colour: every tinted ink is a pin, so a
                // tint the VM resolved differently would be a theme whose
                // text is not the colour this measured.
                check(vm, BuilderParams { text_color: Some(SeedSlot::Primary), text_tint: 0.7, ..chip });
            }
            assert_eq!(evaluated, 12 * 2 * 5 + 2 * 5);
        });
    }

    /// The constants `grounds` is written with are the theme files', and this
    /// is what fails when a file changes one: the two ends of each page in
    /// the order the file mixes them, the fraction each ground sits at, and
    /// the two opaque rungs the inverse page is made of.
    #[test]
    fn the_grounds_are_mixed_the_way_the_theme_files_mix_them() {
        let squeezed = |scheme: Scheme| scheme.source().split_whitespace().collect::<Vec<_>>().join(" ");
        let tinted = |end: &str| format!("theme.color_{end} * mix(#ffffff, theme.color_tint, theme.color_tint_amount)");
        for (scheme, from, to, (bg, fg)) in
            [(Scheme::Dark, "b", "w", DARK_GROUNDS), (Scheme::Light, "w", "b", LIGHT_GROUNDS)]
        {
            let source = squeezed(scheme);
            for (key, fraction) in [("color_bg_app", bg), ("color_fg_app", fg)] {
                let want =
                    format!("{key}: mix( {}, {}, pow({fraction}, theme.color_contrast))", tinted(from), tinted(to));
                assert!(source.contains(&want), "{}: expected `{want}`", scheme.theme_name());
            }
            for want in [
                format!("color_opaque_u_6: mix(theme.color_fg_app, #F, {OPAQUE_U_6})"),
                format!("color_opaque_d_5: mix(theme.color_fg_app, #0, {OPAQUE_D_5})"),
            ] {
                assert!(source.contains(&want), "{}: expected `{want}`", scheme.theme_name());
            }
        }
    }

    /// Places on the lightness slider every sweep visits: both ends of the
    /// dark half, both ends of the light half, and each appearance's house
    /// page.
    fn lightness_ends() -> [f64; 5] {
        [0.0, 0.5, 0.500001, house_lightness(false), 1.0]
    }

    /// The point of the whole rule: whatever the favourite colour, wherever
    /// the sliders are and whichever page it is on, EVERY pair the library
    /// holds its own themes to meets its bar. Every hue at ten degree steps,
    /// every harmony, no colour in the grounds, half and all of it, at both
    /// ends of both appearances' halves of the lightness slider -- and at
    /// both ends of the text contrast.
    #[test]
    fn every_built_theme_reads() {
        let mut built_themes = 0;
        for harmony in Harmony::ALL {
            for step in 0..36 {
                for saturation in [0.0, 0.5, 1.0] {
                    for lightness in lightness_ends() {
                        let params = BuilderParams {
                            favourite: hsl_to_rgb(step as f64 * 10.0, 0.85, 0.5),
                            harmony,
                            saturation,
                            lightness,
                            ..BuilderParams::house(true)
                        };
                        let (least, most) = params.text_contrast_range();
                        for text_contrast in [params.clamped().text_contrast, least, most] {
                            let params = BuilderParams { text_contrast, ..params };
                            let built = build(&params);
                            // Every pair the library holds a theme to, and
                            // the ones this palette's own mapping created on
                            // top of them: a favourite that is not the house
                            // one moves the palette, so the controls are
                            // coloured here and measured where they are drawn.
                            assert!(built.readability.measured > held_pairs().len(), "{params:?}");
                            assert!(built.readability.holds(), "{params:?}: {:#?}", built.readability.failures);
                            assert!(built.readability.margin >= 0.0);
                            built_themes += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(built_themes, 6 * 36 * 3 * 5 * 3);
        // A favourite with no colour in it, and the two that are nothing but.
        for favourite in [0x000000FFu32, 0x808080FF, 0xFFFFFFFF, 0xFFFF00FF, 0x0000FFFF] {
            for lightness in lightness_ends() {
                let params = BuilderParams { favourite, lightness, ..BuilderParams::house(true) };
                let built = build(&params);
                assert!(built.readability.holds(), "{params:?}: {:#?}", built.readability.failures);
            }
        }
        // And the house palette itself, which installs nothing where it is
        // untouched but whose page the lightness slider still moves.
        for lightness in lightness_ends() {
            let params = BuilderParams { lightness, ..BuilderParams::house(true) };
            let built = build(&params);
            assert!(built.readability.holds(), "{params:?}: {:#?}", built.readability.failures);
        }
    }

    /// The sweep above never sees a surface ink replaced: at the amounts the
    /// tint is allowed, the base themes' own inks read on every rung of every
    /// tinted page. So the repair is put to grounds the sliders cannot reach,
    /// because it is there for the day somebody raises those amounts, and a
    /// safety net nobody has fallen into is one nobody knows the state of.
    #[test]
    fn an_ink_that_stops_reading_falls_to_the_plain_end_that_does() {
        let page = |rgba: u32| {
            let mut colors = BTreeMap::new();
            for (ground, ink, _) in held_pairs() {
                if *ink == "color_on_surface" || *ink == "color_on_surface_variant" {
                    colors.insert(ground.to_string(), rgba);
                }
            }
            colors
        };
        // White on a dark page reads, and is kept -- alpha and all.
        assert_eq!(settle_ink(&page(0x202020FF), "color_on_surface", WHITE), WHITE);
        assert_eq!(settle_ink(&page(0x202020FF), "color_on_surface_variant", 0xFFFFFFA8), 0xFFFFFFA8);
        // The same white on a pale page does not, and black does.
        assert_eq!(settle_ink(&page(0xD0D8F0FF), "color_on_surface", WHITE), BLACK);
        // A translucent black that has faded into a mid page is made solid.
        assert_eq!(settle_ink(&page(0x6070A0FF), "color_on_surface_variant", 0x00000060), WHITE);
        // One ink for the whole ladder: a single rung it fails on is enough,
        // and the end chosen is the one that does best on its WORST rung.
        let mut ladder = page(0x202020FF);
        ladder.insert("color_surface_bright".to_string(), 0xC0C0C0FF);
        let grey = 0x909090FF;
        assert!(reads_on(0x202020FF, grey) >= 4.5 && reads_on(0xC0C0C0FF, grey) < 4.5);
        // White is 1.8:1 on the pale rung and black is 1.3:1 on the dark
        // ones, so neither reads everywhere and white is the less bad.
        assert_eq!(settle_ink(&ladder, "color_on_surface", grey), WHITE);
        // And the reading that comes back says so when nothing can be done.
        let reading =
            read_pairs(&ladder.into_iter().chain([("color_on_surface".to_string(), grey)]).collect(), &[], BLACK);
        assert!(!reading.holds());
        assert!(reading.failures[0].starts_with("color_on_surface on color_surface_bright = "), "{:?}", reading.failures);
        assert_eq!(reading.tightest, reading.failures[0]);
        assert!(reading.margin < 0.0);
    }

    /// The defect the mapping is for, in the three places it showed worst.
    ///
    /// A theme grown from an orange favourite used to come out with an orange
    /// page and grey controls: the slider's value fill was `color_opaque_u_2`
    /// -- the page mixed toward white -- the check mark was `color_u_5`, a
    /// translucent white, and the focus ring was `#x7aa2f7`, the one fixed
    /// blue in both base theme files. Every one of them is written here as
    /// the base theme's own value, so this test fails on the theme the
    /// builder made before the mapping and cannot pass by accident.
    ///
    /// One orange per appearance, and they are two different oranges so that
    /// each is a colour at home on its own page: a bright one on a dark page
    /// and a deep one on a light page, which is where a person would put
    /// them. Both are the defect's own colour a shade apart, and the mapping
    /// is what is being measured either way.
    #[test]
    fn an_orange_theme_does_not_leave_the_controls_grey_and_the_focus_blue() {
        for dark in [true, false] {
            let favourite = if dark { 0xE8_73_0C_FF } else { 0x8A_3D_00_FF };
            let params = BuilderParams { favourite, ..BuilderParams::house(dark) };
            let built = build(&params);
            let scheme = built.scheme;
            assert_eq!(scheme, params.scheme(), "{favourite:08X} did not stay in the appearance it was asked for");
            let at = |key: &str| built.color(key).unwrap_or_else(|| panic!("{key} is not a colour the build knows"));
            let page: BTreeMap<String, u32> = ["color_bg_app", "color_fg_app"]
                .iter()
                .map(|key| (key.to_string(), at(key)))
                .collect();
            let stated = |key: &str| file_value(scheme, key, &page);
            // The one fixed blue, gone in both appearances.
            assert_eq!(stated("color_focus"), Some(if dark { 0x7AA2F7FF } else { 0x0067C0FF }));
            for key in ["color_focus", "color_ctrl_selected", "color_bevel_inset_1_focus", "color_bevel_outset_1_focus"] {
                assert_ne!(Some(at(key)), stated("color_focus"), "{key} is still the base theme's blue");
            }
            // The mark, the value fill, the selected row and the selection,
            // off the greys the files derive.
            for key in [
                "color_mark_active",
                "color_val",
                "color_val_1",
                "color_val_2",
                "color_text_cursor",
                "color_inset_active",
                "color_outset_active",
                "color_selection_focus",
            ] {
                assert_ne!(Some(at(key)), stated(key), "{key} is still the base theme's own grey");
            }
            // And what they are instead is the colour that was picked. The
            // two the library keeps the accent under are the accent itself;
            // the ring and the fill are whichever member of the primary
            // family reads where they are drawn, and in the light theme that
            // is the deeper one, because an accent at the lightness a light
            // theme gives it cannot be told from a field that is nearly the
            // page. Both are the favourite's hue, which is the part a person
            // sees. (The mark is the tertiary's, so it is off the greys above
            // but not in this hue.)
            for key in ["color_focus", "color_ctrl_selected"] {
                assert_eq!(at(key), at("color_primary"), "{key} is not the accent");
            }
            let hue = rgb_to_hsl(favourite).0;
            for key in ["color_val", "color_val_2", "color_bevel_focus"] {
                assert!(apart(rgb_to_hsl(at(key)).0, hue) < 12.0, "{key} is not the favourite's hue");
            }
            // Pinned, not merely predicted: the script carries them.
            for (key, _) in &built.overrides {
                assert!(base_theme_keys().contains(&key.as_str()), "{key} is not a token");
            }
            for key in ["color_focus", "color_mark_active", "color_val"] {
                let want = TokenValue::Color(at(key));
                assert!(built.overrides.iter().any(|(k, v)| k == key && *v == want), "{key} is not pinned");
            }
            assert!(built.readability.holds(), "{:#?}", built.readability.failures);
        }
    }

    /// What the operator said, after paging through every widget page with a
    /// palette chosen: "it looks like everything just uses the first color, I
    /// don't see any of the nice palettes in the interface".
    ///
    /// So: all three brand families reach the older tokens, and each kind of
    /// thing wears the one it is supposed to. A triadic harmony puts the
    /// three families 120 degrees apart, which is what makes this measurable
    /// -- the value fill has to be in the favourite's hue, the selected row
    /// in the second, the text selection in the third, and a mapping that
    /// drove everything from the primary fails on the second assertion.
    #[test]
    fn all_three_families_reach_the_older_tokens() {
        for dark in [true, false] {
            let params = BuilderParams {
                favourite: 0xE8730CFF,
                harmony: Harmony::Triadic,
                saturation: 1.0,
                ..BuilderParams::house(dark)
            };
            let built = build(&params);
            let at = |key: &str| built.color(key).unwrap_or_else(|| panic!("{key} is not a colour the build knows"));
            let family = |key: &str| {
                let hue = rgb_to_hsl(at(key)).0;
                let near = |of: &str| apart(rgb_to_hsl(at(of)).0, hue);
                match (near("color_primary"), near("color_secondary"), near("color_tertiary")) {
                    (p, s, t) if p <= s && p <= t => "primary",
                    (_, s, t) if s <= t => "secondary",
                    _ => "tertiary",
                }
            };
            // The main action and the value.
            for key in ["color_focus", "color_bevel_focus", "color_val", "color_val_2"] {
                assert_eq!(family(key), "primary", "{key} on dark={dark}");
            }
            // Selection and the on-state.
            for key in [
                "color_inset_active",
                "color_outset_active",
                "color_outset_1_active",
                "color_highlight",
                "color_label_inner_active",
            ] {
                assert_eq!(family(key), "secondary", "{key} on dark={dark}");
            }
            // And the grounds of the controls wear none of the three: they
            // are the page's, in the background colour's hue.
            let ground = rgb_to_hsl(built.params.palette()[3]).0;
            for key in ["color_outset_hover", "color_outset", "color_inset"] {
                let hue = rgb_to_hsl(over(at("color_bg_app"), at(key))).0;
                assert!(apart(hue, ground) < 6.0, "{key} on dark={dark} is at {hue}, the background at {ground}");
            }
            // What is being pointed out, the tick and the dot among it.
            for key in ["color_selection_focus", "color_bg_highlight_inline", "color_text_cursor", "color_mark_active"] {
                assert_eq!(family(key), "tertiary", "{key} on dark={dark}");
            }
            // And all three are genuinely different colours, so that the
            // three assertions above are three answers and not one.
            let hue_of = |key: &str| rgb_to_hsl(at(key)).0;
            assert!(apart(hue_of("color_val"), hue_of("color_outset_active")) > 60.0);
            assert!(apart(hue_of("color_val"), hue_of("color_selection_focus")) > 60.0);
            assert!(apart(hue_of("color_outset_active"), hue_of("color_selection_focus")) > 60.0);
        }
    }

    /// What the operator approved, having paged through a triadic palette:
    /// the third colour barely showed on an ordinary screen -- a text
    /// selection, a caret, an avatar -- so the tick and the dot moved to it.
    /// A ticked box then reads as a tertiary mark on a secondary ground, and
    /// the focus ring and the value fill are what keep the primary.
    ///
    /// Triadic for the same reason as the test above: three families 120
    /// degrees apart are three answers, and a tick still drawn from the
    /// primary fails the first assertion. Each mark is asked for its family
    /// outright, not its hue, because a mark that cannot be told from its
    /// box gives way to the family's container ink.
    #[test]
    fn a_triadic_palette_puts_the_tertiary_on_the_tick_and_the_dot() {
        for dark in [true, false] {
            let params = BuilderParams {
                favourite: 0xE8730CFF,
                harmony: Harmony::Triadic,
                saturation: 1.0,
                ..BuilderParams::house(dark)
            };
            let built = build(&params);
            let of = |family: &str, key: &str| {
                [format!("color_{family}"), format!("color_{family}_container"), format!("color_on_{family}_container")]
                    .iter()
                    .any(|role| built.color(role).is_some() && built.color(role) == built.color(key))
            };
            for key in ["color_mark_active", "color_mark_active_hover", "color_mark_focus", "color_mark_down"] {
                assert!(of("tertiary", key), "{key} is not the tertiary on dark={dark}");
            }
            for key in ["color_bevel_focus", "color_bevel_inset_1_focus", "color_val", "color_val_1"] {
                assert!(of("primary", key), "{key} is not the primary on dark={dark}");
            }
            assert!(of("secondary", "color_inset_active"), "the ticked box is not the secondary on dark={dark}");
            assert!(built.readability.holds(), "{:#?}", built.readability.failures);
        }
    }

    /// A token spelt wrong pins nothing, moves nothing and fails no other
    /// test: the script would set a key the base theme does not have, the VM
    /// would carry it along beside the one that is really drawn, and the
    /// control would stay grey. So every name the mapping uses -- the tokens
    /// it pins, the grounds it measures on and the inks it protects -- has to
    /// be a key BOTH base theme files declare, and one this module can read a
    /// value for.
    #[test]
    fn every_name_the_mapping_uses_is_a_token_both_base_themes_declare() {
        let named: Vec<&str> = ACCENTED
            .iter()
            .flat_map(|row| row.tokens.iter().copied())
            .chain(accent_grounds())
            .collect();
        assert!(named.len() > 40, "only {} names", named.len());
        // The page is the one pair of names this module works out for itself
        // rather than reading, and the opaque ladder is derived off it, so a
        // reading of the file is a reading that has already been given one.
        let page: BTreeMap<String, u32> =
            [("color_bg_app".to_string(), BLACK), ("color_fg_app".to_string(), 0x303030FF)].into_iter().collect();
        for scheme in [Scheme::Dark, Scheme::Light] {
            let keys = crate::theme_tokens::theme_keys(scheme.source());
            for key in &named {
                assert!(keys.contains(key), "{key} is not a key of {}", scheme.theme_name());
                let read = file_value(scheme, key, &page).is_some();
                assert!(read, "{key} has no value in {}", scheme.theme_name());
            }
        }
        // And no token is claimed by two rows, which would make the answer
        // depend on the order the table happens to be written in.
        let mut once: Vec<&str> = Vec::new();
        for key in ACCENTED.iter().flat_map(|row| row.tokens.iter().copied()) {
            assert!(!once.contains(&key), "{key} is in the table twice");
            once.push(key);
        }
        // Every lean is an amount of a mix.
        for row in ACCENTED {
            if let Reaches::Lean { most, .. } = row.reaches {
                assert!((0.0..=1.0).contains(&most));
            }
        }
    }

    /// A theme has two forms -- pins over the base object, and a whole file
    /// with the pins written into it -- and they have to be the same theme.
    /// They part the moment the mapping pins a token some OTHER key derives
    /// from: over the object that other key keeps the base value, while in
    /// the file it is worked out again off the pin.
    ///
    /// `color_icon_inactive` is `theme.color_inset`, and leaning the inset
    /// without leaning it too made the exported file disagree with the theme
    /// on the screen -- which `the_exported_theme_is_the_built_theme_as_a
    /// _file` caught, in one token, at the far end of a long test. This says
    /// the same thing about every token in the table at once, and says it in
    /// the file's own words.
    #[test]
    fn nothing_the_mapping_leaves_alone_is_derived_from_a_token_it_pins() {
        let pinned: Vec<&str> = ACCENTED.iter().flat_map(|row| row.tokens.iter().copied()).chain(REBUILT_TOKENS.iter().copied()).collect();
        for scheme in [Scheme::Dark, Scheme::Light] {
            let mut owner = "";
            for line in scheme.source().lines() {
                if let Some((key, _)) = line.strip_prefix("        ").and_then(|rest| rest.split_once(':')) {
                    if !key.is_empty() && key.chars().all(is_key_char) {
                        owner = key;
                    }
                }
                for key in &pinned {
                    assert!(
                        !mentions(line, key) || pinned.contains(&owner),
                        "{owner} derives from {key} in {} and is not pinned with it",
                        scheme.theme_name()
                    );
                }
            }
        }
    }

    /// The accents land the moment the palette moves; the control GROUNDS
    /// are the only thing the saturation slider is asked about.
    ///
    /// That is the whole of the reading of the slider this stage is written
    /// against. A person who picked a colour and left both sliders alone has
    /// a coloured mark, value fill, focus ring, selection and caret, because
    /// a control that did nothing would say the panel did nothing; and the
    /// buttons and fields keep the page's own grey until the slider is asked
    /// for colour in them.
    #[test]
    fn the_accents_land_at_once_and_only_the_grounds_wait_for_the_slider() {
        for dark in [true, false] {
            let at = |saturation: f64| {
                let params = BuilderParams { favourite: BLUE, saturation, ..BuilderParams::house(dark) };
                build(&params)
            };
            let (low, middle, top) = (at(0.0), at(0.5), at(1.0));
            let pinned = |built: &BuiltTheme, key: &str| built.overrides.iter().any(|(k, _)| k == key);
            for key in [
                "color_focus",
                "color_mark_active",
                "color_val",
                "color_selection_focus",
                "color_text_cursor",
                "color_inset_active",
                "color_outset_active",
                "color_label_inner_active",
            ] {
                assert!(pinned(&low, key), "{key} does not arrive with the accents");
            }
            // In full, at every place on the slider: each of these IS a
            // member of its family and not a step toward one, so the slider
            // moves the family and never how far the token went toward it.
            // Which member is not fixed -- an accent that cannot be told
            // from the ground it lands on gives way to the family's own
            // container ink, which is the point of having one -- so the test
            // asks for the family and the readability sweep asks the rest.
            for (key, family) in [
                ("color_focus", "primary"),
                ("color_mark_active", "tertiary"),
                ("color_val", "primary"),
                ("color_inset_active", "secondary"),
                ("color_outset_active", "secondary"),
                ("color_label_inner_active", "secondary"),
                ("color_text_cursor", "tertiary"),
            ] {
                for built in [&low, &middle, &top] {
                    let members = [
                        format!("color_{family}"),
                        format!("color_{family}_container"),
                        format!("color_on_{family}_container"),
                    ];
                    let is = members.iter().any(|role| built.color(role) == built.color(key));
                    assert!(is, "{key} is not one of {members:?} outright");
                }
            }
            // The resting and state grounds wait, and then lean further the
            // higher the slider goes.
            for key in ["color_outset", "color_outset_hover", "color_inset"] {
                assert!(!pinned(&low, key), "{key} leaned before it was asked");
                assert!(pinned(&top, key), "{key} never leans");
            }
            // And further the higher the slider goes, measured as plain
            // distance from the grey the file states: the container the lean
            // is toward moves with the slider too, so anything measured
            // against THAT would be measuring two things at once.
            let page: BTreeMap<String, u32> = ["color_bg_app", "color_fg_app"]
                .iter()
                .map(|key| (key.to_string(), low.color(key).unwrap()))
                .collect();
            let moved = |built: &BuiltTheme, key: &str| {
                let base = file_value(built.scheme, key, &page).unwrap();
                let pinned = built.color(key).unwrap();
                let channel = |shift: u32| ((base >> shift) & 0xFF) as f64 - ((pinned >> shift) & 0xFF) as f64;
                (channel(24).powi(2) + channel(16).powi(2) + channel(8).powi(2)).sqrt()
            };
            for key in ["color_outset", "color_outset_hover", "color_inset"] {
                assert_eq!(moved(&low, key), 0.0, "{key} moved with the slider at nought");
                assert!(moved(&middle, key) > 0.0, "{key} never leans");
                assert!(moved(&top, key) > moved(&middle, key), "{key} does not follow the slider");
            }
            // The two washes lean as well, and they do NOT wait: a selection
            // is a selection as soon as there is a palette. They keep the
            // base theme's alpha through all of it, because a text input
            // draws its selection over the words.
            for key in ["color_selection_focus", "color_bg_highlight_inline"] {
                assert!(moved(&low, key) > 0.0, "{key} waited for the slider");
                for built in [&low, &middle, &top] {
                    let base = file_value(built.scheme, key, &page).unwrap();
                    assert_eq!(built.color(key).unwrap() & 0xFF, base & 0xFF, "{key} stopped being a wash");
                }
            }
            // The one function stage two re-points, and what it answers now.
            let of = |saturation: f64| {
                control_ground_lean(&BuilderParams { saturation, ..BuilderParams::house(dark) })
            };
            assert_eq!((of(0.0), of(0.5), of(1.0)), (0.0, 0.5, 1.0));
        }
    }

    /// Somebody who moved the spacing did not ask for coloured controls. The
    /// mapping hangs off the palette alone, and a build whose palette is the
    /// house one pins exactly what it pinned before there was a mapping --
    /// which is what keeps the three house tests true. The background
    /// sliders are not the palette: on the house palette the saturation
    /// colours nothing, and the lightness moves the page and the text and
    /// no accent.
    #[test]
    fn only_a_moved_palette_colours_the_controls() {
        for dark in [true, false] {
            let house = BuilderParams::house(dark);
            assert!(!palette_moved(&house));
            let roomier = BuilderParams { spacing: house.spacing + 4.0, font_size: 14.0, ..house };
            assert!(!palette_moved(&roomier));
            let built = build(&roomier);
            assert_eq!(built.overrides.len(), 27, "a spacing drag coloured something: {:?}", built.overrides);
            assert_eq!(built.readability.measured, held_pairs().len());
            assert!(!built.globals.is_empty(), "the spacing did not move at all");
            // Each of the three palette settings on its own is enough.
            for moved in [
                BuilderParams { favourite: BLUE, ..house },
                BuilderParams { harmony: Harmony::Triadic, ..house },
                house.with_palette(house.palette()),
            ] {
                assert!(palette_moved(&moved), "{moved:?}");
                assert!(build(&moved).overrides.len() > 27, "{moved:?}");
            }
            // The saturation on the house palette is nothing at all.
            let grey = build(&BuilderParams { saturation: 0.0, ..house });
            assert_eq!(grey.overrides.len(), 27);
            assert!(grey.globals.is_empty(), "{:?}", grey.globals);
            // The lightness moves the page and puts the text to it, carrying
            // along the tokens derived from those inks.
            let other = if dark { 0.2 } else { 0.95 };
            let moved = build(&BuilderParams { lightness: other, ..house });
            assert!(!palette_moved(&moved.params));
            assert!(moved.globals.iter().any(|(key, _)| key == "color_bg_app"));
            for (key, _) in moved.overrides.iter().skip(27) {
                assert!(TEXT_INKS.contains(&key.as_str()) || REBUILT_TOKENS.contains(&key.as_str()), "{key} moved with the page");
            }
            // An alpha on the favourite is not a colour setting: `seed`
            // ignores it, so a build that pinned on it would pin on nothing.
            assert!(!palette_moved(&BuilderParams { favourite: house.favourite & !0xFF, ..house }));
        }
    }

    /// The values the mapping measures on are read off the theme files, and
    /// this is what fails when a file moves one. `what_build_predicts_is_what
    /// _the_vm_resolves` holds the same reading to the VM for every colour a
    /// build now predicts; this holds the parsing itself, including the hops
    /// through the aliases that stand between a control's token and the rung
    /// it ends on.
    #[test]
    fn the_values_the_mapping_reads_are_the_ones_the_files_state() {
        let nothing = BTreeMap::new();
        let dark = |key: &str| file_value(Scheme::Dark, key, &nothing);
        // Black at fifteen per cent, four aliases down: `color_inset_active`
        // is `color_inset_hover` is `color_inset` is `color_d_1`.
        assert_eq!(dark("color_d_1"), Some(0x00000026));
        assert_eq!(dark("color_inset_active"), Some(0x00000026));
        // White at thirty-five per cent, which is the dark theme's body ink.
        assert_eq!(dark("color_text"), Some(0xFFFFFFA5));
        assert_eq!(file_value(Scheme::Light, "color_inset", &nothing), Some(0x00000019));
        // A literal, in both of the two ways a file writes one.
        assert_eq!(dark("color_focus"), Some(0x7AA2F7FF));
        assert_eq!(dark("color_w"), Some(0xFFFFFFFF));
        // The opaque ladder, which the value fill and the handles live on:
        // the inverse page mixed toward white. It needs the page, and the
        // page is the build's, not the file's.
        let page: BTreeMap<String, u32> = [("color_fg_app".to_string(), 0x303030FF)].into_iter().collect();
        assert_eq!(file_value(Scheme::Dark, "color_opaque_u_2", &page), Some(vm_mix(0x303030FF, WHITE, 0.25)));
        assert_eq!(file_value(Scheme::Dark, "color_val", &page), Some(vm_mix(0x303030FF, WHITE, 0.25)));
        // A value already worked out beats the file, or a tinted page would
        // be measured against the untinted one.
        assert_eq!(file_value(Scheme::Dark, "color_fg_app", &page), Some(0x303030FF));
        // A token the file derives some other way comes back as nothing
        // rather than as a wrong answer.
        assert_eq!(dark("color_bg_container"), None);
        assert_eq!(dark("color_nothing_at_all"), None);
        // Every name the mapping uses resolves in both files, or the reading
        // it takes is taken against a ground it guessed.
        for scheme in [Scheme::Dark, Scheme::Light] {
            let page: BTreeMap<String, u32> =
                [("color_bg_app".to_string(), BLACK), ("color_fg_app".to_string(), 0x303030FF)]
                    .into_iter()
                    .collect();
            for key in accent_grounds() {
                assert!(file_value(scheme, key, &page).is_some(), "{key} in {}", scheme.theme_name());
            }
        }
    }

    /// A colour literal as the script's own parser reads one, which is how
    /// the opaque ladder's ends and the one fixed focus blue are written.
    #[test]
    fn a_colour_literal_is_read_the_way_the_script_reads_one() {
        assert_eq!(hash_color("#F"), Some(0xFFFFFFFF));
        assert_eq!(hash_color("#0"), Some(0x000000FF));
        assert_eq!(hash_color("#FA0"), Some(0xFFAA00FF));
        assert_eq!(hash_color("#x7aa2f7"), Some(0x7AA2F7FF));
        assert_eq!(hash_color("#FFFFFF00"), Some(0xFFFFFF00));
        assert_eq!(hash_color("#xE6A294FF"), Some(0xE6A294FF));
        // Two digits is not a colour in this language, and neither is a word.
        assert_eq!(hash_color("#FF"), None);
        assert_eq!(hash_color("#zz"), None);
    }
    /// A harmony chosen on the panel is the harmony the palette comes out
    /// in: the three brand families of the built theme sit where the offsets
    /// say, read off the colours the script pins.
    #[test]
    fn the_harmony_reaches_the_built_palette() {
        let first = rgb_to_hsl(BLUE).0;
        for harmony in Harmony::ALL {
            let built = build(&BuilderParams { harmony, ..blue(false) });
            let (second, third) = harmony.offsets();
            let hue = |key: &str| rgb_to_hsl(built.color(key).unwrap()).0;
            assert!(apart(hue("color_primary"), first) < 4.0, "{harmony:?}");
            assert!(apart(hue("color_secondary"), first + second) < 4.0, "{harmony:?}: {}", hue("color_secondary"));
            assert!(apart(hue("color_tertiary"), first + third) < 4.0, "{harmony:?}: {}", hue("color_tertiary"));
            let pinned = |key: &str| {
                let want = TokenValue::Color(built.color(key).unwrap());
                built.overrides.iter().any(|(k, v)| k == key && *v == want)
            };
            assert!(pinned("color_secondary") && pinned("color_tertiary_container"));
        }
    }

    /// The operator, on the build before this one: "if saturation is 0 the
    /// color becomes grey... the brightness slider decides if it becomes dark
    /// or light." So the saturation slider moves the page's CHROMA and
    /// nothing else. At every lightness, on both sides, the page at nought is
    /// the grey whose luminance is the coloured page's -- not black, not
    /// white, not the stock page -- and at the top it is the background
    /// colour's own hue at its own saturation. It never goes past it.
    ///
    /// Seen failing on the build it replaces, where nought was the stock page
    /// and the top multiplied it by a tint: the luminance assertion fails
    /// there at every lightness but the house one.
    #[test]
    fn saturation_moves_the_backgrounds_chroma_and_nothing_else() {
        for dark in [true, false] {
            let chip = suggestions(BLUE)[0].params(BuilderParams::house(dark));
            let [_, _, _, fourth] = chip.palette();
            let (fourth_hue, fourth_sat, _) = rgb_to_hsl(fourth);
            assert!(fourth_sat > 0.3, "the rule's background is not a colour: {fourth:08X}");
            let places = if dark { [0.05, 0.3, 0.5] } else { [0.51, house_lightness(false), 1.0] };
            for lightness in places {
                let page = |saturation: f64| {
                    build(&BuilderParams { saturation, lightness, ..chip }).color("color_bg_app").unwrap()
                };
                let (grey, half, full) = (page(0.0), page(0.5), page(1.0));
                let (_, grey_sat, _) = rgb_to_hsl(grey);
                assert_eq!(grey_sat, 0.0, "{grey:08X} at nought is not a grey");
                // The same lightness to the eye: within one grey step.
                let step = luminance(0x010101FF);
                let apart_by = (luminance(grey) - luminance(full)).abs();
                assert!(
                    apart_by <= luminance(grey).max(luminance(full)) * 0.06 + step,
                    "{grey:08X} and {full:08X} at {lightness} are not one lightness: {} against {}",
                    luminance(grey),
                    luminance(full)
                );
                assert_ne!(grey, BLACK);
                assert_ne!(grey, WHITE);
                let (full_hue, full_sat, _) = rgb_to_hsl(full);
                assert!(apart(full_hue, fourth_hue) < 4.0, "{full:08X} is not the background's hue at {lightness}");
                assert!(full_sat <= fourth_sat + 0.03, "the top went past the palette's own colour");
                assert!(full_sat > fourth_sat - 0.08, "the top stopped short of the palette's colour: {full_sat}");
                // Half way is half the colour, not most of it.
                let half_sat = rgb_to_hsl(half).1;
                assert!((half_sat - fourth_sat / 2.0).abs() < 0.08, "{half_sat} against {}", fourth_sat / 2.0);
            }
            // And the house palette's background colour has no colour in it,
            // so the slider colours nothing anywhere.
            for saturation in [0.0, 0.5, 1.0] {
                let house = build(&BuilderParams { saturation, ..BuilderParams::house(dark) });
                assert_eq!(house.color("color_bg_app"), Some(house_page(house.scheme)));
                assert!(house.globals.is_empty());
            }
        }
    }

    /// The lightness slider alone decides how dark or light the page is, over
    /// the whole range from dark to light, and that makes it the control of
    /// the appearance: the lower half builds on the dark base theme, the
    /// upper half on the light one, the appearance flips exactly once, and
    /// nowhere along the way is there a theme that fails a held pair. Even to
    /// the eye: each half of the travel is spent evenly on `L*`.
    ///
    /// The slider's own travel is measured on a palette the page is FREE of,
    /// which is the house one, because the slider decides the page exactly
    /// where the colours are not deciding it. Every colour there is blocks a
    /// stretch of the axis and none leaves the whole of it open -- a colour
    /// the darkest page can be told from cannot be told from the lightest one
    /// and the other way about -- so a page carrying accents steps over the
    /// stretch its colours block instead of walking it, and that is the page
    /// keeping its promise rather than the slider breaking one. The sweep
    /// after it is the one that wants a real palette: it holds the theme to
    /// its bars at every place on the slider, and holds the base theme to the
    /// page wherever the page ends up.
    #[test]
    fn the_lightness_alone_decides_how_light_the_page_is() {
        for saturation in [0.0, 1.0] {
            let mut flips = 0;
            let mut last: Option<(bool, f64)> = None;
            for step in 0..=100 {
                let lightness = step as f64 / 100.0;
                let params = BuilderParams { saturation, lightness, ..BuilderParams::house(lightness <= 0.5) };
                let built = build(&params);
                assert!(built.readability.holds(), "{lightness}: {:#?}", built.readability.failures);
                let dark = built.params.dark();
                assert_eq!(built.scheme, if dark { Scheme::Dark } else { Scheme::Light });
                assert_eq!(built.crowding, None, "an untouched palette has nothing to crowd the page");
                let lstar = lstar_of(luminance(built.color("color_bg_app").unwrap()));
                if let Some((was_dark, was)) = last {
                    flips += (was_dark != dark) as usize;
                    assert!(lstar >= was - 0.8, "the page got darker going up: {was} then {lstar} at {lightness}");
                    if was_dark == dark {
                        // One percent of the travel is about half a step of
                        // L* in either half, and never a jump.
                        assert!(lstar - was < 1.6, "{was} to {lstar} at {lightness}");
                    }
                }
                last = Some((dark, lstar));
            }
            assert_eq!(flips, 1, "the appearance flipped {flips} times");
        }
        // And a real palette all the way along: every theme reads, and the
        // base theme it derives from is the one the page landed in.
        let chip = suggestions(0xE8730CFF)[5].params(BuilderParams::house(true));
        for saturation in [0.0, 1.0] {
            for step in 0..=100 {
                let lightness = step as f64 / 100.0;
                let built = build(&BuilderParams { saturation, lightness, ..chip });
                assert!(built.readability.holds(), "{lightness}: {:#?}", built.readability.failures);
                let lstar = lstar_of(luminance(built.color("color_bg_app").unwrap()));
                assert_eq!(built.scheme, scheme_at_lightness(lstar), "{lightness}: the base theme left the page");
            }
        }
        // The halves meet at a half, and the house pages are where the
        // settings a builder opens on say.
        assert!(BuilderParams { lightness: 0.5, ..chip }.dark());
        assert!(!BuilderParams { lightness: 0.5000001, ..chip }.dark());
        for dark in [true, false] {
            let house = BuilderParams::house(dark);
            assert_eq!(house.dark(), dark);
            assert_eq!(page_of(&house), house_page(house.scheme()));
        }
        assert_eq!(BuilderParams::house(true).lightness, 0.5);
        // The two ends of each half are where the constants say.
        let at = |lightness: f64| {
            let house = BuilderParams::house(lightness <= 0.5);
            lstar_of(luminance(page_of(&BuilderParams { saturation: 0.0, lightness, ..house })))
        };
        assert!((at(0.0) - DARK_DARKEST).abs() < 0.8, "{}", at(0.0));
        assert!((at(0.5) - dark_lightest()).abs() < 0.8, "{}", at(0.5));
        assert!((at(0.5000001) - LIGHT_DARKEST).abs() < 0.8, "{}", at(0.5000001));
        assert!((at(1.0) - LIGHT_LIGHTEST).abs() < 0.8, "{}", at(1.0));
    }

    /// A Surf colour read into the two background sliders and built again is
    /// that colour, exactly: [`surface_sliders`] and [`asked_page`] are one
    /// round trip, over every hue, every saturation and the whole of both
    /// runs of the lightness axis.
    ///
    /// This is what lets the panel say that the page the theme builds IS the
    /// colour on the Surf square. Seen failing with the saturation read as
    /// the colour's OWN saturation rather than as the whole share of it: the
    /// page then came out at the square of the saturation and only a grey
    /// went round the trip unhurt.
    #[test]
    fn a_surface_colour_read_into_the_sliders_builds_back_to_itself() {
        for dark in [true, false] {
            let (low, high) = if dark { (DARK_DARKEST, dark_lightest()) } else { (LIGHT_DARKEST, LIGHT_LIGHTEST) };
            for hue in [0.0, 47.0, 123.0, 210.0, 299.0] {
                for own in [0.0, 0.2, 0.55, 0.9] {
                    for step in 0..=10 {
                        let lstar = low + (high - low) * f64::from(step) / 10.0;
                        let color = at_luminance(hue, own, luminance_at(lstar));
                        let (saturation, lightness) = surface_sliders(color, dark);
                        let house = BuilderParams::house(dark);
                        let params = BuilderParams {
                            saturation,
                            lightness,
                            ..house.with_palette([0x3366CCFF, 0xCC6633FF, 0x33CC66FF, color])
                        };
                        assert_eq!(params.dark(), dark, "reading a {dark} page's colour left the appearance");
                        let back = asked_page(&params);
                        // To within one step of a channel, which is the only
                        // rounding in the trip: the luminance a L* names is a
                        // real number and a page is three bytes, so at the
                        // very bottom of the dark run -- where a whole
                        // channel is a few units wide -- the nearest byte can
                        // be the neighbour of the one that was read.
                        for shift in [24, 16, 8, 0] {
                            let (was, now) = ((color >> shift) & 0xFF, (back >> shift) & 0xFF);
                            assert!(
                                was.abs_diff(now) <= 1,
                                "a {hue} degree colour at saturation {own} and L* {lstar} came back as {back:#010x}, not {color:#010x}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// A colour no page can be -- one in the band between the two runs, or
    /// past either end -- lands on the nearest page there is, inside the
    /// appearance in force. The colour decides how light the page is; it
    /// does not decide whether the theme is dark or light, because that is
    /// the lightness slider's own question.
    #[test]
    fn a_colour_no_page_can_be_lands_on_the_nearest_page_in_the_appearance() {
        let middle = at_luminance(200.0, 0.6, luminance_at((dark_lightest() + LIGHT_DARKEST) / 2.0));
        assert_eq!(surface_sliders(middle, true), (1.0, 0.5), "a colour in the band left the dark run");
        assert_eq!(surface_sliders(middle, false), (1.0, LIGHT_FLOOR), "a colour in the band left the light run");
        assert!(BuilderParams { lightness: LIGHT_FLOOR, ..BuilderParams::house(false) }.dark() == false);
        assert_eq!(surface_sliders(BLACK, true).1, 0.0, "black is darker than the dark run and did not land on its floor");
        assert_eq!(surface_sliders(WHITE, false).1, 1.0, "white did not land on the top of the light run");
        assert_eq!(surface_sliders(WHITE, true).1, 0.5, "white read into a dark page left the dark run");
    }

    /// The band is where the doc says, and it is a band because no ink
    /// reads in it: just past each edge, on a grey page, the appearance's
    /// plain ink falls short on one of its rungs. So the slider's step over
    /// it is not a design taste but the only way across.
    #[test]
    fn the_band_the_lightness_steps_over_is_the_one_no_text_reads_in() {
        let grey = |lstar: f64| at_luminance(0.0, 0.0, luminance_at(lstar));
        assert!(plain_ink_reads(Scheme::Dark, grey(dark_lightest())));
        assert!(!plain_ink_reads(Scheme::Dark, grey(dark_lightest() + 1.5)));
        assert!(plain_ink_reads(Scheme::Light, grey(LIGHT_DARKEST)));
        assert!(!plain_ink_reads(Scheme::Light, grey(LIGHT_DARKEST - 2.5)));
        // And the lightest dark page is the house dark page, read off the file.
        assert_eq!(grey(dark_lightest()), house_page(Scheme::Dark));
    }


    /// "Text contrast is the contrast with the background color." At both
    /// ends of its range it moves the text inks and their dependents, and the
    /// body ink stands off the REAL page -- after both background sliders --
    /// at the ratio the setting names, to within one step of alpha. The
    /// quieter voices keep their order below the body ink, and the two the
    /// library holds to a bar never drop under it. At its house value on the
    /// house page it leaves the text exactly as the file has it.
    #[test]
    fn text_contrast_moves_the_text_inks_and_nothing_else() {
        for dark in [true, false] {
            let chip = suggestions(BLUE)[3].params(BuilderParams::house(dark));
            for (saturation, lightness) in slider_ends(dark) {
                let at = BuilderParams { saturation, lightness, ..chip };
                let (least, most) = at.text_contrast_range();
                assert_eq!(least, READABLE);
                assert!(most > least + 1.0, "no room for the text at {saturation}/{lightness}: {most}");
                let low = build(&BuilderParams { text_contrast: least, ..at });
                let high = build(&BuilderParams { text_contrast: most, ..at });
                let page = low.color("color_bg_app").unwrap();
                assert_eq!(high.color("color_bg_app"), Some(page));
                for (built, want) in [(&low, least), (&high, most)] {
                    let body = built.color("color_text").unwrap();
                    let stands = reads_on(page, body);
                    assert!(stands >= want - 1e-9, "{stands} under {want}");
                    let one_less = (body & 0xFFFF_FF00) | ((body & 0xFF).saturating_sub(1));
                    assert!(body & 0xFF == 0 || reads_on(page, one_less) < want || body & 0xFF == 0xFF);
                    assert!(built.readability.holds(), "{:#?}", built.readability.failures);
                    // The quieter voices stay quieter.
                    for quiet in ["color_text_placeholder", "color_text_meta", "color_text_disabled"] {
                        assert!(reads_on(page, built.color(quiet).unwrap()) <= stands + 1e-9, "{quiet}");
                    }
                }
                assert!(reads_on(page, high.color("color_text").unwrap()) > reads_on(page, low.color("color_text").unwrap()));
                // Only the words and the tokens derived from them moved.
                let differ: Vec<&String> = low
                    .overrides
                    .iter()
                    .zip(high.overrides.iter())
                    .filter(|(a, b)| a != b)
                    .map(|((key, _), _)| key)
                    .collect();
                assert_eq!(low.overrides.len(), high.overrides.len());
                assert!(!differ.is_empty());
                for key in differ {
                    assert!(TEXT_INKS.contains(&key.as_str()) || REBUILT_TOKENS.contains(&key.as_str()), "{key} moved with the text contrast");
                }
                assert_eq!(low.globals, high.globals);
            }
        }
        // The house value on the house page is the file's text, untouched:
        // no ink is pinned at all. The palette is one the page does not have
        // to move for, since a moved page is a moved text.
        for dark in [true, false] {
            let built = build(&BuilderParams { saturation: 0.0, ..palette_the_house_page_is_clear_of(dark) });
            for key in TEXT_INKS {
                if *key != "color_label_inner_active" {
                    assert!(!built.overrides.iter().any(|(k, _)| k == key), "{key} was pinned on the house page");
                }
            }
        }
    }

    /// Settings with a palette of the person's own that the house page of
    /// this appearance stands `LEGIBLE` off, so that the build leaves the
    /// page exactly where the theme file has it.
    ///
    /// Which colours do that depends on the appearance, and no colour does it
    /// for both: a dark page is told from bright colours and a light page
    /// from dark ones, and the two reaches do not overlap. One chosen colour,
    /// since it is the chosen ones the page answers, and no colour on its own
    /// is hard to leave room for. So the tests that want the page held still
    /// while they measure something else ask for a palette rather than naming
    /// one.
    fn palette_the_house_page_is_clear_of(dark: bool) -> BuilderParams {
        let scheme = if dark { Scheme::Dark } else { Scheme::Light };
        let house = house_page(scheme);
        for step in 0..36 {
            for light in [0.5, 0.4, 0.6, 0.3, 0.7, 0.2, 0.8] {
                let favourite = hsl_to_rgb(step as f64 * 10.0, 0.6, light);
                let params = BuilderParams { favourite, color_count: 1, ..BuilderParams::house(dark) };
                if palette_moved(&params) && page_of(&params) == house {
                    return params;
                }
            }
        }
        panic!("no palette leaves the {scheme:?} house page where it is");
    }

    /// How far two hues stand apart on the circle, the short way round.
    fn hue_apart(a: f64, b: f64) -> f64 {
        let d = (a - b).rem_euclid(360.0);
        d.min(360.0 - d)
    }

    /// A text colour of None is the theme there was before there was one, to
    /// the byte -- and so are the two ways of asking for no colour with a
    /// slot named: the tint at nought, and a slot holding a grey, which has
    /// no hue to give.
    ///
    /// The whole default rests on this. Every digest, every house test and
    /// every theme anybody has saved was built with no text colour, and a
    /// build that moved so much as an alpha under the new default would have
    /// moved all of them.
    #[test]
    fn no_text_colour_is_the_theme_there_was_before() {
        for dark in [true, false] {
            let chip = suggestions(BLUE)[3].params(BuilderParams::house(dark));
            for base in [BuilderParams::house(dark), chip] {
                let plain = build(&base);
                for same in [
                    BuilderParams { text_color: Some(SeedSlot::Primary), text_tint: 0.0, ..base },
                    BuilderParams { text_color: Some(SeedSlot::Secondary), text_tint: 0.0, ..base },
                    // A slot carrying a grey: the hue rounding left in it is
                    // not a colour anybody chose.
                    BuilderParams {
                        text_color: Some(SeedSlot::Primary),
                        text_tint: 1.0,
                        ..base.with_palette([0x808080FF, 0x808080FF, 0x808080FF, base.palette()[3]])
                    },
                ] {
                    let built = build(&same);
                    let want = build(&BuilderParams { text_color: None, text_tint: 0.0, ..same });
                    assert_eq!(built.colors, want.colors, "{same:?}");
                    assert_eq!(built.overrides, want.overrides, "{same:?}");
                    assert_eq!(built.script, want.script, "{same:?}");
                }
                // And no text colour is what the house settings open on.
                assert_eq!((plain.params.text_color, plain.params.text_tint), (None, 0.0));
            }
        }
    }

    /// With a slot named and the tint up, every ink that is words on the page
    /// wears that slot's hue -- and the text contrast still says exactly what
    /// it said: the body ink stands off the real page at the ratio asked for,
    /// and the quieter voices stay quieter.
    ///
    /// Asked on the house palette, where the accent mapping pins nothing, so
    /// what is measured is the text and not a colour some control row chose.
    /// The one ink left out is the label of a chosen row: it is written on
    /// the secondary's ground and belongs to it.
    #[test]
    fn the_words_take_the_slot_s_hue_and_keep_their_contrast() {
        for dark in [true, false] {
            let house = BuilderParams::house(dark);
            for slot in SeedSlot::ALL {
                let hue = rgb_to_hsl(house.palette()[slot.index()] | 0xFF).0;
                if rgb_to_hsl(house.palette()[slot.index()] | 0xFF).1 < HAS_HUE {
                    continue;
                }
                for tint in [0.35, 1.0] {
                    let params = BuilderParams { text_color: Some(slot), text_tint: tint, ..house };
                    let built = build(&params);
                    let page = built.color("color_bg_app").unwrap();
                    let body = built.color("color_text").unwrap();
                    let stands = reads_on(page, body);
                    assert!(stands >= params.text_contrast - 1e-9, "{stands} under the contrast asked for");
                    let mut tinted = 0;
                    for key in TEXT_INKS {
                        if UNTINTED_INKS.contains(key) {
                            continue;
                        }
                        let ink = built.color(key).unwrap();
                        let (ink_hue, ink_sat, _) = rgb_to_hsl(ink);
                        // Every voice is drawn from the one tinted end, so
                        // every one of them is that hue exactly, whatever
                        // alpha it is spent at. The two surface inks are the
                        // exception the engine states: the dark file asks
                        // `color_on_surface` for the most its page has, and
                        // at the ceiling there is no colour left to give.
                        if ink_sat <= 0.02 {
                            assert!(surface_ink(key), "{key} has no colour in it at all");
                            continue;
                        }
                        assert!(hue_apart(ink_hue, hue) < 4.0, "{key} is {ink_hue:.0} and not {hue:.0}");
                        // And on the page, where the words are read: a grey
                        // page mixes nothing of its own into them.
                        let seen = over(page, ink);
                        assert!(hue_apart(rgb_to_hsl(seen).0, hue) < 12.0, "{key} reads as {seen:08X}");
                        tinted += 1;
                    }
                    assert!(tinted >= TEXT_INKS.len() - UNTINTED_INKS.len() - 2, "only {tinted} inks took the colour");
                    for quiet in ["color_text_placeholder", "color_text_meta", "color_text_disabled"] {
                        assert!(reads_on(page, built.color(quiet).unwrap()) <= stands + 1e-9, "{quiet}");
                    }
                    assert!(built.readability.holds(), "{:#?}", built.readability.failures);
                }
            }
        }
    }

    /// The tint is the slot's and not the colour's: a palette whose colours
    /// have been carried onto one another retints the words with whatever is
    /// in the named slot now. The same rule the seed picker follows, and for
    /// the same reason -- what was chosen was a place in the palette.
    #[test]
    fn the_tint_follows_the_slot_through_a_drag() {
        for dark in [true, false] {
            let orange = 0xE8730CFF;
            let blue = BLUE;
            let base = BuilderParams { text_color: Some(SeedSlot::Secondary), text_tint: 0.8, ..BuilderParams::house(dark) };
            let ink_hue = |params: &BuilderParams| rgb_to_hsl(build(params).color("color_text").unwrap()).0;
            let first = base.with_palette([blue, orange, blue, base.palette()[3]]);
            let swapped = base.with_palette([orange, blue, blue, base.palette()[3]]);
            assert!(hue_apart(ink_hue(&first), rgb_to_hsl(orange).0) < 10.0);
            assert!(hue_apart(ink_hue(&swapped), rgb_to_hsl(blue).0) < 10.0);
        }
    }

    /// And a tinted theme reads. The same sweep the untinted one gets --
    /// every hue, both background sliders, both appearances, both ends of the
    /// text contrast -- with the words coloured from each slot in turn, so
    /// that a pair the tint moved is a pair this fails on.
    #[test]
    fn every_tinted_theme_reads() {
        let mut built_themes = 0;
        for step in 0..6 {
            for slot in SeedSlot::ALL {
                for tint in [0.35, 1.0] {
                    for saturation in [0.0, 1.0] {
                        for lightness in lightness_ends() {
                            let params = BuilderParams {
                                favourite: hsl_to_rgb(step as f64 * 60.0 + 11.0, 0.85, 0.5),
                                harmony: Harmony::ALL[step % Harmony::ALL.len()],
                                saturation,
                                lightness,
                                text_color: Some(slot),
                                text_tint: tint,
                                ..BuilderParams::house(true)
                            };
                            let (least, most) = params.text_contrast_range();
                            for text_contrast in [params.clamped().text_contrast, least, most] {
                                let params = BuilderParams { text_contrast, ..params };
                                let built = build(&params);
                                assert!(built.readability.holds(), "{params:?}: {:#?}", built.readability.failures);
                                built_themes += 1;
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(built_themes, 6 * 4 * 2 * 2 * 5 * 3);
    }

    /// The two inks the library holds to a bar on a whole ladder of
    /// surfaces, which the tint gives way to where it cannot carry them.
    fn surface_ink(key: &str) -> bool {
        key == "color_on_surface" || key == "color_on_surface_variant"
    }


    /// Every text ink is a key both files declare, and nothing left out of
    /// the set derives from one in it: a pin lands after the object has
    /// derived, so an alias left out would keep the old contrast while the
    /// ink it names moved.
    #[test]
    fn the_text_inks_are_every_token_the_words_are_drawn_in() {
        for scheme in [Scheme::Dark, Scheme::Light] {
            let keys = crate::theme_tokens::theme_keys(scheme.source());
            for key in TEXT_INKS {
                assert!(keys.contains(key), "{key} is not a key of {}", scheme.theme_name());
                assert!(file_value(scheme, key, &BTreeMap::new()).is_some(), "{key} has no value");
            }
            let pinned: Vec<&str> = TEXT_INKS.iter().chain(REBUILT_TOKENS).copied()
                .chain(ACCENTED.iter().flat_map(|row| row.tokens.iter().copied())).collect();
            for line in scheme.source().lines() {
                let Some((owner, value)) = line.strip_prefix("        ").and_then(|rest| rest.split_once(": ")) else {
                    continue;
                };
                for key in TEXT_INKS {
                    assert!(!mentions(value, key) || pinned.contains(&owner), "{owner} derives from {key} and is not pinned with it");
                }
            }
        }
    }

    /// The operator's ruling on the grounds of controls: they are
    /// backgrounds. At saturation nought every resting, hovered and pressed
    /// control ground is a grey on a grey page; at one it is in the
    /// background colour's hue; and what is SELECTED or ON -- the
    /// secondary's -- is byte for byte the same at both.
    ///
    /// Seen failing on the stage before, which leant these grounds toward
    /// the secondary: the hue assertion fails on the first of them.
    #[test]
    fn control_grounds_are_backgrounds() {
        let grounds = [
            "color_outset",
            "color_outset_1",
            "color_outset_hover",
            "color_outset_1_down",
            "color_inset",
            "color_inset_hover",
            "color_inset_down",
        ];
        let selected = [
            "color_inset_active",
            "color_outset_active",
            "color_outset_1_active",
            "color_outset_2_active",
            "color_highlight",
            "color_label_inner_active",
        ];
        for dark in [true, false] {
            for suggestion in suggestions(0xE8730CFF).iter().take(6) {
                let chip = suggestion.params(BuilderParams::house(dark));
                let (grey, full) = (build(&BuilderParams { saturation: 0.0, ..chip }), build(&chip));
                let fourth = rgb_to_hsl(chip.palette()[3]).0;
                for key in grounds {
                    let drawn = |built: &BuiltTheme| over(built.color("color_bg_app").unwrap(), built.color(key).unwrap());
                    assert_eq!(rgb_to_hsl(drawn(&grey)).1, 0.0, "{key} under {} is not a grey", suggestion.label);
                    let hue = rgb_to_hsl(drawn(&full)).0;
                    assert!(apart(hue, fourth) < 6.0, "{key} under {} is at {hue}, the background at {fourth}", suggestion.label);
                    // And the wash itself was leant into the background's
                    // hue, not merely laid over a page that is in it.
                    let wash = full.color(key).unwrap() | 0xFF;
                    assert!(full.overrides.iter().any(|(k, _)| k == key), "{key} was never leant");
                    let own = rgb_to_hsl(wash).0;
                    assert!(apart(own, fourth) < 6.0, "{key} under {} was leant to {own}, not {fourth}", suggestion.label);
                }
                for key in selected {
                    assert_eq!(grey.color(key), full.color(key), "{key} under {} moved with the saturation", suggestion.label);
                }
            }
        }
    }

    /// Neither background slider touches an accent. The roles -- every
    /// member of all seven families -- are byte for byte the same at no
    /// colour and all of it and at both ends of the appearance's half of the
    /// lightness slider, while the page, which is what the sliders are for,
    /// moves.
    ///
    /// And every older token the palette reaches that is not a ground is the
    /// same at every saturation, save where the coloured page could not hold
    /// the grey page's choice: each token that differs is shown to be one
    /// whose grey-page value FAILS its pair on the coloured page, which is
    /// the only licence an accent has to move. The text contrast is at its
    /// floor here so that the words the fills give way to are the words
    /// measured.
    #[test]
    fn the_background_sliders_leave_every_accent_where_it_is() {
        let accents: Vec<&str> = ACCENTED
            .iter()
            .filter(|row| row.from != Source::Background)
            .flat_map(|row| row.tokens.iter().copied())
            .collect();
        let mut forced = 0;
        let mut kept = 0;
        let mut pages = 0;
        for dark in [true, false] {
            for favourite in [0xE8730CFFu32, BLUE, 0x20A040FF] {
                for suggestion in suggestions(favourite).iter().step_by(2) {
                    let chip = BuilderParams { text_contrast: READABLE, ..suggestion.params(BuilderParams::house(dark)) };
                    let places = slider_ends(dark);
                    let built: Vec<BuiltTheme> = places
                        .iter()
                        .map(|(saturation, lightness)| {
                            build(&BuilderParams { saturation: *saturation, lightness: *lightness, ..chip })
                        })
                        .collect();
                    for (at, other) in built.iter().enumerate().skip(1) {
                        assert_eq!(other.roles, built[0].roles, "{} at {:?}", suggestion.label, places[at]);
                        if at % 3 == 0 && other.color("color_bg_app") != built[0].color("color_bg_app") {
                            // The lightness end really is a second page, and
                            // not always: a palette whose colours block the
                            // whole of a run leaves the page at the one place
                            // in it they allow, wherever the slider stands.
                            // The count at the end is what says the sliders
                            // were doing something.
                            pages += 1;
                        }
                    }
                    for ends in built.chunks(3) {
                        let grey = &ends[0];
                        for coloured in &ends[1..] {
                            for key in &accents {
                                if coloured.color(key) == grey.color(key) {
                                    kept += 1;
                                    continue;
                                }
                                let mut colors = coloured.colors.clone();
                                colors.insert(key.to_string(), grey.color(key).unwrap());
                                let page = coloured.color("color_bg_app").unwrap();
                                let reading = read_pairs(&colors, &coloured.accent_pairs, page);
                                assert!(
                                    !reading.holds(),
                                    "{key} under {} moved with the saturation when the grey page's choice reads",
                                    suggestion.label
                                );
                                forced += 1;
                            }
                        }
                    }
                }
            }
        }
        // Forced is the exception it is written up as.
        assert!(forced * 50 < kept, "{forced} forced against {kept} kept");
        // And the lightness end was a second page most of the time, so the
        // sweep was measuring two pages and not one twice over.
        assert!(pages > 30, "the lightness end moved the page only {pages} times");
    }

    /// Nothing a control can hand over reaches the colour maths or a theme
    /// file raw.
    #[test]
    fn settings_are_brought_inside_what_they_can_mean() {
        let wild = BuilderParams {
            saturation: 9.0,
            lightness: -3.0,
            text_contrast: 90.0,
            spacing: 500.0,
            roundness: -4.0,
            font_size: 1000.0,
            font_contrast: -1.0,
            ..blue(true)
        };
        let tame = wild.clamped();
        assert_eq!((tame.saturation, tame.lightness), (1.0, 0.0));
        assert_eq!(tame.text_contrast, tame.text_contrast_range().1, "a contrast past white on the page");
        let low = BuilderParams { text_contrast: 1.0, ..blue(true) }.clamped();
        assert_eq!(low.text_contrast, READABLE, "a contrast under the readable floor");
        for (key, value) in [
            ("space_factor", tame.spacing),
            ("corner_radius", tame.roundness),
            ("font_size_base", tame.font_size),
            ("font_size_contrast", tame.font_contrast),
        ] {
            let spec = token_spec(key).unwrap();
            assert!((spec.min..=spec.max).contains(&value), "{key} = {value}");
        }
        assert_eq!(build(&wild), build(&tame));
        assert_eq!(build(&wild).params, tame);
        let lost =
            BuilderParams { saturation: f64::NAN, lightness: f64::NAN, text_contrast: f64::NAN, ..blue(true) }.clamped();
        assert_eq!((lost.saturation, lost.lightness), (1.0, 0.5));
        assert_eq!(lost.text_contrast, house_text_contrast(Scheme::Dark));
    }

    /// Pure: the same settings are the same theme down to the script, and the
    /// same seed is the same settings.
    #[test]
    fn the_same_settings_are_the_same_theme() {
        for seed in [0u64, 1, 42, u64::MAX] {
            assert_eq!(random_params(seed), random_params(seed));
            assert_eq!(build(&random_params(seed)), build(&random_params(seed)));
            assert_eq!(build(&random_params(seed)).script, build(&random_params(seed)).script);
        }
        assert_ne!(random_params(1), random_params(2));
    }

    /// A random theme is a theme somebody might keep: inside every range,
    /// readable, and -- over enough draws -- every harmony, both pages and
    /// all four colour counts.
    ///
    /// The counts are the reason for the third list: the die draws them
    /// evenly, so 300 draws that missed one would mean a count nobody can
    /// ever roll, which is the die telling the Colours row a lie about what
    /// it does.
    ///
    /// The words are the newest part of a roll, and a tinted theme is held
    /// to the same bar as a plain one: every draw that names a slot has a
    /// tint inside [`ROLLED_TINT`] and still reads, and so does the same
    /// theme at both ends of that range, since a roll can land anywhere in
    /// it. A roll that leaves the words plain leaves the tint at nought,
    /// where a fresh theme has it.
    #[test]
    fn a_random_theme_is_in_range_and_reads() {
        let mut harmonies = Vec::new();
        let mut pages = Vec::new();
        let mut counts = Vec::new();
        let mut tinted = 0;
        for seed in 0..300u64 {
            let params = random_params(seed);
            assert_eq!(params, params.clamped(), "seed {seed}");
            assert!(rgb_to_hsl(params.favourite).1 > 0.5, "seed {seed} drew a favourite with no colour in it");
            assert!((4.0..=9.0).contains(&params.spacing) && (9.0..=12.0).contains(&params.font_size), "seed {seed}");
            assert_eq!(params.spacing * 2.0, (params.spacing * 2.0).round(), "seed {seed} is off the half step");
            let built = build(&params);
            assert!(built.readability.holds(), "seed {seed}: {:#?}", built.readability.failures);
            match params.text_color {
                None => assert_eq!(params.text_tint, 0.0, "seed {seed} rolled plain words and moved the tint"),
                Some(slot) => {
                    tinted += 1;
                    assert!(slot.chosen_at(params.color_count), "seed {seed} rolled a slot its count derives");
                    assert!(params.gives_the_words_a_hue(slot), "seed {seed} rolled a slot with no hue to give");
                    assert!(
                        (ROLLED_TINT.0..=ROLLED_TINT.1).contains(&params.text_tint),
                        "seed {seed} rolled a tint of {} outside {ROLLED_TINT:?}",
                        params.text_tint
                    );
                    assert!(text_tint_of(&params).is_some(), "seed {seed} rolled words that are not tinted");
                    for text_tint in [ROLLED_TINT.0, ROLLED_TINT.1] {
                        let built = build(&BuilderParams { text_tint, ..params });
                        assert!(
                            built.readability.holds(),
                            "seed {seed} at a tint of {text_tint}: {:#?}",
                            built.readability.failures
                        );
                    }
                }
            }
            if !harmonies.contains(&params.harmony) {
                harmonies.push(params.harmony);
            }
            if !pages.contains(&params.dark()) {
                pages.push(params.dark());
            }
            if !counts.contains(&params.color_count) {
                counts.push(params.color_count);
            }
        }
        assert_eq!(harmonies.len(), Harmony::ALL.len());
        assert_eq!(pages.len(), 2);
        counts.sort();
        assert_eq!(counts, COLOR_COUNTS.to_vec(), "the die never rolled one of the four colour counts");
        assert!(tinted > 60, "only {tinted} of 300 random themes had coloured words");
    }

    /// THE DIE ROLLS THE WORDS, two in three plain. Over six thousand seeds
    /// on each page: None comes up two times in three to within two parts in
    /// a hundred overall and four at each count (the draw is even, so the
    /// tolerance is only the spread of a finite sample, over three standard
    /// deviations wide); every slot the Text colour picker offers at a count
    /// comes up at that count; and no slot the count derives ever does,
    /// since the picker has no entry for it and the panel would put it
    /// straight back to None.
    ///
    /// Seen failing before the ruling, where every roll left the words with
    /// no colour and None came up six thousand times in six thousand.
    #[test]
    fn the_die_rolls_the_words_plain_two_times_in_three() {
        for dark in [true, false] {
            let house = BuilderParams::house(dark);
            let mut plain = [0usize; 5];
            let mut rolls = [0usize; 5];
            let mut seen: [Vec<SeedSlot>; 5] = Default::default();
            for seed in 0..6000u64 {
                let (params, _) = rolled_from(&house, seed);
                let count = params.color_count;
                rolls[count] += 1;
                match params.text_color {
                    None => plain[count] += 1,
                    Some(slot) => {
                        assert!(slot.chosen_at(count), "seed {seed} rolled {slot:?}, which {count} colour(s) derive");
                        if !seen[count].contains(&slot) {
                            seen[count].push(slot);
                        }
                    }
                }
            }
            let share = plain.iter().sum::<usize>() as f64 / 6000.0;
            assert!((share - PLAIN_WORDS_SHARE).abs() < 0.02, "None came up {share} of the time on the dark={dark} page");
            for count in COLOR_COUNTS {
                let share = plain[count] as f64 / rolls[count] as f64;
                assert!(
                    (share - PLAIN_WORDS_SHARE).abs() < 0.04,
                    "None came up {share} of the time at {count} colour(s) on the dark={dark} page"
                );
                // A roll's favourite always has a hue, so the primary is
                // always offered; the others are offered wherever their
                // colour in force has one, and over this many rolls at least
                // one theme at each count gives every chosen slot a hue.
                let mut seen = seen[count].clone();
                seen.sort_by_key(|slot| slot.index());
                assert_eq!(seen, SeedSlot::chosen(count), "at {count} colour(s) the die never rolled every offered slot");
            }
        }
    }

    /// A SLOT WITH NO HUE IS NEVER ROLLED. A palette whose secondary is a
    /// grey offers the secondary in the picker, but naming it would change
    /// the picker and leave the words exactly as plain as None does, so the
    /// die leaves it out and shares the third roll among the other three.
    /// And a palette of nothing but greys has nothing to roll, so every roll
    /// of it is None.
    ///
    /// Seen failing with the hue test taken out of the draw, where one roll
    /// in twelve landed on the grey.
    #[test]
    fn a_slot_with_no_hue_to_give_is_never_rolled() {
        let grey = 0x808080FFu32;
        for dark in [true, false] {
            let house = BuilderParams::house(dark);
            let params = house.with_palette([0x2A7DE1FF, grey, 0xE8730CFF, 0x1B2433FF]);
            assert!(!params.gives_the_words_a_hue(SeedSlot::Secondary), "the grey has a hue to give");
            let mut seen = Vec::new();
            let mut plain = 0;
            for seed in 0..3000u64 {
                let (_, words) = random_draw(seed, Some(dark));
                match words.on(params, &params, false, false).text_color {
                    None => plain += 1,
                    Some(slot) => {
                        assert_ne!(slot, SeedSlot::Secondary, "seed {seed} rolled the grey");
                        if !seen.contains(&slot) {
                            seen.push(slot);
                        }
                    }
                }
            }
            seen.sort_by_key(|slot| slot.index());
            let offered: Vec<SeedSlot> =
                SeedSlot::ALL.into_iter().filter(|slot| params.gives_the_words_a_hue(*slot)).collect();
            assert_eq!(seen, offered, "the die never rolled one of the slots that has a hue");
            assert!((plain as f64 / 3000.0 - PLAIN_WORDS_SHARE).abs() < 0.03, "the grey changed how often None comes up");

            let greys = house.with_palette([grey, 0x606060FF, 0xA0A0A0FF, 0x202020FF]);
            for seed in 0..600u64 {
                let (_, words) = random_draw(seed, Some(dark));
                assert_eq!(words.on(greys, &greys, false, false).text_color, None, "seed {seed} tinted from a grey");
            }
        }
    }

    /// A ROLL THAT LEAVES THE WORDS PLAIN LEAVES THE TINT. Under None the
    /// Text tint row is off, and the number on it is the one the person set
    /// and gets back by choosing a slot again; a roll that moved it would
    /// take that away from under a row nobody can touch. A roll that names
    /// a slot rolls the tint with it, inside [`ROLLED_TINT`].
    ///
    /// Seen failing with the tint drawn on every roll, where a plain roll
    /// moved the 0.23 the hand had set.
    #[test]
    fn a_plain_roll_leaves_the_tint_where_it_was() {
        let start = BuilderParams { text_color: Some(SeedSlot::Primary), text_tint: 0.23, ..BuilderParams::house(true) };
        let (mut plain, mut named) = (0, 0);
        for seed in 0..200u64 {
            let (params, _) = rolled_from(&start, seed);
            if params.text_color.is_none() {
                plain += 1;
                assert_eq!(params.text_tint, 0.23, "seed {seed} rolled plain words and moved the tint");
            } else {
                named += 1;
                assert!((ROLLED_TINT.0..=ROLLED_TINT.1).contains(&params.text_tint), "seed {seed}");
            }
        }
        assert!(plain > 0 && named > 0, "{plain} plain and {named} named rolls");
    }

    /// A theme whose globals moved is built again from source, and that is
    /// the only way the ladders follow: every rung is an expression of the
    /// global, and a pin on the global alone left each of them where it was.
    /// It is also a NEW object the font installer never saw, so the font
    /// families are carried across -- checked against the re-derived source
    /// object too, which is what the theme would have worn without the carry.
    #[test]
    fn moved_globals_move_the_ladder_and_keep_the_fonts() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            for dark in [true, false] {
                // No colour in the page, and a palette the page does not have
                // to move for, so that the page is not one of the globals
                // that moved.
                let params = BuilderParams {
                    spacing: 9.0,
                    roundness: 7.0,
                    font_size: 12.0,
                    font_contrast: 3.0,
                    saturation: 0.0,
                    ..palette_the_house_page_is_clear_of(dark)
                };
                let built = build(&params);
                let keys: Vec<&str> = built.globals.iter().map(|(k, _)| k.as_str()).collect();
                assert_eq!(keys, DIMENSIONS, "only what moved, in file order");
                assert!(built.script.starts_with("    use mod.math.*\n"));
                evaluate(vm, "roomy", built.script_as("roomy_source", "roomy", false));
                let (theme, source, base) =
                    (filed(vm, "roomy"), filed(vm, "roomy_source"), filed(vm, built.scheme.theme_name()));
                let number = |vm: &mut ScriptVm, key: &str| match token(vm, theme, key) {
                    Some(TokenValue::Num(n)) => n,
                    other => panic!("{key} is {other:?}"),
                };
                assert_eq!(number(vm, "space_factor"), 9.0);
                assert_eq!(number(vm, "space_1"), 4.5);
                assert_eq!(number(vm, "space_6"), 36.0);
                assert_eq!(number(vm, "corner_radius"), 7.0);
                assert_eq!(number(vm, "font_size_p"), 12.0);
                assert_eq!(number(vm, "font_size_1"), 36.0);
                assert_eq!(number(vm, "type_title_l_size"), 18.0);
                assert_eq!(inner(vm, theme, "font_title_l", "font_size"), Some(18.0));
                // The palette went on over the re-derived base.
                assert_eq!(color(vm, theme, "color_primary"), Some(built.roles.primary.base));
                // And the base theme the library ships is where it was.
                assert_eq!(token(vm, base, "space_factor"), Some(TokenValue::Num(6.0)));
                for font in CARRIED_FONTS {
                    let at = |vm: &mut ScriptVm, object: ScriptObject| {
                        vm.value(object, LiveId::from_str(font))
                    };
                    assert!(at(vm, base).as_object().is_some(), "{font} is not a style in the base theme");
                    assert!(at(vm, theme) == at(vm, base), "{font} was not carried across");
                    assert!(at(vm, source) != at(vm, base), "{font} needed no carrying, so this test proves nothing");
                }
            }
        });
    }

    /// A theme saved with its dimensions moved comes back with its margins
    /// and its text styles moved, and not only the numbers that say so.
    ///
    /// The store keeps colours and numbers. Pinned over the base OBJECT they
    /// left `mspace_2` and `font_title_l` -- objects the base file derives --
    /// at the library's sizes under a `space_factor` that read twelve.
    #[test]
    fn a_saved_theme_whose_dimensions_moved_brings_its_margins_back_with_it() {
        use crate::theme_store::SavedTheme;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let mut saved = SavedTheme::new("roomy_saved", Scheme::Dark);
            saved.overrides = vec![
                ("color_primary".to_string(), TokenValue::Color(0x112233FF)),
                ("font_size_base".to_string(), TokenValue::Num(12.0)),
                ("space_factor".to_string(), TokenValue::Num(12.0)),
            ];
            evaluate(vm, "roomy_saved", saved.script());
            let (theme, base) = (filed(vm, "roomy_saved"), filed(vm, "dark"));
            assert_eq!(token(vm, theme, "space_factor"), Some(TokenValue::Num(12.0)));
            // The object a pin cannot carry, and the whole point.
            assert_eq!(inner(vm, theme, "mspace_2", "left"), Some(12.0));
            assert_eq!(inner(vm, base, "mspace_2", "left"), Some(6.0), "the library's own theme moved");
            let title = inner(vm, theme, "font_title_l", "font_size");
            assert_ne!(title, inner(vm, base, "font_title_l", "font_size"), "the title kept the library's size");
            match token(vm, theme, "type_title_l_size") {
                Some(TokenValue::Num(size)) => assert_eq!(title, Some(size), "the style and its size part company"),
                other => panic!("type_title_l_size is {other:?}"),
            }
            // The pins still go on over the top of it.
            assert_eq!(color(vm, theme, "color_primary"), Some(0x112233FF));

            // Nothing moved, nothing re-derived: the script is the plain pins
            // it always was, and a palette-only theme pays for no rebuild.
            let mut plain = SavedTheme::new("plain_saved", Scheme::Dark);
            plain.overrides = vec![
                ("color_primary".to_string(), TokenValue::Color(0x112233FF)),
                ("space_factor".to_string(), TokenValue::Num(6.0)),
            ];
            assert!(!plain.script().contains("plain_saved_source"));

            // Under a sheet the base object is the one the sheet wrote its
            // fonts and its skins into, so it stays the thing derived from.
            let mut sheeted = saved.clone();
            sheeted.sheet = Some("omarchy");
            assert!(!sheeted.script().contains("roomy_saved_source"));
        });
    }

    /// `CARRIED_FONTS` is a second copy of a list the font installer owns.
    #[test]
    fn the_carried_fonts_are_the_ones_the_installer_installs() {
        let installer = include_str!("../../../core/src/font_policy.rs");
        let opening = "mod.themes.dark = mod.themes.dark{";
        let block = &installer[installer.find(opening).expect("the installer's dark block") + opening.len()..];
        let mut installed: Vec<&str> = Vec::new();
        for line in block.lines().skip(1) {
            let line = line.trim();
            if line == "}" {
                break;
            }
            if let Some((key, _)) = line.split_once(": ") {
                if key.starts_with("font_") {
                    installed.push(key);
                }
            }
        }
        assert_eq!(installed, CARRIED_FONTS);
    }

    /// The panel's sentence, start to finish: an untouched builder is free,
    /// a moved control is one rebuild, the theme reaches the module the
    /// widgets are built from, the same settings do not go in twice -- not
    /// even after being told about a rebuild -- and the controls back where
    /// they started take the theme off again.
    #[test]
    fn enter_set_apply_leave() {
        let mut builder = ThemeBuilder::new();
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            vm.capture_errors();
            desktop_style::uninstall(vm);

            // Closed, it is inert.
            builder.set(blue(true));
            assert_eq!(builder.params(), BuilderParams::default());
            assert_eq!(builder.apply(vm), Applied::Nothing);
            assert!(builder.built().is_none() && builder.readability().measured == 0);

            builder.enter(vm);
            assert!(builder.is_open());
            assert_eq!(builder.params(), BuilderParams::house(true), "the default base theme is the dark one");
            assert!(!builder.is_dirty(), "entering is not a change to anything");
            assert_eq!(builder.apply(vm), Applied::Nothing);
            assert_eq!(builder.rebuilds(), 0);
            assert!(!vm.cx_mut().pending_style_reload, "an untouched builder asked for a rebuild");

            builder.set(BuilderParams { saturation: 1.0, spacing: 8.0, ..blue(true) });
            assert!(builder.is_dirty());
            assert!(builder.readability().holds());
            let built = builder.built().unwrap().clone();
            assert_eq!(builder.apply(vm), Applied::Theme);
            assert!(Applied::Theme.rebuilt() && !Applied::Nothing.rebuilt());
            assert_eq!(builder.rebuilds(), 1);
            assert_eq!(crate::theme_mix(vm.cx_mut()).as_deref(), Some(built.script.as_str()));
            the_reload_lands(vm);
            let want = Some(built.roles.primary.base);
            assert_ne!(want, Some(roles_for(Scheme::Dark).primary.base));
            let theme = worn(vm);
            assert_eq!(color(vm, theme, "color_primary"), want, "the built theme did not become the theme");
            let handed = widget_theme(vm);
            assert_eq!(color(vm, handed, "color_primary"), want, "the widgets were built off the theme it replaced");
            assert_eq!(color(vm, handed, "color_bg_app"), built.color("color_bg_app"));
            assert_eq!(token(vm, handed, "space_2"), Some(TokenValue::Num(8.0)));

            // Settled, and told about the rebuild it asked for: nothing.
            assert_eq!(builder.apply(vm), Applied::Nothing);
            builder.invalidate();
            assert!(builder.is_dirty());
            assert_eq!(builder.apply(vm), Applied::Nothing, "a theme already in force went in a second time");
            assert_eq!(builder.rebuilds(), 1);
            assert!(!vm.cx_mut().pending_style_reload);

            // A second setting is a second theme.
            builder.set(BuilderParams { harmony: Harmony::Triadic, ..builder.params() });
            assert_eq!(builder.apply(vm), Applied::Theme);
            the_reload_lands(vm);
            assert_eq!(builder.rebuilds(), 2);

            // Back where it opened: the theme comes off.
            builder.reset();
            assert_eq!(builder.params(), BuilderParams::house(true));
            assert_eq!(builder.apply(vm), Applied::Entry);
            assert_eq!(crate::theme_mix(vm.cx_mut()), None);
            the_reload_lands(vm);
            let theme = worn(vm);
            assert_eq!(color(vm, theme, "color_primary"), Some(roles_for(Scheme::Dark).primary.base));
            assert_eq!(builder.rebuilds(), 3);

            builder.leave(vm);
            assert!(!builder.is_open() && builder.built().is_none());
            assert!(!vm.cx_mut().pending_style_reload, "leaving an entry theme that was already back rebuilt again");
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:?}");
        });
    }

    /// Leaving is the inverse of entering: the sheet that came off goes back
    /// on, and so does whatever script stood at the seam -- here a stand-in
    /// for a lab's mix or a saved theme's pins. A builder that was only
    /// looked at puts back nothing, because it took nothing off.
    #[test]
    fn leaving_puts_back_the_sheet_and_the_script_that_stood() {
        let standing =
            theme_module_script("stood", "dark", &[("color_bg_app".to_string(), TokenValue::Color(0x123456FF))]);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            vm.capture_errors();
            desktop_style::install(vm, StyleSheet::load(desktop_style::DesktopStyle::Omarchy.sheet(false)));
            crate::set_theme_mix(vm.cx_mut(), Some(standing.clone()));

            let mut looked = ThemeBuilder::new();
            looked.enter(vm);
            assert!(looked.params().dark(), "a sheet written against the dark theme opens the dark page");
            looked.leave(vm);
            assert!(!vm.cx_mut().pending_style_reload);
            assert_eq!(desktop_style::current_name(vm).as_deref(), Some("omarchy"));

            let mut builder = ThemeBuilder::new();
            builder.enter(vm);
            builder.set(blue(true));
            assert_eq!(builder.apply(vm), Applied::Theme);
            assert_eq!(desktop_style::current_name(vm), None, "a built theme stands on its base, not under a sheet");
            the_reload_lands(vm);
            builder.leave(vm);
            assert_eq!(desktop_style::current_name(vm).as_deref(), Some("omarchy"), "leaving did not put the sheet back");
            assert_eq!(crate::theme_mix(vm.cx_mut()), Some(standing.clone()), "nor the script that stood at the seam");
            assert_eq!(crate::base_theme(vm.cx_mut()), BaseTheme::Dark);
            the_reload_lands(vm);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:?}");
        });

        // On a light base theme with nothing over it, the light page.
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::set_base_theme(vm.cx_mut(), BaseTheme::Light);
            desktop_style::uninstall(vm);
            let mut builder = ThemeBuilder::new();
            builder.enter(vm);
            assert_eq!(builder.params(), BuilderParams::house(false));
        });
    }

    /// A theme picked from outside wins. The app's own picker sets the base
    /// theme, which clears the seam; a builder that finds its script gone
    /// does not put it back, opens again on what was picked, and owes nothing
    /// when it is left.
    #[test]
    fn a_pick_from_outside_stands_the_builder_down() {
        let mut builder = ThemeBuilder::new();
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            desktop_style::uninstall(vm);
            builder.enter(vm);
            builder.set(blue(true));
            assert_eq!(builder.apply(vm), Applied::Theme);
            the_reload_lands(vm);

            crate::set_base_theme(vm.cx_mut(), BaseTheme::Light);
            vm.cx_mut().request_style_reload();
            the_reload_lands(vm);

            // Asked with no word about the rebuild: a pick moves no control,
            // so a builder that looked at its controls first would never see it.
            assert!(!builder.is_dirty());
            assert_eq!(builder.apply(vm), Applied::Nothing, "the builder put itself back over a pick");
            assert_eq!(crate::theme_mix(vm.cx_mut()), None);
            assert!(builder.is_open(), "the section stays open");
            assert_eq!(builder.params(), BuilderParams::house(false), "on the theme that was picked");
            assert!(!builder.is_dirty());
            assert_eq!(builder.rebuilds(), 1);
            builder.leave(vm);
            assert!(!vm.cx_mut().pending_style_reload, "a builder that was stood down took the pick off on its way out");
            assert_eq!(crate::base_theme(vm.cx_mut()), BaseTheme::Light);
        });
    }

    /// Every theme the library ships, made up, so that the lab resolves none
    /// of them and this test does not pay for sixteen module reloads.
    fn made_up_cache() -> BlendCache {
        let mut cache = BlendCache::new();
        for (step, theme) in BlendTheme::all().into_iter().enumerate() {
            let shade = (step as u32) * 0x08;
            let (bg, ink) = match theme.appearance() {
                Appearance::Dark => (0x101010FF + (shade << 24) + (shade << 16) + (shade << 8), 0xEEEEEEFFu32),
                Appearance::Light => (0xF0F0F0FF - (shade << 24) - (shade << 16) - (shade << 8), 0x101010FF),
            };
            let mut values = BTreeMap::new();
            for (key, rgba) in [("color_bg_app", bg), ("color_surface", bg), ("color_on_surface", ink)] {
                values.insert(key.to_string(), BlendValue::Color(rgba));
            }
            cache.insert(ThemeValues::new(theme, values));
        }
        cache
    }

    /// The seam holds one script, so the lab and the builder take turns, and
    /// each turn is well-defined: a builder opened over a mix hands the mix
    /// back when it leaves, and a builder whose theme the lab has mixed over
    /// stands down rather than fighting for the screen.
    #[test]
    fn the_lab_and_the_builder_take_turns() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            vm.capture_errors();
            desktop_style::uninstall(vm);
            let mut lab = ThemeLab::with_cache(made_up_cache());
            lab.enter(vm);
            let omarchy = lab.index_of(BlendTheme::Sheet("omarchy")).unwrap();
            lab.set_weight(omarchy, 100.0);
            assert!(lab.apply(vm).unwrap().rebuilt());
            the_reload_lands(vm);
            let mix = crate::theme_mix(vm.cx_mut()).expect("the lab's mix is at the seam");

            // The builder opens over the mix and takes the screen...
            let mut builder = ThemeBuilder::new();
            builder.enter(vm);
            builder.set(blue(true));
            assert_eq!(builder.apply(vm), Applied::Theme);
            the_reload_lands(vm);
            assert_ne!(crate::theme_mix(vm.cx_mut()).as_deref(), Some(mix.as_str()));
            // ...the lab, whose weights have not moved, does not fight for it...
            assert!(!lab.apply(vm).unwrap().rebuilt());
            // ...and leaving hands the mix back, text for text.
            builder.leave(vm);
            assert_eq!(crate::theme_mix(vm.cx_mut()).as_deref(), Some(mix.as_str()));
            the_reload_lands(vm);
            assert!(!lab.apply(vm).unwrap().rebuilt(), "the lab is right again about what is in force");

            // The other way round: the lab mixes over a built theme.
            builder.enter(vm);
            builder.set(blue(true));
            assert_eq!(builder.apply(vm), Applied::Theme);
            the_reload_lands(vm);
            lab.set_weight(omarchy, 50.0);
            assert!(lab.apply(vm).unwrap().rebuilt());
            the_reload_lands(vm);
            let remixed = crate::theme_mix(vm.cx_mut());
            assert_eq!(builder.apply(vm), Applied::Nothing, "the builder took the screen back from the lab");
            assert_eq!(crate::theme_mix(vm.cx_mut()), remixed);
            assert_eq!(builder.params(), BuilderParams::house(true), "it opened again, on what is in force");
            builder.leave(vm);
            assert_eq!(crate::theme_mix(vm.cx_mut()), remixed, "and owed nothing on its way out");
            assert!(!vm.cx_mut().pending_style_reload);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:?}");
        });
    }

    /// The exported theme is a whole theme file: every key the base has, the
    /// moved globals and the palette as literals, everything else still an
    /// expression, and none of the base file's own tests. Evaluated, it is
    /// the built theme token for token.
    #[test]
    fn the_exported_theme_is_the_built_theme_as_a_file() {
        let params = BuilderParams { saturation: 0.7, spacing: 8.0, font_size: 11.0, ..blue(true) };
        let built = build(&params);
        assert_eq!(built.theme_source("My Sunset"), None, "a name that is no identifier made a file");
        let file = built.theme_source("my_sunset").unwrap();
        assert_eq!(theme_keys(&file), theme_keys(Scheme::Dark.source()), "a key was lost or gained");
        assert!(file.starts_with("use crate::makepad_platform::*;"));
        assert!(file.contains("\n    mod.themes.my_sunset = {\n") && !file.contains("mod.themes.dark"));
        assert!(file.ends_with("    }\n}\n") && !file.contains("#[cfg(test)]"), "the base file's tests came along");
        for (key, value) in built.globals.iter().chain(built.overrides.iter()) {
            assert!(file.contains(&format!("\n        {key}: {}\n", value.render())), "{key} is not a literal in the file");
        }
        assert!(file.contains("\n        space_2: 1.0 * theme.space_factor\n"), "the ladder was flattened");

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let mut code = theme_script_body(&file);
            code.push_str("true\n");
            evaluate(vm, "exported_theme", code);
            evaluate(vm, "exported_theme_built", built.script_as("sunset_source", "sunset_built", false));
            let (exported, theme) = (filed(vm, "my_sunset"), filed(vm, "sunset_built"));
            let mut compared = 0;
            for key in base_theme_keys() {
                let want = token(vm, theme, key);
                assert_eq!(token(vm, exported, key), want, "{key}");
                compared += want.is_some() as usize;
            }
            assert!(compared > 400, "only {compared} tokens were compared");
        });
    }

    /// The exported sheet is in the shape of the shipped ones, `assigned_keys`
    /// reads it back, and -- the part that matters -- installed over the plain
    /// base theme it IS the built theme: every colour, every number, the
    /// padding and the type, with the roles left as the builder made them
    /// rather than regrown from the base theme's focus blue.
    #[test]
    fn the_exported_sheet_installed_is_the_built_theme() {
        // The house colour as well as the blue. A palette that did NOT move
        // is the one a plain diff leaves out of the sheet, and a role a sheet
        // does not name is regrown for it from the base theme's focus blue:
        // the house orange came back as a blue theme with roomier padding.
        for (dark, favourite, saturation) in
            [(true, BLUE, 0.8), (false, BLUE, 0.8), (true, SeedColors::HOUSE.primary, 0.0)]
        {
            let params = BuilderParams {
                favourite,
                saturation,
                spacing: 8.0,
                roundness: 5.0,
                font_size: 11.0,
                ..BuilderParams::house(dark)
            };
            let built = build(&params);
            let mut cx = Cx::new(Box::new(|_, _| {}));
            cx.with_vm(|vm| {
                crate::script_mod(vm);
                vm.capture_errors();
                desktop_style::uninstall(vm);
                let on_screen = worn(vm);
                let before = color(vm, on_screen, "color_primary");
                let sheet = built.sheet_source(vm);
                let on_screen = worn(vm);
                assert_eq!(color(vm, on_screen, "color_primary"), before, "asking for a sheet moved the theme on the screen");

                let first = format!("mod.theme = mod.themes.{}", built.scheme.theme_name());
                assert_eq!(sheet.lines().next(), Some(first.as_str()));
                assert_eq!(sheet.lines().last(), Some("true"));
                let keys = assigned_keys(&sheet);
                assert_eq!(keys.len(), sheet.lines().count() - 2, "a line of the sheet is not an assignment");
                for key in [
                    "color_primary",
                    "color_on_primary",
                    "color_surface",
                    "space_factor",
                    "space_2",
                    "corner_radius",
                    "font_size_p",
                    "mspace_2",
                    "mspace_h_1",
                    "font_title_l",
                    "font_body_m",
                ] {
                    assert!(keys.contains(&key), "{key} is not in the sheet");
                }
                assert_eq!(keys.contains(&"color_bg_app"), saturation > 0.0, "the page is in the sheet when it leant");
                assert!(!keys.contains(&"motion_short_1"), "a token that did not move was written");
                assert!(
                    sheet.contains("mod.theme.mspace_2 = mod.turtle.Inset{top: 8.0, right: 8.0, bottom: 8.0, left: 8.0}\n"),
                    "{sheet}"
                );

                let scratch = filed(vm, EXPORT_NAME);
                let mut want: Vec<(&str, TokenValue)> = Vec::new();
                for key in base_theme_keys() {
                    if let Some(value) = token(vm, scratch, key) {
                        want.push((key, value));
                    }
                }
                let title = inner(vm, scratch, "font_title_l", "font_size");
                assert_eq!(title, Some(11.0 + 2.0 * 2.5));

                desktop_style::install(
                    vm,
                    StyleSheet {
                        name: "built".to_string(),
                        family: desktop_style::DesktopStyle::Omarchy,
                        resources: crate::widgets_dir().into(),
                        theme: sheet,
                        widgets: String::new(),
                        icons: Vec::new(),
                    },
                );
                vm.with_reload(crate::script_mod);
                let theme = widget_theme(vm);
                for (key, value) in want {
                    assert_eq!(token(vm, theme, key), Some(value), "{key} under the installed sheet");
                }
                assert_eq!(inner(vm, theme, "font_title_l", "font_size"), title);
                assert_eq!(inner(vm, theme, "font_body_s", "font_size"), Some(11.0 - 0.4 * 2.5));
                let errors = vm.take_errors();
                assert!(errors.is_empty(), "{errors:?}");
            });
        }
    }

    /// The operator: "if default, single hue, analogous, complementary, split
    /// and triadic are just some variations, they can be the first 6 preset
    /// palettes". So the strip opens on the six harmonies as they are, in the
    /// order a harmony picker listed them and under the harmony's own name,
    /// and only then the moods -- a round robin whose front is varied -- with
    /// nothing called "vivid", which would be the first six again.
    #[test]
    fn a_favourite_offers_the_six_harmonies_first_and_then_their_moods() {
        for dark in [true, false] {
            let made = suggestions(BLUE);
            assert_eq!(made.len(), Harmony::ALL.len() * (Mood::ALL.len() + 1), "{dark}");
            assert_eq!(made, suggestions(BLUE), "the same colour asked twice");
            let labels: Vec<&str> = made[..6].iter().map(|s| s.label.as_str()).collect();
            assert_eq!(labels, ["Default", "Single hue", "Analogous", "Complementary", "Split", "Triadic"]);
            for (at, harmony) in Harmony::ALL.into_iter().enumerate() {
                assert_eq!((made[at].harmony, made[at].mood), (Some(harmony), None));
                // Plain: the primary is the favourite, exactly.
                assert_eq!(made[at].colors[0], BLUE);
            }
            // The moods after, every mood in the first three of them, and no
            // label that says vivid.
            for mood in Mood::ALL {
                assert!(made[6..9].iter().any(|s| s.mood == Some(mood)), "{mood:?} is not at the front of the moods");
            }
            assert!(made.iter().all(|s| !s.label.contains("vivid")));
            // Every pair the rule can make, once each, and named in words.
            let mut pairs: Vec<(Harmony, Option<Mood>)> = made.iter().map(|s| (s.harmony.unwrap(), s.mood)).collect();
            pairs.sort_by_key(|(h, m)| (format!("{h:?}"), format!("{m:?}")));
            pairs.dedup();
            assert_eq!(pairs.len(), made.len());
            let triadic = made.iter().find(|s| s.harmony == Some(Harmony::Triadic) && s.mood == Some(Mood::Muted));
            assert_eq!(triadic.unwrap().label, "Triadic, muted");
        }
    }

    /// A palette is offered once, and the copy that gives way is the one the
    /// rule grew: the curated ones go into the row first, so a person's own
    /// scheme that IS the plain triadic stands and the rule's triadic is the
    /// one dropped.
    ///
    /// It was the other way about while the rule's chips led the row, and it
    /// turned over with them. Which copy stands is what the person sees it
    /// called, and a palette they wrote down is theirs.
    #[test]
    fn a_look_alike_the_rule_grew_gives_way_to_a_chosen_one() {
        let triadic = suggestions(BLUE)[5].clone();
        let copy = vec![triadic.colors[0], triadic.colors[1], triadic.colors[2]];
        let all = all_suggestions(BLUE, &[copy]);
        assert_eq!(theirs(&all), 1, "the person's copy was the one dropped");
        assert_eq!(all[0].label, OWN_LABEL);
        assert_eq!(all[0].colors, triadic.colors, "it is the same palette either way");
        assert_eq!(
            all.iter().filter(|offer| offer.colors == triadic.colors).count(),
            1,
            "the same palette was offered twice"
        );
        assert!(!all.iter().any(|offer| *offer == triadic), "the rule's copy stood as well");
    }

    /// A favourite with no colour in it has no hue for a harmony to turn, so
    /// the six plain palettes are one palette and the strip says so by being
    /// shorter. What is left is that one and the moods that genuinely move
    /// something: muted takes half of no colour, which is none, so it goes
    /// too.
    #[test]
    fn a_grey_favourite_collapses_to_a_handful() {
        for dark in [true, false] {
            let grey = suggestions(0x808080FF);
            let labels: Vec<String> = grey.iter().map(|s| s.label.clone()).collect();
            // The single-hue palette keeps its tertiary a step along the
            // lightness axis, grey or not, so it is the one plain palette
            // left beside the first; and a mood of a grey that lifts or
            // drops it is a palette of its own.
            assert_eq!(&labels[..2], ["Default", "Single hue"], "{dark}");
            assert!(grey.len() < 8, "{labels:?}");
            assert!(labels.iter().all(|label| !label.contains("muted")), "half of no colour is no colour: {labels:?}");
            for suggestion in &grey {
                assert_eq!(rgb_to_hsl(suggestion.seeds.background).1, 0.0, "a grey coloured the page");
            }
            // And a colour still gets the whole row.
            assert_eq!(suggestions(BLUE).len(), 24);
        }
    }

    /// A suggestion's companions are named outright, and the palette follows
    /// them and not the harmony field beside them. Choosing a harmony by hand
    /// lets them go again, which is the only way a harmony picker can mean
    /// anything once a suggestion has been taken.
    #[test]
    fn a_named_seed_beats_the_harmony_and_a_harmony_lets_it_go() {
        let green = hsl_to_rgb(120.0, 0.7, 0.5);
        let purple = hsl_to_rgb(285.0, 0.7, 0.5);
        let named = BuilderParams {
            harmony: Harmony::House,
            seeds: Some(SuggestionSeeds { primary: BLUE, secondary: green, tertiary: purple, background: 0x404040FF }),
            ..blue(true)
        };
        let built = build(&named);
        let hue = |key: &str| rgb_to_hsl(built.color(key).unwrap()).0;
        assert!(apart(hue("color_secondary"), 120.0) < 4.0, "{}", hue("color_secondary"));
        assert!(apart(hue("color_tertiary"), 285.0) < 4.0, "{}", hue("color_tertiary"));
        // The house offsets are +30/-150 off the blue, which is neither.
        let house = rgb_to_hsl(BLUE).0;
        assert!(apart(hue("color_secondary"), house + 30.0) > 20.0);

        let let_go = named.with_harmony(Harmony::Triadic);
        assert_eq!(let_go.seeds, None);
        let plain = build(&let_go);
        let turned = |key: &str| rgb_to_hsl(plain.color(key).unwrap()).0;
        assert!(apart(turned("color_secondary"), house + 120.0) < 4.0, "{}", turned("color_secondary"));
        assert!(apart(turned("color_tertiary"), house - 120.0) < 4.0);
        // And nothing named is what every setting the sliders can reach says.
        assert_eq!(BuilderParams::house(true).seeds, None);
        assert_eq!(random_params(7).seeds, None);
    }

    /// "A palette is four colours, and the fourth is the background's
    /// colour." Every suggestion carries a fourth colour that is visibly a
    /// colour unless the favourite itself is a grey -- the rule's at least;
    /// a list's is taken as it is -- and none of them depends on the sliders.
    /// With the saturation at the top the built page is in that colour's
    /// hue; at nought it is a grey whatever the colour is.
    ///
    /// Seen failing on the build it replaces: the fourth square there was the
    /// page under a faint tint, a near grey for every palette, and the
    /// saturation assertion fails on the first suggestion.
    #[test]
    fn the_fourth_colour_is_the_background_and_the_page_wears_it() {
        // A colour out of the book, so that combinations are offered too.
        let favourite = COMBINATIONS.iter().find(|row| row.len() == 4).unwrap()[0] | 0xFF;
        let own = vec![vec![favourite, 0xE0A020FF, 0x20C080FF, 0x6A1B3AFF], vec![favourite, 0x40D0D0FF]];
        for dark in [true, false] {
            let base = BuilderParams { spacing: 9.0, font_size: 11.5, ..BuilderParams::house(dark) };
            let offered = all_suggestions(favourite, &own);
            assert!(!book(&offered).is_empty() && theirs(&offered) > 0, "nothing but the rule's was offered");
            for suggestion in &offered {
                let [_, _, _, fourth] = suggestion.colors;
                assert_eq!(fourth, suggestion.seeds.background);
                let (hue, sat, _) = rgb_to_hsl(fourth);
                if suggestion.harmony.is_some() {
                    assert!(sat > 0.15, "{} on dark={dark}: {fourth:08X} is not a colour", suggestion.label);
                }
                // A chip moves neither background slider, and what it shows
                // is what it puts on.
                let params = suggestion.params(base);
                assert_eq!((params.saturation, params.lightness), (base.saturation, base.lightness));
                assert_eq!((params.spacing, params.font_size), (9.0, 11.5));
                assert_eq!(params.palette(), suggestion.colors);
                let top = build(&params);
                let page = top.color("color_bg_app").unwrap();
                // How much colour a square actually holds, in the eight bits
                // it is written in. An HSL saturation says a pale grey off the
                // book is a sixth of the way to a colour when its channels are
                // two steps apart, and a hue read off two steps is noise -- so
                // the question is asked only where the background is really a
                // colour AND the page has room left to be one. A page carried
                // to the far end of the axis to clear an accent has a handful
                // of steps of chroma and no hue worth arguing about; what the
                // saturation test below still holds it to is that none of the
                // colour comes back with the slider at nought.
                let steps = |packed: u32, shift: u32| ((packed >> shift) & 0xFF) as i64;
                let spread = |packed: u32| {
                    steps(packed, 24).max(steps(packed, 16)).max(steps(packed, 8))
                        - steps(packed, 24).min(steps(packed, 16)).min(steps(packed, 8))
                };
                if sat >= 0.08 && spread(fourth) >= 8 && spread(page) >= 6 {
                    let at = rgb_to_hsl(page).0;
                    // A hue named in a dozen of 255 is named coarsely. What
                    // it still is not is another colour's hue.
                    let slack = if spread(page) >= 16 { 4.0 } else { 12.0 };
                    assert!(apart(at, hue) < slack, "{}: {page:08X} is not {fourth:08X}'s hue", suggestion.label);
                }
                let none = build(&BuilderParams { saturation: 0.0, ..params });
                assert_eq!(rgb_to_hsl(none.color("color_bg_app").unwrap()).1, 0.0, "{}", suggestion.label);
            }
        }
        // A grey favourite's background is a grey.
        for suggestion in suggestions(0x777777FF) {
            assert_eq!(rgb_to_hsl(suggestion.colors[3]).1, 0.0);
        }
    }

    /// A mood reaches everything in a palette EXCEPT the colour the person
    /// picked: the companions and the background come back calmer, and the
    /// primary is the pick itself, byte for byte, on the chip and in the
    /// theme the chip builds.
    ///
    /// This is the operator's second word on it and it overrides his first.
    /// The first -- "if I don't like saturated color I should pick another
    /// color and strip????" -- put the mood on the primary too, and the row
    /// that came of it showed a dozen chips with a dozen different greens on
    /// top of them: "it shows that there were still variances of the base
    /// color in those palettes". A mood says what the colours ROUND a colour
    /// should be like. Somebody who wants a calmer version of their own
    /// colour has the colour picker and the die, and that is their move.
    #[test]
    fn a_mood_moves_the_companions_and_never_the_colour_picked() {
        let favourite = 0xE8730CFF;
        for dark in [true, false] {
            let house = BuilderParams { favourite, ..BuilderParams::house(dark) };
            let offered = suggestions(favourite);
            let muted = offered.iter().find(|s| s.mood == Some(Mood::Muted)).unwrap();
            assert_eq!(muted.colors[0], favourite, "the mood chip moved the pick");
            // The rest of the palette is calmer, the background colour too.
            let plain = offered.iter().find(|s| s.harmony == muted.harmony && s.mood.is_none()).unwrap();
            for at in 1..4 {
                assert!(rgb_to_hsl(muted.colors[at]).1 < rgb_to_hsl(plain.colors[at]).1, "colour {at}");
            }
            // Every mood of every harmony, and the pick still on top of it.
            for offer in &offered {
                assert_eq!(offer.colors[0], favourite, "{} moved the pick", offer.label);
                assert_eq!(offer.seeds.primary, favourite, "{}", offer.label);
            }
            let pressed = muted.params(house);
            assert_eq!(pressed.favourite, favourite, "the mood chip moved the colour picked");
            let built = build(&pressed);
            assert_eq!(built.color("color_primary").unwrap(), favourite, "the theme is not wearing the pick");
            let back = plain.params(pressed);
            assert_eq!(back.favourite, favourite);
            assert_eq!(back.palette()[0], favourite, "the plain chip did not bring it back");
            assert_eq!(build(&back).color("color_primary").unwrap(), favourite);
        }
    }

    fn contrast_of(a: u32, b: u32) -> f64 {
        crate::theme_tokens::contrast(a, b)
    }

    /// The colour picked IS the primary, byte for byte. Always: not where it
    /// happens to read, not where the rule finds it convenient. Container and
    /// on-container follow from it, and those may move.
    ///
    /// Seen failing twice. First on the build before this one, where the
    /// favourite was read for its hue and the rule put its own saturation and
    /// lightness on it; then on the build after that, which held the colour
    /// only while it stood clear of the page and walked it away when it
    /// did not -- so a colour picked near the page came back changed, which
    /// is the one thing a person who picked a colour did not ask for.
    #[test]
    fn the_colour_picked_comes_back_as_the_primary() {
        for dark in [true, false] {
            for step in 0..24 {
                for (sat, light) in [(0.9, 0.5), (0.6, 0.3), (0.5, 0.75), (0.3, 0.55)] {
                    let favourite = hsl_to_rgb(step as f64 * 15.0, sat, light);
                    let built = build(&BuilderParams { favourite, ..BuilderParams::house(dark) });
                    let primary = built.color("color_primary").unwrap();
                    assert_eq!(primary, favourite, "{favourite:08X} on dark={dark}");
                    assert!(reads_on(primary, built.color("color_on_primary").unwrap()) >= READABLE);
                }
            }
        }
        // And on a page it was picked to sit on top of: every colour the
        // house page of either appearance cannot be told from.
        for dark in [true, false] {
            let page = house_page(if dark { Scheme::Dark } else { Scheme::Light });
            for step in 0..36 {
                for light in [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9] {
                    let favourite = hsl_to_rgb(step as f64 * 10.0, 0.6, light);
                    if contrast_of(favourite, page) >= TOLD_APART {
                        continue;
                    }
                    let built = build(&BuilderParams { favourite, ..BuilderParams::house(dark) });
                    assert_eq!(built.color("color_primary").unwrap(), favourite, "{favourite:08X} dark={dark}");
                    assert_eq!(built.params.palette()[0], favourite);
                }
            }
        }
    }

    /// The colour stands still and the PAGE gets out of its way. A colour
    /// picked within [`TOLD_APART`] of the house page of its appearance
    /// builds a theme whose page is NOT the house page any more, whose
    /// primary is the pick exactly, and on whose page that primary stands off
    /// at [`TOLD_APART`]: moved no further than it had to be -- and STAYING
    /// in the half the lightness slider was left in, because at this bar
    /// there is somewhere in that half for every one of these picks to be
    /// seen against.
    ///
    /// Seen failing three times. On the build that held the page still and
    /// walked the colour instead; on the one after it, which let the page
    /// move only inside its own half at the TEXT bar, so that a near-black
    /// pick on a dark page had nowhere to go and 283 of these picks came back
    /// with the page where it started and an apology under the controls; and
    /// on the one after THAT, which opened the whole axis at the text bar and
    /// took the appearance out of the slider's hands altogether.
    #[test]
    fn a_colour_the_page_hides_moves_the_page_and_not_the_colour() {
        let mut moved = 0;
        let mut crossed = 0;
        let mut crowded = 0;
        for dark in [true, false] {
            let scheme = if dark { Scheme::Dark } else { Scheme::Light };
            let page = house_page(scheme);
            for step in 0..36 {
                for light in [0.15, 0.25, 0.35, 0.45, 0.55, 0.65, 0.75, 0.85] {
                    let favourite = hsl_to_rgb(step as f64 * 10.0, 0.55, light);
                    if contrast_of(favourite, page) >= TOLD_APART {
                        continue;
                    }
                    // One chosen colour, so the page has only the pick to get
                    // clear of and there is always somewhere it can.
                    let params = BuilderParams { favourite, color_count: 1, ..BuilderParams::house(dark) };
                    let built = build(&params);
                    let what = format!("{favourite:08X} dark={dark}");
                    assert_eq!(built.color("color_primary").unwrap(), favourite, "{what}");
                    assert_eq!(built.crowding, None, "{what}: nothing should be hopeless on its own");
                    let built_page = built.color("color_bg_app").unwrap();
                    assert_ne!(built_page, page, "{what}: the page did not move");
                    assert!(contrast_of(favourite, built_page) >= TOLD_APART, "{what}: still hidden");
                    // The appearance is the one the page landed in, and
                    // nothing else -- and it is the one the slider asked for,
                    // because a single accent of this strength always has
                    // room in its own half.
                    let at = lstar_of(luminance(built_page));
                    assert_eq!(built.scheme, scheme_at_lightness(at), "{what}: the base theme left the page");
                    // The half the slider is in is kept unless that half has
                    // nowhere at all, which is checked here by walking it.
                    if a_page_of_this_half_clears(favourite, dark) {
                        assert_eq!(built.scheme, scheme, "{what}: the slider asked for the other appearance");
                    } else {
                        assert_ne!(built.scheme, scheme, "{what}: the half had nowhere and it stayed anyway");
                        crossed += 1;
                    }
                    // No further than it had to: a step back toward where the
                    // slider put it and the pick would not have stood off the
                    // page. Where the step back falls off the end of the run
                    // the page landed in, it is already as near as a page can
                    // be and there is nothing to check.
                    let back = if at > lstar_of(luminance(page)) { at - 1.5 } else { at + 1.5 };
                    let run = lightness_runs().into_iter().find(|(low, high)| at >= low - 1.0 && at <= high + 1.0);
                    if let Some((low, high)) = run {
                        if back >= low && back <= high {
                            let (hue, sat, _) = rgb_to_hsl(built_page);
                            let nearer = at_luminance(hue, sat, luminance_at(back));
                            assert!(
                                contrast_of(favourite, nearer) < TOLD_APART,
                                "{what}: the page went further than it had to"
                            );
                        }
                    } else {
                        panic!("{what}: the page landed at {at}, off both runs");
                    }
                    moved += 1;
                }
            }
        }
        // Every one of them moved, and hardly any of them had to leave the
        // half the slider was in: the softer bar gives an ordinary colour
        // somewhere to be seen in either appearance, and only the narrow band
        // of lightness the dark run cannot hold at all crosses over. The
        // counts are here so that a rule that quietly stops reaching either
        // case fails this test rather than passing it quietly.
        assert!(moved > 60, "only {moved} pages moved: the case is not being reached");
        assert!(crossed * 4 < moved, "{crossed} of {moved} pages left the half the slider asked for");
        // The two outcomes are both common, and which one a pick lands in is
        // arithmetic and not taste: a page can be made darker than a mid
        // colour, and no page in the dark half can be made darker than a
        // The same sweep with all four colours chosen, where the page has
        // three accents to answer at once and can be genuinely stuck. Where
        // it reports one, it has to be really stuck: no page anywhere on the
        // axis clears all three.
        for dark in [true, false] {
            let page = house_page(if dark { Scheme::Dark } else { Scheme::Light });
            for step in 0..36 {
                for light in [0.15, 0.25, 0.35, 0.45, 0.55, 0.65, 0.75, 0.85] {
                    let favourite = hsl_to_rgb(step as f64 * 10.0, 0.55, light);
                    if contrast_of(favourite, page) >= TOLD_APART {
                        continue;
                    }
                    let params = BuilderParams { favourite, ..BuilderParams::house(dark) };
                    let built = build(&params);
                    let what = format!("{favourite:08X} dark={dark}");
                    assert_eq!(built.color("color_primary").unwrap(), favourite, "{what}");
                    let built_page = built.color("color_bg_app").unwrap();
                    // The seed is the primary here, and the seed is never the
                    // one given up on.
                    assert!(contrast_of(favourite, built_page) >= TOLD_APART, "{what}: the seed was given up on");
                    if let Some(slot) = built.crowding {
                        assert!(slot != SeedSlot::Surface, "{what}: {slot:?}");
                        // Where the seed has room in the half the slider
                        // asked for, the page stays in that half, so the room
                        // that matters is that half's. Only where the seed
                        // has none there does the whole axis come into it.
                        let asked = [lightness_runs()[usize::from(!dark)]];
                        if a_page_of_this_half_clears(favourite, dark) {
                            assert!(!clears_them_all_in(&params, &asked), "{what}: reported {slot:?} with room in its own half");
                        } else {
                            assert!(!a_page_clears_them_all(&params), "{what}: reported {slot:?} with room to spare");
                        }
                        crowded += 1;
                    }
                }
            }
        }
        // And the genuinely stuck case is reached, or the sweep above is not
        // saying anything: a palette wanting both ends of the axis at once.
        assert!(crowded > 0, "no set pulled the page two ways: the case is not being reached");
    }

    /// Whether any grey page in ONE half of the lightness axis stands
    /// [`TOLD_APART`] off this colour: the brute-force answer to "did the
    /// slider's half have anywhere to put the page".
    fn a_page_of_this_half_clears(favourite: u32, dark: bool) -> bool {
        let (low, high) = lightness_runs()[usize::from(!dark)];
        let mut lstar = low;
        while lstar <= high {
            if contrast_of(favourite, at_luminance(0.0, 0.0, luminance_at(lstar))) >= TOLD_APART {
                return true;
            }
            lstar += 0.1;
        }
        false
    }

    /// Whether any page on the whole lightness axis stands [`TOLD_APART`] off
    /// every chosen accent of a palette: the brute-force answer the rule's
    /// solved one is checked against.
    fn a_page_clears_them_all(params: &BuilderParams) -> bool {
        clears_them_all_in(params, &lightness_runs())
    }

    /// [`a_page_clears_them_all`] over only the runs named, so that one half
    /// of the axis can be asked about on its own.
    fn clears_them_all_in(params: &BuilderParams, runs: &[(f64, f64)]) -> bool {
        let [_, _, _, background] = params.palette();
        let (hue, own, _) = rgb_to_hsl(background | 0xFF);
        let sat = if own < 0.01 { 0.0 } else { own * params.saturation.clamp(0.0, 1.0) };
        let accents = page_accents(params);
        for (low, high) in runs.iter().copied() {
            let mut lstar = low;
            while lstar <= high {
                let page = at_luminance(hue, sat, luminance_at(lstar));
                if accents.iter().all(|(_, accent)| contrast_of(page, *accent) >= TOLD_APART) {
                    return true;
                }
                lstar += 0.1;
            }
        }
        false
    }

    /// THE LIGHTNESS SLIDER SAYS WHICH APPEARANCE. A bright pick, a deep one,
    /// a near-black one and a near-white one all build a LIGHT theme with the
    /// slider in the light half and a DARK one with it in the dark half: the
    /// page moves inside the half it was asked for, because at [`TOLD_APART`]
    /// there is somewhere in either half that any of these can be seen
    /// against.
    ///
    /// The house colour is here by name. It sits at relative luminance 0.292,
    /// and the lightest page there is stands only 2.9:1 off it -- so the
    /// build that held an accent to the text bar could not give it a light
    /// theme at all, whatever the slider said, and the operator who moved the
    /// slider watched it flip straight back. That is the failure this test
    /// was written off.
    #[test]
    fn the_lightness_slider_says_which_appearance() {
        let picks = [
            0xFF_5C_39_FF, // the house colour, bright
            0xF0_C0_20_FF, // a bright yellow
            0x30_D0_A0_FF, // a bright green
            0x20_30_A0_FF, // a deep blue
            0x10_10_14_FF, // near black
            0xF4_F4_F0_FF, // near white
        ];
        for favourite in picks {
            for (lightness, wanted) in
                [(0.0, Scheme::Dark), (0.25, Scheme::Dark), (0.75, Scheme::Light), (1.0, Scheme::Light)]
            {
                // Named outright, so that the house colour is a PICK here and
                // not the house palette left alone: with nothing chosen the
                // page never has to move and the case is not reached at all.
                let dark = lightness <= 0.5;
                let params = BuilderParams {
                    lightness,
                    color_count: 1,
                    ..BuilderParams::house(dark).with_palette([favourite; 4])
                };
                let built = build(&params);
                let what = format!("{favourite:08X} at {lightness}");
                assert_eq!(built.scheme, wanted, "{what}: the slider was overruled");
                assert_eq!(built.params.built_scheme(), wanted, "{what}");
                assert_eq!(built.color("color_primary").unwrap(), favourite, "{what}: the pick moved");
                let page = built.color("color_bg_app").unwrap();
                assert!(contrast_of(favourite, page) >= TOLD_APART, "{what}: still hidden");
                assert_eq!(built.crowding, None, "{what}: one colour is never hopeless");
            }
        }
    }

    /// And the one case that still crosses, which is why the whole axis is
    /// open at all: a colour no dark page can be told from ANYWHERE.
    ///
    /// The dark run spans about 2.1:1 from its darkest page to its lightest,
    /// so a colour landing in the middle of that span -- around relative
    /// luminance 0.035, which is a very dark grey -- clears neither end of
    /// it. Asked for on a dark page, such a pick sends the page into the
    /// light run and the appearance follows it. The light run is wider than
    /// any one colour's forbidden band, so nothing ever crosses the other
    /// way.
    #[test]
    fn a_colour_no_dark_page_can_be_told_from_crosses_to_the_light() {
        let stuck = 0x35_35_35_FF;
        assert!((luminance(stuck) - 0.035).abs() < 0.01, "{}", luminance(stuck));
        for lightness in [0.0, 0.25, 0.5] {
            let params =
                BuilderParams { lightness, color_count: 1, ..BuilderParams::house(true).with_palette([stuck; 4]) };
            let built = build(&params);
            assert_eq!(built.scheme, Scheme::Light, "at {lightness}: the dark run had nowhere for it");
            assert_eq!(built.color("color_primary").unwrap(), stuck, "at {lightness}: the pick moved");
            assert!(contrast_of(stuck, built.color("color_bg_app").unwrap()) >= TOLD_APART, "at {lightness}");
            assert_eq!(built.crowding, None, "at {lightness}: one colour is never hopeless");
        }
        // Nothing crosses the other way: a light page can be found for
        // anything, so the light half is never given up.
        for step in 0..24 {
            for light in [0.1, 0.3, 0.5, 0.7, 0.9] {
                let favourite = hsl_to_rgb(step as f64 * 15.0, 0.6, light);
                let params = BuilderParams {
                    lightness: 0.9,
                    color_count: 1,
                    ..BuilderParams::house(false).with_palette([favourite; 4])
                };
                assert_eq!(build(&params).scheme, Scheme::Light, "{favourite:08X} left the light half");
            }
        }
    }

    /// The page moves only when it has to. A pick that already stands off the
    /// page leaves the page exactly where the lightness slider asked for it,
    /// at every place on the slider and in both appearances.
    #[test]
    fn a_pick_that_already_reads_leaves_the_page_where_it_was() {
        for dark in [true, false] {
            for lightness in [0.05, 0.2, 0.4, 0.5, 0.6, 0.8, 0.95] {
                let asked = at_luminance(0.0, 0.0, luminance_at(lightness_lstar(lightness)));
                for favourite in [0x20_40_C0_FF, 0xE8_C0_20_FF, 0x18_A0_60_FF] {
                    if contrast_of(favourite, asked) < TOLD_APART {
                        continue;
                    }
                    let params = BuilderParams {
                        favourite,
                        lightness,
                        saturation: 0.0,
                        color_count: 1,
                        ..BuilderParams::house(dark)
                    };
                    let built = build(&params);
                    let page = built.color("color_bg_app").unwrap();
                    assert_eq!(page, asked, "{favourite:08X} at {lightness}: the page moved for nothing");
                    assert_eq!(built.crowding, None);
                }
            }
        }
    }

    /// Where a palette pulls the page more ways than it can go, the SEED
    /// wins. The page clears the slot the person last touched, the others are
    /// still used exactly, and the theme names the one that stands too close
    /// so the panel can say so.
    ///
    /// Three colours are needed to be genuinely stuck now, and it is worth
    /// saying why: at [`TOLD_APART`] one accent's forbidden band is 2.25:1
    /// wide and the light run is 2.33:1 wide, so no single colour can shut
    /// the light run, and a pair of colours can always be laid on some page
    /// somewhere. The palette here shuts the dark run with a very dark grey
    /// and the light run with two pale ones between them.
    #[test]
    fn the_seed_wins_where_a_palette_pulls_more_ways_than_it_can_go() {
        // Relative luminance about 0.035, 0.55 and 0.80: the first shuts the
        // whole dark run, the other two share out the light one.
        let (deep, pale, paler) = (0x35_35_35_FF, 0xC4_C4_C4_FF, 0xE7_E7_E7_FF);
        for seed_slot in [SeedSlot::Primary, SeedSlot::Secondary, SeedSlot::Tertiary] {
            // The same four colours every time: only which one is in hand
            // changes.
            let palette = [deep, pale, paler, 0x40_40_40_FF];
            let seed = palette[seed_slot.index()];
            let params = BuilderParams { seed_slot, ..BuilderParams::house(true).with_palette(palette) };
            let built = build(&params);
            let page = built.color("color_bg_app").unwrap();
            let what = format!("{seed_slot:?}");
            assert!(contrast_of(seed, page) >= TOLD_APART, "{what}: the seed was given up on");
            let named = built.crowding.expect("nothing was crowded after all");
            assert_ne!(named, seed_slot, "{what}: the seed was the one named");
            assert!(
                contrast_of(palette[named.index()], page) < TOLD_APART,
                "{what}: {named:?} was named and stands clear"
            );
            // Every colour is still exactly what was named, whatever the page
            // did about them.
            assert_eq!(&built.params.palette()[..3], &palette[..3], "{what}");
        }
    }

    /// The four colours can be named by hand, and the palette in force can
    /// be asked for: `with_palette(p).palette() == p`, and a chip's own
    /// settings and the same four colours named by hand build one theme.
    #[test]
    fn four_colours_named_by_hand_round_trip() {
        for dark in [true, false] {
            let house = BuilderParams::house(dark);
            for suggestion in all_suggestions(BLUE, &[]).iter().step_by(3) {
                let chip = suggestion.params(house);
                assert_eq!(chip.palette(), suggestion.colors);
                let by_hand = house.with_palette(suggestion.colors);
                assert_eq!(by_hand.palette(), suggestion.colors);
                assert_eq!(by_hand.favourite, suggestion.colors[0]);
                let (a, b) = (build(&chip), build(&by_hand));
                assert_eq!(a.colors, b.colors, "{}", suggestion.label);
                assert_eq!(a.overrides, b.overrides, "{}", suggestion.label);
                assert_eq!(a.globals, b.globals, "{}", suggestion.label);
                // And the built primary, secondary and tertiary are those
                // colours wherever they stand off the house page.
                for (at, key) in ["color_primary", "color_secondary", "color_tertiary"].into_iter().enumerate() {
                    let named = suggestion.colors[at];
                    if contrast_of(named, house_page(a.scheme)) >= LEGIBLE {
                        assert_eq!(a.color(key), Some(named), "{key} of {}", suggestion.label);
                    }
                }
            }
            // Anything named, whatever it is: the four come back as named.
            let named = [0x123456FF, 0xABCDEFFF, 0x7F7F00FF, 0x302010FF];
            assert_eq!(house.with_palette(named).palette(), named);
            // Naming leaves the sliders where they were.
            let set = BuilderParams { saturation: 0.3, ..house };
            let named_over = set.with_palette(named);
            assert_eq!((named_over.saturation, named_over.lightness), (0.3, house.lightness));
        }
        // The house palette is the house SEED laid out by the house harmony,
        // and the house page: the favourite in the primary square, not the
        // role base the theme files carry for it. See
        // `the_squares_show_the_colours_the_chips_are_grown_from` for what
        // went wrong while it was the bases.
        for dark in [true, false] {
            let house = BuilderParams::house(dark);
            let scheme = if dark { Scheme::Dark } else { Scheme::Light };
            let [primary, secondary, tertiary, _] = grown(house.favourite, Harmony::House, None).colors;
            assert_eq!(house.palette(), [primary, secondary, tertiary, house_page(scheme)]);
            assert_eq!(house.palette()[0], SeedColors::HOUSE.primary);
        }
    }

    /// Both ends of an appearance's half of the lightness slider, crossed
    /// with no colour in the page, half of it and all of it: the six places
    /// every sweep over the suggestions builds each one at.
    fn slider_ends(dark: bool) -> Vec<(f64, f64)> {
        let ends = if dark { [0.0, 0.5] } else { [0.500001, 1.0] };
        ends.iter().flat_map(|l| [0.0, 0.5, 1.0].map(|s| (s, *l))).collect()
    }

    /// The sweep the plain builder goes through, over the suggestions
    /// instead: every palette offered for a hue at ten degree steps, on both
    /// pages, at both ends of the page's lightness and with none, half and
    /// all of the background colour, and the greys, builds a theme where
    /// every pair the library holds a theme to meets its bar. The colours a
    /// suggestion names are used as they are -- the primary is the colour
    /// picked -- and this is what says that costs no reading.
    #[test]
    fn every_suggested_theme_reads() {
        let mut checked = 0;
        for dark in [true, false] {
            for step in 0..36 {
                let favourite = hsl_to_rgb(step as f64 * 10.0, 0.85, 0.5);
                for suggestion in suggestions(favourite) {
                    for (saturation, lightness) in slider_ends(dark) {
                        let base = BuilderParams { saturation, lightness, ..BuilderParams::house(dark) };
                        let built = build(&suggestion.params(base));
                        assert!(built.readability.measured > held_pairs().len());
                        assert!(
                            built.readability.holds(),
                            "{} for {favourite:08X} at {saturation}/{lightness}: {:#?}",
                            suggestion.label,
                            built.readability.failures
                        );
                        assert!(built.readability.margin >= 0.0);
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 2 * 36 * 24 * 6);
        for favourite in [0x000000FFu32, 0x808080FF, 0xFFFFFFFF] {
            for dark in [true, false] {
                for suggestion in suggestions(favourite) {
                    for (saturation, lightness) in slider_ends(dark) {
                        let base = BuilderParams { saturation, lightness, ..BuilderParams::house(dark) };
                        let built = build(&suggestion.params(base));
                        assert!(built.readability.holds(), "{favourite:08X}: {:#?}", built.readability.failures);
                    }
                }
            }
        }
    }

    /// A scheme is found by whichever of its colours stands nearest the
    /// favourite, that colour is moved to the front, and the schemes come
    /// back nearest first. Nothing near enough is no schemes, not a list of
    /// everything sorted badly.
    #[test]
    fn a_scheme_is_found_by_the_colour_it_holds() {
        let favourite = 0x2E8BF0FF;
        let schemes = vec![
            vec![0xFFA500FF, 0x1E90FFFF, 0x2F4F4FFF],
            vec![0x8B0000FF, 0xFFD700FF],
            vec![0x111111FF, 0x777777FF, favourite, 0xEEEEEEFF],
        ];
        let found = matching_schemes(favourite, &schemes, OWN_TOLERANCE);
        assert_eq!(found.len(), 2, "{found:X?}");
        assert_eq!(found[0], vec![favourite, 0x111111FF, 0x777777FF, 0xEEEEEEFF]);
        assert_eq!(found[1], vec![0x1E90FFFF, 0xFFA500FF, 0x2F4F4FFF]);
        assert_eq!(color_distance(favourite, favourite), 0.0);
        // The short way round the circle: two reds either side of nought.
        assert!(color_distance(hsl_to_rgb(355.0, 0.8, 0.5), hsl_to_rgb(5.0, 0.8, 0.5)) < 11.0);
        assert!(matching_schemes(0x00FF00FF, &schemes, 5.0).is_empty());
        assert!(matching_schemes(favourite, &[], OWN_TOLERANCE).is_empty());
    }

    /// A scheme moved onto a favourite keeps its shape: the front colour
    /// becomes the favourite itself and every other keeps the distance it
    /// stood at, in all three parts of a colour.
    #[test]
    fn an_adjusted_scheme_starts_on_the_favourite_and_keeps_its_offsets() {
        let scheme = [0x3366CCFF, 0x66CC33FF, 0xCC3366FF];
        let favourite = 0xE07020FF;
        let adjusted = adjust_scheme(favourite, &scheme);
        assert_eq!(adjusted.len(), 3);
        assert_eq!(adjusted[0], favourite);
        let (anchor_hue, anchor_colour, anchor_light) = rgb_to_hsl(scheme[0]);
        let (hue, colour, light) = rgb_to_hsl(favourite);
        for (at, member) in scheme.iter().enumerate() {
            let (was_hue, was_colour, was_light) = rgb_to_hsl(*member);
            let (now_hue, now_colour, now_light) = rgb_to_hsl(adjusted[at]);
            assert!(apart(now_hue, hue + (was_hue - anchor_hue)) < 1.0, "{at}: {now_hue}");
            assert!((now_colour - (colour + (was_colour - anchor_colour))).abs() < 0.01, "{at}: {now_colour}");
            assert!((now_light - (light + (was_light - anchor_light))).abs() < 0.01, "{at}: {now_light}");
        }
        assert!(adjust_scheme(favourite, &[]).is_empty());
    }

    /// A hue that goes below nought comes back round the way it went. Turning
    /// it into `360 - h` instead mirrors the scheme -- a step of forty
    /// degrees back lands forty degrees ON -- and hands back a palette
    /// nobody wrote, in silence.
    #[test]
    fn a_hue_that_went_below_nought_comes_back_round_the_way_it_went() {
        let at = |degrees: f64| hsl_to_rgb(degrees, 0.8, 0.5);
        let hue = |rgba: u32| rgb_to_hsl(rgba).0;
        let scheme = [at(200.0), at(160.0), at(240.0)];
        let adjusted = adjust_scheme(at(10.0), &scheme);
        assert!(apart(hue(adjusted[1]), 330.0) < 1.0, "forty degrees back from ten is 330, not {}", hue(adjusted[1]));
        assert!(apart(hue(adjusted[2]), 50.0) < 1.0, "{}", hue(adjusted[2]));
        // And the other end of the circle, where a step forward runs past it.
        let over = adjust_scheme(at(350.0), &scheme);
        assert!(apart(hue(over[1]), 310.0) < 1.0, "{}", hue(over[1]));
        assert!(apart(hue(over[2]), 30.0) < 1.0, "{}", hue(over[2]));
    }

    /// A lightness that leaves the range takes the whole scheme with it
    /// rather than piling up at the end: the order holds, the spacing holds,
    /// and everything lands inside nought and one.
    #[test]
    fn lightness_that_leaves_the_range_moves_the_whole_scheme_together() {
        let at = |light: f64| hsl_to_rgb(200.0, 0.6, light);
        let light = |rgba: u32| rgb_to_hsl(rgba).2;
        // Offsets of nought, +0.30 and +0.50 laid on a favourite at 0.70
        // want 0.70, 1.00 and 1.20; the three come back over 0.70..1.00.
        let adjusted = adjust_scheme(at(0.70), &[at(0.20), at(0.50), at(0.70)]);
        assert!(light(adjusted[0]) < light(adjusted[1]) && light(adjusted[1]) < light(adjusted[2]));
        assert!(adjusted.iter().all(|c| (0.0..=1.0).contains(&light(*c))));
        assert!((light(adjusted[0]) - 0.70).abs() < 0.01, "{}", light(adjusted[0]));
        assert!((light(adjusted[1]) - 0.88).abs() < 0.01, "{}", light(adjusted[1]));
        assert!((light(adjusted[2]) - 1.0).abs() < 0.01, "{}", light(adjusted[2]));
        // The other end, and the front colour moves with the rest: it is a
        // member of the scheme, not an anchor the scheme hangs off.
        let below = adjust_scheme(at(0.30), &[at(0.60), at(0.30), at(0.10)]);
        assert!(below.iter().all(|c| (0.0..=1.0).contains(&light(*c))));
        assert!(light(below[0]) > light(below[1]) && light(below[1]) > light(below[2]));
        assert!((light(below[2]) - 0.0).abs() < 0.01, "{}", light(below[2]));
        // Nothing out of range is nothing moved.
        let inside = adjust_scheme(at(0.50), &[at(0.40), at(0.60)]);
        assert_eq!(inside[0], at(0.50));
    }

    /// A scheme that went wholly past one end comes back whole, and not as
    /// one colour repeated -- with the pick still exactly where it was.
    ///
    /// The anchor is fixed now, so a scheme laid on a colour hard against an
    /// end of the lightness axis has a side with no room at all to be
    /// squeezed into. Squeezed anyway, every member lands on the anchor and
    /// two or three colours a person wrote down come back as one, and the
    /// strip offers a chip of identical bands under their own name. Turned
    /// round, they keep their distances and stay three colours.
    #[test]
    fn a_scheme_that_went_past_the_end_comes_back_whole() {
        let at = |light: f64| hsl_to_rgb(200.0, 0.6, light);
        let light = |rgba: u32| rgb_to_hsl(rgba).2;
        // Offsets of nought, -0.10 and -0.20 laid on a favourite at nought:
        // every one of them wants to be below the floor, and there is no
        // floor to be below.
        let under = adjust_scheme(at(0.0), &[at(0.30), at(0.20), at(0.10)]);
        assert!(under.iter().all(|c| (0.0..=1.0).contains(&light(*c))));
        assert_eq!(under[0], at(0.0), "the pick moved");
        // The spacing it was written with, kept, taken the only way there is.
        assert!((light(under[1]) - 0.10).abs() < 0.01, "{}", light(under[1]));
        assert!((light(under[2]) - 0.20).abs() < 0.01, "{}", light(under[2]));
        // And the other end, where the whole scheme wants to be over one.
        let over = adjust_scheme(at(1.0), &[at(0.60), at(0.70), at(0.80)]);
        assert!(over.iter().all(|c| (0.0..=1.0).contains(&light(*c))));
        assert_eq!(over[0], at(1.0), "the pick moved");
        assert!((light(over[1]) - 0.90).abs() < 0.01, "{}", light(over[1]));
        assert!((light(over[2]) - 0.80).abs() < 0.01, "{}", light(over[2]));
    }

    /// The pick is the scheme's own base, always: `adjust_scheme` hands back
    /// the favourite itself in front, whatever the scheme asked for and
    /// wherever on the axis the favourite stands.
    ///
    /// Seen failing on the rescale it replaces, which moved the front colour
    /// with the rest by design -- so a book chip showed a green a shade off
    /// the green somebody had picked.
    #[test]
    fn the_scheme_is_laid_round_the_pick_and_the_pick_does_not_move() {
        for scheme in COMBINATIONS.iter().chain(PAIRS.iter()) {
            for step in 0..24 {
                for lightness in [0.02, 0.2, 0.5, 0.8, 0.98] {
                    let favourite = hsl_to_rgb(step as f64 * 15.0, 0.7, lightness);
                    let adjusted = adjust_scheme(favourite, scheme);
                    assert_eq!(adjusted[0], favourite, "{favourite:08X} over {scheme:08X?}");
                    assert_eq!(adjusted.len(), scheme.len());
                }
            }
        }
    }

    /// A person's own schemes come FIRST, before the book's and before the
    /// ones the rule grew, labelled as theirs, anchored on the colour they
    /// picked, and filled out to four places however short the line they
    /// wrote was -- and they go through the same bar and the same dropping
    /// as the rest.
    ///
    /// A file of two is offered whole: a list shorter than
    /// [`FEWEST_MATCHES`] has nothing to cut, and the one holding the colour
    /// leads because the row is ordered by how near each stands.
    #[test]
    fn a_persons_own_palettes_come_before_the_rules() {
        let favourite = 0x2E8BF0FF;
        let own = vec![vec![0xFFA500FF, 0x1E90FFFF, 0x2F4F4FFF], vec![0x8B0000FF, 0xFFD700FF]];
        let grown = suggestions(favourite);
        let all = all_suggestions(favourite, &own);
        assert_eq!(theirs(&all), 2, "a file shorter than the floor is not offered whole");
        let mine = all.first().unwrap();
        assert_eq!(mine.label, OWN_LABEL);
        assert_eq!((mine.harmony, mine.mood), (None, None));
        assert_eq!(mine.colors[0], favourite);
        assert!(build(&mine.params(BuilderParams::house(true))).readability.holds());
        // And the rule's are all still there, in their own order, behind the
        // curated ones: only the place changed.
        let rules: Vec<&Suggestion> = all.iter().filter(|offer| kind_of(offer) == 2).collect();
        assert_eq!(rules.len(), grown.len(), "a grown chip went missing");
        assert!(rules.iter().zip(grown.iter()).all(|(a, b)| a.label == b.label), "the rule's own order moved");

        // Two colours is a scheme; the other two places are filled for it.
        let short = all_suggestions(favourite, &[vec![0x1E90FFFF, 0x20C020FF]]);
        let filled = short.first().unwrap();
        assert_eq!(filled.label, OWN_LABEL);
        assert!(filled.colors.iter().all(|c| c & 0xFF == 0xFF), "{:08X?}", filled.colors);
        // The second swatch is their second colour, turned onto the
        // favourite: the offset they wrote, not a hue the rule chose.
        let turned = rgb_to_hsl(favourite).0 + (rgb_to_hsl(0x20C020FF).0 - rgb_to_hsl(0x1E90FFFF).0);
        assert!(apart(rgb_to_hsl(filled.colors[1]).0, turned) < 1.0, "{}", rgb_to_hsl(filled.colors[1]).0);
        assert_eq!(Some(filled.seeds.tertiary), filled.colors.get(2).copied());
        assert!(build(&filled.params(BuilderParams::house(false))).readability.holds());

        // And a palette that says what the rule would have said is not said
        // twice. It is theirs that stands, now that theirs goes in first: the
        // copy the rule grew is the one dropped.
        let doubled = all_suggestions(favourite, &[vec![favourite, grown[0].colors[1], grown[0].colors[2]]]);
        assert_eq!(theirs(&doubled), 1, "a person's palette was dropped for the rule's copy of it");
        assert_eq!(
            doubled.iter().filter(|offer| offer.colors == doubled[0].colors).count(),
            1,
            "the same palette was offered twice"
        );
        assert_eq!(theirs(&all_suggestions(favourite, &[])), 0);
    }

    /// How many of these palettes came off the person's own file.
    fn theirs(offered: &[Suggestion]) -> usize {
        offered.iter().filter(|offer| offer.label == OWN_LABEL).count()
    }

    /// How many of these palettes came out of the built-in table.
    fn book(offered: &[Suggestion]) -> Vec<&Suggestion> {
        offered.iter().filter(|offer| offer.label.starts_with(COMBINATION_LABEL)).collect()
    }

    /// A colour lifted straight out of a row of the table finds that row, and
    /// finds it before any other: nothing stands nearer to a colour than the
    /// row it was taken from. It comes back under the number the book gives
    /// it, which is the only thing about it a person can look up.
    ///
    /// The rows are ones whose first colour stands in no earlier row, so that
    /// "first" has one answer rather than two equally near ones.
    #[test]
    fn a_colour_out_of_a_row_finds_that_row_first() {
        // Three-colour rows and four-colour rows, by their numbers.
        for number in [121usize, 122, 123, 124, 125, 251, 257, 284, 299] {
            let at = number - FIRST_COMBINATION;
            let favourite = COMBINATIONS[at][0];
            for dark in [true, false] {
                let offered = all_suggestions(favourite, &[]);
                let found = book(&offered);
                assert!(!found.is_empty(), "{number} did not find itself on dark={dark}");
                assert_eq!(found[0].label, combination_label(at), "on dark={dark}");
                assert_eq!(found[0].colors[0], favourite | 0xFF);
                assert_eq!((found[0].harmony, found[0].mood), (None, None));
                assert!(found.len() <= MOST_MATCHES, "{} kept", found.len());
            }
        }
    }

    /// Which kind of palette a chip is: nought for one of the person's own,
    /// one for the book's, two for one the rule grew. The order they are
    /// meant to come in.
    fn kind_of(offer: &Suggestion) -> usize {
        if offer.label == OWN_LABEL {
            0
        } else if offer.label.starts_with(COMBINATION_LABEL) || offer.label.starts_with(BOOK_COLOR_LABEL) {
            1
        } else {
            2
        }
    }

    /// The row leads with the palettes somebody CHOSE: the person's own
    /// first, then the book's, then the ones the rule grew. A palette chosen
    /// by eye reads better than one arithmetic grew, and the rule's chips are
    /// the fallback that always exists, which is why they come last and not
    /// first.
    ///
    /// Every kind is still there and nothing is offered twice; only the order
    /// changed. Seen failing on the build before it, where two dozen grown
    /// chips stood in front of everything curated and a person turned three
    /// pages before meeting one.
    #[test]
    fn the_palettes_somebody_chose_come_first() {
        let favourite = COMBINATIONS[0][0];
        let mine = vec![vec![favourite, 0x20_C0_20_FF, 0xC0_20_20_FF, 0x20_20_20_FF]];
        for dark in [true, false] {
            for count in COLOR_COUNTS {
                let offered = all_suggestions_for(count, SeedSlot::Primary, favourite, dark, &mine, Schemes::RoundThePick);
                let kinds: Vec<usize> = offered.iter().map(kind_of).collect();
                let what = format!("count={count} dark={dark}");
                assert_eq!(kinds.first(), Some(&0), "{what}: {kinds:?}");
                assert!(kinds.windows(2).all(|two| two[0] <= two[1]), "{what}: out of order {kinds:?}");
                for want in 0..=2 {
                    assert!(kinds.contains(&want), "{what}: no chip of kind {want}");
                }
                // With no file of their own, the book's lead instead.
                let without =
                    all_suggestions_for(count, SeedSlot::Primary, favourite, dark, &[], Schemes::RoundThePick);
                assert_eq!(without.first().map(kind_of), Some(1), "{what}: without a list of their own");
            }
        }
    }

    /// The wider tolerance reaches more of the book, and the row can show up
    /// to [`MOST_MATCHES`] of them: a pick that finds many finds more
    /// than the two dozen the cut used to allow, and never more than the cut.
    #[test]
    fn a_pick_with_many_matches_shows_up_to_the_cut() {
        let mut most = 0;
        for step in 0..36 {
            for light in [0.35, 0.5, 0.65] {
                let favourite = hsl_to_rgb(step as f64 * 10.0, 0.45, light);
                let found = book(&all_suggestions(favourite, &[])).len();
                assert!(found <= MOST_MATCHES, "{favourite:08X}: {found} kept");
                most = most.max(found);
            }
        }
        assert!(most > 24, "only {most} of the book's schemes reached the row at most");
    }

    /// How far the book's row behind this chip stands from the pick, read
    /// back off the number the chip is called by. The chip itself has been
    /// re-anchored on the pick, so its own colours no longer say.
    fn book_distance(pick: u32, offer: &Suggestion) -> f64 {
        let at = offer.label.rsplit(' ').next().and_then(|n| n.parse::<usize>().ok()).expect("a numbered chip");
        COMBINATIONS[at - FIRST_COMBINATION]
            .iter()
            .map(|colour| color_distance(pick, *colour))
            .fold(f64::INFINITY, f64::min)
    }

    /// Where in the book's ranking each offered chip came from, in the order
    /// the row shows them.
    fn book_places(pick: u32, offered: &[&Suggestion]) -> Vec<usize> {
        let ranked = matched(pick, COMBINATIONS.iter().copied());
        offered
            .iter()
            .map(|offer| {
                let want = offer.label.rsplit(' ').next().and_then(|n| n.parse::<usize>().ok()).expect("a numbered chip")
                    - FIRST_COMBINATION;
                ranked.iter().position(|(_, at, _)| *at == want).expect("the chip is somewhere in the ranking")
            })
            .collect()
    }

    /// A pick the book hardly answers reaches PAST the tolerance to fill the
    /// floor, and what it reaches for is the nearest of the rest, in order.
    ///
    /// This is the half of the variable reach that the fixed gate could not
    /// do: a colour the book holds two schemes near was shown two chips and
    /// the rule's own arithmetic, and two is not a choice. Seen failing on
    /// the build before it, where the count stopped at whatever the tolerance
    /// let through.
    #[test]
    fn a_pick_the_book_hardly_answers_still_reaches_the_floor() {
        let mut seen = 0;
        for step in 0..72 {
            for light in [0.04, 0.5, 0.96] {
                let pick = hsl_to_rgb(step as f64 * 5.0, 1.0, light);
                let ranked = matched(pick, COMBINATIONS.iter().copied());
                let inside = ranked.iter().take_while(|(distance, _, _)| *distance <= OWN_TOLERANCE).count();
                if inside >= FEWEST_MATCHES {
                    continue;
                }
                seen += 1;
                let all = all_suggestions(pick, &[]);
                let offered = book(&all);
                assert!(
                    offered.len() >= FEWEST_MATCHES,
                    "{pick:08X}: {inside} inside the tolerance and only {} offered",
                    offered.len()
                );
                // Nearest first, and the ones past the tolerance are the
                // nearest of what was left rather than any old scheme: each
                // chip comes from further down the one ranking than the last.
                let places = book_places(pick, &offered);
                assert!(
                    places.windows(2).all(|two| two[0] < two[1]),
                    "{pick:08X}: the reach did not take them in order: {places:?}"
                );
                let mut far = offered.iter().map(|offer| book_distance(pick, offer));
                let mut last = 0.0;
                assert!(far.all(|distance| {
                    let ordered = distance >= last - 1e-9;
                    last = distance;
                    ordered
                }), "{pick:08X}: the row is not nearest first");
            }
        }
        assert!(seen > 0, "no pick the book hardly answers, so the floor was never asked for");
    }

    /// And a pick the book answers in its hundreds is cut back to the cap --
    /// the same thing a tighter tolerance would have done, for that pick and
    /// no other -- and what it keeps is the nearest of them.
    ///
    /// The cut is counted in chips that survive the dropping, so a pick that
    /// reaches the cap shows exactly the cap and not the cap less however
    /// many the book says twice.
    #[test]
    fn a_pick_the_book_answers_often_is_cut_back_to_the_cap() {
        let mut seen = 0;
        for step in 0..36 {
            for light in [0.4, 0.5, 0.6] {
                let pick = hsl_to_rgb(step as f64 * 10.0, 0.4, light);
                let ranked = matched(pick, COMBINATIONS.iter().copied());
                let inside = ranked.iter().take_while(|(distance, _, _)| *distance <= OWN_TOLERANCE).count();
                if inside <= MOST_MATCHES {
                    continue;
                }
                seen += 1;
                let all = all_suggestions(pick, &[]);
                let offered = book(&all);
                assert_eq!(offered.len(), MOST_MATCHES, "{pick:08X}: {inside} inside the tolerance");
                // The chip at the cut and the one after it: nothing past the
                // cut stands nearer than the last one taken, and none of it
                // reached the row.
                let places = book_places(pick, &offered);
                let cut = *places.last().expect("a chip at the cut");
                assert!(cut + 1 < ranked.len(), "{pick:08X}: the book ran out before the cap");
                assert!(
                    ranked[cut + 1].0 >= ranked[cut].0 - 1e-9,
                    "{pick:08X}: the one past the cut stands nearer than the one at it"
                );
                assert!(!places.contains(&(cut + 1)), "{pick:08X}: the one past the cut reached the row");
            }
        }
        assert!(seen > 0, "no pick the book answers past the cap, so the cap was never asked for");
    }

    /// A white, a black and a mid-grey each reach the floor too. They could
    /// not before the hue term was weighted by how much colour the pair has
    /// -- see [`a_pick_with_no_hue_still_finds_the_book`] -- and the floor is
    /// what now says so outright, whatever the measure does next.
    #[test]
    fn a_pick_with_no_hue_reaches_the_floor() {
        for pick in [WHITE, BLACK, 0x808080FF, 0x404040FF, 0xC0C0C0FF] {
            let all = all_suggestions(pick, &[]);
            let offered = book(&all);
            assert!(offered.len() >= FEWEST_MATCHES, "{pick:08X}: only {} of the book reached the row", offered.len());
        }
    }

    /// A list shorter than the floor is offered whole, and the two lists are
    /// reached into separately: a person's own file of three is three chips,
    /// and the book behind it still fills its own floor.
    #[test]
    fn a_list_shorter_than_the_floor_is_offered_whole() {
        let pick = 0x2E8BF0FF;
        let own = vec![
            vec![0xFFA500FF, 0x1E90FFFF, 0x2F4F4FFF],
            vec![0x8B0000FF, 0xFFD700FF],
            vec![0x104030FF, 0x20C080FF, 0xEEDDCCFF],
        ];
        let offered = all_suggestions(pick, &own);
        assert_eq!(theirs(&offered), own.len(), "a file of three was not offered whole");
        assert!(book(&offered).len() >= FEWEST_MATCHES, "the short file spent the book's reach");
    }

    /// The sweep the rule's own palettes go through, over the built-in
    /// combinations instead: a hue every ten degrees, both pages, and every
    /// combination the colour finds builds a theme where each pair the library
    /// holds a theme to meets its bar.
    ///
    /// The favourite is a middling colour rather than a full one. The book is
    /// printed in inks and most of its colours are muted, so a sweep at the
    /// full saturation the rule's sweep uses would find almost no combinations
    /// and pass by checking nothing -- which is why the count is asserted at
    /// the end as well.
    #[test]
    fn every_combination_theme_reads() {
        let mut checked = 0;
        for dark in [true, false] {
            for step in 0..36 {
                let favourite = hsl_to_rgb(step as f64 * 10.0, 0.55, 0.5);
                // Every other one the colour finds. The cut and the measure
                // that finds them both doubled when the curated palettes
                // moved to the front of the row, so a hue now offers up to
                // four dozen; the stride keeps the sweep the length it was
                // while it still runs from the nearest match to the furthest.
                for suggestion in book(&all_suggestions(favourite, &[])).into_iter().step_by(2) {
                    for (saturation, lightness) in slider_ends(dark) {
                        let base = BuilderParams { saturation, lightness, ..BuilderParams::house(dark) };
                        let built = build(&suggestion.params(base));
                        assert!(built.readability.measured > held_pairs().len());
                        assert!(
                            built.readability.holds(),
                            "{} for {favourite:08X} at {saturation}/{lightness}: {:#?}",
                            suggestion.label,
                            built.readability.failures
                        );
                        assert!(built.readability.margin >= 0.0);
                    }
                    checked += 1;
                }
            }
        }
        assert!(checked > 300, "the sweep only found {checked} combinations to check");
    }

    /// The six ways three colours can be written down.
    const WRITTEN_WAYS: [[usize; 3]; 6] =
        [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];

    /// The one suggestion in `offered` that came off the list, whatever it is
    /// called.
    fn off_the_list<'a>(offered: &'a [Suggestion], label: &str) -> &'a Suggestion {
        offered.iter().find(|offer| offer.label == label).expect("the scheme was not offered at all")
    }

    /// A list has no roles in it, only an order somebody happened to type, so
    /// the same four colours written six ways must come out as one palette:
    /// the palette's own end is the background, and of the two left the one
    /// nearer the favourite round the circle is the secondary and the farther
    /// the tertiary.
    #[test]
    fn a_scheme_takes_its_roles_from_the_colours_and_not_the_written_order() {
        let favourite = hsl_to_rgb(210.0, 0.7, 0.5);
        let near = hsl_to_rgb(250.0, 0.7, 0.5);
        let far = hsl_to_rgb(40.0, 0.75, 0.5);
        // Either end of the lightness axis: the rule takes the palette's own
        // end whichever end it is, and says the same thing in both
        // appearances.
        for ground in [hsl_to_rgb(100.0, 0.5, 0.12), hsl_to_rgb(100.0, 0.5, 0.93)] {
            let rest = [near, far, ground];
            for way in WRITTEN_WAYS {
                let written: Vec<u32> = std::iter::once(favourite).chain(way.map(|at| rest[at])).collect();
                // And the anchor itself written in every place, because a
                // list does not put the colour somebody will pick first
                // either.
                for turn in 0..written.len() {
                    let mut scheme = written.clone();
                    scheme.rotate_left(turn);
                    let offered = all_suggestions(favourite, &[scheme.clone()]);
                    let mine = off_the_list(&offered, OWN_LABEL);
                    let hue = |packed: u32| rgb_to_hsl(packed).0;
                    assert!(apart(hue(mine.seeds.secondary), 250.0) < 1.0, "{scheme:08X?} took {:08X} as the secondary", mine.seeds.secondary);
                    assert!(apart(hue(mine.seeds.tertiary), 40.0) < 1.0, "{scheme:08X?} took {:08X} as the tertiary", mine.seeds.tertiary);
                    let background = mine.seeds.background;
                    assert!(apart(hue(background), 100.0) < 2.0, "{scheme:08X?} took {background:08X}");
                }
            }
        }
    }

    /// Which of a four-colour scheme's colours becomes the background, over
    /// the whole book, measured the way the operator measured it: least
    /// saturated picked a grey for nineteen of the hundred and eight
    /// four-colour rows. The palette's own END -- the colour standing
    /// furthest from the middle of the lightness axis -- lands in at least
    /// five of the six sextants of the hue circle and on fewer than fifteen
    /// greys.
    ///
    /// Once, and not once per appearance, because the answer no longer
    /// depends on one: a chip is the palette, and a row of them that dealt
    /// its roles out differently on the two sides of the lightness slider's
    /// middle shuffled itself under the hand for nothing.
    ///
    /// Seen failing with least-saturated put back in place of the end.
    #[test]
    fn the_background_of_a_scheme_is_the_palettes_own_end() {
        let fours: Vec<&[u32]> = COMBINATIONS.iter().copied().filter(|row| row.len() == 4).collect();
        assert_eq!(fours.len(), 108);
        let middle = (dark_lightest() + LIGHT_DARKEST) / 2.0;
        let mut sextants = [0usize; 6];
        let mut greys = 0;
        for row in &fours {
            let ordered = in_role_order(row);
            let (hue, sat, _) = rgb_to_hsl(ordered[3] | 0xFF);
            if sat < HAS_HUE {
                greys += 1;
            } else {
                sextants[(hue.rem_euclid(360.0) / 60.0) as usize % 6] += 1;
            }
            // The background stands further from the middle than either
            // accent does.
            let far = (lstar_of(luminance(ordered[3] | 0xFF)) - middle).abs();
            for other in &ordered[1..3] {
                let theirs = (lstar_of(luminance(*other | 0xFF)) - middle).abs();
                assert!(far >= theirs - 1e-12, "{row:08X?}");
            }
        }
        let covered = sextants.iter().filter(|n| **n > 0).count();
        assert!(covered >= 5, "the backgrounds land in {covered} sextants: {sextants:?}");
        assert!(greys < 15, "{greys} greys");
    }

    /// Three colours are the three accent families exactly, so none of them
    /// is taken for the page -- the rule supplies one, in the widest stretch
    /// of the circle the three leave empty -- and the two that are not the
    /// favourite go near-then-far like the four's do. A colour with no colour
    /// in it cannot be near anything, so it sorts farthest and lands in the
    /// contrast place.
    #[test]
    fn three_colours_keep_their_accents_and_a_grey_sorts_farthest() {
        let favourite = hsl_to_rgb(210.0, 0.7, 0.5);
        let near = hsl_to_rgb(250.0, 0.7, 0.5);
        let far = hsl_to_rgb(40.0, 0.75, 0.5);
        for way in [[0, 1], [1, 0]] {
            let rest = [near, far];
            let scheme: Vec<u32> = std::iter::once(favourite).chain(way.map(|at| rest[at])).collect();
            let offered = all_suggestions(favourite, &[scheme.clone()]);
            let mine = off_the_list(&offered, OWN_LABEL);
            assert!(apart(rgb_to_hsl(mine.seeds.secondary).0, 250.0) < 1.0, "{scheme:08X?}");
            assert!(apart(rgb_to_hsl(mine.seeds.tertiary).0, 40.0) < 1.0, "{scheme:08X?}");
            // 40, 210 and 250 leave 40..210 widest: the page is at 125.
            let (hue, sat, _) = rgb_to_hsl(mine.seeds.background);
            assert!(apart(hue, 125.0) < 3.0 && sat > 0.3, "{:08X}", mine.seeds.background);
        }
        // The grey stands farther from the favourite than a hue on the far
        // side of the circle does, whichever way round the two are written.
        let grey = 0x808080FF;
        for scheme in [vec![favourite, grey, near], vec![favourite, near, grey]] {
            let offered = all_suggestions(favourite, &[scheme.clone()]);
            let mine = off_the_list(&offered, OWN_LABEL);
            assert!(apart(rgb_to_hsl(mine.seeds.secondary).0, 250.0) < 1.0, "{scheme:08X?} made the grey the secondary");
            assert_eq!(rgb_to_hsl(mine.seeds.tertiary).1, 0.0, "{scheme:08X?} did not put the grey across the circle");
        }
    }

    /// What a widget template says a property reads: the key after `theme.`
    /// on the first line that opens with `property: `, inside the block that
    /// opens with `within` where one is named. Read off the widget's own text
    /// so that a test about a widget's colours is a test about the colours
    /// the widget really draws with, and follows it when it changes.
    fn template_token(source: &str, within: Option<&str>, property: &str) -> String {
        let opening = format!("{property}: ");
        let from = within.map(|block| source.find(block).expect("the block is in the template")).unwrap_or(0);
        let line = source[from..]
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with(&opening))
            .unwrap_or_else(|| panic!("no {property} in the template"));
        let at = line.find("theme.").unwrap_or_else(|| panic!("{property} reads no token: {line}")) + "theme.".len();
        line[at..].chars().take_while(|c| is_key_char(*c)).collect()
    }

    /// A token of a built theme, whether the build pinned it, measured it or
    /// left it to the base theme's file.
    fn resolved(built: &BuiltTheme, key: &str) -> u32 {
        file_value(built.scheme, key, &built.colors).unwrap_or_else(|| panic!("{key} has no value"))
    }

    /// Every palette the readability sweeps build, handed over one at a time
    /// with a name for it: each rule-grown suggestion for a hue every ten
    /// degrees and for the three greys, and each combination out of the book
    /// a middling colour finds, on both pages, at both ends of the page's
    /// lightness and with none, half and all of the background colour.
    fn each_swept_palette(mut each: impl FnMut(String, &BuiltTheme)) {
        let mut at = |label: &str, favourite: u32, dark: bool, suggestion: &Suggestion| {
            for (saturation, lightness) in slider_ends(dark) {
                let base = BuilderParams { saturation, lightness, ..BuilderParams::house(dark) };
                let built = build(&suggestion.params(base));
                each(format!("{label} for {favourite:08X} at {saturation}/{lightness}"), &built);
            }
        };
        for dark in [true, false] {
            for step in 0..36 {
                let favourite = hsl_to_rgb(step as f64 * 10.0, 0.85, 0.5);
                for suggestion in suggestions(favourite) {
                    at(&suggestion.label, favourite, dark, &suggestion);
                }
                let middling = hsl_to_rgb(step as f64 * 10.0, 0.55, 0.5);
                // Every other one the colour finds, for the reason
                // `every_combination_theme_reads` gives: the row shows twice
                // as many of the book as it used to, and the stride keeps
                // these sweeps the length they were over the same spread.
                for suggestion in book(&all_suggestions(middling, &[])).into_iter().step_by(2) {
                    at(&suggestion.label, middling, dark, suggestion);
                }
            }
            for favourite in [0x000000FFu32, 0x808080FF, 0xFFFFFFFF] {
                for suggestion in suggestions(favourite) {
                    at(&suggestion.label, favourite, dark, &suggestion);
                }
            }
        }
    }

    /// The WheelPicker's band in each state it has, as the template draws
    /// it: the well of that state, the band laid over it, and the ink of the
    /// row in the band, with the bar that state's words answer to. Read off
    /// the widget's own text, so the test follows the widget when it moves.
    fn wheel_band_states() -> Vec<(&'static str, String, String, String, f64)> {
        let source = include_str!("../../pickers/src/wheel_picker.rs");
        let well = |property: &str| template_token(source, Some("draw_bg +: {"), property);
        let band = |property: &str| template_token(source, None, property);
        let ink = template_token(source, None, "color_selected");
        let disabled_ink = template_token(source, None, "color_selected_disabled");
        vec![
            ("rest", well("color"), band("band_color"), ink.clone(), READABLE),
            ("hover", well("color_hover"), band("band_color_hover"), ink.clone(), READABLE),
            ("focus", well("color_focus"), band("band_color_focus"), ink.clone(), READABLE),
            ("drag", well("color_drag"), band("band_color_drag"), ink, READABLE),
            ("disabled", well("color_disabled"), band("band_color_disabled"), disabled_ink, DISABLED_WORDS),
        ]
    }

    /// How the ink of the row in the band reads in one state: the band laid
    /// over the well and the well over the page, which is the colour a
    /// person actually reads the digits against.
    fn band_reading(built: &BuiltTheme, well: &str, band: &str, ink: &str) -> f64 {
        let page = resolved(built, "color_bg_app");
        let ground = over(over(page, resolved(built, well)), resolved(built, band));
        reads_on(ground, resolved(built, ink))
    }

    /// The report that started this: a palette grown on a LIGHT page made
    /// the WheelPicker's band a dark green and left the digits in it dark
    /// too, and darker still under the pointer. The band borrowed the value
    /// fill, which the mapping pushes dark to stand off its track, and wrote
    /// the body ink on it, which nothing ever held to a fill because nothing
    /// is ever written on one.
    ///
    /// So: over every palette the sweeps build, in every state the band has
    /// -- at rest, under the pointer, focused, spinning and disabled -- the
    /// ink of the row in the band reads on the band at the bar for words,
    /// and a disabled one at the bar for disabled words.
    #[test]
    fn the_wheel_pickers_band_reads_on_every_built_palette() {
        let states = wheel_band_states();
        let (mut checked, mut failed) = (0, 0);
        let mut failures: Vec<String> = Vec::new();
        each_swept_palette(|label, built| {
            for (state, well, band, ink, need) in &states {
                let stands = band_reading(built, well, band, ink);
                if stands < *need {
                    failed += 1;
                    if failures.len() < 12 {
                        failures.push(format!("{state}: {ink} on {band} = {stands:.2} in {label}"));
                    }
                }
            }
            checked += 1;
        });
        assert!(checked > 10_000, "the sweep only built {checked} palettes");
        assert!(failed == 0, "{failed} of {} readings fail, the first of them {failures:#?}", checked * states.len());
    }

    /// The band changes the widget everywhere, not only under a built
    /// palette, so it has to read on the two themes the library ships as
    /// well, in every state: at the bar, or where the theme's own chosen
    /// row does not reach it -- the dark theme's menus write their chosen
    /// item at about three to one -- no worse than that. That second half
    /// is what keeps a hover from paling the band toward its digits, which
    /// the obvious louder rung did, to 2.3.
    #[test]
    fn the_wheel_pickers_band_reads_on_both_base_themes() {
        for dark in [true, false] {
            let built = build(&BuilderParams::house(dark));
            let states = wheel_band_states();
            let (_, well, band, ink, _) = &states[0];
            let selection = band_reading(&built, well, band, ink);
            for (state, well, band, ink, need) in &states {
                let stands = band_reading(&built, well, band, ink);
                let bar = need.min(selection);
                assert!(stands >= bar, "{}: {state}: {ink} on {band} = {stands:.2}, wants {bar:.2}", built.scheme.theme_name());
            }
        }
    }

    /// The band is a selection, so it wears what a selected row wears: the
    /// ground a menu, a list and a file tree draw their chosen row on, and
    /// the ink they write it in. Held here and not left to the band tests,
    /// because a band that read well in some other pair of tokens would pass
    /// those and still not be the theme's selection.
    #[test]
    fn the_wheel_pickers_band_is_drawn_in_the_selected_row_tokens() {
        let selected = ACCENTED
            .iter()
            .find(|row| matches!(row.reaches, Reaches::Ground { ink: "color_label_inner_active", .. }))
            .expect("the mapping has a selected-row ground");
        for (state, _, band, ink, _) in wheel_band_states() {
            if state == "disabled" {
                assert_eq!(band, "color_outset_disabled");
                assert_eq!(ink, "color_label_inner");
                continue;
            }
            assert!(selected.tokens.contains(&band.as_str()), "{state}: {band} is not a selected-row ground");
            assert_eq!(ink, "color_label_inner_active", "{state}");
        }
        // And the time picker's plate, which marks its chosen value the same way.
        let source = include_str!("../../extras/src/time_picker.rs");
        let plate = template_token(source, Some("draw_row +: {"), "color_active");
        let chosen = template_token(source, Some("draw_text_active +: {"), "color");
        assert!(selected.tokens.contains(&plate.as_str()), "{plate}");
        assert_eq!(chosen, "color_label_inner_active");
    }

    /// Every pair [`WRITTEN`] names is measured by a built palette's reading,
    /// and every accented ground a widget that draws words reads is either
    /// in [`WRITTEN`] under that widget or in [`UNWRITTEN`] with a reason.
    /// A widget that starts writing on a coloured ground fails here until
    /// the pair is listed -- and, being listed, measured and given way to.
    #[test]
    fn written_words_are_all_measured() {
        // Which tokens are grounds: every token a row makes a ground, a lean
        // or a veil of, and the value fills, which are drawn as inks on a
        // track but are grounds to anything written on them.
        let grounds: Vec<&str> = ACCENTED
            .iter()
            .filter(|row| {
                matches!(row.reaches, Reaches::Ground { .. } | Reaches::Lean { .. } | Reaches::Veil)
                    || row.tokens.iter().any(|key| key.starts_with("color_val"))
            })
            .flat_map(|row| row.tokens.iter().copied())
            .collect();
        let reads = |text: &str, key: &str| {
            text.match_indices(&format!("theme.{key}")).any(|(at, found)| {
                !text[at + found.len()..].chars().next().is_some_and(is_key_char)
            })
        };
        // Every widget file that draws words and reads an accented ground,
        // found on disk in the core and in every family, so a new one cannot
        // be missed by a list.
        let root = std::path::Path::new(crate::widgets_dir());
        let mut dirs = vec![root.join("core").join("src")];
        if let Ok(families) = std::fs::read_dir(root.join("families")) {
            dirs.extend(families.flatten().map(|family| family.path().join("src")));
        }
        let mut files: Vec<(String, String)> = Vec::new();
        for entry in dirs.iter().flat_map(|dir| std::fs::read_dir(dir).expect("the widget sources")) {
            let path = entry.expect("an entry").path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
            if !name.ends_with(".rs") || name.starts_with("theme_") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let draws_words = text.contains("draw_text") || text.contains("text_style") || text.contains("DrawText");
            if draws_words && grounds.iter().any(|key| reads(&text, key)) {
                files.push((name, text));
            }
        }
        assert!(files.len() > 20, "only {} widget files found", files.len());
        for (file, text) in &files {
            for key in &grounds {
                if !reads(text, key) {
                    continue;
                }
                let written = WRITTEN.iter().any(|w| w.widgets.contains(&file.as_str()) && w.grounds.contains(key));
                let unwritten = UNWRITTEN.iter().any(|(f, keys, _)| f == file && keys.contains(key));
                assert!(written || unwritten, "{file} reads {key}: say what it writes on it, or why it writes nothing");
                assert!(!(written && unwritten), "{file}: {key} is both written on and not");
            }
        }
        // Every name is a token both base themes declare.
        for scheme in [Scheme::Dark, Scheme::Light] {
            let keys = crate::theme_tokens::theme_keys(scheme.source());
            for written in WRITTEN {
                for key in written.grounds.iter().chain(std::iter::once(&written.ink)) {
                    assert!(keys.contains(key), "{key} is not a key of {}", scheme.theme_name());
                }
            }
        }
        // And every pair is one a built palette's reading measures, on both
        // pages.
        for dark in [true, false] {
            let params = BuilderParams { favourite: 0x2E8B57FF, ..BuilderParams::house(dark) };
            let built = build(&params);
            for written in WRITTEN {
                for key in written.grounds {
                    let measured = built.accent_pairs.iter().any(|(g, i, _)| g == key && i == written.ink);
                    assert!(measured, "{} on {key} is not measured on a {} page", written.ink, built.scheme.theme_name());
                }
            }
        }
    }


    /// The colours the seed sweeps grow rows from: hues all round the circle
    /// at a strong and a soft saturation, a colour out of the book so the
    /// combinations are offered too, and the three greys.
    fn seed_colours() -> Vec<u32> {
        let mut out: Vec<u32> = (0..12).map(|step| hsl_to_rgb(step as f64 * 30.0, 0.85, 0.5)).collect();
        out.extend((0..6).map(|step| hsl_to_rgb(15.0 + step as f64 * 60.0, 0.4, 0.3)));
        out.push(COMBINATIONS.iter().find(|row| row.len() == 4).unwrap()[0] | 0xFF);
        out.extend([0x000000FFu32, 0x808080FF, 0xFFFFFFFF]);
        out
    }

    /// Everything the rows grown from the primary offer, folded into one
    /// number: labels, harmonies, moods, colours and seeds, for a spread of
    /// favourites and a person's own list. The number was taken off the rows
    /// as they stood before a row could be grown from any other slot, and
    /// checked against that code chip for chip. One number and not one per
    /// appearance, because a row no longer has one.
    pub(super) fn prim_digest() -> u64 {
        let own = vec![vec![0x3366CCFF, 0xE0A020FF, 0x20C080FF, 0x6A1B3AFF], vec![0x3366CCFF, 0x40D0D0FF], vec![0xCC3344FF, 0x223344FF, 0xEEDDCCFF]];
        let mut favourites: Vec<u32> = (0..36).map(|step| hsl_to_rgb(step as f64 * 10.0, 0.85, 0.5)).collect();
        favourites.extend(COMBINATIONS.iter().step_by(5).map(|row| row[0] | 0xFF));
        favourites.extend([0x000000FFu32, 0x808080FF, 0xFFFFFFFF, 0xFF5C39FF, 0x3366CCFF, 0xCC3344FF]);
        let mut hash: u64 = 0xCBF29CE484222325;
        let mut eat = |bytes: &[u8]| {
            for byte in bytes {
                hash ^= *byte as u64;
                hash = hash.wrapping_mul(0x100000001B3);
            }
        };
        for favourite in favourites {
            for offer in all_suggestions(favourite, &own) {
                eat(offer.label.as_bytes());
                eat(format!("{:?}{:?}", offer.harmony, offer.mood).as_bytes());
                let seeds = offer.seeds;
                for colour in offer.colors.into_iter().chain([seeds.primary, seeds.secondary, seeds.tertiary, seeds.background]) {
                    eat(&colour.to_le_bytes());
                }
            }
        }
        hash
    }

    /// The primary's row, chip for chip, held to a number so that nothing
    /// moves it by accident: the same chips in the same order under the same
    /// names.
    ///
    /// The number was taken off the row as it stood before a row could be
    /// grown from any slot but the first, and it has moved three times since,
    /// every one of them on purpose. Once when the seed became literal in
    /// every chip -- a mood no longer shifts the pick, and a scheme off the
    /// book is re-anchored on it rather than rescaled with it -- once when
    /// the curated palettes moved to the front of the row and the measure
    /// that finds them was loosened, which changes both the order of the row
    /// and how much of the book reaches it, once when the surface square
    /// became the palette's own colour instead of that colour re-lit for the
    /// appearance in force, and once when the tolerance stopped being a gate:
    /// the reach ([`offer_reach`]) fills a floor and holds a cap per list, so
    /// a pick the book hardly answers now carries chips it did not and a pick
    /// it answers past the cap carries the same ones it did.
    #[test]
    fn a_row_grown_from_the_primary_is_the_row_it_always_was() {
        assert_eq!(prim_digest(), PRIM_DIGEST, "the primary's row moved: a chip's colours are not the ones the builder grew");
        assert_eq!(suggestions_from(SeedSlot::Primary, BLUE), suggestions(BLUE));
        assert!(suggestions(BLUE).iter().all(|offer| offer.grown_from == SeedSlot::Primary));
    }

    const PRIM_DIGEST: u64 = 0x10C40F819116E209;

    /// A CHIP IS THE PALETTE. Every square a chip draws -- the accents AND
    /// the surface -- is one of the palette's own four colours as the palette
    /// gives it, hue, saturation and lightness together. Neither background
    /// slider reaches a chip, and neither does the appearance in force: the
    /// same seed offers the same row at nought saturation and at full, at
    /// both ends of the lightness, in the dark and in the light.
    ///
    /// Seen failing on the build before it, where the surface square was the
    /// palette's background colour RE-LIT to the house page lightness of
    /// whichever appearance the lightness slider was sitting in. Dragging the
    /// slider over the middle changed the fourth square of every chip in the
    /// row, and the row went restless under the hand for a reason that had
    /// nothing to do with the palettes it was offering.
    #[test]
    fn a_chip_draws_the_palettes_own_colours_whatever_the_sliders_say() {
        let own = vec![
            vec![0x3366CCFF, 0xE0A020FF, 0x20C080FF, 0x6A1B3AFF],
            vec![0x3366CCFF, 0x40D0D0FF],
            vec![0xCC3344FF, 0x223344FF, 0xEEDDCCFF],
        ];
        let seeds = [BLUE, 0xFF5C39FF, 0x3366CCFF, 0x808080FF, 0x101014FF, 0xF4F4F0FF];
        // Both ends of each half of the lightness slider, with none and all
        // of the saturation, so the appearance moves and the page moves a
        // long way inside each appearance too.
        let places =
            [(0.0, 0.0), (0.0, 0.48), (1.0, 0.0), (1.0, 0.48), (0.0, 0.52), (0.0, 1.0), (1.0, 0.52), (1.0, 1.0)];
        for count in 1..=4 {
            for slot in SeedSlot::ALL {
                for seed in seeds {
                    for schemes in [Schemes::RoundThePick, Schemes::AsWritten] {
                        let mut first: Option<Vec<Vec<u32>>> = None;
                        for (saturation, lightness) in places {
                            // Built the way the panel builds it, off the
                            // settings in force, so that a slider reaching the
                            // row by any road at all shows up here.
                            let params = BuilderParams {
                                saturation,
                                lightness,
                                color_count: count,
                                seed_slot: slot,
                                ..BuilderParams::house(lightness <= 0.5).with_palette([seed; 4])
                            };
                            let row: Vec<Vec<u32>> =
                                all_suggestions_for(count, slot, seed, params.dark(), &own, schemes)
                                    .iter()
                                    .map(|offer| offer.shown())
                                    .collect();
                            let what = format!(
                                "{count} colours from {slot:?}, {seed:08X}, {schemes:?} at {saturation}/{lightness}"
                            );
                            match &first {
                                None => first = Some(row),
                                Some(was) => assert_eq!(&row, was, "{what}: the row is not the row"),
                            }
                        }
                    }
                }
            }
        }
    }

    /// A chip off the book shows the combination's OWN colours: the four the
    /// book wrote down with the switch off, and the four they become when
    /// they are laid round the pick with it on. Never a re-lit fourth.
    #[test]
    fn a_book_chip_shows_the_combination_and_not_a_re_lit_one() {
        let fours: Vec<(usize, &[u32])> =
            COMBINATIONS.iter().copied().enumerate().filter(|(_, row)| row.len() == 4).take(24).collect();
        let mut seen = 0;
        for (at, row) in fours {
            let label = combination_label(at);
            let mut written: Vec<u32> = row.iter().map(|c| c | 0xFF).collect();
            written.sort_unstable();
            // As written: the chip's four squares are the book's four
            // colours, dealt into roles and otherwise untouched.
            for pick in [row[0] | 0xFF, 0x3366CCFF] {
                let offered = all_suggestions_for(4, SeedSlot::Primary, pick, true, &[], Schemes::AsWritten);
                let Some(chip) = offered.iter().find(|offer| offer.label == label) else {
                    continue;
                };
                let mut shown = chip.colors.to_vec();
                shown.sort_unstable();
                assert_eq!(shown, written, "{label} as written is not the book's four colours");
                seen += 1;
            }
            // Round the pick: every square is one of the re-anchored colours,
            // the surface included.
            let pick = 0x3366CCFF;
            let offered = all_suggestions_for(4, SeedSlot::Primary, pick, true, &[], Schemes::RoundThePick);
            let Some(chip) = offered.iter().find(|offer| offer.label == label) else {
                continue;
            };
            // The colour nearest the pick goes to the front before the
            // scheme is re-anchored: that is how the scheme was found.
            let front = row
                .iter()
                .enumerate()
                .min_by(|a, b| color_distance(pick, *a.1 | 0xFF).partial_cmp(&color_distance(pick, *b.1 | 0xFF)).unwrap())
                .map(|(which, _)| which)
                .unwrap();
            let mut ordered: Vec<u32> = row.iter().map(|c| c | 0xFF).collect();
            let head = ordered.remove(front);
            ordered.insert(0, head);
            let mut laid: Vec<u32> = adjust_scheme(pick, &ordered).into_iter().map(|c| c | 0xFF).collect();
            laid.sort_unstable();
            let mut shown = chip.colors.to_vec();
            shown.sort_unstable();
            assert_eq!(shown, laid, "{label} round the pick is not the re-anchored combination");
            seen += 1;
        }
        assert!(seen > 8, "only {seen} of the book's chips were reached");
    }

    /// A white, a black or a grey pick finds as much of the book as a
    /// coloured one does, and it finds a spread of it rather than one hue
    /// over and over.
    ///
    /// Seen failing before the hue term was weighted by how much colour the
    /// two compared actually have: a colour with no hue was measured against
    /// whatever number the arithmetic happened to leave in its hue, so nearly
    /// every scheme was thrown out and the row came back all but empty while
    /// a coloured pick's filled.
    #[test]
    fn a_pick_with_no_hue_still_finds_the_book() {
        let own: Vec<Vec<u32>> = vec![
            vec![0x3366CCFF, 0xE0A020FF, 0x20C080FF, 0x6A1B3AFF],
            vec![0xCC3344FF, 0x223344FF, 0xEEDDCCFF],
            vec![0x20C080FF, 0x104030FF],
            vec![0xF0F0F0FF, 0x303030FF, 0x808080FF],
            vec![0xE8E8E8FF, 0x101010FF],
            vec![0x505050FF, 0xB0B0B0FF, 0x202020FF],
        ];
        for pick in [WHITE, BLACK, 0x808080FF, 0xC0C0C0FF, 0x404040FF] {
            let found: Vec<(usize, Vec<u32>)> = matched(pick, COMBINATIONS.iter().copied())
                .into_iter()
                .take_while(|(distance, _, _)| *distance <= OWN_TOLERANCE)
                .map(|(_, at, scheme)| (at, scheme))
                .collect();
            assert!(found.len() >= 20, "{pick:08X} found only {} of the book's combinations", found.len());
            // And of more than one hue family: the front colour of each match
            // is the one that drew it in, and they are not all the same sort
            // of colour.
            let mut sextants = [0usize; 6];
            for (_, scheme) in &found {
                let (hue, sat, _) = rgb_to_hsl(scheme[0] | 0xFF);
                if sat >= HAS_HUE {
                    sextants[(hue.rem_euclid(360.0) / 60.0) as usize % 6] += 1;
                }
            }
            let covered = sextants.iter().filter(|n| **n > 0).count();
            assert!(covered >= 3, "{pick:08X} found {covered} sextants' worth: {sextants:?}");
            // A person's own list answers too. Fewer, because a list of six
            // is a list of six -- what matters is that a pick with no hue is
            // not shut out of it.
            assert!(
                !matching_schemes(pick, &own, OWN_TOLERANCE).is_empty(),
                "{pick:08X} found nothing on a person's own list"
            );
        }
    }

    /// And a pick with plenty of colour is measured exactly as it always was:
    /// the weighting is for the colours that have no hue, and above the
    /// [`HAS_HUE`] bar it is one, so nothing else moves.
    #[test]
    fn a_pick_with_plenty_of_colour_is_measured_as_it_always_was() {
        // The measure as it stood before the hue was weighted.
        let unweighted = |a: u32, b: u32| {
            let (a_hue, a_colour, a_light) = rgb_to_hsl(a | 0xFF);
            let (b_hue, b_colour, b_light) = rgb_to_hsl(b | 0xFF);
            let turn = (a_hue - b_hue).rem_euclid(360.0);
            turn.min(360.0 - turn) + (a_colour - b_colour).abs() * 100.0 + (a_light - b_light).abs() * 100.0
        };
        let coloured: Vec<u32> =
            COMBINATIONS.iter().flat_map(|row| row.iter()).map(|c| *c | 0xFF).filter(|c| rgb_to_hsl(*c).1 >= HAS_HUE).collect();
        assert!(coloured.len() > 200, "the book has only {} colours with a hue", coloured.len());
        for step in 0..24 {
            for light in [0.3, 0.5, 0.7] {
                let pick = hsl_to_rgb(step as f64 * 15.0, 0.8, light);
                for colour in &coloured {
                    let (mine, theirs) = (color_distance(pick, *colour), unweighted(pick, *colour));
                    assert!((mine - theirs).abs() < 1e-9, "{pick:08X} against {colour:08X}: {mine} not {theirs}");
                }
            }
        }
        // And the row a saturated pick is offered is the row it was offered:
        // the same schemes, nearest first, in the same order.
        for step in 0..12 {
            let pick = hsl_to_rgb(step as f64 * 30.0, 0.75, 0.5);
            let mine: Vec<(usize, Vec<u32>)> = matched(pick, COMBINATIONS.iter().copied())
                .into_iter()
                .take_while(|(distance, _, _)| *distance <= OWN_TOLERANCE)
                .map(|(_, at, scheme)| (at, scheme))
                .collect();
            let mut theirs: Vec<(f64, usize, Vec<u32>)> = Vec::new();
            for (at, row) in COMBINATIONS.iter().enumerate() {
                let near = row
                    .iter()
                    .enumerate()
                    .map(|(which, colour)| (which, unweighted(pick, *colour | 0xFF)))
                    .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
                    .unwrap();
                if near.1 <= OWN_TOLERANCE {
                    let mut laid: Vec<u32> = row.iter().map(|c| c | 0xFF).collect();
                    let front = laid.remove(near.0);
                    laid.insert(0, front);
                    theirs.push((near.1, at, laid));
                }
            }
            theirs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap().then(a.1.cmp(&b.1)));
            let wanted: Vec<usize> = theirs.iter().map(|(_, at, _)| *at).collect();
            let got: Vec<usize> = mine.iter().map(|(at, _)| *at).collect();
            assert_eq!(got, wanted, "{pick:08X}: the row a saturated pick is offered moved");
        }
    }

    /// Grown from the secondary, the tertiary or the surface, every chip in
    /// the row -- the rule's, the book's and a person's own -- holds the seed
    /// in that slot exactly, and the row still offers a choice: the other
    /// three differ from chip to chip. The first six are the six plain
    /// harmonies, as they are for the primary.
    ///
    /// Seen failing before a row could be grown from any slot but the first,
    /// where the chips were the primary's row whatever the seed.
    #[test]
    fn every_chip_holds_the_seed_in_its_slot_and_varies_the_rest() {
        let own = vec![vec![0x3366CCFF, 0xE0A020FF, 0x20C080FF, 0x6A1B3AFF], vec![0x3366CCFF, 0x40D0D0FF], vec![0x3366CCFF, 0x223344FF, 0xEEDDCCFF]];
        for slot in [SeedSlot::Secondary, SeedSlot::Tertiary, SeedSlot::Surface] {
            for dark in [true, false] {
                for seed in seed_colours().into_iter().chain([0x3366CCFF]) {
                    let offered = all_suggestions_from(slot, seed, &own, Schemes::RoundThePick);
                    let what = format!("{slot:?} {seed:08X} dark={dark}");
                    for offer in &offered {
                        assert_eq!(offer.colors[slot.index()], seed | 0xFF, "{what}: {} moved the seed", offer.label);
                        assert_eq!(offer.grown_from, slot, "{what}: {}", offer.label);
                        let seeds = offer.seeds;
                        assert_eq!(offer.colors, [seeds.primary, seeds.secondary, seeds.tertiary, seeds.background], "{what}");
                    }
                    // The rule's own chips stand at the back of the row,
                    // behind the curated ones, and in their own order -- less
                    // any whose palette a curated chip already offered, which
                    // is the rule's chip giving way to the one somebody chose.
                    let rule: Vec<&Suggestion> = offered.iter().filter(|offer| kind_of(offer) == 2).collect();
                    let mut order = suggestions_from(slot, seed).into_iter().map(|offer| offer.label);
                    assert!(
                        rule.iter().all(|offer| order.any(|label| label == offer.label)),
                        "{what}: the rule's own order moved: {:?}",
                        rule.iter().map(|s| s.label.as_str()).collect::<Vec<&str>>()
                    );
                    let has_hue = rgb_to_hsl(seed).1 >= HAS_HUE;
                    if has_hue || slot == SeedSlot::Surface {
                        let firsts: Vec<(Option<Harmony>, Option<Mood>)> = rule[..6].iter().map(|s| (s.harmony, s.mood)).collect();
                        assert_eq!(firsts, Harmony::ALL.map(|h| (Some(h), None)).to_vec(), "{what}: the first six are not the plain harmonies");
                    }
                    let mut rests: Vec<Vec<u32>> = offered
                        .iter()
                        .map(|offer| (0..4).filter(|at| *at != slot.index()).map(|at| offer.colors[at]).collect())
                        .collect();
                    rests.sort();
                    rests.dedup();
                    assert!(rests.len() >= 4, "{what}: only {} different chips", rests.len());
                    if has_hue {
                        assert!(offered.len() >= 20, "{what}: {} chips", offered.len());
                    }
                }
            }
        }
        // And the book and a person's own list are searched for the seed.
        let seed = COMBINATIONS.iter().find(|row| row.len() == 4).unwrap()[2] | 0xFF;
        for slot in [SeedSlot::Secondary, SeedSlot::Tertiary, SeedSlot::Surface] {
            let offered = all_suggestions_from(slot, seed, &[vec![0x10A0F0FF, seed, 0xF0E040FF, 0x202020FF]], Schemes::RoundThePick);
            assert!(!book(&offered).is_empty(), "{slot:?}: the book was not searched for the seed");
            assert_eq!(theirs(&offered), 1, "{slot:?}: their own scheme holding the seed was not offered");
        }
    }

    /// EVERY chip the carousel can offer, for every slot a seed can stand in
    /// and every count the row is drawn at, shows the pick itself in the
    /// seed's square. Not a colour near it: the pick, byte for byte.
    ///
    /// That is the whole promise of a seeded row, and the row broke it in two
    /// places at once. A mood chip shifted all four colours, the pick
    /// included, so a row grown from a bright green offered a dozen chips
    /// whose top square was a dozen different greens; and a chip off the book
    /// came through `adjust_scheme`, which used to rescale the whole scheme's
    /// lightnesses when one of them ran past an end -- the anchor with the
    /// rest, on purpose -- so the pick came back a shade off whenever a
    /// scheme did not fit round it. Both were seen failing here.
    #[test]
    fn every_chip_at_every_count_shows_the_pick_in_the_seed_square() {
        let own = vec![
            vec![0x3366CCFF, 0xE0A020FF, 0x20C080FF, 0x6A1B3AFF],
            vec![0x3366CCFF, 0x40D0D0FF],
            vec![0x3366CCFF, 0x223344FF, 0xEEDDCCFF],
        ];
        // A spread wide enough to make both faults fire: the twelve hues, the
        // greys, a green as bright as the one the operator picked, and two
        // colours hard against the ends of the lightness axis, which is where
        // a scheme laid round them has nowhere to go.
        let picks: Vec<u32> = seed_colours()
            .into_iter()
            .chain([0x00FF40FF, 0x3366CCFF, 0x101010FF, 0xF4F4F0FF])
            .collect();
        for slot in SeedSlot::ALL {
            // Two, three and four: the counts the carousel is drawn at. One
            // colour has no carousel -- see `suggestions_for` for why a row
            // of chips holding the pick would be one chip repeated -- and its
            // row offers other colours to pick instead.
            for count in 2..=4usize {
                let held = if slot.chosen_at(count) { slot } else { SeedSlot::Primary };
                for dark in [true, false] {
                    for pick in picks.iter().copied() {
                        let offered = all_suggestions_for(count, slot, pick, dark, &own, Schemes::RoundThePick);
                        assert!(!offered.is_empty(), "{slot:?} {count} {pick:08X}: no chips at all");
                        for offer in &offered {
                            assert_eq!(
                                offer.colors[held.index()],
                                pick | 0xFF,
                                "{slot:?} at {count} colours, dark={dark}, {pick:08X}: {} moved the pick",
                                offer.label
                            );
                        }
                    }
                }
            }
        }
    }

    /// The role rule round an accent seed, on the harmony it reads plainest
    /// in. Complementary lays one companion on the seed's own hue and one
    /// across from it: with the seed as the secondary, the quiet accent
    /// beside the primary, the primary is the one on its own hue and the
    /// tertiary the one across; with the seed as the tertiary, the contrast
    /// accent across from the primary, the primary is the one across.
    #[test]
    fn an_accent_seed_takes_its_slot_and_the_primary_stands_where_the_role_says() {
        let seed = hsl_to_rgb(200.0, 0.8, 0.5);
        let hue = |c: u32| rgb_to_hsl(c).0;
        let sec = suggestions_from(SeedSlot::Secondary, seed);
        let plain = sec.iter().find(|s| s.harmony == Some(Harmony::Complementary) && s.mood.is_none()).unwrap();
        assert!(apart(hue(plain.colors[0]), 200.0) < 3.0, "the secondary's primary is not beside it: {:08X}", plain.colors[0]);
        assert!(apart(hue(plain.colors[2]), 20.0) < 3.0, "the secondary's tertiary is not across: {:08X}", plain.colors[2]);
        let tert = suggestions_from(SeedSlot::Tertiary, seed);
        let plain = tert.iter().find(|s| s.harmony == Some(Harmony::Complementary) && s.mood.is_none()).unwrap();
        assert!(apart(hue(plain.colors[0]), 20.0) < 3.0, "the tertiary's primary is not across from it: {:08X}", plain.colors[0]);
        assert!(apart(hue(plain.colors[1]), 200.0) < 3.0, "the tertiary's secondary: {:08X}", plain.colors[1]);
        // Triadic is a tie either way, and keeps the harmony's order.
        let triad = sec.iter().find(|s| s.harmony == Some(Harmony::Triadic) && s.mood.is_none()).unwrap();
        assert!(apart(hue(triad.colors[0]), 320.0) < 3.0, "{:08X}", triad.colors[0]);
        assert!(apart(hue(triad.colors[2]), 80.0) < 3.0, "{:08X}", triad.colors[2]);
        // A mood moves the other three and never the seed.
        let muted = sec.iter().find(|s| s.harmony == Some(Harmony::Triadic) && s.mood == Some(Mood::Muted)).unwrap();
        assert_eq!(muted.colors[1], seed);
        assert!(rgb_to_hsl(muted.colors[0]).1 < rgb_to_hsl(triad.colors[0]).1 - 0.2, "the mood left the primary as it was");
    }

    /// A surface seed is the page, and the accents are laid where the
    /// background rule, run forwards from them, would have put that page:
    /// every plain harmony's own rule gives the seed's hue back. They stand
    /// at the house primary's luminance, so they read on the page as the
    /// house colour does, and a grey surface is dressed in the house colour's
    /// harmonies.
    ///
    /// WHICH house primary is the seed's own business and not the lightness
    /// slider's: a dark page borrows the dark theme's, a light page the light
    /// theme's. Seen failing the other way round, where a row grown from the
    /// same dark page was two different rows on the two sides of the slider's
    /// middle.
    #[test]
    fn a_surface_seed_is_the_page_the_accents_were_laid_for() {
        let hue = |c: u32| rgb_to_hsl(c).0;
        let house_for = |page: u32| roles_for(scheme_at_lightness(lstar_of(luminance(page | 0xFF)))).primary.base;
        // Pages at both ends of the axis, so both house primaries are asked
        // for.
        for light in [0.2, 0.9] {
            for step in 0..12 {
                let surface = hsl_to_rgb(step as f64 * 30.0 + 7.0, 0.5, light);
                let house = house_for(surface);
                let offered = suggestions_from(SeedSlot::Surface, surface);
                for harmony in Harmony::ALL {
                    let plain = offered.iter().find(|s| s.harmony == Some(harmony) && s.mood.is_none()).unwrap();
                    let [primary, secondary, tertiary, page] = plain.colors;
                    assert_eq!(page, surface);
                    // Single hue and analogous name one hue; the others the
                    // middle of a widest stretch the accents leave empty.
                    let wanted = hue(surface);
                    match harmony {
                        Harmony::Single | Harmony::Analogous => {
                            let forward = ground_hue(harmony, hue(primary), &[primary, secondary, tertiary]);
                            assert!(apart(forward, wanted) < 3.0, "{harmony:?} on {surface:08X}: the rule puts the page at {forward}");
                        }
                        _ => {
                            let mut hues: Vec<f64> = [primary, secondary, tertiary]
                                .iter()
                                .filter(|c| rgb_to_hsl(**c).1 >= HAS_HUE)
                                .map(|c| hue(*c).rem_euclid(360.0))
                                .collect();
                            hues.sort_by(|a, b| a.partial_cmp(b).unwrap());
                            let gaps: Vec<(f64, f64)> = (0..hues.len())
                                .map(|at| {
                                    let to = if at + 1 < hues.len() { hues[at + 1] } else { hues[0] + 360.0 };
                                    (to - hues[at], (hues[at] + (to - hues[at]) / 2.0).rem_euclid(360.0))
                                })
                                .collect();
                            let widest = gaps.iter().fold(0.0f64, |w, (g, _)| w.max(*g));
                            assert!(
                                gaps.iter().any(|(g, middle)| *g > widest - 3.0 && apart(*middle, wanted) < 3.0),
                                "{harmony:?} on {surface:08X}: the page is not the middle of a widest empty stretch, {gaps:?}"
                            );
                        }
                    }
                    assert!((luminance(primary) - luminance(house)).abs() < 0.01, "{harmony:?}: {primary:08X} is not as light as the house primary");
                }
            }
        }
        // A grey page has no hue to lay a harmony from, so it wears the house
        // colour's -- its OWN appearance's house colour.
        for scheme in [Scheme::Dark, Scheme::Light] {
            let house = roles_for(scheme).primary.base;
            let grey = suggestions_from(SeedSlot::Surface, house_page(scheme));
            let first = grey[0].colors[0];
            assert!(apart(hue(first), hue(house)) < 3.0 && rgb_to_hsl(first).1 > 0.3, "a grey surface lost the house colour: {first:08X}");
        }
    }

    /// A chip grown from another slot hands its primary to the favourite:
    /// the colour the person picked is its seed, still in its own slot, and
    /// a favourite left behind would be a primary nobody can see.
    #[test]
    fn a_chip_from_another_slot_makes_its_primary_the_favourite() {
        let base = BuilderParams { favourite: BLUE, ..BuilderParams::house(true) };
        let green = hsl_to_rgb(120.0, 0.7, 0.5);
        for slot in [SeedSlot::Secondary, SeedSlot::Tertiary, SeedSlot::Surface] {
            let chip = &suggestions_from(slot, green)[3];
            let on = chip.params(base);
            assert_eq!(on.favourite, chip.colors[0], "{slot:?}");
            assert_eq!(on.palette(), chip.colors, "{slot:?}");
            assert_eq!(slot.seed_of(&on), green, "{slot:?}: the seed is not where it was picked");
        }
        // A chip of the primary's OWN row hands over its primary too, and
        // that is the colour picked: no chip moves the seed any more, so the
        // two are the same colour and the favourite does not budge.
        for chip in suggestions(BLUE).iter() {
            assert_eq!(chip.colors[0], BLUE, "{}", chip.label);
            assert_eq!(chip.params(base).favourite, BLUE, "{}: a chip of the primary's row moved the colour picked", chip.label);
        }
        assert_eq!(SeedSlot::Primary.seed_of(&base), BLUE);
    }

    /// The readability sweep over the rows every other seed slot grows: the
    /// rule's chips (every other one, which is every harmony in turn), the
    /// first of the book's and a person's own, for seeds on three sides of
    /// the circle, a soft dark one, one out of the book and a grey, on both
    /// pages, at both ends of the page's lightness with none and all of the
    /// background colour. Every held pair meets its bar. Thinner than the
    /// primary's own sweep on purpose: every chip here goes through the same
    /// `build` that sweep holds to the bar, and what is new is only where the
    /// four colours come from.
    #[test]
    fn every_theme_grown_from_every_seed_slot_reads() {
        let own = vec![vec![0x3366CCFF, 0xE0A020FF, 0x20C080FF, 0x6A1B3AFF], vec![0x3366CCFF, 0x40D0D0FF]];
        let seeds = [
            hsl_to_rgb(0.0, 0.85, 0.5),
            hsl_to_rgb(120.0, 0.85, 0.5),
            hsl_to_rgb(240.0, 0.85, 0.5),
            hsl_to_rgb(75.0, 0.4, 0.3),
            COMBINATIONS.iter().find(|row| row.len() == 4).unwrap()[0] | 0xFF,
            0x808080FF,
            0x3366CCFF,
        ];
        let mut checked = 0;
        for slot in [SeedSlot::Secondary, SeedSlot::Tertiary, SeedSlot::Surface] {
            for dark in [true, false] {
                let ends: Vec<(f64, f64)> = slider_ends(dark).into_iter().filter(|(s, _)| *s != 0.5).collect();
                for seed in seeds {
                    let offered = all_suggestions_from(slot, seed, &own, Schemes::RoundThePick);
                    let rule = offered.iter().filter(|s| s.harmony.is_some()).step_by(2);
                    let lists = offered.iter().filter(|s| s.harmony.is_none()).take(4);
                    for suggestion in rule.chain(lists) {
                        for (saturation, lightness) in ends.iter().copied() {
                            let base = BuilderParams { saturation, lightness, ..BuilderParams::house(dark) };
                            let built = build(&suggestion.params(base));
                            assert!(
                                built.readability.holds(),
                                "{slot:?} {seed:08X} {} at {saturation}/{lightness}: {:#?}",
                                suggestion.label,
                                built.readability.failures
                            );
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert!(checked > 3 * 2 * 7 * 12 * 4, "{checked}");
    }

    /// A palette with four colours named outright, all of them far apart,
    /// at a count, on a page.
    fn counted(count: usize, dark: bool) -> BuilderParams {
        let four = [hsl_to_rgb(210.0, 0.75, 0.5), hsl_to_rgb(30.0, 0.8, 0.55), hsl_to_rgb(120.0, 0.6, 0.45), hsl_to_rgb(300.0, 0.6, 0.5)];
        BuilderParams { color_count: count, ..BuilderParams::house(dark).with_palette(four) }
    }

    fn is_grey(rgba: u32) -> bool {
        let [r, g, b] = [rgba >> 24, (rgba >> 16) & 0xFF, (rgba >> 8) & 0xFF];
        r == g && g == b
    }

    /// Four colours is the builder as it was: the same chips for every
    /// slot, the same palette, and nothing derived. The digest and the house
    /// tests hold the rest of it.
    #[test]
    fn four_colours_is_the_builder_as_it_always_was() {
        let own = vec![vec![0x3366CCFF, 0xE0A020FF, 0x20C080FF, 0x6A1B3AFF], vec![0x3366CCFF, 0x40D0D0FF]];
        for dark in [true, false] {
            assert_eq!(BuilderParams::house(dark).color_count, 4);
            for slot in SeedSlot::ALL {
                for seed in [BLUE, 0x808080FF, COMBINATIONS[130][1] | 0xFF] {
                    assert_eq!(all_suggestions_for(4, slot, seed, dark, &own, Schemes::RoundThePick), all_suggestions_from(slot, seed, &own, Schemes::RoundThePick), "{slot:?} {seed:08X}");
                }
            }
            let params = counted(4, dark);
            assert_eq!(params.palette(), params.chosen_palette());
            assert!(!palette_moved(&BuilderParams::house(dark)));
        }
    }

    /// One colour: the page is a grey at every setting of the saturation --
    /// no hue in the page, the panel ground or any rung stepped off them --
    /// and the saturation changes nothing at all, while the lightness still
    /// carries the page from dark to light.
    ///
    /// Seen failing with the surface left chosen at one, where the page wore
    /// the fourth colour's hue as far as the saturation said.
    ///
    /// The colour is one that stands off the whole of its appearance's half
    /// -- pale for a dark page, deep for a light one -- so that nothing here
    /// is about the page moving out of an accent's way. What the lightness
    /// does to a page it is free to move is the question.
    #[test]
    fn one_colour_is_a_grey_page_at_any_saturation_and_the_lightness_still_moves_it() {
        for dark in [true, false] {
            let lightnesses = if dark { [0.05, 0.3, 0.5] } else { [0.55, 0.8, 1.0] };
            let clear = hsl_to_rgb(210.0, 0.75, if dark { 0.80 } else { 0.22 });
            let mut pages = Vec::new();
            for lightness in lightnesses {
                let at = |saturation: f64| {
                    let mut params = BuilderParams { saturation, lightness, ..counted(1, dark) };
                    if let Some(seeds) = params.seeds.as_mut() {
                        seeds.primary = clear;
                    }
                    params.favourite = clear;
                    build(&params)
                };
                let full = at(1.0);
                for key in ["color_bg_app", "color_fg_app", "color_surface", "color_surface_dim", "color_surface_bright", "color_surface_container"] {
                    let rgba = full.color(key).unwrap_or_else(|| panic!("{key} not built"));
                    assert!(is_grey(rgba), "dark={dark} at {lightness}: {key} is {rgba:08X}, not a grey");
                }
                for saturation in [0.0, 0.5] {
                    let other = at(saturation);
                    assert_eq!(other.colors, full.colors, "dark={dark} at {lightness}: the saturation at {saturation} moved a colour");
                    assert_eq!(other.overrides, full.overrides, "dark={dark} at {lightness}: the saturation at {saturation} moved a pin");
                }
                pages.push(luminance(full.color("color_bg_app").unwrap()));
            }
            assert!(pages[0] < pages[1] && pages[1] < pages[2], "dark={dark}: the lightness did not move the page: {pages:?}");
        }
    }

    /// Under four colours the ones not chosen are the primary's own hue at
    /// another lightness: a family of the built theme grown from each shares
    /// the primary's hue and stands off its base, and at two and one the
    /// secondary and the tertiary stand off each other too, so a tick is not
    /// drawn in the colour of the ground it is on.
    #[test]
    fn the_derived_families_are_the_primarys_hue_a_step_away() {
        let hue = |c: u32| rgb_to_hsl(c | 0xFF).0;
        for dark in [true, false] {
            for step in 0..12 {
                let primary = hsl_to_rgb(step as f64 * 30.0 + 5.0, 0.75, if dark { 0.6 } else { 0.4 });
                for count in [1, 2, 3] {
                    let mut params = counted(count, dark);
                    if let Some(seeds) = params.seeds.as_mut() {
                        seeds.primary = primary;
                    }
                    let built = build(&params);
                    let roles = built.roles;
                    let what = format!("{primary:08X} at {count} dark={dark}");
                    let mut derived = vec![("tertiary", roles.tertiary.base)];
                    if count <= 2 {
                        derived.push(("secondary", roles.secondary.base));
                    }
                    for (name, base) in &derived {
                        assert!(apart(hue(*base), hue(roles.primary.base)) < 6.0, "{what}: the {name} {base:08X} is not the primary's hue");
                        assert!(
                            contrast_of(*base, roles.primary.base) > 1.3,
                            "{what}: the {name} {base:08X} is the primary {:08X} again",
                            roles.primary.base
                        );
                    }
                    if count <= 2 {
                        assert!(contrast_of(roles.secondary.base, roles.tertiary.base) > 1.3, "{what}: the secondary {:08X} and the tertiary {:08X} are one colour ({:08X?})", roles.secondary.base, roles.tertiary.base, params.palette());
                    }
                    if count == 3 {
                        assert_eq!(params.palette()[1], params.chosen_palette()[1], "{what}: the secondary is chosen at three");
                    }
                }
            }
        }
    }

    /// What a lower count hides is still chosen under it, and comes back
    /// whole when the count goes up again -- through the settings, and
    /// through a chip of the lower count tried on meanwhile.
    ///
    /// Seen failing with a chip naming its derived colours as seeds, where a
    /// person who tried a two-colour chip lost their own secondary and
    /// tertiary to it.
    #[test]
    fn what_a_lower_count_hides_comes_back_when_it_goes_up() {
        for dark in [true, false] {
            let four = counted(4, dark);
            let mine = four.chosen_palette();
            for count in [1, 2, 3] {
                let low = BuilderParams { color_count: count, ..four };
                assert_ne!(low.palette(), mine, "{count}: nothing was derived");
                assert_eq!(low.chosen_palette(), mine, "{count}: the chosen four moved");
                assert_eq!(BuilderParams { color_count: 4, ..low }.palette(), mine, "{count}: the four did not come back");
                let chip = all_suggestions_for(count, SeedSlot::Primary, four.favourite, dark, &[], Schemes::RoundThePick)[1].clone();
                let on = chip.params(low);
                assert_eq!(on.palette(), chip.colors, "{count}: the chip is not the palette it builds");
                assert!(chip.worn_by(&on), "{count}: the chip is not worn by its own settings");
                let back = BuilderParams { color_count: 4, ..on }.palette();
                for slot in SeedSlot::ALL.into_iter().filter(|slot| !slot.chosen_at(count)) {
                    assert_eq!(back[slot.index()], mine[slot.index()] | 0xFF, "{count}: the {slot:?} the chip hid did not come back");
                }
            }
        }
    }

    /// Which slots each count chooses, and a seed on one it does not grows
    /// the primary's row.
    #[test]
    fn a_count_chooses_its_slots_and_a_derived_one_is_no_seed() {
        let names = |count| SeedSlot::chosen(count);
        assert_eq!(names(4), SeedSlot::ALL.to_vec());
        assert_eq!(names(3), [SeedSlot::Primary, SeedSlot::Secondary, SeedSlot::Surface]);
        assert_eq!(names(2), [SeedSlot::Primary, SeedSlot::Surface]);
        assert_eq!(names(1), [SeedSlot::Primary]);
        let params = counted(2, true);
        assert_eq!(SeedSlot::Tertiary.seed_of(&params), SeedSlot::Primary.seed_of(&params));
        assert_eq!(SeedSlot::Surface.seed_of(&params), params.palette()[3] | 0xFF);
        assert_eq!(
            all_suggestions_for(2, SeedSlot::Secondary, BLUE, true, &[], Schemes::RoundThePick),
            all_suggestions_for(2, SeedSlot::Primary, BLUE, true, &[], Schemes::RoundThePick)
        );
    }

    /// A chip shows as many squares as the palette has colours, and every
    /// chip, whatever its source, is grown for the count it was asked for.
    #[test]
    fn a_chip_shows_as_many_squares_as_there_are_colours() {
        let own = vec![vec![0x3366CCFF, 0xE0A020FF, 0x20C080FF, 0x6A1B3AFF], vec![0x3366CCFF, 0x40D0D0FF], vec![0x3366CCFF]];
        for count in COLOR_COUNTS {
            for slot in SeedSlot::chosen(count) {
                for dark in [true, false] {
                    for seed in [BLUE, 0x3366CCFF, PAIRS[4][0] | 0xFF, 0x808080FF] {
                        let offered = all_suggestions_for(count, slot, seed, dark, &own, Schemes::RoundThePick);
                        // A grey has no hue for a harmony to turn, and its
                        // chips collapse into a handful.
                        let least = if rgb_to_hsl(seed).1 < HAS_HUE { 1 } else { 4 };
                        assert!(offered.len() >= least, "{count} {slot:?} {seed:08X}: {} chips", offered.len());
                        for offer in &offered {
                            assert_eq!(offer.color_count, count);
                            assert_eq!(offer.shown().len(), count, "{count}: {} shows {:?}", offer.label, offer.shown());
                            let seeds = offer.seeds;
                            assert_eq!(offer.colors, [seeds.primary, seeds.secondary, seeds.tertiary, seeds.background]);
                            assert_eq!(offer.colors, derived_palette(offer.colors, count, dark), "{count}: {} is not derived", offer.label);
                            if slot != SeedSlot::Primary {
                                assert_eq!(offer.colors[slot.index()], seed | 0xFF, "{count} {slot:?}: {} moved the seed", offer.label);
                            }
                        }
                    }
                }
            }
        }
    }

    /// One colour's chips are single colours: the pick itself, then its
    /// three moods, then the book's own colours nearest the pick, nearest
    /// first, each alone as the primary on a grey.
    #[test]
    fn one_colours_chips_are_the_pick_its_moods_and_the_books_colours() {
        for dark in [true, false] {
            let seed = hsl_to_rgb(20.0, 0.8, 0.5);
            let offered = all_suggestions_for(1, SeedSlot::Primary, seed, dark, &[], Schemes::RoundThePick);
            // The book's colours lead the row and the rule's own chips come
            // after them, so the pick and its moods are looked for among the
            // rule's.
            let rule: Vec<&Suggestion> = offered.iter().filter(|offer| kind_of(offer) == 2).collect();
            let firsts: Vec<(u32, Option<Mood>)> = rule[..4].iter().map(|s| (s.colors[0], s.mood)).collect();
            assert_eq!(
                firsts,
                [(seed, None), (in_mood(seed, Some(Mood::Muted)), Some(Mood::Muted)), (in_mood(seed, Some(Mood::Pastel)), Some(Mood::Pastel)), (in_mood(seed, Some(Mood::Deep)), Some(Mood::Deep))]
            );
            assert_eq!(rule[0].label, PLAIN_LABEL);
            let book: Vec<&Suggestion> = offered.iter().filter(|s| s.label.starts_with(BOOK_COLOR_LABEL)).collect();
            assert!(book.len() >= 20, "{} of the book's colours", book.len());
            let dictionary = book_colors();
            for pair in book.windows(2) {
                assert!(color_distance(seed, pair[0].colors[0]) <= color_distance(seed, pair[1].colors[0]) + 1e-9, "not nearest first");
            }
            for offer in &offered {
                assert!(is_grey(offer.colors[3]), "{}: the page of a one-colour chip is {:08X}", offer.label, offer.colors[3]);
                if offer.label.starts_with(BOOK_COLOR_LABEL) {
                    assert!(dictionary.contains(&offer.colors[0]), "{} is not one of the book's colours", offer.label);
                }
            }
        }
        // The dictionary is every colour the combinations are made of, once.
        let dictionary = book_colors();
        assert_eq!(dictionary.len(), 159);
        assert!(PAIRS.iter().chain(COMBINATIONS.iter()).all(|row| row.iter().all(|c| dictionary.contains(c))));
    }

    /// Two colours bring the book's pairs back, as an accent and a page, and
    /// three its threes: each under the number it carries in the book, the
    /// pairs one to a hundred and twenty and the threes the next hundred and
    /// twenty. Four is the threes and fours as it always was.
    #[test]
    fn two_colours_offer_the_books_pairs_and_three_its_threes() {
        let numbers = |offered: &[Suggestion]| -> Vec<usize> {
            offered
                .iter()
                .filter_map(|s| s.label.strip_prefix(&format!("{COMBINATION_LABEL} ")))
                .map(|n| n.parse().unwrap())
                .collect()
        };
        let mut pairs_seen = 0;
        for dark in [true, false] {
            for at in [0, 17, 64, 119] {
                let seed = PAIRS[at][0] | 0xFF;
                let two = all_suggestions_for(2, SeedSlot::Primary, seed, dark, &[], Schemes::RoundThePick);
                let found = numbers(&two);
                assert!(found.iter().all(|n| (1..=120).contains(n)), "{found:?}");
                pairs_seen += found.len();
                // The pair of the seed's own colour is on the strip, or a
                // chip the same colours is, which is the one a strip keeps:
                // the accent, and the pair's other colour as the page --
                // exactly as the book wrote it, at its own lightness and not
                // re-lit for whichever appearance happens to be in force.
                let own = scheme_for(2, SeedSlot::Primary, seed, dark, PAIRS[at], pair_label(at)).unwrap();
                assert_eq!(own.colors[0], seed);
                assert_eq!(own.colors[3], PAIRS[at][1] | 0xFF);
                assert!(two.iter().any(|s| the_same_palette(s, &own)), "pair {} is not offered for its own colour: {found:?}", at + 1);
            }
            let seed = COMBINATIONS[3][0] | 0xFF;
            let three = numbers(&all_suggestions_for(3, SeedSlot::Primary, seed, dark, &[], Schemes::RoundThePick));
            assert!(!three.is_empty() && three.iter().all(|n| (121..=240).contains(n)), "{three:?}");
        }
        assert!(pairs_seen > 8, "{pairs_seen}");
    }

    /// The readability sweep, for every count under four: the rule's chips,
    /// the book's and a person's own, grown from every slot a count chooses,
    /// for hues round the circle, a soft dark one, a colour of the book's and
    /// a grey, on both pages at both ends of the lightness, with none and all
    /// of the saturation -- and a palette named by hand at each count. Every
    /// held pair meets its bar, the derived colours' included.
    #[test]
    fn every_theme_of_fewer_colours_reads() {
        let own = vec![vec![0x3366CCFF, 0xE0A020FF, 0x20C080FF, 0x6A1B3AFF], vec![0x3366CCFF, 0x40D0D0FF]];
        let mut seeds: Vec<u32> = (0..6).map(|step| hsl_to_rgb(step as f64 * 60.0 + 10.0, 0.85, 0.5)).collect();
        seeds.extend([hsl_to_rgb(75.0, 0.4, 0.3), PAIRS[9][0] | 0xFF, COMBINATIONS[5][0] | 0xFF, 0x808080FF, 0xFFFFFFFF, 0x000000FF]);
        let mut checked = 0;
        for count in [1, 2, 3] {
            for dark in [true, false] {
                let ends: Vec<(f64, f64)> = slider_ends(dark).into_iter().filter(|(s, _)| *s != 0.5).collect();
                for (saturation, lightness) in ends.iter().copied() {
                    let base = BuilderParams { saturation, lightness, ..counted(count, dark) };
                    let built = build(&base);
                    assert!(built.readability.holds(), "by hand at {count} {saturation}/{lightness}: {:#?}", built.readability.failures);
                }
                for slot in SeedSlot::chosen(count) {
                    for seed in seeds.iter().copied() {
                        let offered = all_suggestions_for(count, slot, seed, dark, &own, Schemes::RoundThePick);
                        let rule = offered.iter().filter(|s| s.harmony.is_some()).step_by(2);
                        let lists = offered.iter().filter(|s| s.harmony.is_none()).step_by(3).take(4);
                        for suggestion in rule.chain(lists) {
                            for (saturation, lightness) in ends.iter().copied() {
                                let base = BuilderParams { saturation, lightness, color_count: count, ..BuilderParams::house(dark) };
                                let built = build(&suggestion.params(base));
                                assert!(
                                    built.readability.holds(),
                                    "{count} {slot:?} {seed:08X} {} at {saturation}/{lightness}: {:#?}",
                                    suggestion.label,
                                    built.readability.failures
                                );
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 1000, "{checked}");
    }
