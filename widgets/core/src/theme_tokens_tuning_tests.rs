    use super::*;

    /// What `roles_for` returned, entry for entry, on the tree as it stood
    /// before the rule had a tuning, a harmony or a neutral: printed from
    /// that tree by a throwaway test and pasted here. The generator's own
    /// drift test compares it to the theme files, which would move with it
    /// if both were regenerated; this one compares it to the past.
    const BEFORE: [(Scheme, [u32; 29]); 3] = [
        (
            Scheme::Dark,
            [
                0xE6A294FF, 0x4A1C11FF, 0x6E372BFF, 0xF7DAD4FF, 0xD3C5A6FF, 0x3E331EFF, 0x5F533AFF, 0xEFE9DCFF,
                0x9CB1DEFF, 0x172645FF, 0x324367FF, 0xD8E1F3FF, 0xEC8D8DFF, 0xFFFFFFFF, 0x732626FF, 0xFAD1D1FF,
                0xF5D384FF, 0x553E07FF, 0x7A5F1FFF, 0xFDEFCEFF, 0x98E1B1FF, 0x154725FF, 0x2F6A43FF, 0xD6F5E0FF,
                0x8EBAEBFF, 0x0E2C4EFF, 0x274A72FF, 0xD2E4F9FF, 0xA53D27FF,
            ],
        ),
        (
            Scheme::Light,
            [
                0xA53D27FF, 0xFFFFFFFF, 0xF7DAD4FF, 0x32120CFF, 0x897243FF, 0xFFFFFFFF, 0xEFE9DCFF, 0x292214FF,
                0x335499FF, 0xFFFFFFFF, 0xD8E1F3FF, 0x0F192EFF, 0xAF1D1DFF, 0xFFFFFFFF, 0xFAD1D1FF, 0x350909FF,
                0xBD890FFF, 0x392905FF, 0xFDEFCEFF, 0x392905FF, 0x2E9E53FF, 0x000000FF, 0xD6F5E0FF, 0x0E2F19FF,
                0x1F61ADFF, 0xFFFFFFFF, 0xD2E4F9FF, 0x091D34FF, 0xE6A294FF,
            ],
        ),
        (
            Scheme::Skeleton,
            [
                0x595959FF, 0xFFFFFFFF, 0xCCCCCCFF, 0x1A1A1AFF, 0x595959FF, 0xFFFFFFFF, 0xCCCCCCFF, 0x1A1A1AFF,
                0x595959FF, 0xFFFFFFFF, 0xCCCCCCFF, 0x1A1A1AFF, 0x943838FF, 0xFFFFFFFF, 0xF2D9D9FF, 0x2C1111FF,
                0x947838FF, 0x000000FF, 0xF2EBD9FF, 0x2C2411FF, 0x389457FF, 0x000000FF, 0xD9F2E1FF, 0x112C1AFF,
                0x386394FF, 0xFFFFFFFF, 0xD9E5F2FF, 0x111E2CFF, 0xBBBBBBFF,
            ],
        ),
    ];

    /// Making the rule's constants into parameters is only free if the
    /// parameters' defaults ARE the constants. Every way into the rule that
    /// names no tuning is held to the old answer here, byte for byte: the
    /// house seed, the house seed spelled out, the favourite-colour
    /// constructor at the house colour, and both generators.
    #[test]
    fn the_house_roles_did_not_move() {
        for (scheme, before) in BEFORE {
            let name = scheme.theme_name();
            let want: Vec<u32> = before.to_vec();
            let got = |roles: ColorRoles| roles.entries().iter().map(|(_, rgba)| *rgba).collect::<Vec<u32>>();
            assert_eq!(got(roles_for(scheme)), want, "roles_for({name})");
            assert_eq!(got(roles_from_seed(&SeedColors::HOUSE, scheme)), want, "roles_from_seed({name})");
            assert_eq!(
                got(roles_from_seed_tuned(&SeedColors::HOUSE, scheme, &RoleTuning::default())),
                want,
                "the default tuning in {name}"
            );
            let favourite = SeedColors::from_favourite(0xFF5C39FF, Harmony::default());
            assert_eq!(favourite, SeedColors::HOUSE, "the house colour in the house harmony is the house seed");
            assert_eq!(got(roles_from_seed(&favourite, scheme)), want, "from_favourite in {name}");
            assert_eq!(got(BuiltinRoles.generate(&SeedColors::HOUSE, scheme, 1.0)), want, "BuiltinRoles in {name}");
            assert_eq!(
                got(TunedRoles::default().generate(&SeedColors::HOUSE, scheme, 1.0)),
                want,
                "TunedRoles at its default in {name}"
            );
            // The order the numbers above are in is the order of the keys.
            assert_eq!(roles_for(scheme).entries()[0].0, "color_primary");
            assert_eq!(roles_for(scheme).entries()[28].0, "color_inverse_primary");
        }
        // And the grounds: a seed that names no neutral asks for no tint.
        for scheme in Scheme::ALL {
            assert_eq!(ground_tint(&SeedColors::HOUSE, scheme), None);
        }
    }

    /// How far apart two hues are, the short way round.
    fn apart(a: f64, b: f64) -> f64 {
        let d = (a - b).rem_euclid(360.0);
        d.min(360.0 - d)
    }

    /// A harmony is two offsets, and the families have to land on them. Read
    /// off the colours that come out rather than off `offsets()`, which would
    /// be the table agreeing with itself. To within four degrees and no
    /// closer: the secondary keeps about a third of full saturation, so its
    /// channels are some forty steps apart and eight bits blur its hue by a
    /// degree or two. The nearest two harmonies differ by thirty.
    #[test]
    fn each_harmony_puts_its_hues_where_it_says() {
        let want: [(Harmony, f64, f64); 6] = [
            (Harmony::House, 30.0, -150.0),
            (Harmony::Single, 0.0, 0.0),
            (Harmony::Analogous, 30.0, -30.0),
            (Harmony::Complementary, 0.0, 180.0),
            (Harmony::Split, 150.0, -150.0),
            (Harmony::Triadic, 120.0, -120.0),
        ];
        assert_eq!(want.len(), Harmony::ALL.len(), "a harmony was added and not put to this test");
        for scheme in [Scheme::Dark, Scheme::Light] {
            for favourite_hue in [0.0, 47.0, 200.0, 333.0] {
                let favourite = hsl_to_rgb(favourite_hue, 0.9, 0.5);
                let first = rgb_to_hsl(favourite).0;
                for (harmony, second, third) in want {
                    let roles = roles_from_seed(&SeedColors::from_favourite(favourite, harmony), scheme);
                    let hue = |family: RoleFamily| rgb_to_hsl(family.base).0;
                    let at = format!("{harmony:?} from hue {favourite_hue} in {}", scheme.theme_name());
                    assert!(apart(hue(roles.primary), first) < 4.0, "{at}: primary at {}", hue(roles.primary));
                    assert!(
                        apart(hue(roles.secondary), first + second) < 4.0,
                        "{at}: secondary at {}, wanted {}",
                        hue(roles.secondary),
                        first + second
                    );
                    assert!(
                        apart(hue(roles.tertiary), first + third) < 4.0,
                        "{at}: tertiary at {}, wanted {}",
                        hue(roles.tertiary),
                        first + third
                    );
                }
            }
        }
    }

    /// A seed named outright is somebody's decision and a harmony is a
    /// default, so the seed wins -- as it won over the fixed rotation before
    /// there was a harmony to lose to.
    #[test]
    fn a_seed_named_outright_beats_the_harmony() {
        let green = hsl_to_rgb(120.0, 0.9, 0.5);
        let seed = SeedColors { secondary: Some(green), ..SeedColors::from_favourite(0xFF5C39FF, Harmony::Triadic) };
        let roles = roles_from_seed(&seed, Scheme::Light);
        assert!(apart(rgb_to_hsl(roles.secondary.base).0, 120.0) < 4.0);
        // The tertiary named nothing and still follows the triad.
        assert!(apart(rgb_to_hsl(roles.tertiary.base).0, seed_hue() - 120.0) < 4.0);
    }

    /// `brand` is the primary's saturation and the other two keep their
    /// shares of it; the intents do not move with it at all.
    #[test]
    fn brand_moves_the_brand_families_and_leaves_the_intents() {
        let house = roles_for(Scheme::Light);
        let sat = |rgba: u32| rgb_to_hsl(rgba).1;
        let mut last = -1.0;
        for brand in [0.0, 0.3, 0.62, 0.9, 1.0] {
            let tuning = RoleTuning { brand, ..RoleTuning::HOUSE };
            let roles = roles_from_seed_tuned(&SeedColors::HOUSE, Scheme::Light, &tuning);
            assert!((sat(roles.primary.base) - brand).abs() < 0.02, "primary at brand {brand}: {}", sat(roles.primary.base));
            assert!((sat(roles.secondary.base) - brand * 0.55).abs() < 0.02, "secondary at brand {brand}");
            assert!((sat(roles.tertiary.base) - brand * 0.8).abs() < 0.02, "tertiary at brand {brand}");
            assert!(sat(roles.primary.base) > last, "more brand is more colour");
            last = sat(roles.primary.base);
            for (mine, theirs) in [
                (roles.error, house.error),
                (roles.warning, house.warning),
                (roles.success, house.success),
                (roles.info, house.info),
            ] {
                assert_eq!(mine, theirs, "an intent moved with the brand at {brand}");
            }
        }
        // Out of range is clamped rather than handed to the colour maths.
        let over = roles_from_seed_tuned(&SeedColors::HOUSE, Scheme::Light, &RoleTuning { brand: 7.0, ..RoleTuning::HOUSE });
        let full = roles_from_seed_tuned(&SeedColors::HOUSE, Scheme::Light, &RoleTuning { brand: 1.0, ..RoleTuning::HOUSE });
        assert_eq!(over, full);
    }

    /// The lightness targets are where the colours land, in the scheme they
    /// belong to, and the other scheme's base is this one's inverse primary.
    #[test]
    fn the_lightness_targets_are_where_the_families_land() {
        let tuning = RoleTuning {
            brand: 0.62,
            light: FamilyTargets { base: 0.33, container: 0.86, ink: 0.10 },
            dark: FamilyTargets { base: 0.81, container: 0.24, ink: 0.15 },
        };
        let light = roles_from_seed_tuned(&SeedColors::HOUSE, Scheme::Light, &tuning);
        let dark = roles_from_seed_tuned(&SeedColors::HOUSE, Scheme::Dark, &tuning);
        let l = |rgba: u32| rgb_to_hsl(rgba).2;
        for family in [light.primary, light.secondary, light.tertiary, light.success, light.info] {
            assert!((l(family.base) - 0.33).abs() < 0.01, "{:08X}", family.base);
            assert!((l(family.container) - 0.86).abs() < 0.01, "{:08X}", family.container);
        }
        for family in [dark.primary, dark.secondary, dark.tertiary, dark.success, dark.info] {
            assert!((l(family.base) - 0.81).abs() < 0.01, "{:08X}", family.base);
            assert!((l(family.container) - 0.24).abs() < 0.01, "{:08X}", family.container);
        }
        assert_eq!(light.inverse_primary, dark.primary.base);
        assert_eq!(dark.inverse_primary, light.primary.base);
        // The skeleton has no brand to tune and takes none of it.
        assert_eq!(roles_from_seed_tuned(&SeedColors::HOUSE, Scheme::Skeleton, &tuning), roles_for(Scheme::Skeleton));
    }

    /// The ground every ink of a family is really drawn on: the family's own
    /// colours, but for error and warning, whose base every theme keeps as
    /// the older red and amber.
    fn unreadable(roles: &ColorRoles) -> Vec<String> {
        let mut out = Vec::new();
        for quad in roles.entries().chunks(4).take(7) {
            let (on_key, on_base) = quad[1];
            let base = match on_key {
                "color_on_error" => KEPT_ERROR,
                "color_on_warning" => KEPT_WARNING,
                _ => quad[0].1,
            };
            for (key, ink, ground) in [(on_key, on_base, base), (quad[3].0, quad[3].1, quad[2].1)] {
                let ratio = contrast(ink, ground);
                if ratio < READABLE {
                    out.push(format!("{key} {ink:08X} on {ground:08X} is {ratio:.2}:1"));
                }
            }
        }
        out
    }

    /// No tuning, harmony or hue can cost a family its text, because no ink
    /// is ever taken on trust: the targets only say what the rule reaches for
    /// FIRST. Swept well past anything a slider offers -- a base at mid grey,
    /// where neither black nor white is comfortable, a container as dark as
    /// its ink, the two ends swapped over -- since a guarantee that holds
    /// only over the sensible settings is a guarantee about the settings.
    #[test]
    fn no_tuning_can_make_a_family_unreadable() {
        let targets = [
            RoleTuning::HOUSE.light,
            RoleTuning::HOUSE.dark,
            FamilyTargets { base: 0.5, container: 0.5, ink: 0.5 },
            FamilyTargets { base: 0.18, container: 0.18, ink: 0.18 },
            FamilyTargets { base: 0.0, container: 1.0, ink: 0.0 },
            FamilyTargets { base: 1.0, container: 0.0, ink: 1.0 },
            FamilyTargets { base: 0.62, container: 0.41, ink: 0.55 },
        ];
        let mut checked = 0;
        for scheme in [Scheme::Dark, Scheme::Light] {
            for harmony in Harmony::ALL {
                for step in 0..36 {
                    let favourite = hsl_to_rgb(step as f64 * 10.0, 0.85, 0.5);
                    let seed = SeedColors::from_favourite(favourite, harmony);
                    for brand in [0.0, 0.31, 0.62, 1.0] {
                        for light in targets {
                            for dark in targets {
                                let tuning = RoleTuning { brand, light, dark };
                                let bad = unreadable(&roles_from_seed_tuned(&seed, scheme, &tuning));
                                assert!(
                                    bad.is_empty(),
                                    "{} {harmony:?} hue {} {tuning:?}: {bad:#?}",
                                    scheme.theme_name(),
                                    step * 10
                                );
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 2 * 6 * 36 * 4 * 7 * 7);
    }


    /// A family grown from a colour somebody named is that colour, byte for
    /// byte, whatever page it is put to -- including a page it cannot be told
    /// from, which is the case this used to walk the colour out of. Its inks
    /// read on it and on its container whatever the colour, and the intents
    /// are the house rule's.
    #[test]
    fn a_named_colour_is_the_family_base_and_nothing_moves_it() {
        let dark_page = 0x4C4C4CFF;
        let light_page = 0xD8D8D8FF;
        let mut checked = 0;
        for (scheme, page) in [(Scheme::Dark, dark_page), (Scheme::Light, light_page)] {
            for step in 0..36 {
                for (sat, light) in [(0.9, 0.5), (0.5, 0.2), (0.4, 0.85), (0.0, 0.5), (1.0, 0.05), (1.0, 0.97)] {
                    let color = hsl_to_rgb(step as f64 * 10.0, sat, light);
                    let family = family_from_color(scheme, color, page);
                    assert_eq!(family.base, color, "{color:08X} in {}", scheme.theme_name());
                    // And on the page it is nearest of all, its own: still
                    // itself, where the old rule walked it furthest.
                    assert_eq!(family_from_color(scheme, color, color).base, color, "{color:08X} on itself");
                    assert!(contrast(family.on_base, family.base) >= READABLE);
                    assert!(contrast(family.on_container, family.container) >= READABLE);
                    checked += 1;
                }
            }
            let roles = roles_from_colors([0x2060E0FF, 0x20A040FF, 0xC03080FF], scheme, page);
            let house = roles_for(scheme);
            assert_eq!((roles.error, roles.warning, roles.success, roles.info), (house.error, house.warning, house.success, house.info));
            assert!(unreadable(&roles).is_empty(), "{:?}", unreadable(&roles));
        }
        assert_eq!(checked, 2 * 36 * 6);
    }

    /// The neutral is a hue to lean toward and its saturation is how far,
    /// scaled into what each scheme's page can take.
    #[test]
    fn a_neutral_leans_the_grounds_by_how_much_colour_it_has() {
        let seed = |neutral: u32| SeedColors::HOUSE.with_neutral(Some(neutral));
        let blue = hsl_to_rgb(220.0, 1.0, 0.5);
        let (tint, amount) = ground_tint(&seed(blue), Scheme::Dark).unwrap();
        assert_eq!(tint, blue, "the tint is the neutral's hue at full strength");
        assert!((amount - GROUND_TINT_DARK).abs() < 1e-9, "{amount}");
        let (_, amount) = ground_tint(&seed(blue), Scheme::Light).unwrap();
        assert!((amount - GROUND_TINT_LIGHT).abs() < 1e-9, "{amount}");
        // Half the colour is half the lean, toward the same full-strength tint.
        let (tint, amount) = ground_tint(&seed(hsl_to_rgb(220.0, 0.5, 0.5)), Scheme::Dark).unwrap();
        assert!(apart(rgb_to_hsl(tint).0, 220.0) < 1.0 && rgb_to_hsl(tint).1 > 0.99);
        assert!((amount - GROUND_TINT_DARK * 0.5).abs() < 0.005, "{amount}");
        // A grey has no hue to lean toward, and the skeleton has no knob.
        assert_eq!(ground_tint(&seed(0x808080FF), Scheme::Dark), None);
        assert_eq!(ground_tint(&seed(blue), Scheme::Skeleton), None);
        // The roles never read it: the grounds are the theme file's business.
        assert_eq!(roles_from_seed(&seed(blue), Scheme::Dark), roles_for(Scheme::Dark));
    }

    /// The two tint globals are keys `theme_source_with_globals` replaces, in
    /// both themes that have a tint at all -- which is the whole of how a
    /// neutral reaches the page.
    #[test]
    fn the_ground_tint_goes_in_as_globals() {
        for scheme in [Scheme::Dark, Scheme::Light] {
            let (tint, amount) = ground_tint(&SeedColors::HOUSE.with_neutral(Some(0x0044FFFF)), scheme).unwrap();
            let globals = [
                ("color_tint".to_string(), TokenValue::Color(tint)),
                ("color_tint_amount".to_string(), TokenValue::Num(amount)),
            ];
            assert!(globals.iter().all(|(key, _)| is_global_key(key)));
            let out = theme_source_with_globals("tinted", scheme.source(), &globals);
            assert!(out.contains(&format!("\n        color_tint: #x{tint:08X}\n")), "{}", scheme.theme_name());
            assert!(out.contains(&format!("\n        color_tint_amount: {amount:?}\n")), "{}", scheme.theme_name());
            assert!(out.contains("theme.color_w * mix(#ffffff, theme.color_tint, theme.color_tint_amount)"));
        }
    }

    #[test]
    fn a_sheet_is_a_base_line_then_assignments_then_true() {
        let values = [
            ("corner_radius".to_string(), TokenValue::Num(6.0)),
            ("color_primary".to_string(), TokenValue::Color(0xA53D27FF)),
            ("mspace_1".to_string(), TokenValue::Raw("mod.turtle.Inset{top: 3.0 right: 3.0 bottom: 3.0 left: 3.0}".to_string())),
        ];
        let sheet = export_sheet_source(Scheme::Light, &values);
        assert_eq!(
            sheet,
            "mod.theme = mod.themes.light\n\
             mod.theme.corner_radius = 6.0\n\
             mod.theme.color_primary = #xA53D27FF\n\
             mod.theme.mspace_1 = mod.turtle.Inset{top: 3.0 right: 3.0 bottom: 3.0 left: 3.0}\n\
             true\n"
        );
        assert_eq!(assigned_keys(&sheet), vec!["corner_radius", "color_primary", "mspace_1"]);
        // The first line is the one the library reads a sheet's appearance
        // off, and the shipped sheets open the same way.
        let shipped = include_str!("../../themes/macos-dark/theme.splash");
        assert_eq!(shipped.lines().next(), export_sheet_source(Scheme::Dark, &[]).lines().next());
        assert_eq!(shipped.lines().last().map(str::trim), Some("true"));
    }
