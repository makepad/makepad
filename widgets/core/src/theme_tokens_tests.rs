    use super::*;

    /// The table is a second copy of what the theme files say, and a second
    /// copy is only safe while something fails when the first one moves.
    /// The ground error and warning text is drawn on is not the rule's; it
    /// is whatever the theme files keep those two names pointing at.
    #[test]
    fn error_and_warning_are_the_older_colours() {
        for scheme in [Scheme::Dark, Scheme::Light, Scheme::Skeleton] {
            let src = scheme.source();
            let has = |line: &str| src.lines().any(|l| l.trim() == line);
            assert!(has("color_high: #C00") || has("color_high: #xCC0000FF"), "{}", scheme.theme_name());
            assert!(has("color_mid: #FA0") || has("color_mid: #xFFAA00FF"), "{}", scheme.theme_name());
            assert!(has("color_error: theme.color_high") || has("color_error: #xCC0000FF"), "{}", scheme.theme_name());
            assert!(has("color_warning: theme.color_mid") || has("color_warning: #xFFAA00FF"), "{}", scheme.theme_name());
        }
        assert_eq!((KEPT_ERROR, KEPT_WARNING), (0xCC0000FF, 0xFFAA00FF));
    }

    /// The ground a family's text really sits on, which for two of them is
    /// not the family's own base.
    fn ground_of(key: &str, base: u32) -> u32 {
        match key {
            "color_on_error" => KEPT_ERROR,
            "color_on_warning" => KEPT_WARNING,
            _ => base,
        }
    }

    fn unreadable(roles: &ColorRoles) -> Vec<String> {
        let entries = roles.entries();
        let mut out = Vec::new();
        for quad in entries.chunks(4).take(7) {
            let [(_, base), (on_key, on_base), (_, container), (on_c_key, on_container)] = [quad[0], quad[1], quad[2], quad[3]];
            for (key, ink, ground) in [(on_key, on_base, ground_of(on_key, base)), (on_c_key, on_container, container)] {
                let ratio = contrast(ink, ground);
                if ratio < READABLE {
                    out.push(format!("{key} {ink:08X} on {ground:08X} is {ratio:.2}:1"));
                }
            }
        }
        out
    }

    /// White on the warning colour stood at 1.9:1 in every light theme and
    /// the dark theme's error ink at 2.6:1, and the test that pinned those
    /// values compared them only to the rule that made them.
    #[test]
    fn everything_drawn_on_an_accent_reads() {
        for scheme in [Scheme::Dark, Scheme::Light, Scheme::Skeleton] {
            let bad = unreadable(&roles_for(scheme));
            assert!(bad.is_empty(), "{}: {bad:#?}", scheme.theme_name());
        }
    }

    /// A style sheet's accent is a hue nobody chose with this rule in mind,
    /// so the rule has to hold all the way round, not at the house seed.
    #[test]
    fn it_reads_whatever_hue_the_accent_is() {
        for scheme in [Scheme::Dark, Scheme::Light] {
            for step in 0..36 {
                let seed = SeedColors { primary: hsl_to_rgb(step as f64 * 10.0, 0.85, 0.5), ..SeedColors::HOUSE };
                let bad = unreadable(&roles_from_seed(&seed, scheme));
                assert!(bad.is_empty(), "{} at hue {}: {bad:#?}", scheme.theme_name(), step * 10);
            }
            // And a sheet whose accent is no hue at all.
            for grey in [0x000000FFu32, 0x808080FF, 0xFFFFFFFF] {
                let bad = unreadable(&roles_from_seed(&SeedColors { primary: grey, ..SeedColors::HOUSE }, scheme));
                assert!(bad.is_empty(), "{} at grey {grey:08X}: {bad:#?}", scheme.theme_name());
            }
        }
    }

    #[test]
    fn an_accent_with_no_colour_grows_a_family_with_none() {
        let grey = |rgba: u32| { let (r, g, b) = ((rgba >> 24) & 0xFF, (rgba >> 16) & 0xFF, (rgba >> 8) & 0xFF); r == g && g == b };
        for seed in [0x000000FFu32, 0x808080FF, 0xFFFFFFFF] {
            for scheme in [Scheme::Dark, Scheme::Light] {
                let roles = roles_from_seed(&SeedColors { primary: seed, ..SeedColors::HOUSE }, scheme);
                for (key, rgba) in roles.entries() {
                    if ["primary", "secondary", "tertiary"].iter().any(|f| key.contains(f)) {
                        assert!(grey(rgba), "{key} grown from {seed:08X} came out {rgba:08X}, which has a colour in it");
                    }
                }
                // Red still means an error, whatever the accent is.
                assert!(!grey(roles.entries()[14].1), "the error container keeps its red");
            }
        }
        // The house seed is unchanged by any of this.
        assert_eq!(roles_for(Scheme::Light).entries()[0].1, 0xA53D27FF);
    }

    #[test]
    fn the_rule_keeps_its_own_choice_where_that_reads() {
        // A red: white reads on it, so white stays.
        assert_eq!(readable_on(0xA53D27FF, WHITE, 0x32120CFF), WHITE);
        // An amber: white does not, and the ink does.
        assert_eq!(readable_on(0xFFAA00FF, WHITE, 0x392905FF), 0x392905FF);
        // A mid grey that neither end reads on falls to black or white.
        assert_eq!(readable_on(0x777777FF, 0x888888FF, 0x666666FF), BLACK);
    }

    #[test]
    fn the_derived_role_table_is_the_theme_files() {
        for (scheme, pick) in [(Scheme::Light, 0usize), (Scheme::Dark, 1usize)] {
            let source = scheme.source();
            for (role, light, dark) in DERIVED_ROLES {
                let want = if pick == 0 { light.expression() } else { dark.expression() };
                let line = format!("{role}: {want}");
                assert!(
                    source.lines().any(|l| l.trim() == line),
                    "{} theme: expected the line `{line}`",
                    scheme.theme_name()
                );
            }
        }
    }

    /// The value a generated script writes for a role.
    fn written(script: &str, key: &str) -> u32 {
        let line = script
            .lines()
            .find(|l| l.starts_with(&format!("mod.theme.{key} = ")))
            .unwrap_or_else(|| panic!("{key} not written:
{script}"));
        u32::from_str_radix(line.rsplit("#x").next().unwrap(), 16).unwrap()
    }

    fn a_sheet_in_beige_and_navy(key: &str) -> Option<u32> {
        match key {
            "color_bg_app" | "color_fg_app" => Some(0xD4D0C8FF),
            "color_text" => Some(0x000000FF),
            "color_ctrl_selected" => Some(0x000080FF),
            "color_opaque_d_1" => Some(0xB4B1AAFF),
            _ => None,
        }
    }

    #[test]
    fn a_sheet_moves_the_surfaces_and_grows_its_own_accent() {
        let sheet = "mod.theme = mod.themes.light
mod.theme.color_bg_app = #d4d0c8
";
        let script = sheet_roles_script(sheet, &mut a_sheet_in_beige_and_navy);
        // The surface is the ground the sheet set, not the one it replaced.
        assert!(script.contains("mod.theme.color_surface = #xD4D0C8FF
"), "{script}");
        assert!(script.contains("mod.theme.color_on_surface = #x000000FF
"), "{script}");
        // The whole ladder follows the sheet, because it is written against
        // `color_fg_app`, which a sheet sets: it used to alias the opaque
        // ladder, which no sheet sets, so every rung above a sheet's own
        // surfaces kept the base theme's greys.
        assert!(script.contains("mod.theme.color_surface_bright = "), "{script}");
        // A token the sheet left unanswerable is still left alone rather
        // than written as nothing.
        assert!(!script.contains("color_inverse_surface"), "{script}");
        // The accent is grown from the sheet's navy: blue, where the house
        // accent is an orange red.
        let value = |key: &str| written(&script, key);
        let (hue, _, _) = rgb_to_hsl(value("color_primary"));
        assert!((220.0..=260.0).contains(&hue), "primary hue {hue} should be the sheet's blue");
        let (house_hue, _, _) = rgb_to_hsl(roles_for(Scheme::Light).entries()[0].1);
        assert!((house_hue - hue).abs() > 100.0, "and nowhere near the house accent at {house_hue}");
        // What is drawn on it is settled by the same rule, and reads.
        let (_, _, on) = rgb_to_hsl(value("color_on_primary"));
        let (_, _, base) = rgb_to_hsl(value("color_primary"));
        assert!((on - base).abs() > 0.4, "text on the accent has to stand off it: {on} on {base}");
        // Red is an error under every style.
        assert!(!script.contains("color_error"), "{script}");
        assert!(!script.contains("color_success"), "{script}");
    }

    #[test]
    fn what_is_drawn_on_a_status_colour_is_asked_of_the_sheets_own() {
        // The light theme's black, on the darker green a sheet brought.
        let mut read = |key: &str| match key {
            "color_success" => Some(0x2F7D4BFF),
            "color_on_success" => Some(0x000000FF),
            // One that already reads is not rewritten.
            "color_error" => Some(0xCC0000FF),
            "color_on_error" => Some(0xFFFFFFFF),
            _ => None,
        };
        let script = sheet_roles_script("mod.theme = mod.themes.light
", &mut read);
        assert!(script.contains("mod.theme.color_on_success = #xFFFFFFFF
"), "{script}");
        assert!(!script.contains("color_on_error"), "{script}");
        assert!(contrast(0xFFFFFFFF, 0x2F7D4BFF) >= READABLE && contrast(0x000000FF, 0x2F7D4BFF) < READABLE);
    }

    #[test]
    fn a_role_the_sheet_names_is_the_sheets_to_decide() {
        let sheet = "mod.theme = mod.themes.light
mod.theme.color_primary = #ff0000
mod.theme.color_surface=#123456
";
        let script = sheet_roles_script(sheet, &mut a_sheet_in_beige_and_navy);
        assert!(!script.contains("mod.theme.color_primary ="), "{script}");
        assert!(!script.contains("mod.theme.color_surface ="), "{script}");
        // Its neighbours are still grown, and a longer name that merely
        // starts the same way is not mistaken for the one the sheet set.
        assert!(script.contains("mod.theme.color_on_primary ="), "{script}");
        assert!(script.contains("mod.theme.color_primary_container ="), "{script}");
        assert!(script.contains("mod.theme.color_surface_container ="), "{script}");
    }

    #[test]
    fn a_dark_sheet_reads_the_dark_themes_sources() {
        let mut read = |key: &str| match key {
            "color_fg_app" => Some(0x202020FF),
            _ => None,
        };
        // The dark rule lifts the sheet's own foreground toward white and
        // the light rule takes it down toward black. Reading the wrong one
        // is how a dark sheet ended up wearing the light theme's greys.
        let dark = sheet_roles_script("mod.theme = mod.themes.dark
", &mut read);
        let light = sheet_roles_script("mod.theme = mod.themes.light
", &mut read);
        let rung = |script: &str| written(script, "color_surface_container_high");
        assert!(rung(&dark) > 0x202020FF, "{dark}");
        assert!(rung(&light) < 0x202020FF, "{light}");
    }

    /// The keys a theme file defines at its top level, which the equalizer
    /// needs too and so keeps.
    fn own_keys(source: &str) -> Vec<&str> {
        theme_keys(source)
    }

    /// Whether a key falls under one of the prefixes the token programme
    /// introduced: `radius_ elevation_ motion_ state_ type_ size_ space_[4-9]`
    /// and the `color_` roles.
    fn is_new_prefix(key: &str) -> bool {
        const PLAIN: &[&str] = &[
            "radius_", "elevation_", "material_", "motion_", "state_", "type_", "size_", "font_title_", "font_body_",
            "font_label_",
        ];
        if PLAIN.iter().any(|p| key.starts_with(p)) {
            return true;
        }
        if let Some(rest) = key.strip_prefix("font_size_") {
            return rest == "5" || rest == "6";
        }
        if let Some(rest) = key.strip_prefix("space_") {
            return rest.starts_with(|c: char| ('4'..='9').contains(&c));
        }
        if let Some(rest) = key.strip_prefix("color_") {
            const ROLES: &[&str] = &[
                "on_", "primary", "secondary", "tertiary", "error_", "warning_", "success", "info", "surface",
                "outline", "inverse", "scrim", "elevation", "material", "presence", "placeholder", "chart_",
            ];
            return ROLES.iter().any(|p| rest.starts_with(p));
        }
        false
    }

    fn literal_after(source: &str, name: &str) -> Option<String> {
        let needle = format!("\n        {name}: #x");
        let at = source.find(&needle)? + needle.len();
        Some(source[at..at + 8].to_string())
    }

    #[test]
    fn registry_names_are_unique() {
        for (i, a) in THEME_TOKENS.iter().enumerate() {
            assert!(THEME_TOKENS[..i].iter().all(|b| b.name != a.name), "{} registered twice", a.name);
        }
    }

    #[test]
    fn every_registered_token_is_defined_once_in_its_themes() {
        for scheme in Scheme::ALL {
            let source = scheme.source();
            for token in THEME_TOKENS.iter().filter(|t| t.themes.contains(&scheme)) {
                let needle = format!("\n        {}:", token.name);
                let n = source.matches(&needle).count();
                assert_eq!(n, 1, "{} defined {} times in {}", token.name, n, scheme.theme_name());
            }
        }
    }

    #[test]
    fn every_new_prefix_key_is_registered() {
        for scheme in Scheme::ALL {
            for key in own_keys(scheme.source()) {
                if !is_new_prefix(key) {
                    continue;
                }
                let spec = token_spec(key)
                    .unwrap_or_else(|| panic!("{key} in {} is not registered", scheme.theme_name()));
                assert!(
                    spec.themes.contains(&scheme),
                    "{key} is defined in {} but not registered for it",
                    scheme.theme_name()
                );
            }
        }
    }

    #[test]
    fn accent_role_literals_match_the_generator() {
        for scheme in Scheme::ALL {
            let source = scheme.source();
            for (name, rgba) in roles_for(scheme).entries() {
                if name == "color_error" || name == "color_warning" {
                    continue;
                }
                let found = literal_after(source, name)
                    .unwrap_or_else(|| panic!("{name} has no #x literal in {}", scheme.theme_name()));
                assert_eq!(found, format!("{rgba:08X}"), "{name} in {}", scheme.theme_name());
            }
        }
    }

    #[test]
    fn skeleton_ladder_literals_match_the_generator() {
        let source = Scheme::Skeleton.source();
        for (name, rgba) in skeleton_ladder() {
            let found = literal_after(source, name).unwrap_or_else(|| panic!("{name} has no #x literal"));
            assert_eq!(found, format!("{rgba:08X}"), "{name}");
        }
    }

    #[test]
    fn seed_hue_is_the_house_orange() {
        assert!((seed_hue() - 10.606).abs() < 0.01, "{}", seed_hue());
        assert_eq!(hsl_to_rgb(0.0, 0.0, 0.35), 0x595959FF);
        assert_eq!(rgb_to_hsl(0x0000FFFF).0, 240.0);
    }

    #[test]
    fn theme_module_script_renders_a_known_sample() {
        let overrides = [
            ("color_primary".to_string(), TokenValue::Color(0xFF5C39FF)),
            ("radius_m".to_string(), TokenValue::Num(6.0)),
            ("motion_ease_standard".to_string(), TokenValue::Raw("Ease.Linear".to_string())),
        ];
        assert_eq!(
            theme_module_script("mine", "dark", &overrides),
            "mod.themes.mine = mod.themes.dark{ color_primary: #xFF5C39FF radius_m: 6.0 motion_ease_standard: Ease.Linear }\nmod.theme = mod.themes.mine\ntrue\n"
        );
    }

    /// The line before the `true` is the assignment that wears the theme, and
    /// the VM drops the last statement of a body it parsed from text, so the
    /// script ends on something it can afford to lose.
    ///
    /// Driven the way the panel drives a saved theme -- one `vm.eval` of the
    /// text, nothing added to it -- because that is the caller the terminator
    /// was missing for. The second half runs the same script with the
    /// terminator taken off again: it goes in without an error, files its
    /// theme and wears it too, because the parser now stores a field
    /// assignment that ends the source (it once dropped it, which is why the
    /// `true` exists).
    #[test]
    fn a_theme_module_script_wears_the_theme_it_builds() {
        use crate::makepad_platform::Cx;
        const WORN: u32 = 0x1B2B3B4B;
        const UNWORN: u32 = 0x5C6C7C8C;

        fn run(vm: &mut ScriptVm, name: &str, code: &str) {
            vm.capture_errors();
            vm.eval(ScriptMod::new(&crate::widgets_dir(), &format!("theme_tokens_test_{name}"), &format!("{name}.splash"), 0, 0, &code, &[]));
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{name}: {errors:?}");
        }
        fn worn_page(vm: &mut ScriptVm) -> Option<u32> {
            let theme = vm.module(LiveId::from_str("theme"));
            vm.value(theme, LiveId::from_str("color_bg_app")).as_color()
        }
        fn filed_page(vm: &mut ScriptVm, name: &str) -> Option<u32> {
            let themes = vm.module(LiveId::from_str("themes"));
            let one = vm.value(themes, LiveId::from_str(name)).as_object()?;
            vm.value(one, LiveId::from_str("color_bg_app")).as_color()
        }
        let page = |rgba| vec![("color_bg_app".to_string(), TokenValue::Color(rgba))];

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let script = theme_module_script("worn", "light", &page(WORN));
            run(vm, "worn", &script);
            assert_eq!(worn_page(vm), Some(WORN), "the theme was pinned and never put on:\n{script}");

            let stripped = theme_module_script("unworn", "light", &page(UNWORN));
            let stripped = stripped.strip_suffix("true\n").expect("the terminator is what this is about");
            run(vm, "unworn", stripped);
            assert_eq!(filed_page(vm, "unworn"), Some(UNWORN), "the derived theme was never built at all");
            // Since 61de4a8d52 the parser stores a field assignment that ends
            // the source, so the script wears its theme with or without the
            // `true`; the terminator is kept because every script writer and
            // its tests still end on it.
            assert_eq!(
                worn_page(vm),
                Some(UNWORN),
                "a script ending on the assignment that wears the theme must wear it"
            );
        });
    }

    #[test]
    fn theme_source_with_globals_substitutes_only_the_globals() {
        let globals = [
            ("space_factor".to_string(), TokenValue::Num(8.0)),
            ("color_tint".to_string(), TokenValue::Color(0x00FF00FF)),
            ("color_bg_app".to_string(), TokenValue::Color(0x101010FF)),
        ];
        let out = theme_source_with_globals("mine", Scheme::Dark.source(), &globals);
        assert!(out.contains("    mod.themes.mine = {\n"));
        assert!(!out.contains("mod.themes.dark"));
        assert!(out.contains("\n        space_factor: 8.0\n"));
        assert!(out.contains("\n        color_tint: #x00FF00FF\n"));
        assert!(out.contains("\n        color_bg_app: #x101010FF\n        color_fg_app: mix(\n"));
        assert!(out.contains("\n        space_2: 1.0 * theme.space_factor\n"));
        assert!(out.contains("\n        font_label: TextStyle{\n"));
        assert_eq!(out.lines().count(), Scheme::Dark.source().lines().count() - 3);
    }

    #[test]
    fn a_rederived_script_is_the_theme_under_its_own_name_and_ends_in_true() {
        let globals = [("space_factor".to_string(), TokenValue::Raw("12.0".to_string()))];
        let code = theme_rederived_script(Scheme::Dark, &globals);
        assert!(code.starts_with("    use mod.math.*\n"), "the use lines were lost");
        assert!(code.contains("\n    mod.themes.dark = {\n"), "the base was renamed");
        assert!(code.contains("\n        space_factor: 12.0\n"));
        assert!(!code.contains("script_mod!") && !code.contains("#[cfg(test)]"), "Rust leaked into the script");
        assert!(code.ends_with("    }\ntrue\n"), "the script does not end in the statement it can afford to lose");
    }

    #[test]
    fn export_theme_source_is_a_complete_theme_body() {
        let values = [
            ("font_size_base".to_string(), TokenValue::Num(11.0)),
            ("radius_m".to_string(), TokenValue::Num(6.0)),
            ("color_primary".to_string(), TokenValue::Color(0xA53D27FF)),
            ("font_body_m".to_string(), TokenValue::Raw("theme.font_regular{font_size: 11.0}".to_string())),
        ];
        let out = export_theme_source("mine", &values);
        for module in ["math", "pod", "text", "turtle", "res", "animator"] {
            assert!(out.contains(&format!("    use mod.{module}.*\n")));
        }
        assert!(out.contains("    mod.themes.mine = {\n        let theme = me\n"));
        let global = out.find("// GLOBAL PARAMETERS").unwrap();
        let dims = out.find("// DIMENSIONS").unwrap();
        let colors = out.find("// COLORS").unwrap();
        let fonts = out.find("// TYPOGRAPHY").unwrap();
        assert!(global < dims && dims < colors && colors < fonts);
        let base = out.find("        font_size_base: 11.0\n").unwrap();
        let radius = out.find("        radius_m: 6.0\n").unwrap();
        let primary = out.find("        color_primary: #xA53D27FF\n").unwrap();
        let body = out.find("        font_body_m: theme.font_regular{font_size: 11.0}\n").unwrap();
        assert!(global < base && base < dims);
        assert!(dims < radius && radius < colors);
        assert!(colors < primary && primary < fonts);
        assert!(fonts < body);
        assert!(out.ends_with("    }\n}\n"));
    }
