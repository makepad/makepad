    use super::*;
    use crate::desktop_style::{install, uninstall, StyleSheet};
    use crate::makepad_platform::*;
    use crate::script_eval;

    fn val(vm: &mut ScriptVm, key: &str) -> Option<u32> {
        let theme = vm.module(id!(theme));
        vm.value(theme, LiveId::from_str(key)).as_color()
    }

    /// How the pair really reads. An ink is often the theme's text colour,
    /// which carries an alpha, so it is laid over its ground before being
    /// measured: white at 65% on a mid grey is not white.
    fn reads(ground: u32, ink: u32) -> f64 {
        reads_on(ground, ink)
    }

    struct ThemeSnap {
        label: String,
        colors: Vec<(&'static str, Option<u32>)>,
    }

    /// One walk of every base theme and every sheet. The three contrast tests
    /// read the same reloads; building the library twelve times per test was
    /// the whole cost (about 0.25 s each).
    fn snaps() -> &'static [ThemeSnap] {
        use std::sync::OnceLock;
        static SNAPS: OnceLock<Vec<ThemeSnap>> = OnceLock::new();
        SNAPS.get_or_init(|| {
            let mut keys = Vec::new();
            for pairs in [MEANING, SURFACES, VARIANTS, INVERSE] {
                for (ground, ink) in pairs {
                    if !keys.contains(ground) {
                        keys.push(*ground);
                    }
                    if !keys.contains(ink) {
                        keys.push(*ink);
                    }
                }
            }
            let mut out = Vec::new();
            walk(&mut |vm, label| {
                let colors = keys.iter().map(|key| (*key, val(vm, key))).collect();
                out.push(ThemeSnap { label: label.to_string(), colors });
            });
            out
        })
    }

    fn snap_failures(pairs: &[(&str, &str)], need: f64) -> Vec<String> {
        let mut out = Vec::new();
        for snap in snaps() {
            for (ground, ink) in pairs {
                let color = |name: &str| {
                    snap.colors.iter().find(|(key, _)| *key == name).and_then(|(_, value)| *value)
                };
                if let (Some(ground_color), Some(ink_color)) = (color(ground), color(ink)) {
                    let contrast = reads(ground_color | 0xFF, ink_color);
                    if contrast < need {
                        out.push(format!(
                            "{}: {ink} on {ground} = {contrast:.2}, wanted {need}",
                            snap.label
                        ));
                    }
                }
            }
        }
        out
    }

    /// Walks the base themes and then every sheet, handing each to `check`.
    fn walk(check: &mut dyn FnMut(&mut ScriptVm, &str)) {
        // A fresh VM: this walk reloads every sheet and uninstalls at the end,
        // which must not leak into another test's context.
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            check(vm, "dark");
            script_eval!(vm, {
                mod.theme = mod.themes.light
            });
            check(vm, "light");
            script_eval!(vm, {
                mod.theme = mod.themes.skeleton
            });
            check(vm, "skeleton");
            for entry in crate::desktop_style::catalogue() {
                install(vm, StyleSheet::load(entry));
                vm.capture_errors();
                vm.with_reload(crate::script_mod);
                let errors = vm.take_errors();
                assert!(errors.is_empty(), "{}: {errors:?}", entry.id);
                check(vm, entry.id);
            }
            uninstall(vm);
        });
    }

    /// Red is an error under every style, but the ground a sheet gives that
    /// name is its own, and what reads on ours may not read on theirs: black
    /// chosen for our green stood at 4.2:1 on the darker green six sheets
    /// use. The derivation asks the ground that is actually there, and this
    /// holds it to the answer.
    #[test]
    fn a_meaning_family_reads_on_its_own_ground_under_every_sheet() {
        let bad = snap_failures(MEANING, READABLE);
        assert!(bad.is_empty(), "text below {READABLE}:1 on its own ground:
{}", bad.join("
"));
    }

    /// The last statement of an evaluated script is swallowed, so a derived
    /// script that ends on an assignment loses it, silently and without an
    /// error: the role stayed at whatever it was before the sheet. Every
    /// sheet the library ships ends with the same bare `true` for the same
    /// reason. Read the sheets rather than trusting the memory of it.
    #[test]
    fn a_derived_script_ends_in_a_statement_it_can_afford_to_lose() {
        let script = sheet_roles_script("mod.theme = mod.themes.light
", &mut |_| Some(0x808080FF));
        assert_eq!(script.lines().last(), Some("true"), "{script}");
        for entry in crate::desktop_style::catalogue() {
            // The widget half as well: two sheets once put their panel frame
            // after the `true`, and the last of those lines never ran.
            for (half, text) in [("theme", entry.theme), ("widgets", entry.widgets)] {
                assert_eq!(text.lines().last().map(str::trim), Some("true"), "{} {half}", entry.id);
            }
        }
    }

    /// A raised surface is still a surface somebody reads off. Every rung of
    /// the ladder is a ground in the library -- the high one alone is the
    /// ground of thirty-one widget files -- and the ink on it has to hold up
    /// on all of them, in every theme and under every sheet.
    #[test]
    fn the_surface_ladder_carries_its_ink_on_every_rung() {
        let mut bad = snap_failures(SURFACES, READABLE);
        bad.extend(snap_failures(VARIANTS, LEGIBLE));
        assert!(bad.is_empty(), "ink that does not hold on its rung:
{}", bad.join("
"));
    }

    /// A tooltip and a snackbar are a page of the opposite scheme, and the
    /// only ink there is for that page is `color_inverse_on_surface`. Neither
    /// the ladder derivation nor the blend re-derives the pair, and a sheet
    /// that sets one of the two and not the other gets the base theme's other
    /// half, so nothing else in the library has ever asked whether the two
    /// still stand apart.
    #[test]
    fn the_inverse_page_carries_its_own_ink_under_every_sheet() {
        let bad = snap_failures(INVERSE, READABLE);
        assert!(bad.is_empty(), "ink that does not hold on the inverse page:
{}", bad.join("
"));
    }
